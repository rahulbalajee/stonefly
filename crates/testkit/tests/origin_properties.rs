#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]
//! Properties of the fake origin over random stream shapes, clocks and fault sequences, seen
//! as a client sees them:
//!
//! - every playlist it serves parses with zero diagnostics;
//! - a media playlist answers an error only when a fault in force injects exactly that error,
//!   or with "not started" before the client has ever seen the stream start;
//! - once a rendition has served a playlist lasting three target durations, every later one
//!   lasts that long too (RFC 8216 section 6.2.2);
//! - every segment a served media playlist lists can be fetched, unless the playlist declares
//!   it a gap or a segment status fault in force injects the error it answers;
//! - a rendition's `EXT-X-DISCONTINUITY-SEQUENCE` never decreases (RFC 8216 section 6.2.2),
//!   with looping media and signalled clock steps alike;
//! - with no fault in force, a media playlist is the wall-clock window;
//! - a playlist a freeze or a cache holds never moves, and a fault applied while one holds it
//!   shapes only the segments the stream produces after it; so does a signalled clock step,
//!   which tags the first segment it stamps.
//!
//! The faults that break playlists or connections on purpose (`malformed_playlist`,
//! `connection`) and the slow ones are left out; their own tests cover them.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use jiff::{SignedDuration, Timestamp};
use proptest::prelude::*;
use serde_json::{Value, json};
use stonefly_application::ports::Clock;
use stonefly_infra_media::hls::{self, MediaPlaylist, Playlist};
use stonefly_testkit::FixedClock;
use stonefly_testkit::origin::{
    ActiveFault, Fault, Name, Origin, OriginConfig, SegmentError, SegmentRequest, SegmentSource,
    SyntheticSegments, Target,
};
use tower::ServiceExt;

#[derive(Debug)]
struct Looping(u64);

impl SegmentSource for Looping {
    fn kind(&self) -> &'static str {
        "looping-test"
    }

    fn loop_length(&self) -> Option<u64> {
        Some(self.0)
    }

    fn check(&self, _config: &OriginConfig) -> Result<(), SegmentError> {
        Ok(())
    }

    fn segment(&self, _request: &SegmentRequest<'_>) -> Result<Bytes, SegmentError> {
        Ok(Bytes::from_static(b"looping"))
    }
}

#[derive(Debug, Clone)]
enum Step {
    Advance(i64),
    Apply(Value),
    Clear,
    ClearKind(&'static str),
}

const RENDITIONS: [&str; 3] = ["a", "b", "c"];

fn fault() -> impl Strategy<Value = Value> {
    let rendition = prop_oneof![Just("a"), Just("b"), Just("c")];
    prop_oneof![
        Just(json!({"kind": "stall"})),
        rendition.clone().prop_map(|rendition| json!({"kind": "stall", "rendition": rendition})),
        (1u32..100).prop_map(|percent| json!({"kind": "drift", "rate": f64::from(percent) / 100.0})),
        proptest::option::of(rendition.clone())
            .prop_map(|rendition| json!({"kind": "gap", "rendition": rendition})),
        (1i64..2_000).prop_map(|millis| json!({"kind": "irregular_cadence", "spread": format!("{millis}ms")})),
        Just(json!({"kind": "end_list"})),
        (prop_oneof![Just("master"), Just("media"), Just("segment")], 400u16..600)
            .prop_map(|(target, status)| json!({"kind": "http_status", "target": target, "status": status})),
        (rendition.clone(), 400u16..600).prop_map(|(rendition, status)| {
            json!({"kind": "http_status", "target": "media", "status": status, "rendition": rendition})
        }),
        rendition.prop_map(|rendition| json!({"kind": "drop_rendition", "rendition": rendition})),
        (-5_000i64..5_000)
            .prop_filter("non-zero", |by| *by != 0)
            .prop_map(|by| json!({"kind": "sequence_jump", "by": by})),
        pdt_skew(),
        Just(json!({"kind": "require_token", "token": "tok"})),
        (1i64..40_000).prop_map(|millis| json!({"kind": "stale_cache", "ttl": format!("{millis}ms")})),
        // At or below the stream's own target duration it is refused, which must change nothing.
        (1u64..20).prop_map(|target| json!({"kind": "inflated_target", "target_duration": target})),
    ]
}

/// A clock step of up to a day either way, signalled or not.
fn pdt_skew() -> impl Strategy<Value = Value> {
    (
        (-86_400i64..86_400).prop_filter("non-zero", |by| *by != 0),
        any::<bool>(),
    )
        .prop_map(|(by, discontinuity)| {
            json!({"kind": "pdt_skew", "by": format!("{by}s"), "discontinuity": discontinuity})
        })
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        8 => (0i64..20_000).prop_map(Step::Advance),
        6 => fault().prop_map(Step::Apply),
        1 => Just(Step::Clear),
        1 => proptest::sample::select(&Fault::KINDS[..]).prop_map(Step::ClearKind),
    ]
}

