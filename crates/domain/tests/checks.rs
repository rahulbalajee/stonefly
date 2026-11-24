//! Each check at its boundaries, and the state machine's bookkeeping.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unreachable_pub,
    reason = "tests and the builders they share"
)]

mod support;

use std::ops::Range;

use jiff::SignedDuration;
use stonefly_domain::probe::{
    CheckKind, CheckSet, EndpointState, FailureKind, LadderOutcome, Level, Observations,
    PlaylistStalled, SegmentGaps, SpecWarning, Status, StreamEnded, Thresholds,
};
use support::{
    KEY, Probe, READ_TIME, assert_verdict, failed_read, known_from, ladder, ladder_failed, ok_read,
    plus, sample, sample_failed, secs, snapshot, ts, with_break, with_lag,
};

fn t0() -> jiff::Timestamp {
    ts("2026-11-23T10:00:00Z")
}

fn at(offset: f64) -> jiff::Timestamp {
    plus(t0(), offset)
}

/// Healthy reads every 6 s from `from` for `count` reads, one new segment each.
fn steady(probe: &mut Probe, rendition: &str, from: f64, count: u32, first_sequence: u64) {
    for index in 0..count {
        let offset = from + 6.0 * f64::from(index);
        probe.read(ok_read(
            rendition,
            at(offset),
            snapshot(first_sequence + u64::from(index)),
        ));
    }
}

mod production_rate {
    use super::*;

    #[test]
    fn long_target_durations_are_still_judged() {
        // A 90 s target needs 180 s of reads, longer than the two-minute live-edge window.
        let mut probe = Probe::default();
        for index in 0..5_u32 {
            let mut long = snapshot(1 + u64::from(index));
            long.target_duration = secs(90.0);
            long.newest_segment_duration = secs(90.0);
            long.mean_segment_duration = secs(90.0);
            probe.read(ok_read(KEY, at(90.0 * f64::from(index)), long));
        }
        assert_verdict(
            probe.verdict(CheckKind::ProductionRate),
            Level::Ok,
            "4 new segments in 360 s",
        );
    }

    #[test]
    fn needs_two_target_durations_of_reads() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(10)));
        assert_verdict(
            probe.verdict(CheckKind::ProductionRate),
            Level::Unknown,
            "needs 12 s",
        );
    }

    #[test]
    fn slower_than_real_time_warns() {
        // One new segment every 14 s at 6 s segments: 0.43 of real time, never a stall
        // (2.5 x 6 s = 15 s). With the default 0.4 band, any rate below it leaves gaps over
        // 15 s, so playlist_stalled speaks first; the low band matters to tuned thresholds.
        let mut probe = Probe {
            thresholds: Thresholds {
                rate_low_factor: 0.5,
                ..Thresholds::default()
            },
            ..Probe::default()
        };
        for index in 0..30_u32 {
            let offset = 3.0 * f64::from(index);
            let sequence = 10 + u64::from(index * 3 / 14);
            probe.read(ok_read(KEY, at(offset), snapshot(sequence)));
        }
        assert_eq!(probe.verdict(CheckKind::PlaylistStalled).level, Level::Ok);
        assert_verdict(
            probe.verdict(CheckKind::ProductionRate),
            Level::Warn,
            "slower than real time",
        );
    }

    #[test]
    fn a_burst_warns() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(10)));
        probe.read(ok_read(KEY, at(6.0), snapshot(11)));
        probe.read(ok_read(KEY, at(12.0), snapshot(20)));
        assert_verdict(
            probe.verdict(CheckKind::ProductionRate),
            Level::Warn,
            "burst",
        );
    }

    #[test]
    fn a_sequence_going_back_warns_for_the_window_then_clears() {
        let mut probe = Probe::default();
        steady(&mut probe, KEY, 0.0, 3, 500);
        probe.read(ok_read(KEY, at(18.0), snapshot(3)));
        assert_verdict(
            probe.verdict(CheckKind::ProductionRate),
            Level::Warn,
            "went back from 502 to 3",
        );
        steady(&mut probe, KEY, 24.0, 21, 4);
        assert_eq!(probe.verdict(CheckKind::ProductionRate).level, Level::Ok);
        assert_eq!(probe.status(), Status::Up);
    }

    #[test]
    fn an_ended_stream_is_not_judged_for_rate() {
        let mut probe = Probe::default();
        steady(&mut probe, KEY, 0.0, 3, 1);
        let mut ended = snapshot(3);
        ended.ended = true;
        probe.read(ok_read(KEY, at(18.0), ended));
        assert_eq!(
            probe.verdict(CheckKind::ProductionRate).level,
            Level::Unknown
        );
        assert_eq!(probe.verdict(CheckKind::LiveEdge).level, Level::Unknown);
    }

    #[test]
    fn a_zero_target_duration_never_counts_as_a_successful_read() {
        let mut probe = Probe::default();
        let mut odd = snapshot(1);
        odd.target_duration = SignedDuration::ZERO;
        probe.read(ok_read(KEY, at(0.0), odd.clone()));
        assert_eq!(probe.status(), Status::Unknown);
        assert_verdict(
            probe.verdict(CheckKind::PlaylistStalled),
            Level::Unknown,
            "no successful read yet",
        );
        // Like any invalid playlist: two in a row warn, a span over 15 s fails.
        probe.read(ok_read(KEY, at(5.0), odd));
        assert_eq!(probe.status(), Status::Degraded);
        assert_verdict(
            probe.verdict(CheckKind::ManifestInvalid),
            Level::Warn,
            "2 reads in a row failed: invalid playlist: the playlist's target duration is not positive",
        );
    }

    #[test]
    fn mean_duration_falls_back_to_the_target() {
        let mut probe = Probe::default();
        for (index, sequence) in [1_u64, 2, 3].into_iter().enumerate() {
            let mut odd = snapshot(sequence);
            odd.mean_segment_duration = SignedDuration::ZERO;
            let offset = 6.0 * f64::from(u32::try_from(index).unwrap());
            probe.read(ok_read(KEY, at(offset), odd));
        }
        assert_verdict(
            probe.verdict(CheckKind::ProductionRate),
            Level::Ok,
            "at 6.0 s segments",
        );
    }
}

mod stall {
    use super::*;

