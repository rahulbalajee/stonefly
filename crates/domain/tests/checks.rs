//! Each check at its boundaries, and the state machine's bookkeeping.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unreachable_pub,
    reason = "tests and the builders they share"
)]

mod support;

use std::ops::Range;

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::probe::{
    CheckKind, CheckResult, CheckSet, EndpointState, FailureKind, LadderOutcome, LadderRead, Level,
    Observations, PlaylistStalled, RenditionSnapshot, SegmentGaps, Severity, SpecWarning, Status,
    StreamEnded, Thresholds,
};
use support::{
    KEY, Probe, READ_TIME, assert_verdict, failed_read, known_from, ladder, ladder_failed, ok_read,
    plus, sample, sample_failed, secs, snapshot, ts, with_break, with_lag,
};

fn t0() -> Timestamp {
    ts("2026-11-23T10:00:00Z")
}

fn at(offset: f64) -> Timestamp {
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
    use stonefly_domain::probe::ReadOutcome;

    use crate::support::sim::{Origin, Pacing, Slow, agent_reads, agent_reads_paced};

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
    fn a_cache_older_than_the_first_read_is_not_slow_production() {
        // Pinned from the fake origin: 3.84 s segments under a 4 s target, a cache refilled
        // every 6 s, the first read 0.3 s after a refill that brought a new segment. Reads 4,
        // 6 and 10 s later saw one new segment, the copy refilled at 6 s; counted from the
        // first read to the latest, that was 1 segment in 10 s where 2.6 were due, and the
        // check warned on a healthy stream. (The refills fall 0.01 s after a segment
        // completes, as they do on the origin, whose clock has no rounding.)
        let origin = Origin {
            epoch: t0(),
            segment: 3.84,
            latency: 0.0,
            cache_ttl: 6.0,
            cache_phase: 0.01,
            stalls: Vec::new(),
            slow: Vec::new(),
            steps: Vec::new(),
            window: 6,
            declared_target: None,
            publish_every: None,
        };
        let first = 3.84 * 25.0 + 0.3;
        let mut probe = Probe::default();
        for read in agent_reads(&origin, KEY, first, first + 120.0, 0.02) {
            let started = read.started_at;
            probe.read(read);
            let rate = probe.verdict(CheckKind::ProductionRate);
            assert_ne!(rate.level, Level::Warn, "at {started}: {rate:?}");
        }
        assert_verdict(
            probe.verdict(CheckKind::ProductionRate),
            Level::Ok,
            "new segments in",
        );
    }

    #[test]
    fn a_segment_counted_from_the_reads_that_first_listed_it_is_not_slow_production() {
        // 4 s segments behind a cache refilling every 7.96 s, read every 6 s from 0.01 s
        // after a refill that brought a new segment. The next refill, 0.04 s before a segment
        // completes, brings one segment; the read 12 s after the first lists it first. One
        // segment in the 12 s between those reads is below 0.4x of the 3 due, but it reached
        // the copy after the second read, 6 s after the first ended: too short a time to judge
        // (8 s). The next refill brings two more, and the count is right.
        let origin = Origin {
            epoch: t0(),
            segment: 4.0,
            latency: 0.0,
            cache_ttl: 7.96,
            cache_phase: 0.01,
            stalls: Vec::new(),
            slow: Vec::new(),
            steps: Vec::new(),
            window: 6,
            declared_target: None,
            publish_every: None,
        };
        let first = 0.01 + 7.96 * 100.0 + 0.01;
        let mut probe = Probe::default();
        let reads = agent_reads_paced(&origin, KEY, first, first + 120.0, 0.02, Pacing::Every(6.0));
        let listed: Vec<u64> = reads
            .iter()
            .take(4)
            .filter_map(|read| match &read.outcome {
                ReadOutcome::Ok(snapshot) => Some(snapshot.newest_sequence),
                ReadOutcome::Failed(_) => None,
            })
            .collect();
        assert_eq!(listed[1], listed[0], "{listed:?}");
        assert_eq!(listed[2], listed[0] + 1, "{listed:?}");
        assert_eq!(listed[3], listed[0] + 3, "{listed:?}");
        for read in reads {
            let started = read.started_at;
            probe.read(read);
            let rate = probe.verdict(CheckKind::ProductionRate);
            assert_ne!(rate.level, Level::Warn, "at {started}: {rate:?}");
        }
    }

    #[test]
    fn an_encoder_slow_from_the_first_read_still_warns() {
        // The same stream produced at 0.3 x real time from the start: a segment every 12.8 s.
        // The first read's copy may be any age, so the count runs from it only as the latest
        // possible arrival of its segment; the slow production still shows within a minute.
        let origin = Origin {
            epoch: t0(),
            segment: 3.84,
            latency: 0.0,
            cache_ttl: 6.0,
            cache_phase: 0.0,
            stalls: Vec::new(),
            slow: vec![Slow {
                from: 0.0,
                until: f64::INFINITY,
                rate: 0.3,
            }],
            steps: Vec::new(),
            window: 6,
            declared_target: None,
            publish_every: None,
        };
        let first = 100.3;
        let mut probe = Probe::default();
        let mut warned = None;
        for read in agent_reads(&origin, KEY, first, first + 120.0, 0.02) {
            let started = read.started_at;
            probe.read(read);
            let rate = probe.verdict(CheckKind::ProductionRate);
            if rate.level == Level::Warn && warned.is_none() {
                assert!(rate.summary.contains("slower than real time"), "{rate:?}");
                warned = Some(started.duration_since(at(first)).as_secs_f64());
            }
        }
        let warned = warned.unwrap();
        assert!(warned <= 60.0, "warned {warned} s after the first read");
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

    /// A rendition declaring `target` seconds over segments of which the longest listed is
    /// `longest` (`None` from an agent that does not report it): read first at 0, listing
    /// segment 1, and then at each of `offsets` still listing it. The stall check's level after
    /// each read.
    fn stall_levels(target: f64, longest: Option<f64>, offsets: &[f64]) -> Vec<(f64, Level)> {
        let read = |offset: f64| {
            let mut listed = snapshot(1);
            listed.target_duration = secs(target);
            listed.longest_segment_duration = longest.map(secs);
            ok_read(KEY, at(offset), listed)
        };
        let mut probe = Probe::default();
        probe.read(read(0.0));
        offsets
            .iter()
            .map(|&offset| {
                probe.read(read(offset));
                (offset, probe.verdict(CheckKind::PlaylistStalled).level)
            })
            .collect()
    }

    #[test]
    fn an_inflated_target_is_timed_by_its_longest_segment() {
        // TD 12 on 6 s segments (the shape seen live): the stall unit is 6 s. It warns past
        // 18 s, the 1.5 target durations a compliant server may take between playlist versions
        // (RFC 8216 6.2.1), above 2.5 units (15 s), and fails past 4 units, 24 s (48 s before).
        assert_eq!(
            stall_levels(12.0, Some(6.0), &[15.5, 18.0, 18.5, 24.0, 24.5]),
            [
                (15.5, Level::Ok),
                (18.0, Level::Ok),
                (18.5, Level::Warn),
                (24.0, Level::Warn),
                (24.5, Level::Fail),
            ]
        );
    }

    #[test]
    fn segments_under_half_the_target_count_half_the_target() {
        // TD 6 on 2 s segments: a packager may publish three at once every target duration,
        // which reads cannot tell from one at a time, so the unit is held at half the target,
        // 3 s: warns past 9 s (1.5 target durations), fails past 12 s.
        assert_eq!(
            stall_levels(6.0, Some(2.0), &[8.5, 9.0, 9.5, 12.0, 12.5]),
            [
                (8.5, Level::Ok),
                (9.0, Level::Ok),
                (9.5, Level::Warn),
                (12.0, Level::Warn),
                (12.5, Level::Fail),
            ]
        );
    }

    #[test]
    fn without_the_longest_segment_the_target_is_the_unit() {
        // An agent older than the longest segment: TD 12 times as before, 30 s and 48 s.
        assert_eq!(
            stall_levels(12.0, None, &[30.0, 30.5, 48.0, 48.5]),
            [
                (30.0, Level::Ok),
                (30.5, Level::Warn),
                (48.0, Level::Warn),
                (48.5, Level::Fail),
            ]
        );
    }

    #[test]
    fn a_segment_longer_than_the_target_never_stretches_the_unit() {
        // A 6.173 s segment at an ad cue under TD 6: the unit stays the target, 6 s.
        assert_eq!(
            stall_levels(6.0, Some(6.173), &[15.0, 15.5, 24.0, 24.5]),
            [
                (15.0, Level::Ok),
                (15.5, Level::Warn),
                (24.0, Level::Warn),
                (24.5, Level::Fail),
            ]
        );
    }

    #[test]
    fn the_verdict_names_the_unit_it_counts_in() {
        let mut probe = Probe::default();
        let read = |offset: f64, target: f64, longest: f64| {
            let mut listed = snapshot(7);
            listed.target_duration = secs(target);
            listed.longest_segment_duration = Some(secs(longest));
            ok_read(KEY, at(offset), listed)
        };
        probe.read(read(0.0, 12.0, 6.0));
        probe.read(read(26.0, 12.0, 6.0));
        assert_verdict(
            probe.verdict(CheckKind::PlaylistStalled),
            Level::Fail,
            "no new segment for 26 s (4.3 x 6 s, the longest segment listed under the 12 s \
             target duration), stuck at segment 7",
        );
        let mut probe = Probe::default();
        probe.read(read(0.0, 6.0, 2.0));
        probe.read(read(10.0, 6.0, 2.0));
        assert_verdict(
            probe.verdict(CheckKind::PlaylistStalled),
            Level::Warn,
            "playlist not advancing for 10 s (3.3 x 3 s, half the 6 s target duration, as \
             segments of up to 2.0 s may be published together) at segment 7",
        );
        let mut probe = Probe::default();
        probe.read(read(0.0, 6.0, 6.0));
        probe.read(read(26.0, 6.0, 6.0));
        assert_verdict(
            probe.verdict(CheckKind::PlaylistStalled),
            Level::Fail,
            "no new segment for 26 s (4.3 x the 6 s target duration), stuck at segment 7",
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

    /// The offset is the agent's word: the extremes of its type are untrusted like any other
    /// large offset, never a panic (`SignedDuration::abs` overflows at the minimum).
    #[test]
    fn an_absurd_clock_offset_is_untrusted_not_a_panic() {
        for offset in [SignedDuration::MIN, SignedDuration::MAX] {
            let mut probe = Probe {
                clock_offset: Some(offset),
                ..Probe::default()
            };
            probe.read(ok_read(KEY, at(0.0), with_lag(snapshot(1), at(0.1), 5.0)));
            assert_eq!(
                probe.verdict(CheckKind::LiveEdge).level,
                Level::Unknown,
                "{offset:?}"
            );
        }
    }

    #[test]
    fn timestamps_ahead_of_the_clock_are_not_the_live_edges_to_judge() {
        // Ahead of the clock the live edge is not behind: timestamps_ahead says how far.
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), with_lag(snapshot(1), at(0.1), -9.0)));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Ok,
            "9 s ahead of the clock (judged by timestamps_ahead)",
        );
        assert_eq!(probe.verdict(CheckKind::TimestampsAhead).level, Level::Warn);
        assert_eq!(probe.status(), Status::Up);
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
        assert_verdict(probe.verdict(CheckKind::LiveEdge), Level::Ok, "steady");
        assert_verdict(probe.verdict(CheckKind::LatencyHigh), Level::Warn, "steady");
        probe.read(lagging(132.0, 122, 43.7));
        assert_eq!(probe.verdict(CheckKind::LiveEdge).level, Level::Ok);
        probe.read(lagging(138.0, 123, 43.7));
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Fail,
            "falling behind real time: 44 s now, up from 30 s 138 s ago",
        );
        // Not a steady latency once it grows: the live edge judges it.
        assert_verdict(
            probe.verdict(CheckKind::LatencyHigh),
            Level::Unknown,
            "growing (judged by live_edge)",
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
        assert_verdict(probe.verdict(CheckKind::LiveEdge), Level::Ok, "steady");
        assert_verdict(
            probe.verdict(CheckKind::LatencyHigh),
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
        assert_verdict(probe.verdict(CheckKind::LatencyHigh), Level::Warn, "steady");
        after_break(&mut probe, 120.0, 120, 4, 40.0, 120, 20.0);
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Unknown,
            "afresh since segment 120, where the playlist signalled a timeline break and its \
             timestamps stepped ahead 20 s",
        );
        after_break(&mut probe, 144.0, 124, 8, 40.0, 120, 20.0);
        assert_verdict(
            probe.verdict(CheckKind::LatencyHigh),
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
            probe.verdict(CheckKind::LatencyHigh),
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
        assert_verdict(probe.verdict(CheckKind::LiveEdge), Level::Ok, "steady");
        assert_verdict(probe.verdict(CheckKind::LatencyHigh), Level::Warn, "steady");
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
            probe.verdict(CheckKind::LatencyHigh),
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
            let latency = probe.verdict(CheckKind::LatencyHigh);
            if offset - 114.0 > 15.0 {
                assert!(!verdict.summary.contains("steady"), "{offset}: {verdict:?}");
                assert!(!latency.summary.contains("steady"), "{offset}: {latency:?}");
                assert_eq!(latency.level, Level::Unknown, "{offset}: {latency:?}");
            }
        }
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Ok,
            "live edge 76 s behind real time while the playlist has listed no new segment for \
             51 s (judged by playlist_stalled)",
        );
        assert_verdict(
            probe.verdict(CheckKind::LatencyHigh),
            Level::Unknown,
            "live edge 76 s behind real time and rising: the playlist has listed no new segment \
             for 51 s (judged by playlist_stalled)",
        );
        assert_eq!(probe.verdict(CheckKind::PlaylistStalled).level, Level::Fail);
    }

    #[test]
    fn an_inflated_target_stands_still_on_the_stall_unit() {
        // TD 12 on 6 s segments: the playlist stands still past the stall warning after 18 s
        // without a new segment, when playlist_stalled warns, not after 30 s, so the two
        // checks agree on when a stall has begun.
        use stonefly_domain::probe::{ReadOutcome, RenditionRead};
        let inflated = |mut read: RenditionRead| {
            if let ReadOutcome::Ok(listed) = &mut read.outcome {
                listed.target_duration = secs(12.0);
            }
            read
        };
        let mut probe = Probe::default();
        for index in 0..20_u32 {
            let offset = 6.0 * f64::from(index);
            probe.read(inflated(lagging(offset, 100 + u64::from(index), 25.0)));
        }
        for step in 1..=7_u32 {
            let offset = 114.0 + 3.0 * f64::from(step);
            probe.read(inflated(lagging(offset, 119, 25.0 + 3.0 * f64::from(step))));
            let edge = probe.verdict(CheckKind::LiveEdge);
            let stalled = probe.verdict(CheckKind::PlaylistStalled);
            let still = 3.0 * f64::from(step);
            let named = edge.summary.contains("(judged by playlist_stalled)");
            assert_eq!(named, still > 18.0, "{still} s: {edge:?}");
            assert_eq!(
                stalled.level == Level::Warn,
                still > 18.0,
                "{still} s: {stalled:?}"
            );
        }
        assert_verdict(
            probe.verdict(CheckKind::LatencyHigh),
            Level::Unknown,
            "the playlist has listed no new segment for 21 s (judged by playlist_stalled)",
        );
    }
}

