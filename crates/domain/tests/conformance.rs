//! Conformance with the rules Stonefly ports (ADR 0012 lists their sources). Each test names the
//! case it ports. Six differences are deliberate, and tested as such here or in `properties.rs`:
//!
//! - The console calls a sequence frozen over one 16 s pair of pulls red. Stonefly follows the
//!   playback monitor page: warn past 2.5 and fail past 4 target durations, because a playlist
//!   behind a CDN cache can show no new segment for about two.
//! - The console calls one failed pull red. Stonefly warns after two failed reads in a row and
//!   fails when failures span more than 15 s (the playback page's rule), so a single dropped
//!   request does not flip a stream.
//! - The console calls the lag growing when the current lag exceeds the mean of the window's
//!   oldest third by one segment. Stonefly calls it growing only when, at two reads in a row
//!   that each list a new segment, the lag less the time since the previous read exceeds the
//!   lowest lag of the growth window (150 target durations) by more than a segment and a
//!   quarter of a target duration: more than a cached or late-read playlist can explain. A CDN
//!   cache makes the lag a sawtooth, and a reload cadence near the cache's TTL aliases it into
//!   a ramp that rises for minutes, which failed the console's rule and then a least-squares
//!   trend on healthy streams (ADR 0012, "Why the lag aliases"). Every growth case in
//!   `TestAssessEgress` is still caught.
//! - The console calls timestamps more than a segment ahead of the clock amber. Stonefly calls
//!   it an advisory (`timestamps_ahead`): players time by media timestamps, so viewers are not
//!   affected, while anything keyed to wall-clock time is shifted.
//! - The console calls a lag held steady above six segments amber. Stonefly calls it an
//!   advisory (`latency_high`): viewers watch a constant delay, not a fault.
//! - The console calls a spread of segment durations of a second or more amber. Stonefly calls
//!   it an advisory (`cadence_irregular`): ad cue splits cause it on healthy streams.
//!
//! Not ported: the MediaPackage active-input switch (`TestAssessEgress`, "switched"), which
//! needs the `x-amzn-mediapackage-*` headers and arrives with the platform signals in Phase 8.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unreachable_pub,
    reason = "tests and the builders they share"
)]

mod support;

use stonefly_domain::probe::{CheckKind, FailureKind, Level, Status};
use support::{KEY, Probe, READ_TIME, assert_verdict, ok_read, plus, secs, snapshot, ts, with_lag};

/// `TestAssessEgress` uses `now = 2026-10-14T10:01:00Z` and 6 s segments.
fn now() -> jiff::Timestamp {
    ts("2026-10-14T10:01:00Z")
}

/// A read at `now + offset` showing `sequence` with the live edge `lag` seconds behind.
fn read_with_lag(offset: f64, sequence: u64, lag: f64) -> stonefly_domain::probe::RenditionRead {
    let started = plus(now(), offset);
    let completed = plus(started, READ_TIME);
    ok_read(KEY, started, with_lag(snapshot(sequence), completed, lag))
}

/// Twenty reads over the 115 s before `now` whose lag runs from `start` to `start + rise`,
/// like the Go test's `lagSamples`, with the sequence advancing one segment per read.
fn lag_history(probe: &mut Probe, start: f64, rise: f64) {
    for index in 0..20_u32 {
        let fraction = f64::from(index) / 19.0;
        let offset = -(1.0 - fraction) * 115.0 - 1.0;
        probe.read(read_with_lag(
            offset,
            100 + u64::from(index),
            start + rise * fraction,
        ));
    }
}

#[test]
fn healthy_pair_of_reads_is_ok() {
    // TestAssessEgress "healthy case": +3 segments in 16 s at 6 s, live edge 8 s behind.
    let mut probe = Probe::default();
    probe.read(read_with_lag(-16.0, 100, 8.0));
    probe.read(read_with_lag(0.0, 103, 8.0));
    assert_eq!(probe.status(), Status::Up);
    assert_verdict(
        probe.verdict(CheckKind::ProductionRate),
        Level::Ok,
        "3 new segments in 16 s",
    );
    assert_verdict(
        probe.verdict(CheckKind::PlaylistStalled),
        Level::Ok,
        "advancing",
    );
    assert_verdict(probe.verdict(CheckKind::LiveEdge), Level::Ok, "tracking");
}

