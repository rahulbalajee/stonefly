#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]
//! Every probe rule, driven to each of its levels by a fault of the fake origin.
//!
//! A simulated probe reads the origin the way an agent does (the ladder every target
//! duration, each rendition at the reload cadence of RFC 8216 section 6.3.4, every new
//! segment timed), through the real HLS reader of `stonefly-infra-media`, and feeds what it
//! saw to the real `EndpointState` of `stonefly-domain`. Nothing touches the network and
//! nothing sleeps: the origin's clock is a `FixedClock` the probe moves, and download times
//! come from tokio's paused clock, which jumps over every delay the origin injects.
//!
//! This is the fast, network-free precursor of task 1.2.5, which runs the same rules against
//! the origin over HTTP with the real fetcher (`crates/infra-http/tests/against_origin.rs`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::Request;
use http_body_util::BodyExt;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use stonefly_domain::probe::{
    CheckKind, CheckResult, CheckSet, EndpointState, FailureKind, FetchFailure, Judging,
    LadderOutcome, LadderRead, Level, Observations, ReadOutcome, RenditionKey, RenditionRead,
    SampleOutcome, SegmentSample, Severity, Status, Thresholds,
};
use stonefly_infra_media::hls::{self, Playlist};
use stonefly_infra_media::{Manifest, ManifestFormat, reader_for};
use stonefly_testkit::FixedClock;
use stonefly_testkit::origin::{
    Fault, Origin, OriginConfig, SegmentError, SegmentRequest, SegmentSource, SyntheticSegments,
};
use tower::ServiceExt;

/// The built-in stream's target duration, and its segment duration.
const TD: SignedDuration = SignedDuration::from_secs(4);
const RENDITIONS: [&str; 3] = ["720p", "540p", "360p"];
/// The fetcher's limits (plan section 4.6): first byte in 5 s, a segment in at most
/// min(3 x segment duration, 30 s), a playlist in 10 s.
const FIRST_BYTE: Duration = Duration::from_secs(5);
const SEGMENT_TOTAL: Duration = Duration::from_secs(12);
const PLAYLIST_TOTAL: Duration = Duration::from_secs(10);
/// How finely the simulation moves the origin's clock.
const TICK: SignedDuration = SignedDuration::from_millis(250);

fn secs(n: i64) -> SignedDuration {
    SignedDuration::from_secs(n)
}

struct Downloaded {
    body: Vec<u8>,
    time_to_first_byte: SignedDuration,
    total: SignedDuration,
}

struct RenditionProbe {
    name: &'static str,
    key: RenditionKey,
    next_reload: Timestamp,
    newest: Option<u64>,
    sampled: Option<u64>,
}

struct Probe {
    origin: Origin,
    clock: Arc<FixedClock>,
    state: EndpointState,
    checks: CheckSet,
    thresholds: Thresholds,
    renditions: Vec<RenditionProbe>,
    next_ladder: Timestamp,
    /// Appended to every URL, as a probe configured with a query token does.
    query: String,
    /// The worst level each check reached since the last `forget`, with its result then.
    worst: BTreeMap<CheckKind, CheckResult>,
    /// When each check first reached each level since the last `forget`.
    first_at: BTreeMap<(CheckKind, &'static str), Timestamp>,
}

impl Probe {
    /// A probe that has watched the healthy built-in stream for 150 s, so the production
    /// rate and live-edge windows are full, and found every check ok.
    async fn warmed_up() -> Self {
        let mut probe = Self::reading(Arc::new(SyntheticSegments));
        probe.run(secs(150)).await;
        for kind in CheckKind::ALL {
            assert_eq!(probe.level(kind), Level::Ok, "{kind} before any fault");
        }
        probe.forget();
        probe
    }

    /// A probe about to read the built-in stream, its segments from `source`.
    fn reading(source: Arc<dyn SegmentSource>) -> Self {
        let start: Timestamp = "2026-06-01T00:00:00.3Z".parse().unwrap();
        let clock = Arc::new(FixedClock::at(start));
        let origin = Origin::new(OriginConfig::builtin().unwrap(), clock.clone(), source).unwrap();
        Self {
            origin,
            clock,
            state: EndpointState::new(),
            checks: CheckSet::transport(),
            thresholds: Thresholds::default(),
            renditions: RENDITIONS
                .into_iter()
                .map(|name| RenditionProbe {
                    name,
                    key: RenditionKey::parse(&format!("{name}/index.m3u8")).unwrap(),
                    next_reload: start,
                    newest: None,
                    sampled: None,
                })
                .collect(),
            next_ladder: start,
            query: String::new(),
            worst: BTreeMap::new(),
            first_at: BTreeMap::new(),
        }
    }

    fn now(&self) -> Timestamp {
        use stonefly_application::ports::Clock;
        self.clock.now()
    }

    fn fault(&self, fault: Value) {
        let fault: Fault = serde_json::from_value(fault).unwrap();
        self.origin.apply_fault("demo", fault).unwrap();
    }

    fn clear(&self) {
        self.origin.clear_faults("demo").unwrap();
    }

    fn forget(&mut self) {
        self.worst.clear();
        self.first_at.clear();
    }

    fn level(&self, kind: CheckKind) -> Level {
        self.state.result(kind).unwrap().verdict.level
    }