/// Timestamps that run ahead of the clock: split from the live edge, an advisory by default.
mod timestamps_ahead {
    use super::*;

    #[test]
    fn warns_only_beyond_one_segment_ahead() {
        // 6 s segments: exactly one segment ahead is still within it.
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), with_lag(snapshot(1), at(0.1), -6.0)));
        assert_verdict(
            probe.verdict(CheckKind::TimestampsAhead),
            Level::Ok,
            "6 s ahead of the clock, within one segment",
        );
        probe.read(ok_read(KEY, at(6.0), with_lag(snapshot(2), at(6.1), -6.1)));
        assert_verdict(
            probe.verdict(CheckKind::TimestampsAhead),
            Level::Warn,
            "playlist timestamps run 6 s ahead of the clock",
        );
        probe.read(ok_read(KEY, at(12.0), with_lag(snapshot(3), at(12.1), 4.0)));
        assert_verdict(
            probe.verdict(CheckKind::TimestampsAhead),
            Level::Ok,
            "not ahead of the clock",
        );
    }

    #[test]
    fn an_advisory_by_default_that_leaves_the_stream_up() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), with_lag(snapshot(1), at(0.1), -9.0)));
        let result = probe.state.result(CheckKind::TimestampsAhead).unwrap();
        assert_eq!(result.severity, Severity::Advisory);
        assert_eq!(probe.status(), Status::Up);
        assert_eq!(probe.state.reason(), "all checks pass");
        let advisories: Vec<_> = probe.state.advisories().map(|r| r.kind).collect();
        assert_eq!(advisories, [CheckKind::TimestampsAhead]);
    }

    #[test]
    fn without_a_measured_lag_it_cannot_judge() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        assert_verdict(
            probe.verdict(CheckKind::TimestampsAhead),
            Level::Unknown,
            "no EXT-X-PROGRAM-DATE-TIME",
        );
        let mut probe = Probe {
            clock_offset: Some(secs(-1.5)),
            ..Probe::default()
        };
        probe.read(ok_read(KEY, at(0.0), with_lag(snapshot(1), at(0.1), -9.0)));
        assert_verdict(
            probe.verdict(CheckKind::TimestampsAhead),
            Level::Unknown,
            "-1.5 s off the server",
        );
        let mut ended = with_lag(snapshot(2), at(6.1), -9.0);
        ended.ended = true;
        probe.read(ok_read(KEY, at(6.0), ended));
        assert_verdict(
            probe.verdict(CheckKind::TimestampsAhead),
            Level::Unknown,
            "stream ended",
        );
    }
}