    #[test]
    fn one_read_cannot_say_and_reads_without_change_stay_ok_below_the_warning() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        assert_verdict(
            probe.verdict(CheckKind::PlaylistStalled),
            Level::Unknown,
            "one read so far",
        );
        probe.read(ok_read(KEY, at(3.0), snapshot(1)));
        assert_verdict(
            probe.verdict(CheckKind::PlaylistStalled),
            Level::Ok,
            "no new segment yet in 3 s",
        );
    }

    #[test]
    fn failed_reads_do_not_extend_a_stall() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.read(ok_read(KEY, at(6.0), snapshot(2)));
        for offset in [9.0, 12.0, 30.0, 60.0] {
            probe.read(failed_read(KEY, at(offset), FailureKind::Network));
        }
        assert_verdict(
            probe.verdict(CheckKind::PlaylistStalled),
            Level::Ok,
            "advancing",
        );
        assert_eq!(
            probe.verdict(CheckKind::ManifestUnreachable).level,
            Level::Fail
        );
    }
}

mod live_edge {
    use super::*;

    #[test]
    fn without_timestamps_it_cannot_be_measured() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Unknown,
            "no EXT-X-PROGRAM-DATE-TIME",
        );
    }

    #[test]
    fn an_unmeasured_or_drifting_agent_clock_is_not_trusted() {
        let mut probe = Probe {
            clock_offset: None,
            ..Probe::default()
        };
        probe.read(ok_read(KEY, at(0.0), with_lag(snapshot(1), at(0.1), 5.0)));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Unknown,
            "not measured yet",
        );
        probe.clock_offset = Some(secs(-1.5));
        probe.read(ok_read(KEY, at(6.0), with_lag(snapshot(2), at(6.1), 5.0)));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Unknown,
            "-1.5 s off the server",
        );
        probe.clock_offset = Some(secs(1.0));
        probe.read(ok_read(KEY, at(12.0), with_lag(snapshot(3), at(12.1), 5.0)));
        assert_verdict(probe.verdict(CheckKind::LiveEdge), Level::Ok, "tracking");
    }

    #[test]
    fn timestamps_ahead_of_the_clock_warn_beyond_one_segment() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), with_lag(snapshot(1), at(0.1), -3.0)));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Ok,
            "within one segment",
        );
        probe.read(ok_read(KEY, at(6.0), with_lag(snapshot(2), at(6.1), -9.0)));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Warn,
            "9 s ahead of the clock",
        );
    }

    #[test]
    fn a_mean_duration_of_zero_falls_back_to_the_target() {
        let mut probe = Probe::default();
        let mut odd = with_lag(snapshot(1), at(0.1), 4.0);
        odd.mean_segment_duration = SignedDuration::ZERO;
        probe.read(ok_read(KEY, at(0.0), odd));
        assert_verdict(probe.verdict(CheckKind::LiveEdge), Level::Ok, "tracking");
    }

    /// A read at `offset` listing segment `sequence`, its live edge `lag` seconds behind when
    /// the read completes.
    fn lagging(offset: f64, sequence: u64, lag: f64) -> stonefly_domain::probe::RenditionRead {
        let completed = at(offset + READ_TIME);
        ok_read(
            KEY,
            at(offset),
            with_lag(snapshot(sequence), completed, lag),
        )
    }

    /// Twenty reads 6 s apart from `from`, each listing a new segment, the lag steady at `lag`.
    fn steady_lag(probe: &mut Probe, from: f64, first_sequence: u64, lag: f64) {
        for index in 0..20_u32 {
            let offset = from + 6.0 * f64::from(index);
            probe.read(lagging(offset, first_sequence + u64::from(index), lag));
        }
    }

    #[test]
    fn growth_must_outrun_a_segment_the_margin_and_the_reload_interval() {
        // The floor is 30 s. A read 6 s after the previous one that lists a new segment saw it
        // up to 6.1 s (the reload interval and the read) after it reached the playlist, whose
        // newest segment is up to one segment (6 s) old: plus the 1.5 s margin, a lag up to
        // 43.6 s is still staleness. It must be exceeded at two new segments in a row.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 30.0);
        probe.read(lagging(120.0, 120, 43.5));
        probe.read(lagging(126.0, 121, 43.5));
        assert_verdict(probe.verdict(CheckKind::LiveEdge), Level::Warn, "steady");
        probe.read(lagging(132.0, 122, 43.7));
        assert_eq!(probe.verdict(CheckKind::LiveEdge).level, Level::Warn);
        probe.read(lagging(138.0, 123, 43.7));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Fail,
            "falling behind real time: 44 s now, up from 30 s 138 s ago",
        );
        assert_eq!(probe.status(), Status::Down);
    }

    #[test]
    fn one_read_with_an_outlying_lag_cannot_fail_the_check() {
        // One segment stamped 30 s early, or one view from a staler cache: a single new
        // segment far above the floor is not yet falling behind.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 30.0);
        probe.read(lagging(120.0, 120, 60.0));
        assert_ne!(probe.verdict(CheckKind::LiveEdge).level, Level::Fail);
        probe.read(lagging(126.0, 121, 30.0));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Ok,
            "pipeline latency",
        );
        assert!(probe.changes.iter().all(|change| change.to != Status::Down));
    }

    #[test]
    fn a_restart_measures_the_new_timeline_afresh() {
        // A failover to a pipeline 20 s further behind restarts the sequence. Its latency says
        // nothing about the old pipeline's, so the jump is not growth.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        for index in 0..4_u32 {
            let offset = 120.0 + 6.0 * f64::from(index);
            probe.read(lagging(offset, 1 + u64::from(index), 45.0));
        }
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Unknown,
            "measuring whether it is steady",
        );
        assert!(probe.changes.iter().all(|change| change.to != Status::Down));
    }

    /// A read at `offset` listing segment `sequence` with the live edge `lag` seconds behind,
    /// whose playlist signals a timeline break before segment `at` across which the
    /// timestamps jump `jump` seconds, while its window still lists that segment.
    fn breaking(
        offset: f64,
        sequence: u64,
        lag: f64,
        at: u64,
        jump: Option<f64>,
    ) -> stonefly_domain::probe::RenditionRead {
        let completed = super::at(offset + READ_TIME);
        let snapshot = with_break(with_lag(snapshot(sequence), completed, lag), at, jump);
        ok_read(KEY, super::at(offset), snapshot)
    }

    /// Reads 6 s apart from `from`, one new segment each from `first_sequence`, the lag steady
    /// at `lag`, each signalling the timeline break before segment `at` while it is listed.
    fn after_break(
        probe: &mut Probe,
        from: f64,
        first_sequence: u64,
        count: u32,
        lag: f64,
        at: u64,
        jump: f64,
    ) {
        for index in 0..count {
            let offset = from + 6.0 * f64::from(index);
            let sequence = first_sequence + u64::from(index);
            probe.read(breaking(offset, sequence, lag, at, Some(jump)));
        }
    }

    #[test]
    fn a_signalled_clock_step_back_measures_the_new_timeline_afresh() {
        // The encoder's clock steps back 60 s at segment 120 and the playlist says so: the lag
        // goes from 25 s to 85 s and stays there. That is a new timeline, not the stream
        // falling behind, so the live edge is measured afresh as after a restart.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        after_break(&mut probe, 120.0, 120, 4, 85.0, 120, -60.0);
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Unknown,
            "measuring whether it is steady (latency) or growing (stall) afresh since segment \
             120, where the playlist signalled a timeline break and its timestamps stepped back \
             60 s",
        );
        // Once the new timeline spans the trend's minimum (48 s), its lag is a steady latency.
        after_break(&mut probe, 144.0, 124, 8, 85.0, 120, -60.0);
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Warn,
            "steady (85 to 85 s over the last 66 s)",
        );
        assert!(probe.changes.iter().all(|change| change.to != Status::Down));
    }

    #[test]
    fn a_signalled_clock_step_ahead_measures_the_new_timeline_afresh() {
        // A step ahead of 20 s takes the lag from 60 s to 40 s. The samples of the old
        // timeline say nothing about the new one, so the trend no longer spans both.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 60.0);
        assert_verdict(probe.verdict(CheckKind::LiveEdge), Level::Warn, "steady");
        after_break(&mut probe, 120.0, 120, 4, 40.0, 120, 20.0);
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Unknown,
            "afresh since segment 120, where the playlist signalled a timeline break and its \
             timestamps stepped ahead 20 s",
        );
        after_break(&mut probe, 144.0, 124, 8, 40.0, 120, 20.0);
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Warn,
            "steady (40 to 40 s",
        );
    }

    #[test]
    fn an_unsignalled_clock_step_back_is_still_falling_behind() {
        // The same step without a break in the playlist: nothing says the timeline changed,
        // so a lag that jumps and holds is judged as growth (ADR 0012).
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        for index in 0..4_u32 {
            probe.read(lagging(
                120.0 + 6.0 * f64::from(index),
                120 + u64::from(index),
                85.0,
            ));
        }
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Fail,
            "falling behind real time: 85 s now, up from 25 s",
        );
    }

    #[test]
    fn a_break_whose_timestamps_run_on_measures_through() {
        // Loops of the same media and splices signal a break while the clock runs on. A jump
        // up to the growth margin (0.25 target durations, 1.5 s here) cannot pass for growth,
        // and one that is not known on both sides is no evidence of a new timeline either.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        probe.read(breaking(120.0, 120, 25.0, 120, Some(0.0)));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Ok,
            "pipeline latency",
        );
        probe.read(breaking(126.0, 121, 25.0, 121, None));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Ok,
            "pipeline latency",
        );
        probe.read(breaking(132.0, 122, 26.5, 122, Some(-1.5)));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Ok,
            "pipeline latency",
        );
        probe.read(breaking(138.0, 123, 24.5, 123, Some(1.5)));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Ok,
            "pipeline latency",
        );
        // Just past the margin, the timeline is new.
        probe.read(breaking(144.0, 124, 26.1, 124, Some(-1.6)));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Unknown,
            "measuring whether it is steady",
        );
    }

    #[test]
    fn a_break_still_listed_does_not_start_the_measurement_again() {
        // A long playlist keeps the break listed for 30 reads. Only the read that first
        // listed the segment after it starts the measurement afresh; if every read that still
        // lists it did, the new timeline would never be judged.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        for index in 0..12_u32 {
            let offset = 120.0 + 6.0 * f64::from(index);
            let completed = at(offset + READ_TIME);
            let mut long = snapshot(120 + u64::from(index));
            long.segment_count = 30;
            let long = with_break(with_lag(long, completed, 85.0), 120, Some(-60.0));
            assert_eq!(long.timeline_breaks.len(), 1);
            probe.read(ok_read(KEY, at(offset), long));
        }
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Warn,
            "steady (85 to 85 s over the last 66 s)",
        );
    }

    #[test]
    fn a_break_is_named_only_while_it_explains_the_measuring() {
        // A restart after the break starts the measurement for its own reason.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        after_break(&mut probe, 120.0, 120, 2, 85.0, 120, -60.0);
        probe.read(lagging(132.0, 1, 85.0));
        let verdict = probe.verdict(CheckKind::LiveEdge);
        assert_verdict(verdict, Level::Unknown, "measuring whether it is steady");
        assert!(!verdict.summary.contains("timeline break"), "{verdict:?}");

        // Lags unmeasured for longer than the trend window (two minutes) after the break: the
        // measuring that follows is not the break's doing.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        after_break(&mut probe, 120.0, 120, 12, 85.0, 120, -60.0);
        for index in 0..30_u32 {
            let offset = 192.0 + 6.0 * f64::from(index);
            probe.read(ok_read(KEY, at(offset), snapshot(132 + u64::from(index))));
        }
        probe.read(lagging(372.0, 162, 85.0));
        let verdict = probe.verdict(CheckKind::LiveEdge);
        assert_verdict(verdict, Level::Unknown, "measuring whether it is steady");
        assert!(!verdict.summary.contains("timeline break"), "{verdict:?}");
    }

    #[test]
    fn a_starve_after_a_signalled_step_is_still_caught() {
        // A failover to a pipeline 60 s behind, which then starves: growth is measured from
        // the new timeline's floor, so the starve fails the check as it would have before.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        after_break(&mut probe, 120.0, 120, 12, 85.0, 120, -60.0);
        assert_verdict(probe.verdict(CheckKind::LiveEdge), Level::Warn, "steady");
        assert!(probe.changes.iter().all(|change| change.to != Status::Down));
        // The lag now grows 2 s with every 6 s segment. A sighting is the lag less the 6.1 s
        // since the previous read; above 85 s plus a segment and the margin (92.5 s) at two
        // new segments in a row, the stream is falling behind: at 99 s and 101 s.
        for step in 1..=8_u32 {
            let offset = 186.0 + 6.0 * f64::from(step);
            let lag = 85.0 + 2.0 * f64::from(step);
            probe.read(lagging(offset, 131 + u64::from(step), lag));
            if step < 8 {
                assert_ne!(
                    probe.verdict(CheckKind::LiveEdge).level,
                    Level::Fail,
                    "{lag}"
                );
            }
        }
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Fail,
            "falling behind real time: 101 s now, up from 85 s",
        );
    }

    /// A minute of refused reads, 6 s apart from 120 s.
    fn refused_reads(probe: &mut Probe) {
        for index in 0..10_u32 {
            let offset = 120.0 + 6.0 * f64::from(index);
            probe.read(failed_read(KEY, at(offset), FailureKind::HttpStatus(503)));
        }
    }

    /// Reads 6 s apart from 180 s, read `index` listing segment `130 + index` first for each
    /// index in `indexes`, the lag steady at `lag`, each read knowing the timeline breaks only
    /// from `known` segments before its newest. Asserts the endpoint is never down after any.
    fn reads_after_refusal(probe: &mut Probe, indexes: Range<u32>, lag: f64, known: u64) {
        for index in indexes {
            let offset = 180.0 + 6.0 * f64::from(index);
            let sequence = 130 + u64::from(index);
            let snapshot = with_lag(snapshot(sequence), at(offset + READ_TIME), lag);
            probe.read(ok_read(
                KEY,
                at(offset),
                known_from(snapshot, sequence - known),
            ));
            assert_ne!(probe.status(), Status::Down, "after {sequence}");
        }
    }

    #[test]
    fn segments_a_read_lists_first_without_their_breaks_measure_the_live_edge_afresh() {
        // While reads were refused the playlist moved on from 119 to 130, and the first read
        // after shows its timeline breaks only from 127 (a delta update skipped the segments
        // before, or they left the window). A clock step before any of 120 to 126 would not
        // show, so the lag of 85 s says nothing about falling behind: measured afresh, with
        // the reason, and never down.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        refused_reads(&mut probe);
        assert_eq!(probe.status(), Status::Down);
        reads_after_refusal(&mut probe, 0..4, 85.0, 3);
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Unknown,
            "measuring whether it is steady (latency) or growing (stall) afresh since segment \
             120: the next successful read after segments 120 to 126 reached the playlist could \
             not show whether the timestamps jump before them (it no longer listed what came \
             before, or a delta update skipped it), so a clock step there cannot be ruled out",
        );
        reads_after_refusal(&mut probe, 4..12, 85.0, 3);
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Warn,
            "steady (85 to 85 s over the last 66 s)",
        );

        // One segment unseen is enough, and it is named alone.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        probe.read(ok_read(
            KEY,
            at(120.0),
            known_from(with_lag(snapshot(121), at(120.0 + READ_TIME), 85.0), 121),
        ));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Unknown,
            "afresh since segment 120: the next successful read after segment 120 reached the \
             playlist could not show whether the timestamps jump before it (",
        );
    }

    #[test]
    fn a_read_that_shows_the_breaks_of_every_segment_it_lists_first_measures_through() {
        // The read lists 120 and 121 first and knows the breaks from 120 on, the first of
        // them: nothing is unseen, so a jump it does not signal is still growth.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        for (offset, sequence) in [(120.0, 121), (126.0, 122), (132.0, 123)] {
            let snapshot = with_lag(snapshot(sequence), at(offset + READ_TIME), 85.0);
            probe.read(ok_read(KEY, at(offset), known_from(snapshot, sequence - 1)));
        }
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Fail,
            "falling behind real time: 85 s now, up from 25 s",
        );
    }

    #[test]
    fn a_signalled_step_names_the_reset_over_unseen_segments() {
        // The read that first lists unseen segments also shows a signalled step among those it
        // sees: the step is what the operator should read.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        let snapshot = with_lag(snapshot(130), at(120.0 + READ_TIME), 85.0);
        let snapshot = with_break(known_from(snapshot, 127), 129, Some(-60.0));
        probe.read(ok_read(KEY, at(120.0), snapshot));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Unknown,
            "afresh since segment 129, where the playlist signalled a timeline break and its \
             timestamps stepped back 60 s",
        );
    }

    #[test]
    fn a_frozen_playlist_is_left_to_playlist_stalled() {
        // The newest segment stops changing for 21 s, 3.5 target durations: the lag climbs
        // with the clock, but no new segment shows it, so only the stall check speaks.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        for step in 1..=7_u32 {
            let offset = 114.0 + 3.0 * f64::from(step);
            probe.read(lagging(offset, 119, 25.0 + 3.0 * f64::from(step)));
        }
        assert_ne!(probe.verdict(CheckKind::LiveEdge).level, Level::Fail);
        assert_verdict(
            probe.verdict(CheckKind::PlaylistStalled),
            Level::Warn,
            "not advancing for 21 s",
        );
        assert_eq!(probe.status(), Status::Degraded);
    }
    #[test]
    fn a_stall_is_never_called_steady_latency() {
        // The newest segment stops at 119 for 51 s: the lag climbs with the clock, through
        // the 3 segments above which it counts as behind and the 6 above which it warns. No
        // new segment arrives, so the live edge cannot know whether segments flow or at what
        // rate: it must not say so, and it names the stall it sees instead.
        let mut probe = Probe::default();
        steady_lag(&mut probe, 0.0, 100, 25.0);
        for step in 1..=17_u32 {
            let offset = 114.0 + 3.0 * f64::from(step);
            probe.read(lagging(offset, 119, 25.0 + 3.0 * f64::from(step)));
            let verdict = probe.verdict(CheckKind::LiveEdge);
            for claim in ["not a stall", "segments flow", "right rate"] {
                assert!(!verdict.summary.contains(claim), "{offset}: {verdict:?}");
            }
            // Past the stall warning (2.5 target durations) nothing calls the lag steady.
            if offset - 114.0 > 15.0 {
                assert!(!verdict.summary.contains("steady"), "{offset}: {verdict:?}");
            }
        }
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Warn,
            "live edge 76 s behind real time and rising: the playlist has listed no new segment \
             for 51 s (judged by playlist_stalled)",
        );
        assert_eq!(probe.verdict(CheckKind::PlaylistStalled).level, Level::Fail);
    }
}