    fn result(&self, kind: CheckKind) -> &CheckResult {
        self.state.result(kind).unwrap()
    }

    /// The worst level `kind` reached since the last `forget`.
    fn worst(&self, kind: CheckKind) -> Level {
        self.worst
            .get(&kind)
            .map_or(Level::Unknown, |result| result.verdict.level)
    }

    fn worst_result(&self, kind: CheckKind) -> &CheckResult {
        self.worst.get(&kind).unwrap()
    }

    /// When `kind` first reached `level` since the last `forget`, measured from `from`.
    fn reached_after(&self, kind: CheckKind, level: Level, from: Timestamp) -> Option<f64> {
        self.first_at
            .get(&(kind, level.as_str()))
            .map(|at| at.duration_since(from).as_secs_f64())
    }

    async fn run(&mut self, duration: SignedDuration) {
        let end = self.now().checked_add(duration).unwrap();
        while self.now() < end {
            self.tick().await;
            self.clock.advance(TICK);
        }
    }

    async fn tick(&mut self) {
        let now = self.now();
        if now >= self.next_ladder {
            self.next_ladder = now.checked_add(TD).unwrap();
            self.read_ladder(now).await;
        }
        for index in 0..self.renditions.len() {
            if now >= self.renditions[index].next_reload {
                self.read_rendition(index, now).await;
            }
        }
    }

    async fn fetch(&self, path: &str, total: Duration) -> Result<Downloaded, FetchFailure> {
        let url = format!("{path}{}", self.query);
        let started = tokio::time::Instant::now();
        let request = Request::get(url).body(Body::empty()).unwrap();
        let Ok(response) =
            tokio::time::timeout(FIRST_BYTE, self.origin.router().oneshot(request)).await
        else {
            return Err(FetchFailure::new(
                FailureKind::Timeout,
                "no response in 5 s",
            ));
        };
        let response = response.unwrap();
        let time_to_first_byte = started.elapsed();
        let status = response.status();
        if !status.is_success() {
            return Err(FetchFailure::new(
                FailureKind::HttpStatus(status.as_u16()),
                "",
            ));
        }
        let remaining = total.saturating_sub(time_to_first_byte);
        match tokio::time::timeout(remaining, response.into_body().collect()).await {
            Err(_) => Err(FetchFailure::new(FailureKind::Timeout, "body too slow")),
            Ok(Err(err)) => Err(FetchFailure::new(FailureKind::Network, err.to_string())),
            Ok(Ok(collected)) => Ok(Downloaded {
                body: collected.to_bytes().to_vec(),
                time_to_first_byte: signed(time_to_first_byte),
                total: signed(started.elapsed()),
            }),
        }
    }

    async fn read_ladder(&mut self, now: Timestamp) {
        let outcome = match self.fetch("/live/demo/master.m3u8", PLAYLIST_TOTAL).await {
            Err(failure) => LadderOutcome::Failed(failure),
            Ok(downloaded) => match reader_for(ManifestFormat::Hls).read(&downloaded.body) {
                Ok(Manifest::Ladder(snapshot)) => LadderOutcome::Ok(snapshot),
                Ok(Manifest::Rendition(_)) => LadderOutcome::Failed(FetchFailure::new(
                    FailureKind::Invalid,
                    "a media playlist where the ladder was expected",
                )),
                Err(unreadable) => LadderOutcome::Failed(unreadable.into()),
            },
        };
        self.observe(Observations {
            ladder_reads: vec![LadderRead {
                started_at: now,
                outcome,
            }],
            ..Observations::default()
        });
    }

    async fn read_rendition(&mut self, index: usize, now: Timestamp) {
        let name = self.renditions[index].name;
        let fetched = self
            .fetch(&format!("/live/demo/{name}/index.m3u8"), PLAYLIST_TOTAL)
            .await;
        let elapsed = fetched
            .as_ref()
            .map_or(SignedDuration::ZERO, |downloaded| downloaded.total);
        let mut sample = None;
        let outcome = match fetched {
            Err(failure) => ReadOutcome::Failed(failure),
            Ok(downloaded) => match reader_for(ManifestFormat::Hls).read(&downloaded.body) {
                Ok(Manifest::Rendition(snapshot)) => {
                    sample = self.newest_playable(index, &downloaded.body);
                    ReadOutcome::Ok(snapshot)
                }
                Ok(Manifest::Ladder(_)) => ReadOutcome::Failed(FetchFailure::new(
                    FailureKind::Invalid,
                    "a ladder where a media playlist was expected",
                )),
                Err(unreadable) => ReadOutcome::Failed(unreadable.into()),
            },
        };
        // RFC 8216 section 6.3.4: reload after the target duration the playlist declares when
        // it changed, after half of one when it did not (or the read failed).
        let (changed, target) = match &outcome {
            ReadOutcome::Ok(snapshot) => {
                let previous = self.renditions[index]
                    .newest
                    .replace(snapshot.newest_sequence);
                (
                    previous != Some(snapshot.newest_sequence),
                    snapshot.target_duration,
                )
            }
            ReadOutcome::Failed(_) => (false, TD),
        };
        let wait = if changed { target } else { target / 2 };
        self.renditions[index].next_reload = now.checked_add(wait).unwrap();
        let key = self.renditions[index].key.clone();
        self.observe(Observations {
            rendition_reads: vec![RenditionRead {
                rendition: key.clone(),
                started_at: now,
                elapsed,
                outcome,
            }],
            ..Observations::default()
        });

        // Time every new segment, as the full profile does.
        if let Some((sequence, uri, duration)) = sample {
            let after = now.checked_add(elapsed).unwrap();
            let outcome = match self
                .fetch(&format!("/live/demo/{name}/{uri}"), SEGMENT_TOTAL)
                .await
            {
                Ok(downloaded) => SampleOutcome::Downloaded {
                    time_to_first_byte: downloaded.time_to_first_byte,
                    total: downloaded.total,
                    bytes: u64::try_from(downloaded.body.len()).unwrap(),
                },
                Err(failure) => SampleOutcome::Failed(failure),
            };
            self.observe(Observations {
                segment_samples: vec![SegmentSample {
                    rendition: key,
                    sequence,
                    started_at: after,
                    segment_duration: duration,
                    outcome,
                }],
                ..Observations::default()
            });
        }
    }