/// Segment durations in milliseconds with a window that keeps three target durations.
fn shape() -> impl Strategy<Value = (i64, u32)> {
    prop_oneof![
        Just(1_000i64),
        Just(1_500),
        Just(2_000),
        Just(4_000),
        Just(6_006)
    ]
    .prop_flat_map(|millis| {
        let target = (millis + 999) / 1_000;
        let minimum = u32::try_from((target * 3_000 + millis - 1) / millis)
            .unwrap()
            .max(4);
        (Just(millis), minimum..minimum + 8)
    })
}

struct Reply {
    status: StatusCode,
    body: Bytes,
}

async fn get(origin: &Origin, path: &str) -> Reply {
    let response = origin
        .router()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    Reply { status, body }
}

fn parse_clean(body: &[u8]) -> Playlist {
    let text = String::from_utf8_lossy(body);
    let parsed = hls::parse(body).unwrap_or_else(|invalid| panic!("{invalid}\n{text}"));
    assert!(
        parsed.diagnostics.is_empty(),
        "{:?}\n{text}",
        parsed.diagnostics
    );
    parsed.playlist
}

/// The status the faults in force inject on `target` requests for `rendition`: the latest
/// applied fault that covers it wins, as the origin documents.
fn injected(faults: &[ActiveFault], target: Target, rendition: &str) -> Option<StatusCode> {
    let mut status = None;
    for active in faults {
        if let Fault::HttpStatus {
            target: on,
            status: code,
            rendition: only,
        } = &active.fault
            && *on == target
            && only.as_ref().is_none_or(|name| name.as_str() == rendition)
        {
            status = Some(StatusCode::from_u16(*code).unwrap());
        }
    }
    status
}