mod segments {
    use super::*;

    #[test]
    fn a_late_older_sample_is_ignored() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.samples(vec![sample_failed(
            KEY,
            2,
            at(7.0),
            FailureKind::HttpStatus(404),
        )]);
        // Delivered late, in a later report: it must not end the newer missing run.
        probe.samples(vec![sample(KEY, 1, at(1.0), 1.0)]);
        assert_verdict(
            probe.verdict(CheckKind::SegmentMissing),
            Level::Warn,
            "sampled segment 2 missing",
        );
    }

    #[test]
    fn a_missing_segment_interrupts_a_slow_streak() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.samples(vec![sample(KEY, 1, at(1.0), 5.0)]);
        probe.samples(vec![sample_failed(
            KEY,
            2,
            at(7.0),
            FailureKind::HttpStatus(404),
        )]);
        assert_verdict(
            probe.verdict(CheckKind::SegmentSlow),
            Level::Unknown,
            "latest sampled segment could not be timed",
        );
        probe.samples(vec![sample(KEY, 3, at(13.0), 5.0)]);
        assert_verdict(
            probe.verdict(CheckKind::SegmentSlow),
            Level::Ok,
            "speed ratio 0.83",
        );
    }

    #[test]
    fn a_timed_out_segment_interrupts_a_missing_streak() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.samples(vec![sample_failed(
            KEY,
            1,
            at(1.0),
            FailureKind::HttpStatus(404),
        )]);
        probe.samples(vec![sample_failed(KEY, 2, at(7.0), FailureKind::Timeout)]);
        probe.samples(vec![sample_failed(
            KEY,
            3,
            at(13.0),
            FailureKind::HttpStatus(404),
        )]);
        assert_verdict(
            probe.verdict(CheckKind::SegmentMissing),
            Level::Warn,
            "sampled segment 3 missing",
        );
    }

    #[test]
    fn a_declared_gap_near_the_live_edge_warns_until_it_ages_out() {
        let gaps = Some(SegmentGaps {
            newest_sequence: 9,
            count: 1,
        });
        let mut probe = Probe::default();
        let mut holed = snapshot(10);
        holed.gaps = gaps;
        probe.read(ok_read(KEY, at(0.0), holed));
        assert_verdict(
            probe.verdict(CheckKind::SegmentMissing),
            Level::Warn,
            "segment 9 declared as having no media, 1 segment before the newest",
        );
        // 21 segments on, the gap sits more than the two-minute window behind the newest.
        let mut aged = snapshot(30);
        aged.gaps = gaps;
        probe.read(ok_read(KEY, at(6.0), aged));
        assert_eq!(
            probe.verdict(CheckKind::SegmentMissing).level,
            Level::Unknown
        );
    }

    #[test]
    fn nothing_sampled_is_unknown() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        assert_verdict(
            probe.verdict(CheckKind::SegmentMissing),
            Level::Unknown,
            "no segment sampled",
        );
        assert_verdict(
            probe.verdict(CheckKind::SegmentSlow),
            Level::Unknown,
            "no segment sampled",
        );
    }

    #[test]
    fn a_missing_segment_warns_then_fails_and_a_download_clears_it() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.samples(vec![sample_failed(
            KEY,
            1,
            at(1.0),
            FailureKind::HttpStatus(404),
        )]);
        assert_verdict(
            probe.verdict(CheckKind::SegmentMissing),
            Level::Warn,
            "segment 1 missing: HTTP 404",
        );
        assert_verdict(
            probe.verdict(CheckKind::SegmentSlow),
            Level::Unknown,
            "could not be timed",
        );
        probe.samples(vec![sample_failed(
            KEY,
            2,
            at(7.0),
            FailureKind::HttpStatus(503),
        )]);
        assert_verdict(
            probe.verdict(CheckKind::SegmentMissing),
            Level::Fail,
            "2 sampled segments in a row missing",
        );
        assert_eq!(probe.status(), Status::Down);
        probe.samples(vec![sample(KEY, 3, at(13.0), 0.5)]);
        assert_verdict(
            probe.verdict(CheckKind::SegmentMissing),
            Level::Ok,
            "download",
        );
        assert_verdict(
            probe.verdict(CheckKind::SegmentSlow),
            Level::Ok,
            "speed ratio 0.08",
        );
    }

    #[test]
    fn slow_downloads_warn_then_fail_only_when_sustained() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.samples(vec![sample(KEY, 1, at(1.0), 5.0)]);
        assert_eq!(probe.verdict(CheckKind::SegmentSlow).level, Level::Ok);
        probe.samples(vec![sample(KEY, 2, at(7.0), 5.4)]);
        assert_verdict(
            probe.verdict(CheckKind::SegmentSlow),
            Level::Warn,
            "close to real time",
        );
        probe.samples(vec![sample(KEY, 3, at(13.0), 6.0)]);
        assert_eq!(probe.verdict(CheckKind::SegmentSlow).level, Level::Warn);
        probe.samples(vec![sample(KEY, 4, at(19.0), 7.0)]);
        assert_verdict(
            probe.verdict(CheckKind::SegmentSlow),
            Level::Fail,
            "slower than real time",
        );
        probe.samples(vec![sample(KEY, 5, at(25.0), 1.0)]);
        assert_eq!(probe.verdict(CheckKind::SegmentSlow).level, Level::Ok);
    }

    #[test]
    fn a_timed_out_download_counts_as_the_slowest() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.samples(vec![
            sample_failed(KEY, 1, at(1.0), FailureKind::Timeout),
            sample_failed(KEY, 2, at(7.0), FailureKind::Timeout),
        ]);
        assert_verdict(
            probe.verdict(CheckKind::SegmentSlow),
            Level::Fail,
            "timed out",
        );
        assert_eq!(probe.verdict(CheckKind::SegmentMissing).level, Level::Ok);
    }
}

