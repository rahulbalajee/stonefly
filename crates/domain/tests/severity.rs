//! How a check's severity turns its verdict into the endpoint's status (ADR 0012, "Severity").
//!
//! A check only measures; its kind's severity decides what a warning or a failure does: `down`
//! is the rule every check had before severities (fail down, warn degraded), `degraded` caps
//! both at degraded, and an advisory never touches the status, the reason or the transitions.
//! The property that an advisory changes nothing over any history is in `properties.rs`.
//!
//! What severities cannot do: show up a stream whose every read fails (ADR 0022). Once every
//! playlist has failed for a run the availability checks warn of, a status that would be up is
//! unknown, the demoted findings listed as advisories; down and degraded stand as derived.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unreachable_pub,
    reason = "tests and the builders they share"
)]

mod support;

use std::collections::BTreeMap;

use stonefly_domain::probe::{CheckKind, CheckSeverities, FailureKind, Level, Severity, Status};
use support::{
    KEY, Probe, failed_read, ladder, ladder_failed, ok_read, plus, sample_failed, snapshot, ts,
};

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

// --- a stream with no successful read is never shown up (ADR 0022) ---------------------------

/// The read `index` of a stream read every 6 s, listing one new segment each time it succeeds.
fn good(probe: &mut Probe, index: u32) {
    probe.read(ok_read(
        KEY,
        at(6.0 * f64::from(index)),
        snapshot(10 + u64::from(index)),
    ));
}

/// The read `index` of the same stream, failing with a 404.
fn failed(probe: &mut Probe, index: u32) {
    probe.read(failed_read(
        KEY,
        at(6.0 * f64::from(index)),
        FailureKind::HttpStatus(404),
    ));
}

fn moves(probe: &Probe) -> Vec<(Status, Status)> {
    probe.changes.iter().map(|c| (c.from, c.to)).collect()
}

/// With `manifest_unreachable` demoted to an advisory, a stream whose every read fails for a
/// run the availability checks warn of reads unknown, not up, and the demoted finding is listed
/// as an advisory. It stays unknown while the failures go on to fail the check.
#[test]
fn every_read_failing_reads_unknown_with_unreachable_demoted_and_lists_the_advisory() {
    let mut probe = probe_with(&[(CheckKind::ManifestUnreachable, Severity::Advisory)]);
    for index in 0..3 {
        good(&mut probe, index);
    }
    assert_eq!(probe.status(), Status::Up);

    for index in 3..5 {
        failed(&mut probe, index);
    }

    assert_eq!(
        probe.verdict(CheckKind::ManifestUnreachable).level,
        Level::Warn
    );
    assert_eq!(probe.status(), Status::Unknown);
    let reason = probe.reason();
    assert!(
        reason.starts_with("no successful read: 720p.m3u8: 2 reads in a row failed"),
        "{reason}"
    );
    let advisories: Vec<_> = probe.state.advisories().map(|r| r.kind).collect();
    assert_eq!(advisories, [CheckKind::ManifestUnreachable]);
    for index in 5..10 {
        failed(&mut probe, index);
    }
    assert_eq!(
        probe.verdict(CheckKind::ManifestUnreachable).level,
        Level::Fail
    );
    assert_eq!(probe.status(), Status::Unknown);
    assert_eq!(
        moves(&probe),
        [(Status::Unknown, Status::Up), (Status::Up, Status::Unknown)]
    );
    // Stamped at the read whose failure made the run a warning.
    assert_eq!(probe.changes.last().unwrap().at, plus(at(24.0), 0.1));
}

/// One failed read is no warning of the availability checks, so it never flips the status:
/// no new flapping between up and unknown on a dropped request.
#[test]
fn one_failed_read_keeps_the_stream_up() {
    let mut probe = probe_with(&[(CheckKind::ManifestUnreachable, Severity::Advisory)]);
    for index in 0..3 {
        good(&mut probe, index);
    }

    failed(&mut probe, 3);

    assert_eq!(probe.status(), Status::Up);
    assert_eq!(probe.reason(), "all checks pass");
    good(&mut probe, 4);
    failed(&mut probe, 5);
    good(&mut probe, 6);
    assert_eq!(moves(&probe), [(Status::Unknown, Status::Up)]);
}

/// The first good read after the failures brings the stream back up.
#[test]
fn the_first_good_read_after_the_failures_reads_up() {
    let mut probe = probe_with(&[(CheckKind::ManifestUnreachable, Severity::Advisory)]);
    for index in 0..3 {
        good(&mut probe, index);
    }
    for index in 3..8 {
        failed(&mut probe, index);
    }
    assert_eq!(probe.status(), Status::Unknown);

    good(&mut probe, 8);

    assert_eq!(probe.status(), Status::Up);
    assert_eq!(probe.reason(), "all checks pass");
    assert!(probe.state.advisories().next().is_none());
    let back = probe.changes.last().unwrap();
    assert_eq!(
        (back.from, back.to, back.at),
        (Status::Unknown, Status::Up, plus(at(48.0), 0.1))
    );
}