fn listed_seconds(media: &MediaPlaylist) -> f64 {
    media.segments.iter().map(|segment| segment.duration).sum()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn what_a_client_sees_is_clean_consistent_and_fetchable(
        (millis, window) in shape(),
        loop_length in prop_oneof![Just(None), (1u64..20).prop_map(Some)],
        start in 0i64..100_000,
        steps in proptest::collection::vec(step(), 1..30),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let config = OriginConfig::from_json(&json!({"streams": [{
                "name": "demo",
                "segment_duration": format!("{millis}ms"),
                "window": window,
                "epoch": "2026-01-01T00:00:00Z",
                "renditions": [
                    {"name": "a", "bandwidth": 3000, "codecs": "avc1.64001f"},
                    {"name": "b", "bandwidth": 2000, "codecs": "avc1.64001f"},
                    {"name": "c", "bandwidth": 1000, "codecs": "avc1.64001f"}
                ]
            }]}).to_string()).unwrap();
            let epoch: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
            let clock = Arc::new(FixedClock::at(epoch.checked_add(SignedDuration::from_millis(start)).unwrap()));
            let source: Arc<dyn SegmentSource> = match loop_length {
                Some(length) => Arc::new(Looping(length)),
                None => Arc::new(SyntheticSegments),
            };
            let origin = Origin::new(config, clock.clone(), source).unwrap();
            let target_seconds = f64::from(u32::try_from((millis + 999) / 1_000).unwrap());
            // Renditions the client has seen a playlist of, and of three target durations.
            let mut started: HashSet<&str> = HashSet::new();
            let mut full: HashSet<&str> = HashSet::new();
            let mut discontinuity_sequences: HashMap<&str, u64> = HashMap::new();

            for step in steps {
                match step {
                    Step::Advance(by) => clock.advance(SignedDuration::from_millis(by)),
                    Step::Apply(fault) => {
                        let parsed: Fault = serde_json::from_value(fault).unwrap();
                        // Some faults are refused in some states (the last rendition, a jump
                        // below zero); a refusal must leave the stream as it was.
                        let before = origin.status("demo").unwrap().faults;
                        if origin.apply_fault("demo", parsed).is_err() {
                            prop_assert_eq!(origin.status("demo").unwrap().faults, before);
                        }
                    }
                    Step::Clear => {
                        origin.clear_faults("demo").unwrap();
                    }
                    Step::ClearKind(kind) => {
                        origin.clear_fault_kind("demo", kind).unwrap();
                    }
                }
                let faults = origin.status("demo").unwrap().faults;

                let master = get(&origin, "/live/demo/master.m3u8?token=tok").await;
                if master.status == StatusCode::OK {
                    parse_clean(&master.body);
                } else {
                    prop_assert_eq!(Some(master.status), injected(&faults, Target::Multivariant, ""));
                }
                for rendition in RENDITIONS {
                    let reply = get(&origin, &format!("/live/demo/{rendition}/index.m3u8?token=tok")).await;
                    if reply.status != StatusCode::OK {
                        let expected = injected(&faults, Target::Media, rendition);
                        if expected != Some(reply.status) {
                            // Only a stream the client has never seen start may say so.
                            prop_assert_eq!(reply.status, StatusCode::NOT_FOUND);
                            prop_assert_eq!(&reply.body[..], &b"the stream has not started"[..]);
                            prop_assert!(!started.contains(rendition), "{} says it has not started", rendition);
                        }
                        continue;
                    }
                    let Playlist::Media(media) = parse_clean(&reply.body) else {
                        panic!("not a media playlist");
                    };
                    started.insert(rendition);
                    let before = discontinuity_sequences.insert(rendition, media.discontinuity_sequence);
                    prop_assert!(
                        before.is_none_or(|before| before <= media.discontinuity_sequence),
                        "{} discontinuity sequence went from {:?} to {}", rendition, before, media.discontinuity_sequence
                    );
                    let seconds = listed_seconds(&media);
                    if seconds >= 3.0 * target_seconds {
                        full.insert(rendition);
                    } else {
                        prop_assert!(!full.contains(rendition), "{} lists {} s, under three target durations", rendition, seconds);
                    }
                    let failing = injected(&faults, Target::Segment, rendition);
                    for listed in [&media.segments[0], &media.segments[media.segments.len() - 1]] {
                        let uri = &listed.uri;
                        let segment = get(&origin, &format!("/live/demo/{rendition}/{uri}")).await;
                        let gap = listed.gap && segment.status == StatusCode::NOT_FOUND;
                        prop_assert!(
                            segment.status == StatusCode::OK || Some(segment.status) == failing || gap,
                            "{} answered {}", uri, segment.status
                        );
                    }
                    if faults.is_empty() {
                        let elapsed = elapsed_millis(&clock, epoch);
                        let completed = u64::try_from(elapsed / millis).unwrap();
                        let first = completed - 1 - u64::from(window - 1).min(completed - 1);
                        prop_assert_eq!(media.media_sequence, first);
                        prop_assert_eq!(media.newest_sequence(), Some(completed - 1));
                    }
                }
            }
            Ok(())
        })?;
    }
}