mod cadence {
    use super::*;

    #[test]
    fn a_spread_of_a_second_or_more_warns() {
        let mut probe = Probe::default();
        let mut irregular = snapshot(1);
        irregular.cadence_spread = Some(secs(1.0));
        probe.read(ok_read(KEY, at(0.0), irregular));
        assert_verdict(
            probe.verdict(CheckKind::CadenceIrregular),
            Level::Warn,
            "vary by 1.00 s",
        );
        let mut steady_one = snapshot(2);
        steady_one.cadence_spread = Some(secs(0.02));
        probe.read(ok_read(KEY, at(6.0), steady_one));
        assert_verdict(
            probe.verdict(CheckKind::CadenceIrregular),
            Level::Ok,
            "within 0.02 s",
        );
        let mut short = snapshot(3);
        short.cadence_spread = None;
        probe.read(ok_read(KEY, at(12.0), short));
        assert_eq!(
            probe.verdict(CheckKind::CadenceIrregular).level,
            Level::Unknown
        );
    }
}

mod renditions {
    use super::*;

    #[test]
    fn each_missing_rendition_has_its_own_acceptance_timer() {
        let mut probe = Probe::default();
        probe.ladder(ladder(at(0.0), &["a.m3u8", "b.m3u8"]));
        probe.ladder(ladder(at(60.0), &["b.m3u8"]));
        // a returns as b disappears: b's five minutes start now, not when a went missing.
        probe.ladder(ladder(at(240.0), &["a.m3u8"]));
        probe.ladder(ladder(at(360.0), &["a.m3u8"]));
        assert_verdict(
            probe.verdict(CheckKind::RenditionMissing),
            Level::Warn,
            "b.m3u8 missing from the multivariant playlist for 120 s",
        );
        probe.ladder(ladder(at(540.0), &["a.m3u8"]));
        assert_verdict(
            probe.verdict(CheckKind::RenditionMissing),
            Level::Ok,
            "all 1 renditions present",
        );
    }