#[test]
fn frozen_sequence_warns_at_16_s_and_fails_past_four_target_durations() {
    // TestAssessEgress "frozen": the console says stalled (red) after one 16 s pair. Stonefly
    // warns at 16 s (2.7 target durations) and fails past 24 s (4 target durations).
    let mut probe = Probe::default();
    probe.read(read_with_lag(-16.0, 100, 8.0));
    probe.read(read_with_lag(0.0, 100, 24.0));
    assert_eq!(probe.status(), Status::Degraded);
    assert_verdict(
        probe.verdict(CheckKind::PlaylistStalled),
        Level::Warn,
        "not advancing for 16 s",
    );

    // Exactly 4 target durations is not past them yet.
    probe.read(read_with_lag(8.0, 100, 32.0));
    assert_eq!(probe.status(), Status::Degraded);
    probe.read(read_with_lag(9.0, 100, 33.0));
    assert_eq!(probe.status(), Status::Down);
    assert_verdict(
        probe.verdict(CheckKind::PlaylistStalled),
        Level::Fail,
        "no new segment for 25 s",
    );
    let change = probe.changes.last().unwrap();
    assert!(
        change.reason.starts_with("playlist_stalled on 720p.m3u8"),
        "{}",
        change.reason
    );
}

#[test]
fn a_big_lag_without_a_trend_is_measured_not_judged() {
    // TestAssessEgress "behind": 39 s behind with no history is grey, "measuring".
    let mut probe = Probe::default();
    probe.read(read_with_lag(-16.0, 100, 39.0));
    probe.read(read_with_lag(0.0, 103, 39.0));
    assert_verdict(
        probe.verdict(CheckKind::LiveEdge),
        Level::Unknown,
        "measuring whether it is steady",
    );
    assert_eq!(probe.status(), Status::Up);
}

#[test]
fn steady_high_latency_is_an_advisory_and_not_a_stall() {
    // TestAssessEgress "steady": 39 s (6.5 segments) for two minutes is amber, not red. In
    // Stonefly it is up with an advisory: a constant delay, not a fault.
    let mut probe = Probe::default();
    lag_history(&mut probe, 39.0, 0.0);
    probe.read(read_with_lag(0.0, 120, 39.0));
    assert_verdict(probe.verdict(CheckKind::LiveEdge), Level::Ok, "steady");
    assert_verdict(probe.verdict(CheckKind::LatencyHigh), Level::Warn, "steady");
    assert_eq!(probe.status(), Status::Up);
    let advisories: Vec<_> = probe.state.advisories().map(|result| result.kind).collect();
    assert_eq!(advisories, [CheckKind::LatencyHigh]);
}

#[test]
fn timestamps_ahead_of_the_clock_are_an_advisory() {
    // The console's egress rule (`lag < -segdur`) calls a newest segment that ends more than a
    // segment in the future amber; `TestAssessEgress` has no case for it. In Stonefly it is up
    // with an advisory.
    let mut probe = Probe::default();
    probe.read(read_with_lag(-16.0, 100, -8.0));
    probe.read(read_with_lag(0.0, 103, -8.0));
    assert_verdict(
        probe.verdict(CheckKind::TimestampsAhead),
        Level::Warn,
        "8 s ahead of the clock",
    );
    assert_eq!(probe.status(), Status::Up);
}

#[test]
fn a_cadence_spread_is_an_advisory() {
    // The console's egress rule: an EXTINF spread of a second or more is amber. In Stonefly it
    // is up with an advisory.
    let mut probe = Probe::default();
    let mut irregular = snapshot(100);
    irregular.cadence_spread = Some(secs(1.0));
    probe.read(ok_read(KEY, now(), irregular));
    assert_verdict(
        probe.verdict(CheckKind::CadenceIrregular),
        Level::Warn,
        "vary by 1.00 s",
    );
    assert_eq!(probe.status(), Status::Up);
}

#[test]
fn steady_pipeline_latency_is_ok() {
    // TestAssessEgress case 6385235869112: a steady 25 s lag (about 4 segments) with the right
    // production rate is green.
    let mut probe = Probe::default();
    lag_history(&mut probe, 25.0, 0.0);
    probe.read(read_with_lag(0.0, 120, 25.0));
    assert_verdict(
        probe.verdict(CheckKind::LiveEdge),
        Level::Ok,
        "pipeline latency",
    );
    assert_eq!(probe.status(), Status::Up);
}

#[test]
fn a_growing_lag_is_falling_behind() {
    // TestAssessEgress "growing": the lag rises 30 to 45 s over the window, 39 s now.
    let mut probe = Probe::default();
    lag_history(&mut probe, 30.0, 15.0);
    probe.read(read_with_lag(0.0, 120, 39.0));
    assert_verdict(
        probe.verdict(CheckKind::LiveEdge),
        Level::Fail,
        "falling behind",
    );
    assert_eq!(probe.status(), Status::Down);
}

#[test]
fn a_lag_below_three_segments_tracks_real_time() {
    // TestAssessEgress "lagging": the edge 20 s behind by its start, 14 s by its end.
    let mut probe = Probe::default();
    probe.read(read_with_lag(-16.0, 100, 14.0));
    probe.read(read_with_lag(0.0, 103, 14.0));
    assert_verdict(probe.verdict(CheckKind::LiveEdge), Level::Ok, "tracking");
}

