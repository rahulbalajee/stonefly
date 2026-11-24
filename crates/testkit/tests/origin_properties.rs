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
//! - with no fault in force, a media playlist is the wall-clock window.
//!
//! The faults that break playlists or connections on purpose (`malformed_playlist`,
//! `connection`) and the slow ones are left out; their own tests cover them.

use std::collections::HashSet;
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
    ActiveFault, Fault, Origin, OriginConfig, SegmentError, SegmentRequest, SegmentSource,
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
        (-86_400i64..86_400)
            .prop_filter("non-zero", |by| *by != 0)
            .prop_map(|by| json!({"kind": "pdt_skew", "by": format!("{by}s")})),
        Just(json!({"kind": "require_token", "token": "tok"})),
        (1i64..40_000).prop_map(|millis| json!({"kind": "stale_cache", "ttl": format!("{millis}ms")})),
    ]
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