    #[test]
    fn every_probed_rendition_failing_is_not_down_while_listed_ones_are_unprobed() {
        // The Light profile reads only the top and bottom renditions.
        let mut probe = Probe::default();
        probe.ladder(ladder(at(0.0), &["hi.m3u8", "mid.m3u8", "lo.m3u8"]));
        probe.reads(vec![
            ok_read("hi.m3u8", at(0.5), snapshot(1)),
            ok_read("lo.m3u8", at(0.5), snapshot(1)),
        ]);
        for offset in [6.0, 12.0, 18.0, 24.0] {
            probe.reads(vec![
                failed_read("hi.m3u8", at(offset), FailureKind::HttpStatus(404)),
                failed_read("lo.m3u8", at(offset), FailureKind::HttpStatus(404)),
            ]);
        }
        assert_verdict(
            probe.verdict(CheckKind::ManifestUnreachable),
            Level::Warn,
            "every probed rendition failing (2 of 3 listed; 1 not probed)",
        );
        assert_eq!(probe.status(), Status::Degraded);
        // Once the agent widens to the whole ladder and the third fails too, it is down.
        for offset in [25.0, 31.0, 37.0, 43.0] {
            probe.reads(
                ["hi.m3u8", "mid.m3u8", "lo.m3u8"]
                    .into_iter()
                    .map(|key| failed_read(key, at(offset), FailureKind::HttpStatus(404)))
                    .collect(),
            );
        }
        assert_eq!(
            probe.verdict(CheckKind::ManifestUnreachable).level,
            Level::Fail
        );
        assert_eq!(probe.status(), Status::Down);
    }

