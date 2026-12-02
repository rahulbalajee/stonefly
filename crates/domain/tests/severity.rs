//! How a check's severity turns its verdict into the endpoint's status (ADR 0012, "Severity").
//!
//! A check only measures; its kind's severity decides what a warning or a failure does: `down`
//! is the rule every check had before severities (fail down, warn degraded), `degraded` caps
//! both at degraded, and an advisory never touches the status, the reason or the transitions.
//! The property that an advisory changes nothing over any history is in `properties.rs`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unreachable_pub,
    reason = "tests and the builders they share"
)]

mod support;

use std::collections::BTreeMap;

use stonefly_domain::probe::{CheckKind, CheckSeverities, FailureKind, Level, Severity, Status};
use support::{KEY, Probe, ok_read, plus, sample_failed, snapshot, ts};

fn at(offset: f64) -> jiff::Timestamp {
    plus(ts("2026-11-23T10:00:00Z"), offset)
}

fn probe_with(overrides: &[(CheckKind, Severity)]) -> Probe {
    Probe {
        severities: CheckSeverities::new(overrides.iter().copied().collect::<BTreeMap<_, _>>()),
        ..Probe::default()
    }
}

/// Reads every 6 s that list one new segment each, then the same segment for `still` seconds:
/// the stall check warns past 15 s and fails past 24 s.
fn stall(probe: &mut Probe, still: f64) {
    for index in 0..4_u32 {
        probe.read(ok_read(
            KEY,
            at(6.0 * f64::from(index)),
            snapshot(10 + u64::from(index)),
        ));
    }
    let mut offset = 18.0;
    while offset < 18.0 + still {
        offset += 3.0;
        probe.read(ok_read(KEY, at(offset), snapshot(13)));
    }
}

#[test]
fn a_down_check_fails_down_and_warns_degraded() {
    let mut probe = Probe::default();
    stall(&mut probe, 18.0);
    assert_eq!(probe.verdict(CheckKind::PlaylistStalled).level, Level::Warn);
    assert_eq!(probe.status(), Status::Degraded);
    let mut probe = Probe::default();
    stall(&mut probe, 30.0);
    assert_eq!(probe.verdict(CheckKind::PlaylistStalled).level, Level::Fail);
    assert_eq!(probe.status(), Status::Down);
    let stalled = probe.state.result(CheckKind::PlaylistStalled).unwrap();
    assert_eq!(stalled.severity, Severity::Down);
    assert!(probe.state.advisories().next().is_none());
}

#[test]
fn a_degraded_check_that_fails_degrades_and_explains() {
    let mut probe = probe_with(&[(CheckKind::PlaylistStalled, Severity::Degraded)]);
    stall(&mut probe, 30.0);
    assert_eq!(probe.verdict(CheckKind::PlaylistStalled).level, Level::Fail);
    assert_eq!(probe.status(), Status::Degraded);
    let reason = probe.state.reason();
    assert!(
        reason.starts_with("playlist_stalled on 720p.m3u8"),
        "{reason}"
    );
    let change = probe.changes.last().unwrap();
    assert_eq!((change.from, change.to), (Status::Up, Status::Degraded));
    assert_eq!(
        probe
            .state
            .result(CheckKind::PlaylistStalled)
            .unwrap()
            .severity,
        Severity::Degraded
    );
}

#[test]
fn an_advisory_never_changes_the_status_or_the_reason_and_is_listed() {
    let mut probe = probe_with(&[
        (CheckKind::PlaylistStalled, Severity::Advisory),
        // The rate and the live edge also see the stall; only the advisory is under test.
        (CheckKind::ProductionRate, Severity::Advisory),
        (CheckKind::LiveEdge, Severity::Advisory),
    ]);
    stall(&mut probe, 30.0);
    assert_eq!(probe.verdict(CheckKind::PlaylistStalled).level, Level::Fail);
    assert_eq!(probe.status(), Status::Up);
    assert_eq!(probe.state.reason(), "all checks pass");
    // Up from the first read, and never anything else.
    let moves: Vec<_> = probe.changes.iter().map(|c| (c.from, c.to)).collect();
    assert_eq!(moves, [(Status::Unknown, Status::Up)]);
    let advisories: Vec<_> = probe.state.advisories().map(|r| r.kind).collect();
    assert!(
        advisories.contains(&CheckKind::PlaylistStalled),
        "{advisories:?}"
    );
    assert!(
        probe
            .state
            .advisories()
            .all(|r| r.severity == Severity::Advisory && r.verdict.level != Level::Ok)
    );
}

#[test]
fn the_reason_is_the_first_result_that_causes_the_status_never_an_advisory() {
    // The stall fails first in reason order, but as an advisory: the stream stays up, and a
    // missing segment's warning (later in reason order) is what the status says and why.
    let mut probe = probe_with(&[(CheckKind::PlaylistStalled, Severity::Advisory)]);
    stall(&mut probe, 30.0);
    assert_eq!(probe.verdict(CheckKind::PlaylistStalled).level, Level::Fail);
    assert_eq!(probe.status(), Status::Up);
    probe.samples(vec![sample_failed(
        KEY,
        13,
        at(49.0),
        FailureKind::HttpStatus(404),
    )]);
    assert_eq!(probe.verdict(CheckKind::SegmentMissing).level, Level::Warn);
    assert_eq!(probe.status(), Status::Degraded);
    let reason = probe.state.reason();
    assert!(reason.starts_with("segment_missing"), "{reason}");
    // A down result outranks an earlier degraded one: the worst status first, then reason
    // order within it.
    let mut both = probe_with(&[(CheckKind::PlaylistStalled, Severity::Degraded)]);
    stall(&mut both, 30.0);
    assert_eq!(both.status(), Status::Degraded);
    both.samples(vec![
        sample_failed(KEY, 12, at(49.0), FailureKind::HttpStatus(404)),
        sample_failed(KEY, 13, at(50.0), FailureKind::HttpStatus(404)),
    ]);
    assert_eq!(both.verdict(CheckKind::SegmentMissing).level, Level::Fail);
    assert_eq!(both.status(), Status::Down);
    let reason = both.state.reason();
    assert!(reason.starts_with("segment_missing"), "{reason}");
}

#[test]
fn each_result_carries_the_severity_it_was_judged_with() {
    let mut probe = probe_with(&[(CheckKind::SegmentSlow, Severity::Advisory)]);
    probe.read(ok_read(KEY, at(0.0), snapshot(10)));
    for result in probe.state.results() {
        let expected = if result.kind == CheckKind::SegmentSlow {
            Severity::Advisory
        } else {
            result.kind.default_severity()
        };
        assert_eq!(result.severity, expected, "{}", result.kind);
    }
}