/// A steady lag above six segment durations: split from the live edge, an advisory by default.
mod latency_high {
    use super::*;

    /// Twenty reads 6 s apart from 0 s, each listing a new segment, the lag steady at `lag`.
    fn steady_at(lag: f64) -> Probe {
        let mut probe = Probe::default();
        for index in 0..20_u32 {
            let offset = 6.0 * f64::from(index);
            let completed = at(offset + READ_TIME);
            probe.read(ok_read(
                KEY,
                at(offset),
                with_lag(snapshot(100 + u64::from(index)), completed, lag),
            ));
        }
        probe
    }

    #[test]
    fn warns_only_above_six_segments_held_steady() {
        // 6 s segments: 36 s is exactly six, 36.1 s just above.
        let probe = steady_at(36.0);
        assert_verdict(
            probe.verdict(CheckKind::LatencyHigh),
            Level::Ok,
            "36 s behind real time, within 6 segments",
        );
        let probe = steady_at(36.1);
        assert_verdict(
            probe.verdict(CheckKind::LatencyHigh),
            Level::Warn,
            "live edge 36 s behind real time and steady (36 to 36 s over the last 114 s): \
             unusually high latency",
        );
        assert_verdict(probe.verdict(CheckKind::LiveEdge), Level::Ok, "steady");
        assert_eq!(probe.status(), Status::Up);
        let result = probe.state.result(CheckKind::LatencyHigh).unwrap();
        assert_eq!(result.severity, Severity::Advisory);
        assert!(result.is_advisory());
    }

    #[test]
    fn a_high_lag_is_measured_before_it_is_called_steady() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), with_lag(snapshot(1), at(0.1), 40.0)));
        assert_verdict(
            probe.verdict(CheckKind::LatencyHigh),
            Level::Unknown,
            "measuring whether it is steady",
        );
    }

    #[test]
    fn without_a_measured_lag_it_cannot_judge() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        assert_verdict(
            probe.verdict(CheckKind::LatencyHigh),
            Level::Unknown,
            "no EXT-X-PROGRAM-DATE-TIME",
        );
    }
}

/// Copies of one playlist from CDN edges out of step with each other (DNS round robin hands
/// out edges whose caches refill at different times), against restarts and failovers, which
/// also list an older newest segment than the read before.
mod copies {
    use stonefly_domain::probe::{RenditionRead, RenditionSnapshot, Restart};

    use super::*;

    /// Segment `sequence` as the newest of a playlist on one timeline of 6 s segments, segment
    /// 100 starting 31 s before `at(0)`: a read at `at(6k)` listing segment `100 + k` sees the
    /// live edge 25 s behind.
    fn on_timeline(sequence: u64) -> RenditionSnapshot {
        let mut listed = snapshot(sequence);
        let index = f64::from(u32::try_from(sequence).unwrap()) - 100.0;
        listed.newest_segment_start = Some(at(6.0 * index - 31.0));
        listed
    }

    fn read(offset: f64, listed: RenditionSnapshot) -> RenditionRead {
        ok_read(KEY, at(offset), listed)
    }

    /// Twenty reads 6 s apart from `at(0)`, listing segments 100 to 119 as they arrive.
    fn warm_up(probe: &mut Probe) {
        for index in 0..20_u32 {
            let offset = 6.0 * f64::from(index);
            probe.read(read(offset, on_timeline(100 + u64::from(index))));
        }
    }

    fn restart(probe: &Probe) -> Option<Restart> {
        probe
            .state
            .history()
            .rendition(&support::key(KEY))
            .unwrap()
            .restart()
            .copied()
    }