    #[test]
    fn a_rendition_leaving_the_ladder_warns_until_the_change_is_accepted() {
        let mut probe = Probe::default();
        probe.ladder(ladder(at(0.0), &["a.m3u8", "b.m3u8"]));
        steady(&mut probe, "a.m3u8", 0.0, 2, 1);
        assert_verdict(
            probe.verdict(CheckKind::RenditionMissing),
            Level::Ok,
            "all 2 renditions present",
        );
        probe.ladder(ladder(at(30.0), &["a.m3u8"]));
        probe.ladder(ladder(at(60.0), &["a.m3u8"]));
        assert_verdict(
            probe.verdict(CheckKind::RenditionMissing),
            Level::Warn,
            "b.m3u8 missing from the multivariant playlist for 30 s",
        );
        probe.ladder(ladder(at(90.0), &["a.m3u8", "b.m3u8", "c.m3u8"]));
        assert_verdict(
            probe.verdict(CheckKind::RenditionMissing),
            Level::Ok,
            "all 3 renditions present",
        );
        probe.ladder(ladder(at(120.0), &["a.m3u8"]));
        probe.ladder(ladder(at(419.0), &["a.m3u8"]));
        assert_eq!(
            probe.verdict(CheckKind::RenditionMissing).level,
            Level::Warn
        );
        probe.ladder(ladder(at(420.0), &["a.m3u8"]));
        assert_verdict(
            probe.verdict(CheckKind::RenditionMissing),
            Level::Ok,
            "all 1 renditions present",
        );
    }

    #[test]
    fn one_rendition_failing_while_others_work_is_degraded_not_down() {
        let mut probe = Probe::default();
        for index in 0..5_u32 {
            let offset = 6.0 * f64::from(index);
            probe.reads(vec![
                ok_read("a.m3u8", at(offset), snapshot(1 + u64::from(index))),
                failed_read("b.m3u8", at(offset), FailureKind::HttpStatus(404)),
            ]);
        }
        assert_verdict(
            probe.verdict(CheckKind::RenditionMissing),
            Level::Warn,
            "failing while other renditions work",
        );
        assert_eq!(
            probe
                .verdict(CheckKind::RenditionMissing)
                .rendition
                .as_ref()
                .unwrap()
                .as_str(),
            "b.m3u8"
        );
        assert_verdict(
            probe.verdict(CheckKind::ManifestUnreachable),
            Level::Ok,
            "reachable",
        );
        assert_eq!(probe.status(), Status::Degraded);
    }