fn elapsed_millis(clock: &FixedClock, epoch: Timestamp) -> i64 {
    (clock.now().as_millisecond() - epoch.as_millisecond()).max(0)
}

/// The faults that hold a view (the freezes, the cache), the ones that map it onto the
/// timeline or label it (drift, sequence jump, PDT skew) and the ones that shape the segments
/// produced after them (gap, irregular cadence), in any order and replacing each other.
fn mapping_fault() -> impl Strategy<Value = Value> {
    let rendition = prop_oneof![Just("a"), Just("b"), Just("c")];
    prop_oneof![
        Just(json!({"kind": "stall"})),
        rendition
            .clone()
            .prop_map(|rendition| json!({"kind": "stall", "rendition": rendition})),
        proptest::option::of(rendition.clone())
            .prop_map(|rendition| json!({"kind": "gap", "rendition": rendition})),
        (1i64..2_000, proptest::option::of(rendition)).prop_map(|(millis, rendition)| {
            json!({"kind": "irregular_cadence", "spread": format!("{millis}ms"), "rendition": rendition})
        }),
        Just(json!({"kind": "end_list"})),
        (1u32..100)
            .prop_map(|percent| json!({"kind": "drift", "rate": f64::from(percent) / 100.0})),
        (1i64..40_000)
            .prop_map(|millis| json!({"kind": "stale_cache", "ttl": format!("{millis}ms")})),
        (-5_000i64..5_000)
            .prop_filter("non-zero", |by| *by != 0)
            .prop_map(|by| json!({"kind": "sequence_jump", "by": by})),
        pdt_skew(),
    ]
}

const MAPPING_KINDS: [&str; 8] = [
    "stall",
    "end_list",
    "drift",
    "stale_cache",
    "sequence_jump",
    "pdt_skew",
    "gap",
    "irregular_cadence",
];

fn mapping_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => (0i64..20_000).prop_map(Step::Advance),
        6 => mapping_fault().prop_map(Step::Apply),
        1 => Just(Step::Clear),
        2 => proptest::sample::select(&MAPPING_KINDS[..]).prop_map(Step::ClearKind),
    ]
}

/// What the faults in force say about one rendition, read from the control API.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Held {
    /// A stall of the stream or of the rendition, or an end of stream, holds its playlist.
    frozen: bool,
    /// The fill a cache in front shows: the latest multiple of the ttl from the epoch, or the
    /// moment the cache was applied if that is later.
    fill: Option<Timestamp>,
    sequence_offset: i64,
    pdt_skew: SignedDuration,
}

fn held(faults: &[ActiveFault], rendition: &str, epoch: Timestamp, now: Timestamp) -> Held {
    let mut held = Held {
        frozen: false,
        fill: None,
        sequence_offset: 0,
        pdt_skew: SignedDuration::ZERO,
    };
    for active in faults {
        match &active.fault {
            Fault::Stall { rendition: only } => {
                held.frozen |= only.as_ref().is_none_or(|name| name.as_str() == rendition);
            }
            Fault::EndList {} => held.frozen = true,
            Fault::StaleCache { ttl } => {
                let period = ttl.as_nanos();
                let elapsed = now.as_nanosecond() - epoch.as_nanosecond();
                let fill = Timestamp::from_nanosecond(
                    epoch.as_nanosecond() + elapsed.div_euclid(period) * period,
                )
                .unwrap();
                held.fill = Some(fill.max(active.applied_at).min(now));
            }
            Fault::SequenceJump { by } => held.sequence_offset = *by,
            Fault::PdtSkew {
                by,
                discontinuity: false,
            } => held.pdt_skew = *by,
            // Stamps what is produced after it, not what a playlist shows: see `Steps`.
            Fault::PdtSkew {
                discontinuity: true,
                ..
            } => {}
            Fault::Drift { .. }
            | Fault::HttpStatus { .. }
            | Fault::Connection { .. }
            | Fault::SlowSegments { .. }
            | Fault::DropRendition { .. }
            | Fault::RequireToken { .. }
            | Fault::Gap { .. }
            | Fault::IrregularCadence { .. }
            | Fault::MalformedPlaylist { .. }
            | Fault::InflatedTarget { .. } => {}
        }
    }
    held
}

