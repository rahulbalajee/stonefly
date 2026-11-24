//! Properties of the state machine over simulated streams and arbitrary observations.
//!
//! - A healthy stream never leaves "up", whatever its latency, CDN cache or batching, and a
//!   cache too old for the stall thresholds may degrade it but never takes it down.
//! - A stalled encoder takes the stream down within about four target durations, and the stream
//!   recovers when it resumes.
//! - How reports are batched never changes a transition or the verdict.
//! - No input panics, and the status always agrees with the check results.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unreachable_pub,
    reason = "tests and the builders they share"
)]

mod support;

use jiff::{SignedDuration, Timestamp};
use proptest::prelude::*;
use stonefly_domain::probe::{
    CheckSet, EndpointState, FailureKind, FetchFailure, Level, Observations, ReadOutcome,
    RenditionRead, RenditionSnapshot, Status, StatusChange, Thresholds,
};
use support::sim::{Origin, agent_reads, batches};
use support::{key, plus, secs, ts};

fn epoch() -> Timestamp {
    ts("2026-11-23T10:00:00Z")
}

fn run(reports: &[Observations]) -> (EndpointState, Vec<StatusChange>) {
    let checks = CheckSet::transport();
    let thresholds = Thresholds::default();
    let mut state = EndpointState::new();
    let changes = reports
        .iter()
        .flat_map(|report| state.apply(report, &checks, &thresholds))
        .collect();
    (state, changes)
}

fn origin(segment: f64, latency: f64, cache_ttl: f64, cache_phase: f64) -> Origin {
    Origin {
        epoch: epoch(),
        segment,
        latency,
        cache_ttl,
        cache_phase,
        stalls: Vec::new(),
        slow: Vec::new(),
        window: 5,
    }
}