    #[test]
    fn a_copy_from_an_edge_one_segment_behind_is_not_a_restart() {
        // Reads alternate between an edge that keeps up and one whose cache holds the
        // playlist a segment longer: every other read lists the segment before the newest
        // already seen, with the timestamps it had then.
        let mut probe = Probe::default();
        warm_up(&mut probe);
        for index in 0..20_u32 {
            let offset = 120.0 + 6.0 * f64::from(index);
            let newest = 120 + u64::from(index);
            probe.read(read(offset, on_timeline(newest)));
            probe.read(read(offset + 3.0, on_timeline(newest - 1)));
            assert_eq!(restart(&probe), None, "at {offset}");
        }
        assert_verdict(
            probe.verdict(CheckKind::ProductionRate),
            Level::Ok,
            "new segments in",
        );
        assert_verdict(
            probe.verdict(CheckKind::PlaylistStalled),
            Level::Ok,
            "advancing, newest segment 139",
        );
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Ok,
            "pipeline latency",
        );
        assert!(probe.changes.iter().all(|change| change.to == Status::Up));
    }

    #[test]
    fn a_starving_encoder_behind_copies_that_step_back_is_still_caught() {
        // From 120 s the encoder delivers a 6 s segment every 7.5 s (0.8 x real time): the
        // edge that keeps up lists one more at each of its reads, the lag 1.5 s higher each
        // time, and the other edge lists the segment before in between. Read as restarts, the
        // copies would clear the lags at every other read and the live edge would never judge.
        let mut probe = Probe::default();
        warm_up(&mut probe);
        for index in 0..18_u32 {
            let offset = 120.0 + 7.5 * f64::from(index);
            let newest = 120 + u64::from(index);
            probe.read(read(offset, on_timeline(newest)));
            probe.read(read(offset + 3.75, on_timeline(newest - 1)));
        }
        assert_eq!(restart(&probe), None);
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Fail,
            "falling behind real time",
        );
        let down = probe
            .changes
            .iter()
            .find(|change| change.to == Status::Down)
            .unwrap();
        // Copies out of step: any edge may serve any read, so a new segment reached the copy
        // serving it no earlier than that copy may be old, 2.5 target durations (15 s) before
        // the read: 15.1 s before its end. The lag less that must top the 25.1 s floor by a
        // segment and the margin (7.5 s) at two new segments in a row: at the reads 120 and
        // 127.5 s into the starve, when the lag is 49.1 and 50.6 s.
        assert_eq!(down.at, at(120.0 + 7.5 * 17.0 + READ_TIME));
        assert!(down.reason.contains("live_edge"), "{}", down.reason);
    }

    #[test]
    fn a_new_segment_is_bounded_by_the_age_of_whichever_copy_served_it() {
        // Three edges take turns once a stale copy has shown the copies out of step. Edge A
        // lists 120 at 120 s; B and C, refreshed since, list 120 too at 122 and 124 s; A lists
        // 121 at 126 s. A was last read at 120 s and may have refreshed right after, so 121 can
        // have reached it any time from then: the read two back, at 122 s, was another edge's.
        // DNS may hand out any edge for any read, so the bound reaches back as far as a copy may
        // be old, the stall tolerance (2.5 target durations, 15 s), whichever edge served it.
        let mut probe = Probe::default();
        warm_up(&mut probe);
        probe.read(read(117.0, on_timeline(118)));
        for (offset, newest) in [(120.0, 120), (122.0, 120), (124.0, 120), (126.0, 121)] {
            probe.read(read(offset, on_timeline(newest)));
        }
        let history = probe.state.history().rendition(&support::key(KEY)).unwrap();
        assert!(history.stale_copy().is_some());
        let latest = history.progress().back().unwrap();
        assert_eq!(latest.sequence, 121);
        assert!(
            latest.arrived_after.is_some_and(|after| after <= at(120.0)),
            "{latest:?}"
        );
        assert_eq!(latest.arrived_after, Some(at(126.0 - 15.0)));
        assert_eq!(
            history
                .lag_samples()
                .back()
                .and_then(|sample| sample.first_seen_within),
            Some(SignedDuration::from_secs_f64(15.0 + READ_TIME))
        );
    }

    #[test]
    fn a_copy_age_past_any_time_bounds_no_arrival() {
        // A target duration so long that the oldest a copy may be reaches back past any time
        // there is. Once copies are out of step, a new segment's arrival is then bounded by
        // nothing, as at a first read, and is never taken to be the read itself.
        let long = |sequence| {
            let mut listed = snapshot(sequence);
            listed.target_duration = SignedDuration::from_secs(i64::MAX / 2);
            listed
        };
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), long(100)));
        probe.read(ok_read(KEY, at(6.0), long(101)));
        probe.read(ok_read(KEY, at(9.0), long(100)));
        probe.read(ok_read(KEY, at(12.0), long(102)));
        let history = probe.state.history().rendition(&support::key(KEY)).unwrap();
        assert!(history.stale_copy().is_some());
        let latest = history.progress().back().unwrap();
        assert_eq!(latest.sequence, 102);
        assert_eq!(latest.arrived_after, None);
    }

    #[test]
    fn a_stale_copy_does_not_hide_a_stall() {
        // The edge that keeps up stops at 119 (the encoder stalled); the other still serves
        // its copy listing 118. The older copy must neither restart the stall's clock nor
        // count as an advance when the newer one is read again.
        let mut probe = Probe::default();
        warm_up(&mut probe);
        for index in 0..5_u32 {
            let offset = 117.0 + 6.0 * f64::from(index);
            probe.read(read(offset, on_timeline(118)));
            probe.read(read(offset + 3.0, on_timeline(119)));
        }
        assert_eq!(restart(&probe), None);
        assert_verdict(
            probe.verdict(CheckKind::PlaylistStalled),
            Level::Fail,
            "no new segment for 30 s",
        );
        assert_eq!(probe.status(), Status::Down);
    }

    #[test]
    fn a_restart_that_reuses_recent_numbers_on_a_new_timeline_is_a_restart() {
        // An encoder restarted with numbers a segment or two below the newest seen: segment
        // 117 again, but stamped now, 18 s after the 117 read before. Not a copy of anything
        // seen, so a restart: reported, and the live edge measured afresh.
        let mut probe = Probe::default();
        warm_up(&mut probe);
        let completed = at(120.0 + READ_TIME);
        probe.read(read(120.0, with_lag(snapshot(117), completed, 25.0)));
        assert_eq!(
            restart(&probe).map(|restart| (restart.from, restart.to)),
            Some((119, 117))
        );
        assert_verdict(
            probe.verdict(CheckKind::ProductionRate),
            Level::Warn,
            "went back from 119 to 117",
        );
        assert_verdict(
            probe.verdict(CheckKind::LiveEdge),
            Level::Unknown,
            "measuring whether it is steady",
        );
    }

    #[test]
    fn a_failover_that_signals_a_break_the_known_timeline_lacks_is_a_restart() {
        // A failover to a pipeline a segment behind, which signals the switch with a
        // discontinuity before 117 where the reads before listed none: the same numbers
        // and timestamps, but not the same playlist.
        let mut probe = Probe::default();
        warm_up(&mut probe);
        probe.read(read(120.0, with_break(on_timeline(118), 117, None)));
        assert_eq!(
            restart(&probe).map(|restart| (restart.from, restart.to)),
            Some((119, 118))
        );
    }

    #[test]
    fn a_copy_further_behind_than_the_stall_tolerance_is_a_restart() {
        // Without timestamps only the distance can tell. A cache the stall check tolerates
        // (up to 2.5 target durations, 15 s) holds a copy at most three 6 s segments behind
        // the newest; four is further than any copy a healthy edge serves.
        let mut probe = Probe::default();
        steady(&mut probe, KEY, 0.0, 20, 100);
        probe.read(ok_read(KEY, at(117.0), snapshot(116)));
        assert_eq!(restart(&probe), None);
        assert_ne!(probe.verdict(CheckKind::ProductionRate).level, Level::Warn);
        probe.read(ok_read(KEY, at(120.0), snapshot(115)));
        assert_verdict(
            probe.verdict(CheckKind::ProductionRate),
            Level::Warn,
            "went back from 119 to 115",
        );
    }

    #[test]
    fn a_copy_from_before_a_signalled_clock_step_is_not_a_restart() {
        // The encoder's clock stepped back 60 s at segment 118 and the playlist said so. The
        // reads that keep up listed 116 and then 119, so 117 and 118 were never anyone's
        // newest; a copy listing 117, on the old clock, still fits: it ends one segment
        // before 119 starts, once the signalled jump is taken out.
        let mut probe = Probe::default();
        for index in 0..17_u32 {
            let offset = 6.0 * f64::from(index);
            probe.read(read(offset, on_timeline(100 + u64::from(index))));
        }
        let mut stepped = on_timeline(119);
        stepped.newest_segment_start = Some(at(6.0 * 19.0 - 31.0 - 60.0));
        probe.read(read(108.0, with_break(stepped, 118, Some(-60.0))));
        probe.read(read(111.0, on_timeline(117)));
        assert_eq!(restart(&probe), None);
        assert_ne!(probe.verdict(CheckKind::ProductionRate).level, Level::Warn);

        // On a clock that never stepped, a copy listing 117 ends 60 s too late: not this
        // timeline.
        let mut unstepped = on_timeline(117);
        unstepped.newest_segment_start = Some(at(6.0 * 17.0 - 31.0 + 60.0));
        probe.read(read(114.0, unstepped));
        assert_eq!(
            restart(&probe).map(|restart| (restart.from, restart.to)),
            Some((119, 117))
        );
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

    #[test]
    fn an_irregular_cadence_is_an_advisory_and_leaves_the_stream_up() {
        // An ad cue split cuts a short segment and the next one long: viewers see nothing.
        let mut probe = Probe::default();
        let mut irregular = snapshot(1);
        irregular.cadence_spread = Some(secs(2.336));
        probe.read(ok_read(KEY, at(0.0), irregular));
        let result = probe.state.result(CheckKind::CadenceIrregular).unwrap();
        assert_eq!(result.verdict.level, Level::Warn);
        assert_eq!(result.severity, Severity::Advisory);
        assert_eq!(probe.status(), Status::Up);
        assert_eq!(probe.state.reason(), "all checks pass");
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

    #[test]
    fn failures_of_a_url_that_turns_out_to_be_one_rendition_end_with_its_first_good_read() {
        // The agent reads an endpoint's URL as a ladder until it knows what it is, so the
        // failed reads of a URL whose stream has not started yet are the multivariant
        // playlist's. Once the URL answers as one rendition's media playlist, no ladder read
        // ever comes to end them: the rendition's first good read does, as the URL has no
        // multivariant playlist to fail.
        let mut probe = Probe::default();
        for offset in [0.0, 10.0, 20.0] {
            probe.ladder(ladder_failed(at(offset), FailureKind::HttpStatus(404)));
        }
        assert_eq!(probe.status(), Status::Down);
        steady(&mut probe, KEY, 30.0, 6, 1);
        assert_eq!(
            probe.verdict(CheckKind::ManifestUnreachable).level,
            Level::Ok
        );
        assert_eq!(probe.status(), Status::Up);
        // Once a ladder was read, its failures stand until it reads again, renditions or not
        // (the test above), and so do failures that come after the rendition's good read.
        let mut probe = Probe::default();
        steady(&mut probe, KEY, 0.0, 2, 1);
        for offset in [10.0, 20.0, 30.0] {
            probe.ladder(ladder_failed(at(offset), FailureKind::HttpStatus(404)));
        }
        assert_eq!(
            probe.verdict(CheckKind::ManifestUnreachable).level,
            Level::Fail
        );
        // A good read from before them, reported late, does not end them either.
        probe.read(ok_read(KEY, at(8.0), snapshot(3)));
        assert_eq!(
            probe.verdict(CheckKind::ManifestUnreachable).level,
            Level::Fail
        );
    }

    #[test]
    fn a_rendition_the_ladder_never_listed_does_not_hold_its_renditions_from_down() {
        // A URL first read as one rendition, `index.m3u8`, turned out to be a ladder of `a`
        // and `b`, which the agent reads from then on. `index.m3u8`, last read well, is kept
        // until it has not been read for two minutes; meanwhile it must not count as a
        // rendition that plays, or every rendition the ladder lists failing reads degraded.
        let mut probe = Probe::default();
        steady(&mut probe, "index.m3u8", 0.0, 3, 1);
        probe.ladder(ladder(at(18.0), &["a.m3u8", "b.m3u8"]));
        steady(&mut probe, "a.m3u8", 18.0, 2, 1);
        steady(&mut probe, "b.m3u8", 18.0, 2, 1);
        assert_eq!(probe.status(), Status::Up);
        for offset in [30.0, 36.0, 42.0, 48.0] {
            for rendition in ["a.m3u8", "b.m3u8"] {
                probe.read(failed_read(
                    rendition,
                    at(offset),
                    FailureKind::HttpStatus(404),
                ));
            }
        }
        assert!(
            probe
                .state
                .history()
                .rendition(&support::key("index.m3u8"))
                .is_some(),
            "still kept"
        );
        assert_verdict(
            probe.verdict(CheckKind::ManifestUnreachable),
            Level::Fail,
            "failing for 18 s",
        );
        assert_eq!(probe.status(), Status::Down);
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
    fn a_ladder_over_the_agents_limit_keeps_the_stream_degraded() {
        // Not a breach of the specification but a limit of the probe (decision 16): the
        // renditions past it are not read, so the stream is degraded while it holds.
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.ladder(warned_ladder(
            at(1.0),
            warning(
                None,
                "the ladder lists 100 renditions, more than the 64 an agent reads",
                Some(SpecWarning::LADDER_TRUNCATED),
            ),
        ));
        assert_verdict(
            probe.verdict(CheckKind::ManifestInvalid),
            Level::Warn,
            "multivariant playlist: the ladder lists 100 renditions, more than the 64",
        );
        assert_eq!(probe.status(), Status::Degraded);
        assert_eq!(probe.verdict(CheckKind::SpecBreach).level, Level::Ok);
        probe.ladder(ladder(at(2.0), &[KEY]));
        assert_eq!(probe.verdict(CheckKind::ManifestInvalid).level, Level::Ok);
        assert_eq!(probe.status(), Status::Up);
    }

    #[test]
    fn an_older_agents_ladder_warning_without_a_code_keeps_the_stream_degraded() {
        // An agent older than the warning codes sends its truncation warning, like every
        // ladder warning, without one. Read as a harmless breach, a ladder only partly watched
        // would read up while the renditions past the limit are never probed.
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.ladder(warned_ladder(
            at(1.0),
            warning(
                None,
                "the ladder lists 80 renditions, more than the 64 an agent reads",
                None,
            ),
        ));
        assert_verdict(
            probe.verdict(CheckKind::ManifestInvalid),
            Level::Warn,
            "multivariant playlist: the ladder lists 80 renditions, more than the 64",
        );
        assert_eq!(probe.status(), Status::Degraded);
        assert_eq!(probe.verdict(CheckKind::SpecBreach).level, Level::Ok);
    }

    /// A ladder read listing [`KEY`] that warns it lists more renditions than an agent reads.
    fn truncated_ladder(offset: f64) -> LadderRead {
        warned_ladder(
            at(offset),
            warning(
                None,
                "the ladder lists 100 renditions, more than the 64 an agent reads",
                Some(SpecWarning::LADDER_TRUNCATED),
            ),
        )
    }

    #[test]
    fn one_failed_ladder_read_keeps_a_truncated_ladder_degraded() {
        // One timed-out multivariant request is no warning (two in a row are). Judged by it,
        // the ladder would read up for one reload and degraded again after it: two status
        // changes, and up shown for a ladder only partly watched.
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.ladder(truncated_ladder(1.0));
        assert_eq!(probe.status(), Status::Degraded);
        let since = probe.result(CheckKind::ManifestInvalid).since;
        let changes = probe.changes.len();
        probe.ladder(ladder_failed(at(7.0), FailureKind::Timeout));
        assert_verdict(
            probe.verdict(CheckKind::ManifestInvalid),
            Level::Warn,
            "multivariant playlist: the ladder lists 100 renditions",
        );
        assert_eq!(probe.result(CheckKind::ManifestInvalid).since, since);
        assert_eq!(
            probe.verdict(CheckKind::ManifestUnreachable).level,
            Level::Ok
        );
        assert_eq!(probe.status(), Status::Degraded);
        probe.ladder(truncated_ladder(13.0));
        assert_eq!(probe.changes.len(), changes, "{:?}", probe.changes);

        // Failures that are a warning themselves are what the ladder is judged by from then
        // on: degraded still, then down once they span more than 15 s.
        for offset in [19.0, 25.0] {
            probe.ladder(ladder_failed(at(offset), FailureKind::Timeout));
        }
        assert_verdict(
            probe.verdict(CheckKind::ManifestUnreachable),
            Level::Warn,
            "multivariant playlist: 2 reads in a row failed",
        );
        assert_verdict(
            probe.verdict(CheckKind::ManifestInvalid),
            Level::Ok,
            "playlists valid",
        );
        assert_eq!(probe.status(), Status::Degraded);
        assert_eq!(probe.changes.len(), changes, "{:?}", probe.changes);
        for offset in [31.0, 37.0] {
            probe.ladder(ladder_failed(at(offset), FailureKind::Timeout));
        }
        assert_eq!(
            probe.verdict(CheckKind::ManifestUnreachable).level,
            Level::Fail
        );
        assert_eq!(probe.status(), Status::Down);
    }

    #[test]
    fn a_ladder_failing_past_the_fail_span_is_judged_by_its_failures_before_the_count_warns() {
        // A profile may warn only after more reads in a row. Failures spanning more than the
        // fail span fail all the same, and the ladder's older warnings then no longer speak.
        let mut probe = Probe {
            thresholds: Thresholds {
                unreachable_warn_after: 10,
                ..Thresholds::default()
            },
            ..Probe::default()
        };
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.ladder(truncated_ladder(1.0));
        probe.ladder(ladder_failed(at(2.0), FailureKind::Timeout));
        probe.ladder(ladder_failed(at(10.0), FailureKind::Timeout));
        assert_eq!(probe.verdict(CheckKind::ManifestInvalid).level, Level::Warn);
        probe.ladder(ladder_failed(at(18.0), FailureKind::Timeout));
        assert_verdict(
            probe.verdict(CheckKind::ManifestUnreachable),
            Level::Fail,
            "multivariant playlist failing for 16 s (3 reads in a row)",
        );
        assert_verdict(
            probe.verdict(CheckKind::ManifestInvalid),
            Level::Ok,
            "playlists valid",
        );
    }
}

/// Breaches of the specification that players tolerate: advisories, each judged by exactly one
/// check chosen by its code (ADR 0012, "Severity").
mod spec {
    use super::*;

    #[test]
    fn specification_breaches_are_advisories_with_their_line() {
        let mut probe = Probe::default();
        let mut breached = snapshot(1);
        breached.spec_warnings.push(warning(
            Some(14),
            "EXT-X-MEDIA-SEQUENCE after the first segment",
            Some("misplaced_tag"),
        ));
        probe.read(ok_read(KEY, at(0.0), breached));
        let result = probe.result(CheckKind::SpecBreach);
        assert_verdict(
            &result.verdict,
            Level::Warn,
            "1 specification breach(es) players tolerate, first at line 14: EXT-X-MEDIA-SEQUENCE",
        );
        assert_eq!(result.severity, Severity::Advisory);
        assert_eq!(probe.status(), Status::Up);
        assert_eq!(probe.reason(), "all checks pass");
        assert_eq!(probe.verdict(CheckKind::ManifestInvalid).level, Level::Ok);
        probe.read(ok_read(KEY, at(6.0), snapshot(2)));
        assert_verdict(probe.verdict(CheckKind::SpecBreach), Level::Ok, "no breach");
    }

    #[test]
    fn a_segment_longer_than_the_target_is_its_own_advisory() {
        let mut probe = Probe::default();
        let mut breached = snapshot(1);
        breached.spec_warnings.push(warning(
            Some(9),
            "EXTINF 6.6 rounds to 7, above the target duration 6",
            Some("segment_exceeds_target"),
        ));
        probe.read(ok_read(KEY, at(0.0), breached));
        let result = probe.result(CheckKind::SegmentExceedsTarget);
        assert_verdict(
            &result.verdict,
            Level::Warn,
            "line 9: EXTINF 6.6 rounds to 7",
        );
        assert_eq!(result.severity, Severity::Advisory);
        assert_eq!(probe.status(), Status::Up);
        assert_eq!(probe.verdict(CheckKind::SpecBreach).level, Level::Ok);
        assert_eq!(probe.verdict(CheckKind::ManifestInvalid).level, Level::Ok);
    }

    #[test]
    fn ladder_breaches_are_judged_until_a_clean_ladder_read() {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.ladder(warned_ladder(
            at(1.0),
            warning(
                Some(3),
                "EXT-X-STREAM-INF has no BANDWIDTH",
                Some("missing_attribute"),
            ),
        ));
        assert_verdict(
            probe.verdict(CheckKind::SpecBreach),
            Level::Warn,
            "multivariant playlist: 1 specification breach(es) players tolerate, first at line 3",
        );
        assert_eq!(probe.status(), Status::Up);
        // One dropped request is no warning: the breaches of the last good read stand, with
        // their since. A failing ladder is judged by its failures once they are a warning.
        let since = probe.result(CheckKind::SpecBreach).since;
        probe.ladder(ladder_failed(at(2.0), FailureKind::Network));
        assert_eq!(probe.verdict(CheckKind::SpecBreach).level, Level::Warn);
        assert_eq!(probe.result(CheckKind::SpecBreach).since, since);
        probe.ladder(ladder_failed(at(3.0), FailureKind::Network));
        assert_eq!(probe.verdict(CheckKind::SpecBreach).level, Level::Ok);
        probe.ladder(ladder(at(4.0), &[KEY]));
        assert_eq!(probe.verdict(CheckKind::SpecBreach).level, Level::Ok);
    }

    #[test]
    fn a_failing_rendition_is_judged_by_its_failures_not_an_older_reads_breaches() {
        let judged = [CheckKind::SegmentExceedsTarget, CheckKind::SpecBreach];
        let mut probe = Probe::default();
        let mut breached = snapshot(1);
        breached.spec_warnings.push(warning(
            Some(9),
            "EXTINF 6.6 rounds to 7",
            Some("segment_exceeds_target"),
        ));
        breached
            .spec_warnings
            .push(warning(Some(2), "no EXT-X-VERSION", None));
        probe.read(ok_read(KEY, at(0.0), breached));
        let since = judged.map(|kind| probe.result(kind).since);
        // One dropped request is no warning: the last good read's breaches stand through it.
        probe.read(failed_read(KEY, at(6.0), FailureKind::Network));
        for (kind, since) in judged.into_iter().zip(since) {
            assert_eq!(probe.verdict(kind).level, Level::Warn, "{kind}");
            assert_eq!(probe.result(kind).since, since, "{kind}");
        }
        probe.read(failed_read(KEY, at(12.0), FailureKind::Network));
        for kind in judged {
            assert_verdict(
                probe.verdict(kind),
                Level::Unknown,
                "the latest reads of the playlist fail, so its last successful read is not judged",
            );
        }
        assert_eq!(probe.state.advisories().count(), 0);
        probe.read(ok_read(KEY, at(18.0), snapshot(2)));
        for kind in judged {
            assert_eq!(probe.verdict(kind).level, Level::Ok, "{kind}");
        }
    }

    /// The breach checks read every playlist, the ladder too, each as `per_current_read` reads
    /// a rendition: one whose failures are a warning says nothing of its last good read, and a
    /// current read elsewhere still says there is no breach. Only once every playlist that
    /// read well fails are they unknown, never "no breach" from reads no longer current.
    #[test]
    fn the_breach_checks_are_unknown_once_every_playlist_read_before_fails() {
        let judged = [CheckKind::SegmentExceedsTarget, CheckKind::SpecBreach];
        let levels = |probe: &Probe| judged.map(|kind| probe.verdict(kind).level);
        let other = "360p.m3u8";

        // A rendition never read well fails beside a clean one: no breach.
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.read(failed_read(other, at(0.0), FailureKind::HttpStatus(404)));
        assert_eq!(levels(&probe), [Level::Ok; 2]);
        // So does a ladder never read well (a URL that turned out to be one rendition).
        probe.ladder(ladder_failed(at(7.0), FailureKind::HttpStatus(404)));
        assert_eq!(levels(&probe), [Level::Ok; 2]);
        // The clean rendition fails too: nothing that read well is current any more. The
        // playlists that never read well speak for nothing, a single failure or not.
        probe.read(failed_read(KEY, at(12.0), FailureKind::Timeout));
        probe.read(failed_read(KEY, at(18.0), FailureKind::Timeout));
        assert_eq!(levels(&probe), [Level::Unknown; 2]);

        // A ladder read well, then failing, with its rendition failing too: unknown.
        let mut probe = Probe::default();
        probe.ladder(ladder(at(0.0), &[KEY]));
        probe.read(ok_read(KEY, at(0.0), snapshot(1)));
        probe.ladder(ladder_failed(at(6.0), FailureKind::Network));
        probe.ladder(ladder_failed(at(12.0), FailureKind::Network));
        assert_eq!(levels(&probe), [Level::Ok; 2], "the rendition reads well");
        probe.read(failed_read(KEY, at(6.0), FailureKind::Network));
        assert_eq!(levels(&probe), [Level::Ok; 2], "one dropped request");
        probe.read(failed_read(KEY, at(12.0), FailureKind::Network));
        assert_eq!(levels(&probe), [Level::Unknown; 2]);
        // The ladder reads well again: its read is current, and clean.
        probe.ladder(ladder(at(18.0), &[KEY]));
        assert_eq!(levels(&probe), [Level::Ok; 2]);
    }

    /// The advisories that read a rendition's latest successful read stand through one dropped
    /// request, with their since: it is no warning. Once its failures are one, that read is no
    /// longer a current fact, so they report nothing of it, and the failures are judged by the
    /// checks of availability. They read it again once the playlist does.
    #[test]
    fn a_failing_rendition_reports_no_advisory_from_an_older_read() {
        let read_from = [
            CheckKind::WindowShort,
            CheckKind::TargetDurationInflated,
            CheckKind::TimestampsAhead,
            CheckKind::CadenceIrregular,
        ];
        // VBL-193's shape: five 6 s segments under a target of 12, timestamps 13 s ahead of
        // the clock, segment durations 2 s apart.
        let findings = |sequence: u64, offset: f64| {
            let mut read = snapshot(sequence);
            read.target_duration = secs(12.0);
            read.cadence_spread = Some(secs(2.0));
            with_lag(read, at(offset + READ_TIME), -13.0)
        };
        let mut probe = Probe::default();
        // Before any read succeeded there is no older read to speak of, however long the
        // failures run.
        probe.read(failed_read(KEY, at(-12.0), FailureKind::HttpStatus(404)));
        probe.read(failed_read(KEY, at(-6.0), FailureKind::HttpStatus(404)));
        for kind in read_from {
            assert_verdict(
                probe.verdict(kind),
                Level::Unknown,
                "no successful read yet",
            );
        }
        probe.read(ok_read(KEY, at(0.0), findings(1, 0.0)));
        for kind in read_from {
            assert_eq!(probe.verdict(kind).level, Level::Warn, "{kind}");
        }
        let since = read_from.map(|kind| probe.result(kind).since);
        let advisories = probe.state.advisories().count();
        probe.read(failed_read(KEY, at(6.0), FailureKind::HttpStatus(404)));
        for (kind, since) in read_from.into_iter().zip(since) {
            assert_eq!(probe.verdict(kind).level, Level::Warn, "{kind}");
            assert_eq!(probe.result(kind).since, since, "{kind}");
        }
        assert_eq!(probe.state.advisories().count(), advisories);
        probe.read(failed_read(KEY, at(12.0), FailureKind::HttpStatus(404)));
        for kind in read_from {
            assert_verdict(
                probe.verdict(kind),
                Level::Unknown,
                "the latest reads of the playlist fail",
            );
        }
        assert_eq!(probe.state.advisories().count(), 0);
        probe.read(ok_read(KEY, at(18.0), findings(2, 18.0)));
        for kind in read_from {
            assert_eq!(probe.verdict(kind).level, Level::Warn, "{kind}");
        }
        // A failing rendition never hides another one's finding.
        let other = "360p.m3u8";
        for (sequence, offset) in [(3, 24.0), (4, 30.0)] {
            probe.read(failed_read(KEY, at(offset), FailureKind::HttpStatus(404)));
            probe.read(ok_read(other, at(offset), findings(sequence, offset)));
        }
        for kind in read_from {
            let verdict = probe.verdict(kind);
            let on = verdict.rendition.as_ref().map(|key| key.as_str());
            assert_eq!((verdict.level, on), (Level::Warn, Some(other)), "{kind}");
        }

        // A lag held steady at 40 s over 20 reads, then failed reads.
        let mut probe = Probe::default();
        for index in 0..20_u32 {
            let offset = 6.0 * f64::from(index);
            let steady = with_lag(
                snapshot(100 + u64::from(index)),
                at(offset + READ_TIME),
                40.0,
            );
            probe.read(ok_read(KEY, at(offset), steady));
        }
        assert_eq!(probe.verdict(CheckKind::LatencyHigh).level, Level::Warn);
        let since = probe.result(CheckKind::LatencyHigh).since;
        probe.read(failed_read(KEY, at(120.0), FailureKind::Timeout));
        assert_eq!(probe.verdict(CheckKind::LatencyHigh).level, Level::Warn);
        assert_eq!(probe.result(CheckKind::LatencyHigh).since, since);
        probe.read(failed_read(KEY, at(126.0), FailureKind::Timeout));
        assert_verdict(
            probe.verdict(CheckKind::LatencyHigh),
            Level::Unknown,
            "the latest reads of the playlist fail",
        );
        assert_eq!(probe.state.advisories().count(), 0);
    }

    /// Every code the parser gives a warning, the agent's own, an unknown one and none: each
    /// warning is judged by exactly one check, on a rendition as on the ladder. A warning
    /// without a code is a breach on a rendition and, from an agent older than the codes, its
    /// truncation warning on the ladder.
    #[test]
    fn no_warning_is_judged_twice() {
        let parser = [
            "not_utf8",
            "byte_order_mark",
            "missing_header",
            "mixed_playlist_types",
            "not_a_playlist",
            "missing_target_duration",
            "no_segments",
            "no_variant_streams",
            "invalid_tag_value",
            "duplicate_tag",
            "misplaced_tag",
            "segment_exceeds_target",
            "uri_without_tag",
            "tag_without_uri",
            "missing_attribute",
            "too_many_findings",
        ];
        let codes = parser.into_iter().map(Some).chain([
            Some(SpecWarning::LADDER_TRUNCATED),
            Some("unheard_of"),
            None,
        ]);
        let judges = [
            CheckKind::ManifestInvalid,
            CheckKind::SegmentExceedsTarget,
            CheckKind::SpecBreach,
        ];
        for code in codes {
            let expected = |ladder_warned: bool| match code {
                Some("segment_exceeds_target") => CheckKind::SegmentExceedsTarget,
                Some(SpecWarning::LADDER_TRUNCATED) => CheckKind::ManifestInvalid,
                None if ladder_warned => CheckKind::ManifestInvalid,
                _ => CheckKind::SpecBreach,
            };
            let mut on_rendition = Probe::default();
            let mut breached = snapshot(1);
            breached
                .spec_warnings
                .push(warning(Some(5), "breach", code));
            on_rendition.read(ok_read(KEY, at(0.0), breached));
            let mut on_ladder = Probe::default();
            on_ladder.read(ok_read(KEY, at(0.0), snapshot(1)));
            on_ladder.ladder(warned_ladder(at(1.0), warning(Some(5), "breach", code)));
            for (probe, ladder_warned) in [(&on_rendition, false), (&on_ladder, true)] {
                let warned: Vec<CheckKind> = judges
                    .into_iter()
                    .filter(|kind| probe.verdict(*kind).level == Level::Warn)
                    .collect();
                assert_eq!(
                    warned,
                    [expected(ladder_warned)],
                    "{code:?} on the ladder: {ladder_warned}"
                );
            }
        }
    }
}

/// The playlist's window and target duration against what it lists: advisories.
mod window {
    use super::*;

    fn listing(target: f64, mean: f64, count: u32, skipped: Option<u64>) -> RenditionSnapshot {
        let mut listed = snapshot(20);
        listed.target_duration = secs(target);
        listed.mean_segment_duration = secs(mean);
        listed.newest_segment_duration = secs(mean);
        listed.segment_count = count;
        listed.skipped_segments = skipped;
        listed
    }

    fn window_short(listed: RenditionSnapshot) -> CheckResult {
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), listed));
        let result = probe.result(CheckKind::WindowShort).clone();
        assert_eq!(probe.status(), Status::Up, "{result:?}");
        result
    }

    #[test]
    fn a_window_under_three_target_durations_is_short() {
        // (target, mean, count, skipped, level)
        let cases = [
            // Exactly 3 target durations: not short.
            (6.0, 6.0, 3, Some(0), Level::Ok),
            (6.0, 6.0, 2, Some(0), Level::Warn),
            // VBL-193: 5 segments of 6 s listed under a target of 12, 30 s under 36.
            (12.0, 6.0, 5, Some(0), Level::Warn),
            (12.0, 6.0, 6, Some(0), Level::Ok),
            // A delta update lists only part of its window: the skipped segments count.
            (6.0, 6.0, 2, Some(10), Level::Ok),
            (6.0, 6.0, 1, Some(1), Level::Warn),
            // An agent that does not report skipped segments: whether it read a delta update
            // is unknown, so the window is too.
            (6.0, 6.0, 2, None, Level::Unknown),
        ];
        for (target, mean, count, skipped, level) in cases {
            let result = window_short(listing(target, mean, count, skipped));
            assert_eq!(
                result.verdict.level, level,
                "target {target}, {count} x {mean} s, skipped {skipped:?}: {result:?}"
            );
            assert_eq!(result.severity, Severity::Advisory);
        }
        let short = window_short(listing(12.0, 6.0, 5, Some(0)));
        assert_verdict(
            &short.verdict,
            Level::Warn,
            "the playlist lists 30 s (5 segments), under 3 target durations (36 s)",
        );
    }

    #[test]
    fn an_ended_playlist_is_never_short() {
        let mut ended = listing(6.0, 6.0, 1, Some(0));
        ended.ended = true;
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), ended));
        assert_verdict(
            probe.verdict(CheckKind::WindowShort),
            Level::Ok,
            "the playlist has ended",
        );
    }

    #[test]
    fn a_tuned_window_minimum_applies() {
        let mut probe = Probe {
            thresholds: Thresholds {
                window_min_targets: 2.0,
                ..Thresholds::default()
            },
            ..Probe::default()
        };
        probe.read(ok_read(KEY, at(0.0), listing(6.0, 6.0, 2, Some(0))));
        assert_eq!(probe.verdict(CheckKind::WindowShort).level, Level::Ok);
    }

    fn inflated(target: f64, longest: Option<f64>) -> CheckResult {
        let mut listed = listing(target, 6.0, 10, Some(0));
        listed.longest_segment_duration = longest.map(secs);
        let mut probe = Probe::default();
        probe.read(ok_read(KEY, at(0.0), listed));
        let result = probe.result(CheckKind::TargetDurationInflated).clone();
        assert_eq!(probe.status(), Status::Up, "{result:?}");
        result
    }

    #[test]
    fn a_target_far_above_the_longest_segment_is_inflated() {
        // (target, longest, level)
        let cases = [
            // VBL-193: a target of 12 on 6.000 s segments.
            (12.0, Some(6.0), Level::Warn),
            // At the factor, 1.5 times the longest and 3 s more.
            (9.0, Some(6.0), Level::Warn),
            (9.0, Some(6.01), Level::Ok),
            // At the 2 s minimum: twice the longest, 2 s more.
            (4.0, Some(2.0), Level::Warn),
            // Below it: 1.5 times the longest but 1 s more.
            (3.0, Some(2.0), Level::Ok),
            (4.0, Some(2.01), Level::Ok),
            // Healthy streams: segment duration plus one, and a target the segments round to.
            (7.0, Some(6.0), Level::Ok),
            (6.0, Some(6.006), Level::Ok),
            (6.0, Some(6.173), Level::Ok),
            // An agent that does not report the longest segment.
            (12.0, None, Level::Unknown),
        ];
        for (target, longest, level) in cases {
            let result = inflated(target, longest);
            assert_eq!(
                result.verdict.level, level,
                "target {target} on {longest:?}: {result:?}"
            );
            assert_eq!(result.severity, Severity::Advisory);
        }
        assert_verdict(
            &inflated(12.0, Some(6.0)).verdict,
            Level::Warn,
            "target duration 12 s is 2.0 times the longest segment listed (6.0 s)",
        );
    }

    #[test]
    fn tuned_inflation_thresholds_apply() {
        let mut probe = Probe {
            thresholds: Thresholds {
                target_inflation_factor: 2.5,
                target_inflation_min: SignedDuration::from_secs(1),
                ..Thresholds::default()
            },
            ..Probe::default()
        };
        let mut listed = listing(12.0, 6.0, 10, Some(0));
        listed.longest_segment_duration = Some(secs(6.0));
        probe.read(ok_read(KEY, at(0.0), listed));
        assert_eq!(
            probe.verdict(CheckKind::TargetDurationInflated).level,
            Level::Ok
        );
    }
}