    /// The newest segment a player would play (gaps are skipped) when it is new to this
    /// probe: its sequence number, URI and declared duration.
    fn newest_playable(
        &mut self,
        index: usize,
        body: &[u8],
    ) -> Option<(u64, String, SignedDuration)> {
        let Ok(parsed) = hls::parse(body) else {
            return None;
        };
        let Playlist::Media(media) = parsed.playlist else {
            return None;
        };
        let (position, segment) = media
            .segments
            .iter()
            .enumerate()
            .rev()
            .find(|(_, segment)| !segment.gap)?;
        let sequence = media.sequence_of(position);
        let rendition = &mut self.renditions[index];
        if rendition.sampled.is_some_and(|sampled| sampled >= sequence) {
            return None;
        }
        rendition.sampled = Some(sequence);
        let duration = SignedDuration::try_from_secs_f64(segment.duration).unwrap();
        Some((sequence, segment.uri.clone(), duration))
    }

    fn observe(&mut self, mut observations: Observations) {
        // The agent's clock is the origin's: the offset is measured as zero.
        observations.clock_offset = Some(SignedDuration::ZERO);
        let at = observations.latest_at().unwrap_or_else(|| self.now());
        self.state
            .apply(&observations, &Judging::new(&self.checks, &self.thresholds));
        for result in self.state.results() {
            let level = result.verdict.level;
            self.first_at
                .entry((result.kind, level.as_str()))
                .or_insert(at);
            let worse = self
                .worst
                .get(&result.kind)
                .is_none_or(|worst| level.severity() > worst.verdict.level.severity());
            if worse {
                self.worst.insert(result.kind, result.clone());
            }
        }
    }
}

fn signed(duration: Duration) -> SignedDuration {
    SignedDuration::try_from(duration).unwrap()
}

/// Runs `fault` on a warmed-up probe for `duration` and returns the probe.
async fn with_fault(fault: Value, duration: SignedDuration) -> Probe {
    let mut probe = Probe::warmed_up().await;
    probe.fault(fault);
    probe.run(duration).await;
    probe
}

fn on(result: &CheckResult) -> Option<&str> {
    result.verdict.rendition.as_ref().map(RenditionKey::as_str)
}

// --- playlist_stalled ----------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_stall_warns_past_2_5_and_fails_past_4_target_durations_then_recovers() {
    let mut probe = Probe::warmed_up().await;
    let applied = probe.now();
    probe.fault(json!({"kind": "stall"}));
    probe.run(secs(30)).await;
    let stalled = CheckKind::PlaylistStalled;
    let warned = probe.reached_after(stalled, Level::Warn, applied).unwrap();
    let failed = probe.reached_after(stalled, Level::Fail, applied).unwrap();
    // The newest segment was first seen up to a target duration before the stall.
    assert!((6.0..=12.0).contains(&warned), "warned {warned} s after");
    assert!((12.0..=18.0).contains(&failed), "failed {failed} s after");
    assert_eq!(probe.level(stalled), Level::Fail);
    // E2 asserts this result, not the status reason: with 4 s segments live_edge fails first.
    assert!(
        probe
            .result(stalled)
            .verdict
            .summary
            .contains("no new segment"),
        "{:?}",
        probe.result(stalled)
    );

    let cleared = probe.now();
    probe.clear();
    probe.run(secs(10)).await;
    let ok = probe.reached_after(stalled, Level::Ok, cleared).unwrap();
    assert!(
        ok <= 8.0,
        "ok {ok} s after the clear, more than 2 target durations"
    );
    assert_eq!(probe.level(stalled), Level::Ok);
}

#[tokio::test(start_paused = true)]
async fn a_stall_cleared_before_4_target_durations_only_warns() {
    let mut probe = with_fault(json!({"kind": "stall"}), secs(13)).await;
    probe.clear();
    probe.run(secs(20)).await;
    assert_eq!(probe.worst(CheckKind::PlaylistStalled), Level::Warn);
    assert_eq!(probe.level(CheckKind::PlaylistStalled), Level::Ok);
}