    #[test]
    fn every_rendition_failing_is_as_bad_as_the_best_of_them() {
        let mut probe = Probe::default();
        probe.reads(vec![
            ok_read("a.m3u8", at(0.0), snapshot(1)),
            ok_read("b.m3u8", at(0.0), snapshot(1)),
        ]);
        for offset in [6.0, 12.0, 18.0, 24.0] {
            probe.reads(vec![
                failed_read("a.m3u8", at(offset), FailureKind::HttpStatus(503)),
                failed_read("b.m3u8", at(offset + 3.0), FailureKind::HttpStatus(503)),
            ]);
        }
        // a failed for 18 s (fail), b for 18 s too: down.
        assert_verdict(
            probe.verdict(CheckKind::ManifestUnreachable),
            Level::Fail,
            "failing for 18 s",
        );
        probe.read(failed_read(
            "c.m3u8",
            at(30.0),
            FailureKind::HttpStatus(503),
        ));
        probe.read(failed_read(
            "c.m3u8",
            at(31.0),
            FailureKind::HttpStatus(503),
        ));
        // c has failed for 1 s only: the endpoint is only as unreachable as c.
        assert_verdict(
            probe.verdict(CheckKind::ManifestUnreachable),
            Level::Warn,
            "2 reads in a row failed",
        );
        assert_eq!(probe.verdict(CheckKind::RenditionMissing).level, Level::Ok);
    }

    #[test]
    fn a_failing_multivariant_playlist_is_unreachable_even_when_renditions_load() {
        let mut probe = Probe::default();
        probe.ladder(ladder(at(0.0), &[KEY]));
        steady(&mut probe, KEY, 0.0, 6, 1);
        for offset in [30.0, 40.0, 50.0] {
            probe.ladder(ladder_failed(at(offset), FailureKind::HttpStatus(500)));
        }
        assert_verdict(
            probe.verdict(CheckKind::ManifestUnreachable),
            Level::Fail,
            "multivariant playlist failing for 20 s",
        );
        probe.ladder(ladder(at(60.0), &[KEY]));
        assert_eq!(
            probe.verdict(CheckKind::ManifestUnreachable).level,
            Level::Ok
        );
    }
}

mod validity {
    use super::*;

    #[test]
    fn a_playlist_without_a_positive_target_duration_is_an_invalid_read() {
        let mut probe = Probe::default();
        for (offset, sequence) in [0.0, 6.0, 12.0, 18.0].into_iter().zip(1_u64..) {
            let mut unpaced = snapshot(sequence);
            unpaced.target_duration = SignedDuration::ZERO;
            probe.read(ok_read(KEY, at(offset), unpaced));
        }
        assert_verdict(
            probe.verdict(CheckKind::ManifestInvalid),
            Level::Fail,
            "target duration",
        );
        assert_eq!(probe.status(), Status::Down);
    }

    #[test]
    fn unusable_playlists_are_invalid_not_unreachable() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.read(failed_read(KEY, at(6.0), FailureKind::Invalid));
        probe.read(failed_read(KEY, at(22.0), FailureKind::Invalid));
        assert_verdict(
            probe.verdict(CheckKind::ManifestInvalid),
            Level::Fail,
            "invalid playlist",
        );
        assert_verdict(
            probe.verdict(CheckKind::ManifestUnreachable),
            Level::Ok,
            "reachable",
        );
        probe.ladder(ladder_failed(at(23.0), FailureKind::Invalid));
        probe.ladder(ladder_failed(at(24.0), FailureKind::Invalid));
        assert_eq!(probe.verdict(CheckKind::ManifestInvalid).level, Level::Fail);
    }

    #[test]
    fn specification_breaches_warn_with_their_line() {
        let mut probe = Probe::default();
        let mut breached = snapshot(1);
        breached.spec_warnings.push(SpecWarning {
            line: Some(14),
            message: "EXTINF 6.6 rounds above the target duration 6".to_owned(),
        });
        probe.read(ok_read(KEY, at(0.0), breached));
        assert_verdict(
            probe.verdict(CheckKind::ManifestInvalid),
            Level::Warn,
            "first at line 14: EXTINF 6.6",
        );
        assert_eq!(probe.status(), Status::Degraded);
        probe.read(ok_read(KEY, at(6.0), snapshot(2)));
        assert_verdict(
            probe.verdict(CheckKind::ManifestInvalid),
            Level::Ok,
            "valid",
        );
    }

    #[test]
    fn ladder_breaches_warn_until_a_clean_ladder_read() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        let mut breached = ladder(at(1.0), &[KEY]);
        if let LadderOutcome::Ok(ladder) = &mut breached.outcome {
            ladder.spec_warnings.push(SpecWarning {
                line: Some(3),
                message: "EXT-X-STREAM-INF has no BANDWIDTH".to_owned(),
            });
        }
        probe.ladder(breached);
        assert_verdict(
            probe.verdict(CheckKind::ManifestInvalid),
            Level::Warn,
            "multivariant playlist: 1 specification breach(es) players tolerate, first at line 3",
        );
        // A failing ladder is judged by its failures, not by the breaches of an older read.
        probe.ladder(ladder_failed(at(2.0), FailureKind::Network));
        assert_verdict(
            probe.verdict(CheckKind::ManifestInvalid),
            Level::Ok,
            "valid",
        );
        probe.ladder(ladder(at(3.0), &[KEY]));
        assert_verdict(
            probe.verdict(CheckKind::ManifestInvalid),
            Level::Ok,
            "valid",
        );
    }
}

mod state_machine {
    use super::*;

    #[test]
    fn after_a_gap_only_a_fresh_successful_read_brings_the_endpoint_back() {
        let mut probe = Probe::default();
        let mut breached = ladder(at(0.0), &[KEY]);
        if let LadderOutcome::Ok(ladder) = &mut breached.outcome {
            ladder.spec_warnings.push(SpecWarning {
                line: Some(2),
                message: "EXT-X-STREAM-INF has no BANDWIDTH".to_owned(),
            });
        }
        probe.ladder(breached);
        probe.read(ok_read(KEY, at(0.5), snapshot(1)));
        assert_eq!(probe.status(), Status::Degraded);
        let thresholds = probe.thresholds.clone();
        assert!(probe.state.expire(at(60.0), &thresholds).is_some());
        assert_eq!(probe.status(), Status::Unknown);
        // Evidence from before the gap proves nothing about now.
        probe.read(failed_read(KEY, at(61.0), FailureKind::Network));
        assert_eq!(probe.status(), Status::Unknown);
        probe.read(ok_read(KEY, at(62.0), snapshot(2)));
        assert_eq!(probe.status(), Status::Up);
    }

    #[test]
    fn an_empty_report_changes_nothing() {
        let mut probe = Probe::default();
        assert!(probe.report(&Observations::default()).is_empty());
        assert_eq!(probe.state.last_observation_at(), None);
    }