fn warning(line: Option<u32>, message: &str, code: Option<&str>) -> SpecWarning {
    SpecWarning {
        line,
        message: message.to_owned(),
        code: code.map(str::to_owned),
    }
}

/// A ladder read listing [`KEY`] with one specification warning.
fn warned_ladder(at: Timestamp, warning: SpecWarning) -> LadderRead {
    let mut read = ladder(at, &[KEY]);
    if let LadderOutcome::Ok(ladder) = &mut read.outcome {
        ladder.spec_warnings.push(warning);
    }
    read
}

mod state_machine {
    use super::*;

    #[test]
    fn after_a_gap_only_a_fresh_successful_read_brings_the_endpoint_back() {
        let mut probe = Probe::default();
        // Renditions left unread past the agent's limit keep the endpoint degraded.
        probe.ladder(warned_ladder(
            at(0.0),
            warning(
                None,
                "the ladder lists 100 renditions, more than the 64 an agent reads",
                Some(SpecWarning::LADDER_TRUNCATED),
            ),
        ));
        probe.read(ok_read(KEY, at(0.5), snapshot(1)));
        assert_eq!(probe.status(), Status::Degraded);
        let thresholds = probe.thresholds.clone();
        let heard = probe.state.last_observation_at().unwrap();
        assert!(probe.state.expire(heard, at(60.0), &thresholds).is_some());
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
        // The engine schedules its pass by stale_after: expiry happens strictly after it. It
        // counts from when the newest observation was heard on the server's clock, here the
        // same as the agent's.
        let heard = at(12.1);
        assert_eq!(probe.state.stale_after(heard, &thresholds), Some(at(30.1)));
        assert_eq!(probe.state.expire(heard, at(30.1), &thresholds), None);
        let change = probe.state.expire(heard, at(31.0), &thresholds).unwrap();
        assert_eq!((change.from, change.to), (Status::Up, Status::Unknown));
        assert_eq!(change.at, at(30.1));
        assert!(
            change.reason.contains("stopped reporting"),
            "{}",
            change.reason
        );
        assert!(probe.state.results().next().is_none());
        assert_eq!(probe.state.expire(heard, at(90.0), &thresholds), None);

        // Nothing measured before the gap is judged across it.
        probe.read(ok_read(KEY, at(100.0), snapshot(3)));
        assert_verdict(
            probe.verdict(CheckKind::PlaylistStalled),
            Level::Unknown,
            "one read so far",
        );
        assert_eq!(probe.status(), Status::Up);
    }