#[tokio::test(start_paused = true)]
async fn a_stall_on_one_rendition_fails_that_rendition_only() {
    let probe = with_fault(json!({"kind": "stall", "rendition": "540p"}), secs(30)).await;
    let result = probe.result(CheckKind::PlaylistStalled);
    assert_eq!(result.verdict.level, Level::Fail);
    assert_eq!(on(result), Some("540p/index.m3u8"));
}

/// E8's shape through the real parser: a target duration of 8 s on the built-in 4 s segments.
/// The stall unit is the longest segment, 4 s, so the stall fails past 16 s without a new
/// segment, not past 32 s. From the stall, every stage bounds it: the newest segment is first
/// listed up to one reload of a changed playlist (8 s, the declared target) after the stall
/// froze it, and no earlier than it was published, under a segment (4 s) before; then 16 s;
/// then the unchanged reread (every 4 s) that first finds the time strictly past the line,
/// which on this exact clock is the one after the read at 16 s. So down comes after more than
/// 16 s and at most 28 s after the stall, whatever the stall's moment in the read cycle.
#[tokio::test(start_paused = true)]
#[allow(
    clippy::print_stdout,
    reason = "prints every run beside its worst case, as the plan asks"
)]
async fn an_inflated_target_goes_down_on_the_stall_unit() {
    const BEST: f64 = 16.0;
    const WORST: f64 = 8.0 + 16.0 + 4.0;
    let stalled = CheckKind::PlaylistStalled;
    let mut downs = Vec::new();
    for step in 0..16_u32 {
        let mut probe = Probe::warmed_up().await;
        probe.fault(json!({"kind": "inflated_target", "target_duration": 8}));
        // Reloads settle on the declared 8 s; the stall then lands at 16 moments 0.5 s apart
        // across a reload cycle.
        let offset = 0.5 * f64::from(step);
        let settle = secs(40)
            .checked_add(SignedDuration::from_secs_f64(offset))
            .unwrap();
        probe.run(settle).await;
        assert_eq!(
            probe.worst(stalled),
            Level::Ok,
            "step {step} before the stall"
        );
        assert_eq!(probe.state.status(), Status::Up, "{}", probe.state.reason());
        probe.forget();
        let applied = probe.now();
        probe.fault(json!({"kind": "stall"}));
        probe.run(secs(40)).await;
        let down = probe.reached_after(stalled, Level::Fail, applied).unwrap();
        println!(
            "stall at +{offset:.1} s in the cycle: down {down:.2} s after it, worst case {WORST:.0} s"
        );
        assert_eq!(
            probe.state.status(),
            Status::Down,
            "{}",
            probe.state.reason()
        );
        downs.push(down);
    }
    let fastest = downs.iter().copied().fold(f64::INFINITY, f64::min);
    let slowest = downs.iter().copied().fold(0.0_f64, f64::max);
    println!(
        "down {fastest:.2} to {slowest:.2} s after the stall over {} runs",
        downs.len()
    );
    assert!(fastest > BEST && slowest <= WORST, "{downs:?}");
}

// --- stale_cache: the apparent stall the tolerance absorbs -----------------------------------