/// A gap or an irregular cadence the origin accepted, with the first segment it must shape:
/// the one being produced when it was applied.
#[derive(Debug, Clone)]
struct Anchored {
    fault: Fault,
    applied_at: Timestamp,
    from: u64,
}

/// What the gap and the cadence in force for `rendition` declare: the first gap, and the
/// spread with the first segment it shapes. The latest applied that covers it wins.
fn shaping(
    faults: &[ActiveFault],
    anchored: &[Anchored],
    rendition: &str,
) -> (Option<u64>, Option<(SignedDuration, u64)>) {
    let from = |active: &ActiveFault| {
        anchored
            .iter()
            .rev()
            .find(|anchor| anchor.fault == active.fault && anchor.applied_at == active.applied_at)
            .map(|anchor| anchor.from)
            .unwrap()
    };
    let covers = |only: Option<&Name>| only.is_none_or(|name| name.as_str() == rendition);
    let mut gaps_from = None;
    let mut cadence = None;
    for active in faults {
        if let Fault::Gap { rendition: only } = &active.fault
            && covers(only.as_ref())
        {
            gaps_from = Some(from(active));
        }
        if let Fault::IrregularCadence {
            spread,
            rendition: only,
        } = &active.fault
            && covers(only.as_ref())
        {
            cadence = Some((*spread, from(active)));
        }
    }
    (gaps_from, cadence)
}

/// The `EXTINF` of segment `index` under `cadence`, as the fault documents it: from the first
/// segment it shapes, the multiples of three are two thirds of the spread short and the others
/// a third long.
fn declared(millis: i64, cadence: Option<(SignedDuration, u64)>, index: u64) -> f64 {
    let segment = SignedDuration::from_millis(millis);
    let duration = match cadence {
        Some((spread, from)) if index >= from => {
            let third = spread / 3;
            if index.is_multiple_of(3) {
                segment - third * 2
            } else {
                segment + third
            }
        }
        Some(_) | None => segment,
    };
    duration.as_secs_f64()
}

/// The signalled clock steps a client must see, built from what the test applied and when, by
/// the rule the fault documents: from the segment being produced when a signalled skew is
/// applied, timestamps run its `by` off the timeline and that segment carries a
/// discontinuity; clearing it, or replacing it with an unsignalled one, steps back the same
/// way. Changes while one segment is produced make one step, and one to the offset already in
/// force makes none.
#[derive(Debug, Default)]
struct Steps(Vec<(u64, SignedDuration)>);

impl Steps {
    fn offset(&self, index: u64) -> SignedDuration {
        self.0
            .iter()
            .rev()
            .find(|(from, _)| *from <= index)
            .map_or(SignedDuration::ZERO, |(_, offset)| *offset)
    }

    fn step(&mut self, from: u64, offset: SignedDuration) {
        self.0.retain(|(at, _)| *at < from);
        if self.offset(from) != offset {
            self.0.push((from, offset));
        }
    }

    fn tagged(&self, index: u64) -> bool {
        self.0.iter().any(|(from, _)| *from == index)
    }

    fn before(&self, first: u64) -> u64 {
        u64::try_from(self.0.iter().filter(|(from, _)| *from < first).count()).unwrap()
    }
}