#[test]
fn a_single_failed_read_does_not_flip_the_stream() {
    // TestAssessEgress "failed": the console reports an error at once; Stonefly waits for a
    // second failure (warn) and for 15 s of failures (fail).
    let mut probe = Probe::default();
    probe.read(read_with_lag(-16.0, 100, 8.0));
    probe.read(support::failed_read(
        KEY,
        plus(now(), 0.0),
        FailureKind::HttpStatus(404),
    ));
    assert_eq!(probe.status(), Status::Up);
    probe.read(support::failed_read(
        KEY,
        plus(now(), 3.0),
        FailureKind::HttpStatus(404),
    ));
    assert_eq!(probe.status(), Status::Degraded);
    assert_verdict(
        probe.verdict(CheckKind::ManifestUnreachable),
        Level::Warn,
        "2 reads in a row failed: HTTP 404",
    );
    probe.read(support::failed_read(
        KEY,
        plus(now(), 15.5),
        FailureKind::HttpStatus(404),
    ));
    assert_eq!(probe.status(), Status::Down);
    assert_verdict(
        probe.verdict(CheckKind::ManifestUnreachable),
        Level::Fail,
        "failing for 16 s",
    );
}

#[test]
fn nothing_read_is_unknown() {
    // TestAssessEgress "no pulls".
    let probe = Probe::default();
    assert_eq!(probe.status(), Status::Unknown);
    assert!(probe.state.results().next().is_none());
}

#[test]
fn failures_are_measured_from_first_to_latest_failed_read() {
    // Playback monitor page: "failing for" is first to latest failed read, never first failure
    // to now. Exactly 15 s of failures still warns; just past it fails.
    let mut probe = Probe::default();
    probe.read(read_with_lag(-10.0, 100, 8.0));
    for offset in [0.0, 5.0, 10.0, 15.0] {
        probe.read(support::failed_read(
            KEY,
            plus(now(), offset),
            FailureKind::Timeout,
        ));
    }
    assert_verdict(
        probe.verdict(CheckKind::ManifestUnreachable),
        Level::Warn,
        "4 reads in a row failed",
    );
    probe.read(support::failed_read(
        KEY,
        plus(now(), 15.1),
        FailureKind::Timeout,
    ));
    assert_verdict(
        probe.verdict(CheckKind::ManifestUnreachable),
        Level::Fail,
        "failing for 15 s",
    );
}

#[test]
fn stall_thresholds_are_strictly_above_their_factors() {
    // Playback monitor page: amber when frozen for more than 2.5 x the target duration, red for
    // more than 4 x. Exactly at a factor stays below it.
    let mut probe = Probe::default();
    probe.read(read_with_lag(0.0, 100, 8.0));
    probe.read(read_with_lag(15.0, 100, 8.0));
    assert_eq!(probe.verdict(CheckKind::PlaylistStalled).level, Level::Ok);
    probe.read(read_with_lag(15.1, 100, 8.0));
    assert_eq!(probe.verdict(CheckKind::PlaylistStalled).level, Level::Warn);
    probe.read(read_with_lag(24.0, 100, 8.0));
    assert_eq!(probe.verdict(CheckKind::PlaylistStalled).level, Level::Warn);
    probe.read(read_with_lag(24.1, 100, 8.0));
    assert_eq!(probe.verdict(CheckKind::PlaylistStalled).level, Level::Fail);
    // The next new segment clears the stall at once. Over the trailing window the stream
    // still produced too little, which production_rate reports until the window has passed.
    probe.read(read_with_lag(26.0, 101, 8.0));
    assert_eq!(probe.verdict(CheckKind::PlaylistStalled).level, Level::Ok);
    assert_verdict(
        probe.verdict(CheckKind::ProductionRate),
        Level::Warn,
        "slower than real time",
    );
    assert_eq!(probe.status(), Status::Degraded);
    probe.read(read_with_lag(32.0, 102, 8.0));
    probe.read(read_with_lag(38.0, 103, 8.0));
    assert_eq!(
        probe.status(),
        Status::Up,
        "two target durations after the stall cleared"
    );
}

#[test]
fn endlist_is_red() {
    // Playback monitor page: ENDLIST in the playlist is "stream ended", red.
    let mut probe = Probe::default();
    let mut ended = snapshot(100);
    ended.ended = true;
    probe.read(ok_read(KEY, now(), ended));
    assert_eq!(probe.status(), Status::Down);
    assert_verdict(
        probe.verdict(CheckKind::StreamEnded),
        Level::Fail,
        "EXT-X-ENDLIST",
    );
    assert_eq!(
        probe.verdict(CheckKind::PlaylistStalled).level,
        Level::Unknown
    );
}