prop_compose! {
    /// A stream as found in the field: 1 to 10 s segments (including a fractional one), up to
    /// four segments of pipeline latency, a CDN cache up to half a segment.
    fn field_stream()(
        segment in prop::sample::select(vec![1.0, 2.0, 3.84, 4.0, 6.0, 10.0]),
        latency_segments in 0.0..4.0_f64,
        cache_share in 0.0..0.5_f64,
        phase_share in 0.0..1.0_f64,
        read_time in 0.02..0.5_f64,
        batch_every in 1.0..10.0_f64,
    ) -> (Origin, f64, f64) {
        let cache_ttl = segment * cache_share;
        (origin(segment, segment * latency_segments, cache_ttl, cache_ttl * phase_share), read_time, batch_every)
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn a_healthy_stream_stays_up((origin, read_time, batch_every) in field_stream()) {
        let reads = agent_reads(&origin, "v.m3u8", origin.segment * 2.0, 900.0, read_time);
        let reports = batches(epoch(), reads, batch_every, SignedDuration::ZERO);
        let (state, changes) = run(&reports);
        for change in &changes {
            prop_assert!(
                change.to == Status::Up,
                "healthy stream went {} at {}: {}",
                change.to,
                change.at,
                change.reason
            );
        }
        prop_assert_eq!(state.status(), Status::Up);
    }

    #[test]
    fn a_long_cdn_cache_never_takes_a_healthy_stream_down(
        (mut origin, read_time, batch_every) in field_stream(),
        cache_segments in 0.5..2.5_f64,
        phase_share in 0.0..1.0_f64,
    ) {
        // A cache this old can legitimately hide new segments for more than 2.5 target
        // durations, so playlist_stalled may warn. Nothing may fail: the stream is healthy.
        origin.cache_ttl = origin.segment * cache_segments;
        origin.cache_phase = origin.cache_ttl * phase_share;
        let reads = agent_reads(&origin, "v.m3u8", origin.segment * 2.0, 900.0, read_time);
        let reports = batches(epoch(), reads, batch_every, SignedDuration::ZERO);
        let (_, changes) = run(&reports);
        for change in &changes {
            prop_assert!(
                change.to != Status::Down,
                "cached healthy stream went down at {}: {}",
                change.at,
                change.reason
            );
        }
    }

    #[test]
    fn a_stalled_encoder_takes_the_stream_down_and_back_up(
        (mut origin, read_time, batch_every) in field_stream(),
        stall_targets in 7.0..12.0_f64,
    ) {
        // The stall must outlast what hides it: the first sighting of the last segment can trail
        // its publication by a cache age and a reload, so the stall is that much longer than the
        // span the failing threshold needs.
        let target = origin.target();
        let stall_start = 300.0;
        let stall_end = stall_start + stall_targets * target + origin.cache_ttl;
        origin.stalls.push((stall_start, stall_end));
        let until = stall_end + 240.0;
        let reads = agent_reads(&origin, "v.m3u8", origin.segment * 2.0, until, read_time);
        let reports = batches(epoch(), reads, batch_every, SignedDuration::ZERO);
        let (state, changes) = run(&reports);

        let started = plus(epoch(), stall_start);
        let before: Vec<_> = changes.iter().filter(|change| change.at < started).collect();
        prop_assert!(before.iter().all(|change| change.to == Status::Up), "{before:?}");

        // The last segment before the stall is first seen within a cache age and a target
        // duration; four target durations later (plus a half-target retry and the batch) the
        // stall is past the failing threshold.
        let deadline = plus(
            epoch(),
            stall_start + origin.cache_ttl + target * 5.5 + read_time + batch_every + 1.0,
        );
        let down = changes.iter().find(|change| change.to == Status::Down);
        prop_assert!(down.is_some(), "never went down: {changes:?}");
        let down = down.unwrap();
        prop_assert!(down.at <= deadline, "down at {} after deadline {}: {}", down.at, deadline, down.reason);
        prop_assert!(down.reason.contains("playlist_stalled") || down.reason.contains("live_edge"), "{}", down.reason);
        prop_assert_eq!(state.status(), Status::Up, "did not recover: {:?}", changes.last());
    }

    #[test]
    fn batching_never_changes_the_transitions_or_the_verdict(
        (mut origin, read_time, _) in field_stream(),
        small in 0.5..3.0_f64,
        large in 10.0..60.0_f64,
        stalled in any::<bool>(),
    ) {
        if stalled {
            origin.stalls.push((200.0, 200.0 + origin.target() * 6.0));
        }
        let reads = agent_reads(&origin, "v.m3u8", origin.segment * 2.0, 400.0, read_time);
        let (fine, fine_changes) = run(&batches(epoch(), reads.clone(), small, SignedDuration::ZERO));
        let (coarse, coarse_changes) = run(&batches(epoch(), reads, large, SignedDuration::ZERO));
        prop_assert_eq!(fine_changes, coarse_changes);
        prop_assert_eq!(fine.status(), coarse.status());
        let results = |state: &EndpointState| -> Vec<_> { state.results().cloned().collect() };
        prop_assert_eq!(results(&fine), results(&coarse));
    }

    #[test]
    fn no_input_panics_and_status_agrees_with_the_results(
        reports in prop::collection::vec(arbitrary_report(), 1..12),
        silence in 0.0..120.0_f64,
    ) {
        let checks = CheckSet::transport();
        let thresholds = Thresholds::default();
        let mut state = EndpointState::new();
        for report in &reports {
            state.apply(report, &checks, &thresholds);
            let worst = state.results().map(|result| result.verdict.level).max_by_key(|level| level.severity());
            let expected = match worst {
                Some(Level::Fail) => Some(Status::Down),
                Some(Level::Warn) => Some(Status::Degraded),
                Some(Level::Ok | Level::Unknown) | None => None,
            };
            if let Some(expected) = expected {
                prop_assert_eq!(state.status(), expected);
            } else {
                prop_assert!(matches!(state.status(), Status::Up | Status::Unknown));
            }
        }
        let last = state.last_observation_at().unwrap_or_else(epoch);
        if let Some(change) = state.expire(plus(last, silence), &thresholds) {
            prop_assert_eq!(change.to, Status::Unknown);
        }
    }
}

/// Pinned from a CI failure of `a_long_cdn_cache_never_takes_a_healthy_stream_down` (proptest
/// cc 0241826c4888c89bd25916b5ca5b4ce7e68ca839f4aabd786043f7a61e4fac76). The cache's TTL of
/// 3.83 s sits just under the 4 s reload cadence, so each read finds the cached copy 0.17 s
/// older than the read before; it also sits just under the 3.84 s segments, so the cache's
/// refreshes creep against the segments until one misses a segment and the lag jumps by one.
/// Together they made the lag a ramp from 8 s to 16 s over 88 s on a healthy stream, which the
/// least-squares trend called falling behind.
#[test]
fn a_cache_ttl_beating_against_the_reload_cadence_is_not_falling_behind() {
    let segment = 3.84;
    let cache_ttl = segment * 0.996_316_157_812_544_6;
    let origin = origin(
        segment,
        8.244_607_103_114_328,
        cache_ttl,
        cache_ttl * 0.039_552_811_310_768_63,
    );
    let reads = agent_reads(&origin, "v.m3u8", segment * 2.0, 900.0, 0.02);
    let reports = batches(epoch(), reads, 1.0, SignedDuration::ZERO);
    let (_, changes) = run(&reports);
    let down: Vec<_> = changes
        .iter()
        .filter(|change| change.to == Status::Down)
        .collect();
    assert!(
        down.is_empty(),
        "cached healthy stream went down: {down:#?}"
    );
}

fn arbitrary_report() -> impl Strategy<Value = Observations> {
    let read = (
        prop::sample::select(vec!["a.m3u8", "b.m3u8"]),
        0.0..600.0_f64,
        0.0..3.0_f64,
        prop::option::of(arbitrary_snapshot()),
        prop::sample::select(vec![
            FailureKind::HttpStatus(404),
            FailureKind::Timeout,
            FailureKind::Invalid,
            FailureKind::Network,
        ]),
    )
        .prop_map(
            |(rendition, offset, elapsed, snapshot, kind)| RenditionRead {
                rendition: key(rendition),
                started_at: plus(epoch(), offset),
                elapsed: secs(elapsed),
                outcome: snapshot.map_or_else(
                    || ReadOutcome::Failed(FetchFailure::new(kind, "synthetic")),
                    ReadOutcome::Ok,
                ),
            },
        );
    (
        prop::collection::vec(read, 0..8),
        prop::option::of(-3.0..3.0_f64),
    )
        .prop_map(|(rendition_reads, offset)| Observations {
            rendition_reads,
            clock_offset: offset.map(secs),
            ..Observations::default()
        })
}

fn arbitrary_snapshot() -> impl Strategy<Value = RenditionSnapshot> {
    (
        -2.0..12.0_f64,
        0_u64..40,
        0.0..12.0_f64,
        prop::option::of(-120.0..700.0_f64),
        any::<bool>(),
        prop::option::of(0.0..3.0_f64),
    )
        .prop_map(
            |(target, sequence, duration, start, ended, spread)| RenditionSnapshot {
                target_duration: secs(target),
                newest_sequence: sequence,
                segment_count: 5,
                newest_segment_duration: secs(duration),
                newest_segment_start: start.map(|start| plus(epoch(), start)),
                mean_segment_duration: secs(duration),
                cadence_spread: spread.map(secs),
                ended,
                gaps: None,
                spec_warnings: Vec::new(),
            },
        )
}
