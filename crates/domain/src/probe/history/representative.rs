//! A history in which every stored field holds a value that shows how it is stored (no `None`
//! hiding the shape inside it, no empty list hiding its items), for the memory format test in
//! `state/memory_format.rs`. It is built with struct literals and no `..Default::default()`,
//! so adding, removing or renaming a field of a stored type stops it compiling: such a change
//! cannot reach the stored form without passing the test that asks for a new
//! `EndpointState::MEMORY_FORMAT`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use jiff::{SignedDuration, Timestamp};

use super::{
    EndpointHistory, FailureRun, LadderGap, LadderHistory, LagReading, LagSample, MissingSegment,
    Progress, RenditionHistory, Restart, SegmentRuns, StaleCopy, TimelineReset, TimelineStep,
    UnseenSegments,
};
use crate::probe::{
    FailureKind, FetchFailure, RenditionKey, RenditionSnapshot, SegmentGaps, SpecWarning,
    TimelineBreak,
};

/// 2027-01-15T08:00:00Z plus `seconds`, with a fraction so the stored precision shows.
pub(in crate::probe) fn at(seconds: i64) -> Timestamp {
    Timestamp::new(1_800_000_000 + seconds, 250_000_000).expect("in range")
}

pub(in crate::probe) fn key(raw: &str) -> RenditionKey {
    RenditionKey::parse(raw).expect("a valid key")
}

fn ms(millis: i64) -> SignedDuration {
    SignedDuration::from_millis(millis)
}

/// `at(seconds)` plus `millis`: the end of a read that started then.
fn ended(seconds: i64, millis: i64) -> Timestamp {
    at(seconds).checked_add(ms(millis)).expect("in range")
}

fn failure(kind: FailureKind, detail: &str) -> FetchFailure {
    FetchFailure::new(kind, detail)
}

fn snapshot(newest: u64) -> RenditionSnapshot {
    RenditionSnapshot {
        target_duration: ms(6_000),
        newest_sequence: newest,
        segment_count: 5,
        newest_segment_duration: ms(6_006),
        newest_segment_start: Some(at(54)),
        mean_segment_duration: ms(5_994),
        cadence_spread: Some(ms(12)),
        ended: false,
        gaps: Some(SegmentGaps {
            newest_sequence: newest - 1,
            count: 1,
        }),
        timeline_breaks: vec![
            TimelineBreak {
                sequence: newest - 3,
                timestamp_jump: None,
            },
            TimelineBreak {
                sequence: newest - 1,
                timestamp_jump: Some(ms(-30_000)),
            },
        ],
        timeline_breaks_known_from: newest - 4,
        spec_warnings: vec![SpecWarning {
            line: Some(7),
            message: "EXTINF 6.6 rounds above the target duration 6".to_owned(),
            code: Some("segment_exceeds_target".to_owned()),
        }],
        longest_segment_duration: Some(ms(6_173)),
        skipped_segments: Some(12),
    }
}