    #[test]
    fn a_stall_that_starts_and_clears_inside_one_report_is_still_reported() {
        let sequences = [1, 2, 2, 2, 2, 2, 2, 3];
        let reads: Vec<_> = sequences
            .iter()
            .zip(0_u32..)
            .map(|(sequence, index)| ok_read(KEY, at(6.0 * f64::from(index)), snapshot(*sequence)))
            .collect();

        let mut batched = Probe::default();
        let changes = batched.reads(reads.clone());
        let mut one_by_one = Probe::default();
        for read in reads {
            one_by_one.read(read);
        }
        assert_eq!(changes, one_by_one.changes);

        let down = changes
            .iter()
            .find(|change| change.to == Status::Down)
            .unwrap();
        // The last advance was read at 6.1 s; 4 target durations (24 s) pass at 30.1 s, and the
        // first read past them completes at 36.1 s.
        assert_eq!(down.at, at(36.1));
        assert!(down.reason.contains("no new segment"), "{}", down.reason);
        let last = changes.last().unwrap();
        assert_eq!((last.from, last.at), (Status::Down, at(42.1)));
        assert_ne!(last.to, Status::Down);
    }

    #[test]
    fn transitions_carry_the_time_and_reason_of_the_observation_that_caused_them() {
        let mut probe = Probe::default();
        let up = probe
            .read(ok_read(KEY, at(0.0), snapshot(1)))
            .pop()
            .unwrap();
        assert_eq!((up.from, up.to), (Status::Unknown, Status::Up));
        assert_eq!(up.at, at(0.1));
        assert_eq!(up.reason, "all checks pass");
        assert_eq!(probe.state.status_since(), Some(at(0.1)));
        assert!(probe.read(ok_read(KEY, at(6.0), snapshot(2))).is_empty());
    }

    #[test]
    fn a_check_keeps_its_since_while_its_level_holds() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.read(ok_read(KEY, at(6.0), snapshot(2)));
        let since = probe.state.result(CheckKind::StreamEnded).unwrap().since;
        probe.read(ok_read(KEY, at(12.0), snapshot(3)));
        assert_eq!(
            probe.state.result(CheckKind::StreamEnded).unwrap().since,
            since
        );
        let kinds: Vec<_> = probe.state.results().map(|result| result.kind).collect();
        assert_eq!(kinds, CheckKind::ALL);
    }

    #[test]
    fn a_failed_first_read_leaves_the_endpoint_unknown() {
        let mut probe = Probe::default();
        assert!(
            probe
                .read(failed_read(KEY, at(0.0), FailureKind::Network))
                .is_empty()
        );
        assert_eq!(probe.status(), Status::Unknown);
        assert_verdict(
            probe.verdict(CheckKind::ManifestUnreachable),
            Level::Unknown,
            "no successful read",
        );
        assert_verdict(
            probe.verdict(CheckKind::RenditionMissing),
            Level::Ok,
            "all 1 renditions present",
        );
    }

    #[test]
    fn a_late_older_read_is_ignored() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(6.0), snapshot(5)));
        probe.read(ok_read(KEY, at(0.0), snapshot(4)));
        assert!(
            probe
                .state
                .history()
                .rendition(&support::key(KEY))
                .unwrap()
                .restart()
                .is_none()
        );
        assert_eq!(
            probe.verdict(CheckKind::ProductionRate).level,
            Level::Unknown
        );
        probe.ladder(ladder(at(10.0), &[KEY]));
        probe.ladder(ladder(at(5.0), &[KEY, "gone.m3u8"]));
        assert_eq!(probe.state.history().ladder().baseline().unwrap().len(), 1);
    }

    #[test]
    fn a_rendition_no_longer_read_is_forgotten() {
        let mut probe = Probe::default();
        probe.reads(vec![
            ok_read("a.m3u8", at(0.0), snapshot(1)),
            ok_read("b.m3u8", at(0.0), snapshot(1)),
        ]);
        steady(&mut probe, "a.m3u8", 6.0, 21, 2);
        let history = probe.state.history();
        assert!(history.rendition(&support::key("b.m3u8")).is_none());
        assert!(history.rendition(&support::key("a.m3u8")).is_some());
    }

    #[test]
    fn silence_makes_the_endpoint_unknown_at_the_end_of_the_window() {
        let mut probe = Probe::default();
        steady(&mut probe, KEY, 0.0, 3, 1);
        let thresholds = Thresholds::default();
        // Longest target duration 6 s: the window is max(15 s, 3 x 6 s) = 18 s after 12.1 s.
        assert_eq!(
            probe.state.staleness_window(&thresholds),
            SignedDuration::from_secs(18)
        );
        assert_eq!(probe.state.expire(at(30.1), &thresholds), None);
        let change = probe.state.expire(at(31.0), &thresholds).unwrap();
        assert_eq!((change.from, change.to), (Status::Up, Status::Unknown));
        assert_eq!(change.at, at(30.1));
        assert!(
            change.reason.contains("stopped reporting"),
            "{}",
            change.reason
        );
        assert!(probe.state.results().next().is_none());
        assert_eq!(probe.state.expire(at(90.0), &thresholds), None);

        // Nothing measured before the gap is judged across it.
        probe.read(ok_read(KEY, at(100.0), snapshot(3)));
        assert_verdict(
            probe.verdict(CheckKind::PlaylistStalled),
            Level::Unknown,
            "one read so far",
        );
        assert_eq!(probe.status(), Status::Up);
    }

    #[test]
    fn an_endpoint_never_heard_from_does_not_expire() {
        let mut state = EndpointState::default();
        assert_eq!(state.expire(at(1000.0), &Thresholds::default()), None);
        assert_eq!(
            state.staleness_window(&Thresholds::default()),
            SignedDuration::from_secs(15)
        );
    }

    #[test]
    fn a_smaller_check_set_judges_only_its_kinds() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.checks =
            CheckSet::new(vec![Box::new(StreamEnded), Box::new(PlaylistStalled)]).unwrap();
        probe.read(ok_read(KEY, at(6.0), snapshot(2)));
        let kinds: Vec<_> = probe.state.results().map(|result| result.kind).collect();
        assert_eq!(kinds, [CheckKind::StreamEnded, CheckKind::PlaylistStalled]);
    }
}