    /// A batch delayed past the moment the endpoint went stale (a control-plane outage, a
    /// retried upload) holds observations older than the change to unknown. Judging them must
    /// not stamp the change back up before it: ordered by time, the history would end on
    /// unknown while the endpoint is up, and the status would date from before its own cause.
    #[test]
    fn a_batch_delayed_past_staleness_never_records_a_change_before_it() {
        let mut probe = Probe::default();
        steady(&mut probe, KEY, 0.0, 3, 1);
        let thresholds = Thresholds::default();
        let stale = probe.state.expire(at(12.1), at(31.0), &thresholds).unwrap();
        assert_eq!((stale.to, stale.at), (Status::Unknown, at(30.1)));

        // Reads made at 18 s and 24 s, before the stamp, reach the state only now.
        let changes = probe.reads(vec![
            ok_read(KEY, at(18.0), snapshot(4)),
            ok_read(KEY, at(24.0), snapshot(5)),
        ]);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(
            (changes[0].from, changes[0].to),
            (Status::Unknown, Status::Up)
        );
        assert!(
            changes[0].at >= stale.at,
            "{} before {}",
            changes[0].at,
            stale.at
        );
        assert_eq!(probe.state.status_since(), Some(changes[0].at));
    }

    /// Staleness counts on the server's clock, from when the newest observation was heard
    /// there: an agent whose clock runs 16 s behind (and says so) reports observations that
    /// look 16 s old by the server's clock, and must not be expired for it.
    #[test]
    fn staleness_counts_from_when_the_server_heard_the_newest_observation() {
        let mut probe = Probe::default();
        steady(&mut probe, KEY, 0.0, 3, 1);
        let thresholds = Thresholds::default();
        // The agent's newest read completed at 12.1 s on its clock, 28.1 s on the server's.
        let heard = at(28.1);
        assert_eq!(probe.state.stale_after(heard, &thresholds), Some(at(46.1)));
        assert_eq!(probe.state.expire(heard, at(31.0), &thresholds), None);
        assert_eq!(probe.status(), Status::Up);
        let change = probe.state.expire(heard, at(47.0), &thresholds).unwrap();
        assert_eq!((change.to, change.at), (Status::Unknown, at(46.1)));
    }

    #[test]
    fn an_endpoint_never_heard_from_does_not_expire() {
        let mut state = EndpointState::default();
        assert_eq!(state.stale_after(at(0.0), &Thresholds::default()), None);
        assert_eq!(
            state.expire(at(0.0), at(1000.0), &Thresholds::default()),
            None
        );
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