#[tokio::test(start_paused = true)]
async fn a_cache_near_two_target_durations_is_absorbed_by_every_check() {
    let probe = with_fault(json!({"kind": "stale_cache", "ttl": "9s"}), secs(240)).await;
    for kind in CheckKind::ALL {
        assert!(
            probe.worst(kind).severity() <= Level::Ok.severity(),
            "{kind}: {:?}",
            probe.worst.get(&kind)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_cache_past_2_5_target_durations_warns_but_never_fails() {
    let probe = with_fault(json!({"kind": "stale_cache", "ttl": "14s"}), secs(180)).await;
    assert_eq!(probe.worst(CheckKind::PlaylistStalled), Level::Warn);
    assert!(probe.worst(CheckKind::ProductionRate).severity() <= Level::Ok.severity());
}

#[tokio::test(start_paused = true)]
async fn a_stall_behind_a_cache_still_fails() {
    let mut probe = Probe::warmed_up().await;
    probe.fault(json!({"kind": "stale_cache", "ttl": "8s"}));
    probe.run(secs(30)).await;
    probe.fault(json!({"kind": "stall"}));
    probe.run(secs(40)).await;
    assert_eq!(probe.level(CheckKind::PlaylistStalled), Level::Fail);
}

// --- stream_ended --------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn end_list_fails_stream_ended() {
    let probe = with_fault(json!({"kind": "end_list"}), secs(10)).await;
    assert_eq!(probe.level(CheckKind::StreamEnded), Level::Fail);
}

// --- production_rate and live_edge -----------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_timeline_at_half_speed_fails_the_live_edge_without_a_stall() {
    let probe = with_fault(json!({"kind": "drift", "rate": 0.5}), secs(180)).await;
    let edge = probe.result(CheckKind::LiveEdge);
    assert_eq!(edge.verdict.level, Level::Fail, "{edge:?}");
    assert!(edge.verdict.summary.contains("falling behind"), "{edge:?}");
    // A new segment every 8 s is two target durations: not a stall, and 0.5 x real time is
    // within the production-rate band.
    assert!(probe.worst(CheckKind::PlaylistStalled).severity() <= Level::Ok.severity());
    assert!(probe.worst(CheckKind::ProductionRate).severity() <= Level::Ok.severity());
}

#[tokio::test(start_paused = true)]
async fn a_timeline_below_0_4_of_real_time_warns_production_rate_and_a_catch_up_bursts() {
    let mut probe = with_fault(json!({"kind": "drift", "rate": 0.3}), secs(150)).await;
    let rate = probe.result(CheckKind::ProductionRate);
    assert_eq!(rate.verdict.level, Level::Warn, "{rate:?}");
    assert!(
        rate.verdict.summary.contains("slower than real time"),
        "{rate:?}"
    );

    // Cleared after more than the two-minute window, the origin catches up with the wall
    // clock at once: about 70 segments of backlog flushing in one go.
    probe.run(secs(250)).await;
    probe.clear();
    probe.run(secs(10)).await;
    let rate = probe.result(CheckKind::ProductionRate);
    assert_eq!(rate.verdict.level, Level::Warn, "{rate:?}");
    assert!(rate.verdict.summary.contains("burst"), "{rate:?}");
}

#[tokio::test(start_paused = true)]
async fn sequence_jumps_read_as_a_burst_forwards_and_a_restart_backwards() {
    let forward = with_fault(json!({"kind": "sequence_jump", "by": 1000}), secs(30)).await;
    let rate = forward.worst_result(CheckKind::ProductionRate);
    assert_eq!(rate.verdict.level, Level::Warn);
    assert!(rate.verdict.summary.contains("burst"), "{rate:?}");

    let backward = with_fault(json!({"kind": "sequence_jump", "by": -500}), secs(30)).await;
    let rate = backward.worst_result(CheckKind::ProductionRate);
    assert_eq!(rate.verdict.level, Level::Warn);
    assert!(rate.verdict.summary.contains("went back"), "{rate:?}");
}

#[tokio::test(start_paused = true)]
async fn a_clock_step_back_reads_as_falling_behind_until_the_growth_window_passes() {
    // A step back is a lag that jumps up and holds without a sequence restart. ADR 0012 judges
    // growth from the lowest lag of the last 150 TD (600 s at the built-in 4 s segments), so
    // the live edge stays down until the lag from before the step leaves that window, then
    // settles to a steady lag: up, with the latency_high advisory. The owner accepted that
    // longer red on 2026-11-24.
    let mut probe = Probe::warmed_up().await;
    probe.fault(json!({"kind": "pdt_skew", "by": "-60s"}));

    probe.run(secs(60)).await;
    let edge = probe.result(CheckKind::LiveEdge);
    assert_eq!(edge.verdict.level, Level::Fail, "{edge:?}");
    assert!(edge.verdict.summary.contains("falling behind"), "{edge:?}");

    // Still inside the growth window, well past the old two-minute trend.
    probe.run(secs(440)).await;
    assert_eq!(probe.level(CheckKind::LiveEdge), Level::Fail);

    // 700 s after the step: the floor from before it has left the window.
    probe.run(secs(200)).await;
    let edge = probe.result(CheckKind::LiveEdge);
    assert_eq!(edge.verdict.level, Level::Ok, "{edge:?}");
    assert!(edge.verdict.summary.contains("steady"), "{edge:?}");
    let latency = probe.result(CheckKind::LatencyHigh);
    assert_eq!(latency.verdict.level, Level::Warn, "{latency:?}");
    assert!(latency.verdict.summary.contains("steady"), "{latency:?}");
}

#[tokio::test(start_paused = true)]
async fn a_signalled_clock_step_back_reads_measuring_then_a_steady_latency() {
    // The same step, signalled with EXT-X-DISCONTINUITY on the first segment stamped on the
    // new clock: the live edge is measured afresh, as after a sequence restart. The step lands
    // on the segment being produced (complete within 4 s) and is read within a target duration
    // more, so the live edge reads "measuring" within 10 s. The trend then needs 32 s of the
    // new timeline (8 segments) and a reload, so the steady high latency (the latency_high
    // advisory) follows within 50 s of the step, and holds: never down, all the way past the
    // growth window.
    let mut probe = Probe::warmed_up().await;
    let applied = probe.now();
    probe.fault(json!({"kind": "pdt_skew", "by": "-60s", "discontinuity": true}));

    probe.run(secs(60)).await;
    let edge = CheckKind::LiveEdge;
    let latency = CheckKind::LatencyHigh;
    let measuring = probe.reached_after(edge, Level::Unknown, applied).unwrap();
    assert!(measuring <= 10.0, "measuring {measuring} s after the step");
    let steady = probe.reached_after(latency, Level::Warn, applied).unwrap();
    assert!(
        measuring < steady && steady <= 50.0,
        "measuring {measuring} s, steady {steady} s after the step"
    );
    let result = probe.result(edge);
    assert_eq!(result.verdict.level, Level::Ok, "{result:?}");
    assert!(result.verdict.summary.contains("steady"), "{result:?}");
    let result = probe.result(latency);
    assert_eq!(result.verdict.level, Level::Warn, "{result:?}");
    assert!(result.verdict.summary.contains("steady"), "{result:?}");

    probe.run(secs(640)).await;
    assert_eq!(
        probe.worst(latency),
        Level::Warn,
        "{:?}",
        probe.worst_result(latency)
    );
    assert_eq!(probe.level(latency), Level::Warn);
    assert_eq!(
        probe.worst(edge),
        Level::Ok,
        "{:?}",
        probe.worst_result(edge)
    );
    for kind in CheckKind::ALL.into_iter().filter(|kind| *kind != latency) {
        assert!(
            probe.worst(kind).severity() <= Level::Ok.severity(),
            "{kind}: {:?}",
            probe.worst.get(&kind)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_starve_after_a_signalled_clock_step_still_fails_the_live_edge() {
    // A failover to a pipeline 60 s behind, which then starves at half speed: the new
    // timeline's own floor is what the lag outgrows. Measured: down 28 s after the starve
    // begins, as without the step (`a_timeline_at_half_speed_fails_the_live_edge_without_a_stall`
    // fails 28 s after the drift too).
    let mut probe = Probe::warmed_up().await;
    probe.fault(json!({"kind": "pdt_skew", "by": "-60s", "discontinuity": true}));
    probe.run(secs(60)).await;
    assert_eq!(probe.worst(CheckKind::LiveEdge), Level::Ok);
    assert_eq!(probe.worst(CheckKind::LatencyHigh), Level::Warn);

    let starved = probe.now();
    probe.fault(json!({"kind": "drift", "rate": 0.5}));
    probe.run(secs(120)).await;
    let failed = probe
        .reached_after(CheckKind::LiveEdge, Level::Fail, starved)
        .unwrap();
    assert!(failed <= 60.0, "failed {failed} s after the starve began");
    let edge = probe.result(CheckKind::LiveEdge);
    assert_eq!(edge.verdict.level, Level::Fail, "{edge:?}");
    assert!(edge.verdict.summary.contains("falling behind"), "{edge:?}");
}

/// Media that loops every three segments: the origin marks each wrap with
/// `EXT-X-DISCONTINUITY` while its program date times run on, as the container image does.
#[derive(Debug)]
struct Looping;

impl SegmentSource for Looping {
    fn kind(&self) -> &'static str {
        "looping-test"
    }

    fn loop_length(&self) -> Option<u64> {
        Some(3)
    }

    fn check(&self, _config: &OriginConfig) -> Result<(), SegmentError> {
        Ok(())
    }

    fn segment(&self, _request: &SegmentRequest<'_>) -> Result<Bytes, SegmentError> {
        Ok(Bytes::from_static(b"looping"))
    }
}

#[tokio::test(start_paused = true)]
async fn the_wraps_of_looping_media_never_restart_the_live_edge_measurement() {
    // A wrap is a signalled break whose timestamps run on. With the lag held above three
    // segments by an unsignalled skew, a measurement started afresh at each wrap (every 12 s,
    // within the 32 s the trend needs) would read "measuring" for good; measured through, it
    // settles on a steady lag (the latency_high advisory) and stays there.
    let mut probe = Probe::reading(Arc::new(Looping));
    probe.fault(json!({"kind": "pdt_skew", "by": "-30s"}));
    probe.run(secs(60)).await;
    let edge = probe.result(CheckKind::LiveEdge);
    assert_eq!(edge.verdict.level, Level::Ok, "{edge:?}");
    assert_eq!(probe.level(CheckKind::LatencyHigh), Level::Warn);
    probe.forget();
    probe.run(secs(120)).await;
    assert_eq!(probe.worst(CheckKind::LiveEdge), Level::Ok);
    assert_eq!(probe.worst(CheckKind::LatencyHigh), Level::Warn);
    assert_eq!(
        probe.reached_after(CheckKind::LiveEdge, Level::Unknown, probe.now()),
        None,
        "{:?}",
        probe.first_at
    );
}

#[tokio::test(start_paused = true)]
async fn a_clock_step_ahead_warns_timestamps_ahead() {
    let ahead = with_fault(json!({"kind": "pdt_skew", "by": "30s"}), secs(20)).await;
    let timestamps = ahead.result(CheckKind::TimestampsAhead);
    assert_eq!(timestamps.verdict.level, Level::Warn, "{timestamps:?}");
    assert!(
        timestamps.verdict.summary.contains("ahead"),
        "{timestamps:?}"
    );
    // Not the live edge's to judge: ahead of the clock it is not behind.
    let edge = ahead.result(CheckKind::LiveEdge);
    assert_eq!(edge.verdict.level, Level::Ok, "{edge:?}");
}

// --- manifest_unreachable, rendition_missing -------------------------------------------------

#[tokio::test(start_paused = true)]
async fn ladder_errors_warn_then_fail_manifest_unreachable() {
    let mut probe = Probe::warmed_up().await;
    let applied = probe.now();
    probe.fault(json!({"kind": "http_status", "target": "master", "status": 503}));
    probe.run(secs(30)).await;
    let unreachable = CheckKind::ManifestUnreachable;
    let warned = probe
        .reached_after(unreachable, Level::Warn, applied)
        .unwrap();
    let failed = probe
        .reached_after(unreachable, Level::Fail, applied)
        .unwrap();
    assert!(
        warned < failed && failed > 15.0,
        "warned {warned} s, failed {failed} s"
    );
    assert_eq!(probe.level(unreachable), Level::Fail);
}

#[tokio::test(start_paused = true)]
async fn errors_on_every_rendition_fail_manifest_unreachable() {
    let probe = with_fault(
        json!({"kind": "http_status", "target": "media", "status": 500}),
        secs(30),
    )
    .await;
    assert_eq!(probe.level(CheckKind::ManifestUnreachable), Level::Fail);
}

#[tokio::test(start_paused = true)]
async fn errors_on_one_rendition_warn_rendition_missing() {
    let probe = with_fault(
        json!({"kind": "http_status", "target": "media", "status": 404, "rendition": "720p"}),
        secs(30),
    )
    .await;
    let missing = probe.result(CheckKind::RenditionMissing);
    assert_eq!(missing.verdict.level, Level::Warn);
    assert_eq!(on(missing), Some("720p/index.m3u8"));
    assert!(probe.worst(CheckKind::ManifestUnreachable).severity() <= Level::Ok.severity());
}

#[tokio::test(start_paused = true)]
async fn a_rendition_dropped_from_the_ladder_warns_rendition_missing() {
    let probe = with_fault(
        json!({"kind": "drop_rendition", "rendition": "540p"}),
        secs(10),
    )
    .await;
    let missing = probe.result(CheckKind::RenditionMissing);
    assert_eq!(missing.verdict.level, Level::Warn);
    assert!(missing.verdict.summary.contains("540p"), "{missing:?}");
}

#[tokio::test(start_paused = true)]
async fn broken_connections_on_playlists_fail_manifest_unreachable() {
    for mode in ["reset", "hang", "close_mid_body"] {
        let probe = with_fault(
            json!({"kind": "connection", "target": "media", "mode": mode}),
            secs(30),
        )
        .await;
        let result = probe.result(CheckKind::ManifestUnreachable);
        assert_eq!(result.verdict.level, Level::Fail, "{mode}: {result:?}");
        let expected = if mode == "hang" {
            "timed out"
        } else {
            "network error"
        };
        assert!(
            result.verdict.summary.contains(expected),
            "{mode}: {result:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_token_the_probe_does_not_have_fails_manifest_unreachable() {
    let probe = with_fault(json!({"kind": "require_token", "token": "t0ken"}), secs(30)).await;
    let result = probe.result(CheckKind::ManifestUnreachable);
    assert_eq!(result.verdict.level, Level::Fail);
    assert!(result.verdict.summary.contains("HTTP 403"), "{result:?}");

    let mut probe = Probe::warmed_up().await;
    probe.query = "?token=t0ken".to_owned();
    probe.fault(json!({"kind": "require_token", "token": "t0ken"}));
    probe.run(secs(30)).await;
    assert!(probe.worst(CheckKind::ManifestUnreachable).severity() <= Level::Ok.severity());
}

// --- manifest_invalid ----------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn playlists_no_player_can_use_fail_manifest_invalid() {
    for defect in ["missing_target_duration", "truncated"] {
        let mut probe = Probe::warmed_up().await;
        let applied = probe.now();
        probe.fault(json!({"kind": "malformed_playlist", "defect": defect}));
        probe.run(secs(30)).await;
        let invalid = CheckKind::ManifestInvalid;
        let warned = probe.reached_after(invalid, Level::Warn, applied).unwrap();
        assert!(warned < 15.0, "{defect}: warned {warned} s after");
        let result = probe.result(invalid);
        assert_eq!(result.verdict.level, Level::Fail, "{defect}: {result:?}");
        // Unusable is not unreachable: the body arrived.
        assert!(probe.worst(CheckKind::ManifestUnreachable).severity() <= Level::Ok.severity());
    }
}

// --- segment_exceeds_target ----------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_segment_over_the_target_is_an_advisory_not_an_invalid_playlist() {
    let probe = with_fault(
        json!({"kind": "malformed_playlist", "defect": "extinf_over_target"}),
        secs(30),
    )
    .await;
    let result = probe.worst_result(CheckKind::SegmentExceedsTarget);
    assert_eq!(result.verdict.level, Level::Warn, "{result:?}");
    assert!(result.verdict.summary.contains("rounds to 4"), "{result:?}");
    assert_eq!(result.severity, Severity::Advisory);
    // Judged once: neither manifest_invalid nor spec_breach reports it.
    assert_eq!(probe.worst(CheckKind::ManifestInvalid), Level::Ok);
    assert_eq!(probe.worst(CheckKind::SpecBreach), Level::Ok);
    assert_eq!(probe.state.status(), Status::Up, "{}", probe.state.reason());
}

// --- target_duration_inflated, window_short ---------------------------------------------------

#[tokio::test(start_paused = true)]
async fn an_inflated_target_is_an_advisory_and_shortens_the_window_in_target_durations() {
    // The built-in stream lists six segments of 4 s, 24 s. (declared target, inflated, short)
    let cases = [
        // 1.25 times the segments: not inflated.
        (5, Level::Ok, Level::Ok),
        // 1.5 times and 2 s more: inflated, at both bounds. 24 s is four targets.
        (6, Level::Warn, Level::Ok),
        // 24 s is exactly three targets: not short.
        (8, Level::Warn, Level::Ok),
        (9, Level::Warn, Level::Warn),
        (12, Level::Warn, Level::Warn),
    ];
    for (target, inflated, short) in cases {
        let mut probe = with_fault(
            json!({"kind": "inflated_target", "target_duration": target}),
            secs(60),
        )
        .await;
        for (kind, level) in [
            (CheckKind::TargetDurationInflated, inflated),
            (CheckKind::WindowShort, short),
        ] {
            let result = probe.result(kind);
            assert_eq!(result.verdict.level, level, "target {target}: {result:?}");
            assert_eq!(result.severity, Severity::Advisory);
        }
        // Advisories only: the stream stays up, explained by nothing.
        assert_eq!(
            probe.state.status(),
            Status::Up,
            "target {target}: {}",
            probe.state.reason()
        );
        let active: Vec<CheckKind> = probe.state.advisories().map(|result| result.kind).collect();
        let expected: Vec<CheckKind> = [
            (CheckKind::WindowShort, short),
            (CheckKind::TargetDurationInflated, inflated),
        ]
        .into_iter()
        .filter(|(_, level)| *level == Level::Warn)
        .map(|(kind, _)| kind)
        .collect();
        assert_eq!(
            sorted(active),
            sorted(expected),
            "target {target}: the only advisories"
        );

        probe.clear();
        probe.run(secs(30)).await;
        assert_eq!(probe.level(CheckKind::TargetDurationInflated), Level::Ok);
        assert_eq!(probe.level(CheckKind::WindowShort), Level::Ok);
    }
}

#[tokio::test(start_paused = true)]
async fn an_inflated_target_names_the_ratio_and_the_window_it_leaves() {
    let probe = with_fault(
        json!({"kind": "inflated_target", "target_duration": 12}),
        secs(60),
    )
    .await;
    let inflated = &probe.result(CheckKind::TargetDurationInflated).verdict;
    assert!(
        inflated
            .summary
            .contains("target duration 12 s is 3.0 times the longest segment listed (4.0 s)"),
        "{inflated:?}"
    );
    let short = &probe.result(CheckKind::WindowShort).verdict;
    assert!(
        short
            .summary
            .contains("lists 24 s (6 segments), under 3 target durations (36 s)"),
        "{short:?}"
    );
}

fn sorted(mut kinds: Vec<CheckKind>) -> Vec<CheckKind> {
    kinds.sort_by_key(|kind| kind.as_str());
    kinds
}

// --- segment_missing, segment_slow -----------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn missing_segments_warn_then_fail_segment_missing() {
    let mut probe = Probe::warmed_up().await;
    let applied = probe.now();
    probe.fault(json!({"kind": "http_status", "target": "segment", "status": 404}));
    probe.run(secs(20)).await;
    let missing = CheckKind::SegmentMissing;
    let warned = probe.reached_after(missing, Level::Warn, applied).unwrap();
    let failed = probe.reached_after(missing, Level::Fail, applied).unwrap();
    assert!(warned < failed, "warned {warned} s, failed {failed} s");
    assert_eq!(probe.level(missing), Level::Fail);
}

#[tokio::test(start_paused = true)]
async fn broken_connections_on_segments_fail_segment_missing_or_segment_slow() {
    for (mode, kind) in [
        ("reset", CheckKind::SegmentMissing),
        ("close_mid_body", CheckKind::SegmentMissing),
        // A segment that never arrives is the slowest download there is.
        ("hang", CheckKind::SegmentSlow),
    ] {
        let probe = with_fault(
            json!({"kind": "connection", "target": "segment", "mode": mode}),
            secs(20),
        )
        .await;
        assert_eq!(
            probe.level(kind),
            Level::Fail,
            "{mode}: {:?}",
            probe.result(kind)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn declared_gaps_warn_segment_missing() {
    let probe = with_fault(json!({"kind": "gap"}), secs(20)).await;
    let result = probe.worst_result(CheckKind::SegmentMissing);
    assert_eq!(result.verdict.level, Level::Warn, "{result:?}");
    assert!(result.verdict.summary.contains("declared"), "{result:?}");
}

#[tokio::test(start_paused = true)]
async fn slow_downloads_warn_then_fail_segment_slow() {
    // 3.4 s for a 4 s segment is a speed ratio of 0.85: close to real time.
    let close = with_fault(
        json!({"kind": "slow_segments", "delay": "3.4s", "mode": "throttle"}),
        secs(20),
    )
    .await;
    assert_eq!(close.worst(CheckKind::SegmentSlow), Level::Warn);

    for (delay, mode) in [("5s", "throttle"), ("4.6s", "first_byte")] {
        let slow = with_fault(
            json!({"kind": "slow_segments", "delay": delay, "mode": mode}),
            secs(20),
        )
        .await;
        let result = slow.result(CheckKind::SegmentSlow);
        assert_eq!(result.verdict.level, Level::Fail, "{mode}: {result:?}");
    }
}

// --- cadence_irregular ---------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn segments_of_uneven_length_warn_cadence_irregular() {
    let probe = with_fault(
        json!({"kind": "irregular_cadence", "spread": "1.2s"}),
        secs(30),
    )
    .await;
    let result = probe.result(CheckKind::CadenceIrregular);
    assert_eq!(result.verdict.level, Level::Warn, "{result:?}");
    // The declared durations stay within the target duration: nothing else is breached.
    assert!(probe.worst(CheckKind::ManifestInvalid).severity() <= Level::Ok.severity());
}