/// One media playlist as a client saw it: the timeline segments it listed, read back from
/// their sequence numbers, and what held it.
#[derive(Debug, Clone)]
struct Seen {
    held: Held,
    indices: Vec<u64>,
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// However faults are applied, replaced and cleared, also several at one instant: a
    /// playlist a freeze holds, or a cached copy between two fills, never changes, and the
    /// newest segment a client sees never goes back. Sequence numbers and program date times
    /// are labels on the timeline: the numbers go back only by what a sequence jump in force
    /// says, and every listed segment can be fetched, or answers 404 when declared a gap.
    ///
    /// A freeze or a cache holds what playlists show, not what the stream produces: a gap or
    /// an irregular cadence shapes exactly the segments from the one being produced when it
    /// was applied, on the stream's media clock, so one applied during a freeze never alters a
    /// segment completed before it. That segment is read from a twin of the stream that only
    /// the drifts reach, whose newest segment is the newest the stream has produced.
    #[test]
    fn held_views_never_move_and_the_newest_segment_never_goes_back(
        (millis, window) in shape(),
        start in 0i64..100_000,
        steps in proptest::collection::vec(mapping_step(), 1..40),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let config = OriginConfig::from_json(&json!({"streams": [{
                "name": "demo",
                "segment_duration": format!("{millis}ms"),
                "window": window,
                "epoch": "2026-01-01T00:00:00Z",
                "renditions": [
                    {"name": "a", "bandwidth": 3000, "codecs": "avc1.64001f"},
                    {"name": "b", "bandwidth": 2000, "codecs": "avc1.64001f"},
                    {"name": "c", "bandwidth": 1000, "codecs": "avc1.64001f"}
                ]
            }]}).to_string()).unwrap();
            let epoch: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
            let clock = Arc::new(FixedClock::at(epoch.checked_add(SignedDuration::from_millis(start)).unwrap()));
            let origin = Origin::new(config.clone(), clock.clone(), Arc::new(SyntheticSegments)).unwrap();
            let producing = Origin::new(config, clock.clone(), Arc::new(SyntheticSegments)).unwrap();
            let mut anchored: Vec<Anchored> = Vec::new();
            let mut clock_steps = Steps::default();
            let mut last: HashMap<&str, Seen> = HashMap::new();

            for (number, step) in steps.into_iter().enumerate() {
                let action = format!("{step:?}");
                // The segment the stream is producing before this step changes anything.
                let producing_now = producing.status("demo").unwrap().newest_sequence.map_or(0, |newest| newest + 1);
                // Applying a cache fills it afresh, even at the instant of the previous fill.
                let refilled = matches!(&step, Step::Apply(fault) if fault["kind"] == "stale_cache");
                match step {
                    Step::Advance(by) => clock.advance(SignedDuration::from_millis(by)),
                    Step::Apply(fault) => {
                        let parsed: Fault = serde_json::from_value(fault).unwrap();
                        // A refused fault (a jump below zero) leaves the stream as it was; the
                        // property above checks that.
                        if origin.apply_fault("demo", parsed.clone()).is_err() {
                            continue;
                        }
                        if matches!(parsed, Fault::Drift { .. }) {
                            producing.apply_fault("demo", parsed.clone()).unwrap();
                        }
                        if let Fault::PdtSkew { by, discontinuity } = &parsed {
                            let offset = if *discontinuity { *by } else { SignedDuration::ZERO };
                            clock_steps.step(producing_now, offset);
                        }
                        if matches!(parsed, Fault::Gap { .. } | Fault::IrregularCadence { .. }) {
                            let newest = producing.status("demo").unwrap().newest_sequence;
                            anchored.push(Anchored {
                                fault: parsed,
                                applied_at: clock.now(),
                                from: newest.map_or(0, |newest| newest + 1),
                            });
                        }
                    }
                    Step::Clear => {
                        origin.clear_faults("demo").unwrap();
                        producing.clear_faults("demo").unwrap();
                        clock_steps.step(producing_now, SignedDuration::ZERO);
                    }
                    Step::ClearKind(kind) => {
                        origin.clear_fault_kind("demo", kind).unwrap();
                        producing.clear_fault_kind("demo", kind).unwrap();
                        if kind == "pdt_skew" {
                            clock_steps.step(producing_now, SignedDuration::ZERO);
                        }
                    }
                }
                let now = clock.now();
                let faults = origin.status("demo").unwrap().faults;
                for rendition in RENDITIONS {
                    let reply = get(&origin, &format!("/live/demo/{rendition}/index.m3u8")).await;
                    if reply.status != StatusCode::OK {
                        prop_assert_eq!(&reply.body[..], &b"the stream has not started"[..]);
                        continue;
                    }
                    let Playlist::Media(media) = parse_clean(&reply.body) else {
                        panic!("not a media playlist");
                    };
                    let held = held(&faults, rendition, epoch, now);
                    let (gaps_from, cadence) = shaping(&faults, &anchored, rendition);
                    let mut indices = Vec::new();
                    for (position, segment) in media.segments.iter().enumerate() {
                        let sequence = i64::try_from(media.sequence_of(position)).unwrap();
                        let index = u64::try_from(sequence - held.sequence_offset).unwrap();
                        // Its timestamp is where the timeline puts it, moved by the signalled
                        // steps up to it and by an unsignalled skew in force.
                        let start = epoch
                            .checked_add(SignedDuration::from_millis(i64::try_from(index).unwrap() * millis))
                            .unwrap();
                        let stamped = start
                            .checked_add(clock_steps.offset(index))
                            .and_then(|at| at.checked_add(held.pdt_skew))
                            .unwrap();
                        prop_assert_eq!(
                            segment.program_date_time,
                            Some(stamped),
                            "step {} {}: {} segment {} numbered {} under a jump of {}, steps {:?}",
                            number, action, rendition, index, sequence, held.sequence_offset, clock_steps
                        );
                        prop_assert_eq!(
                            segment.discontinuity,
                            clock_steps.tagged(index),
                            "step {} {}: {} segment {} under steps {:?}", number, action, rendition, index, clock_steps
                        );
                        if position == 0 {
                            prop_assert_eq!(
                                media.discontinuity_sequence,
                                clock_steps.before(index),
                                "step {} {}: {} from segment {} under steps {:?}", number, action, rendition, index, clock_steps
                            );
                        }
                        prop_assert_eq!(&segment.uri, &format!("{sequence}.ts"));
                        prop_assert_eq!(
                            segment.gap,
                            gaps_from.is_some_and(|from| index >= from),
                            "step {} {}: {} segment {} under gaps from {:?}", number, action, rendition, index, gaps_from
                        );
                        prop_assert_eq!(
                            segment.duration,
                            declared(millis, cadence, index),
                            "step {} {}: {} segment {} under {:?}", number, action, rendition, index, cadence
                        );
                        indices.push(index);
                    }
                    for listed in [&media.segments[0], &media.segments[media.segments.len() - 1]] {
                        let uri = &listed.uri;
                        let expected = if listed.gap { StatusCode::NOT_FOUND } else { StatusCode::OK };
                        let segment = get(&origin, &format!("/live/demo/{rendition}/{uri}")).await;
                        prop_assert_eq!(segment.status, expected, "step {} {}: {} {}", number, action, rendition, uri);
                    }
                    let seen = Seen { held, indices };
                    if let Some(before) = last.get(rendition) {
                        let context = format!("step {number} {action}: {rendition} {before:?} then {seen:?}");
                        prop_assert!(seen.indices.last() >= before.indices.last(), "went back: {}", context);
                        let still_frozen = before.held.frozen && seen.held.frozen && before.held.fill == seen.held.fill;
                        let same_fill = !before.held.frozen && !seen.held.frozen && !refilled
                            && seen.held.fill.is_some() && before.held.fill == seen.held.fill;
                        if still_frozen || same_fill {
                            prop_assert_eq!(&seen.indices, &before.indices, "moved: {}", context);
                        }
                    }
                    last.insert(rendition, seen);
                }
            }
            Ok(())
        })?;
    }
}