/// Three renditions between them hold every variant of the history's own enums: a signalled
/// clock step and unseen segments, and each kind of lag reading. The first is read through
/// copies out of step, with a stale copy and the segment starts it was compared with.
pub(in crate::probe) fn history() -> EndpointHistory {
    let stepped = RenditionHistory {
        last_read_at: at(60),
        latest: Some(snapshot(101)),
        last_ok_at: Some(at(60)),
        copies_out_of_step: true,
        newest_first_seen_at: Some(at(54)),
        newest_last_listed_at: Some(at(57)),
        advanced: true,
        failures: Some(FailureRun {
            first_at: at(40),
            last_at: at(46),
            count: 2,
            last: failure(FailureKind::HttpStatus(503), "503 from the origin"),
        }),
        progress: VecDeque::from([
            // Before any stale copy: after the read that listed the segment before.
            Progress {
                at: at(48),
                sequence: 100,
                arrived_after: Some(at(45)),
                arrived_by: ended(48, 150),
            },
            // After one: the oldest a copy may be before the read (2.5 target durations).
            Progress {
                at: at(54),
                sequence: 101,
                arrived_after: Some(at(39)),
                arrived_by: ended(54, 175),
            },
        ]),
        restart: Some(Restart {
            at: at(30),
            from: 2_000,
            to: 95,
        }),
        stale_copy: Some(StaleCopy {
            at: at(60),
            newest: 100,
            behind: 1,
        }),
        known_starts: BTreeMap::from([(99, at(42)), (100, at(48)), (101, at(54))]),
        timeline_reset: Some(TimelineReset::Step(TimelineStep {
            at: at(54),
            sequence: 100,
            jump: ms(-30_000),
        })),
        latest_lag: Some(LagReading::Measured {
            at: at(55),
            lag: ms(13_500),
        }),
        lag_samples: VecDeque::from([LagSample {
            at: at(55),
            lag: ms(13_500),
            first_seen_within: Some(ms(6_100)),
        }]),
        segments: SegmentRuns {
            sampled: true,
            missing: 0,
            last_missing: None,
            slow_warn: 3,
            slow_fail: 1,
            // A timed-out download: stored as a word, since JSON has no infinity.
            last_ratio: Some(f64::INFINITY),
            last_sample_at: Some(at(57)),
        },
    };
    let unseen = RenditionHistory {
        last_read_at: at(59),
        latest: Some(snapshot(220)),
        last_ok_at: Some(at(59)),
        copies_out_of_step: false,
        newest_first_seen_at: Some(at(59)),
        newest_last_listed_at: Some(at(59)),
        advanced: true,
        failures: None,
        // The first read: its copy may be any age.
        progress: VecDeque::from([Progress {
            at: at(59),
            sequence: 220,
            arrived_after: None,
            arrived_by: ended(59, 90),
        }]),
        restart: None,
        stale_copy: None,
        known_starts: BTreeMap::from([(220, at(54))]),
        timeline_reset: Some(TimelineReset::Unseen(UnseenSegments {
            at: at(59),
            first: 211,
            last: 215,
        })),
        latest_lag: Some(LagReading::ClockUntrusted {
            offset: Some(ms(2_750)),
        }),
        lag_samples: VecDeque::new(),
        segments: SegmentRuns {
            sampled: true,
            missing: 2,
            last_missing: Some(MissingSegment {
                sequence: 219,
                failure: failure(FailureKind::Timeout, "no first byte in 5 s"),
            }),
            slow_warn: 0,
            slow_fail: 0,
            last_ratio: None,
            last_sample_at: Some(at(58)),
        },
    };
    let untimed = RenditionHistory {
        last_read_at: at(58),
        latest: None,
        last_ok_at: None,
        copies_out_of_step: false,
        newest_first_seen_at: None,
        newest_last_listed_at: None,
        advanced: false,
        failures: None,
        progress: VecDeque::new(),
        restart: None,
        stale_copy: None,
        known_starts: BTreeMap::new(),
        timeline_reset: None,
        latest_lag: Some(LagReading::NoTimestamps),
        lag_samples: VecDeque::new(),
        segments: SegmentRuns {
            sampled: true,
            missing: 0,
            last_missing: None,
            slow_warn: 0,
            slow_fail: 0,
            last_ratio: Some(0.25),
            last_sample_at: None,
        },
    };
    EndpointHistory {
        renditions: BTreeMap::from([
            (key("video/720p.m3u8"), stepped),
            (key("video/360p.m3u8"), unseen),
            (key("audio/en.m3u8"), untimed),
        ]),
        ladder: LadderHistory {
            baseline: Some(BTreeSet::from([
                key("video/720p.m3u8"),
                key("video/360p.m3u8"),
                key("audio/en.m3u8"),
                key("video/1080p.m3u8"),
            ])),
            gap: Some(LadderGap {
                missing: BTreeMap::from([(key("video/1080p.m3u8"), at(50))]),
            }),
            failures: Some(FailureRun {
                first_at: at(10),
                last_at: at(10),
                count: 1,
                last: failure(FailureKind::Network, "connection reset"),
            }),
            last_read_at: Some(at(56)),
            last_ok_at: Some(at(56)),
            spec_warnings: vec![SpecWarning {
                line: None,
                message: "the ladder lists 80 renditions, more than the 64 an agent reads"
                    .to_owned(),
                code: Some(SpecWarning::LADDER_TRUNCATED.to_owned()),
            }],
        },
    }
}