/// Through a ladder that still reads while every rendition fails, nothing of the stream itself
/// reads: a multivariant playlist lists the renditions and says nothing of whether they play.
/// The stream reads unknown as well, and up again at the first rendition read that succeeds.
#[test]
fn a_ladder_that_reads_while_every_rendition_fails_is_no_successful_read() {
    let mut probe = probe_with(&[(CheckKind::ManifestUnreachable, Severity::Advisory)]);
    for index in 0..3 {
        probe.ladder(ladder(at(6.0 * f64::from(index)), &[KEY]));
        good(&mut probe, index);
    }
    assert_eq!(probe.status(), Status::Up);

    for index in 3..5 {
        probe.ladder(ladder(at(6.0 * f64::from(index)), &[KEY]));
        failed(&mut probe, index);
    }

    assert_eq!(probe.status(), Status::Unknown);
    let reason = probe.reason();
    assert!(
        reason.starts_with("no successful read: 720p.m3u8"),
        "{reason}"
    );
    good(&mut probe, 5);
    assert_eq!(probe.status(), Status::Up);
}

/// Every playlist read must have failed for a warning run: a rendition whose latest read only
/// failed once holds the stream up while another fails on, and the reason names the run that
/// began last, since no playlist has read since then.
#[test]
fn a_rendition_that_failed_once_holds_the_stream_up_while_another_fails_on() {
    let mut probe = probe_with(&[(CheckKind::ManifestUnreachable, Severity::Advisory)]);
    let other = "360p.m3u8";
    for index in 0..3 {
        good(&mut probe, index);
        probe.read(ok_read(
            other,
            plus(at(6.0 * f64::from(index)), 1.0),
            snapshot(10 + u64::from(index)),
        ));
    }
    failed(&mut probe, 3);
    failed(&mut probe, 4);
    probe.read(ok_read(other, plus(at(24.0), 1.0), snapshot(14)));
    assert_eq!(probe.status(), Status::Up);

    failed(&mut probe, 5);
    probe.read(failed_read(
        other,
        plus(at(30.0), 1.0),
        FailureKind::Timeout,
    ));
    assert_eq!(probe.status(), Status::Up);
    failed(&mut probe, 6);
    probe.read(failed_read(
        other,
        plus(at(36.0), 1.0),
        FailureKind::Timeout,
    ));

    assert_eq!(probe.status(), Status::Unknown);
    let reason = probe.reason();
    assert!(
        reason.starts_with("no successful read: 360p.m3u8: 2 reads in a row failed: timed out"),
        "{reason}"
    );
}

/// A rendition the ladder does not list is one the agent no longer reads: the URL's own
/// playlist, read before the URL served a ladder, lingers a while with its last good read and
/// must not hold up a stream whose every listed rendition fails.
#[test]
fn a_rendition_the_ladder_does_not_list_is_no_read_of_the_stream() {
    let mut probe = probe_with(&[(CheckKind::ManifestUnreachable, Severity::Advisory)]);
    probe.read(ok_read("live.m3u8", at(-6.0), snapshot(9)));
    probe.ladder(ladder(at(0.0), &[KEY]));
    for index in 0..3 {
        good(&mut probe, index);
    }

    for index in 3..5 {
        failed(&mut probe, index);
    }

    assert!(
        probe
            .state
            .history()
            .rendition(&support::key("live.m3u8"))
            .is_some()
    );
    assert_eq!(probe.status(), Status::Unknown);
}

/// With no rendition read, the multivariant playlist's failures are the stream's: they turn
/// an endpoint whose ladder read once unknown when they warn.
#[test]
fn a_failing_ladder_with_no_rendition_read_is_no_successful_read() {
    let mut probe = probe_with(&[(CheckKind::ManifestUnreachable, Severity::Advisory)]);
    probe.ladder(ladder(at(0.0), &[KEY]));
    assert_eq!(probe.status(), Status::Up);
    probe.ladder(ladder_failed(at(6.0), FailureKind::HttpStatus(503)));
    assert_eq!(probe.status(), Status::Up);

    probe.ladder(ladder_failed(at(12.0), FailureKind::HttpStatus(503)));

    assert_eq!(probe.status(), Status::Unknown);
    let reason = probe.reason();
    assert!(
        reason.starts_with("no successful read: multivariant playlist: 2 reads in a row failed"),
        "{reason}"
    );
}

/// A stream never read successfully says so ("yet"), however long its reads have failed: the
/// reason tells a stream that never worked from one that stopped.
#[test]
fn a_stream_never_read_has_no_successful_read_yet_however_its_reads_fail() {
    let mut probe = probe_with(&[(CheckKind::ManifestUnreachable, Severity::Advisory)]);

    for index in 0..5 {
        failed(&mut probe, index);
    }

    assert_eq!(probe.status(), Status::Unknown);
    assert_eq!(probe.reason(), "no successful read yet");
    assert!(probe.changes.is_empty());
}

/// A demotion to degraded still degrades: only a status that would be up turns unknown.
#[test]
fn every_read_failing_with_unreachable_demoted_to_degraded_reads_degraded() {
    let mut probe = probe_with(&[(CheckKind::ManifestUnreachable, Severity::Degraded)]);
    for index in 0..3 {
        good(&mut probe, index);
    }

    for index in 3..10 {
        failed(&mut probe, index);
    }

    assert_eq!(
        probe.verdict(CheckKind::ManifestUnreachable).level,
        Level::Fail
    );
    assert_eq!(probe.status(), Status::Degraded);
    let reason = probe.reason();
    assert!(reason.starts_with("manifest_unreachable"), "{reason}");
    assert_eq!(
        moves(&probe),
        [
            (Status::Unknown, Status::Up),
            (Status::Up, Status::Degraded)
        ]
    );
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
