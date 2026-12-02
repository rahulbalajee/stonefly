//! The state machine's memory survives being saved and restored between any two reports.
//!
//! Ingestion judges each report inside one database transaction, on whichever API replica the
//! agent's request reaches, so the [`EndpointState`] lives in the endpoint's state row between
//! reports: serialised after one report, read back before the next. These properties prove that
//! round trip loses nothing a later verdict depends on: a state saved and restored after every
//! report judges exactly like one that never left memory.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unreachable_pub,
    reason = "tests and the builders they share"
)]

mod support;

use jiff::{SignedDuration, Timestamp};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use stonefly_domain::probe::{
    CheckSet, EndpointState, FailureKind, FetchFailure, Judging, LadderOutcome, LadderRead,
    LadderSnapshot, Observations, ReadOutcome, RenditionRead, RenditionSnapshot, SampleOutcome,
    SegmentGaps, SegmentSample, SpecWarning, Status, StatusChange, Thresholds, TimelineBreak,
};
use support::sim::{
    ClockStep, Origin, Pacing, Slow, Spread, agent_reads, agent_reads_through, batches,
};
use support::{key, plus, sample, sample_failed, secs, ts};

fn epoch() -> Timestamp {
    ts("2026-11-23T10:00:00Z")
}

fn config(cases: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(cases);
    ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

/// What ingestion does between two reports: write the state out and read it back.
fn saved_and_restored(state: &EndpointState) -> EndpointState {
    let stored = serde_json::to_vec(state).unwrap();
    serde_json::from_slice(&stored).unwrap()
}

/// Runs the same reports through a state kept in memory and through one saved and restored
/// before every report, and asserts they never diverge.
fn assert_same_judgement(reports: &[Observations]) -> Result<(), TestCaseError> {
    let checks = CheckSet::transport();
    let thresholds = Thresholds::default();
    let mut kept = EndpointState::new();
    let mut stored = EndpointState::new();
    for report in reports {
        stored = saved_and_restored(&stored);
        let kept_changes = kept.apply(report, &Judging::new(&checks, &thresholds));
        let stored_changes = stored.apply(report, &Judging::new(&checks, &thresholds));
        prop_assert_eq!(kept_changes, stored_changes);
        prop_assert_eq!(&kept, &stored);
    }
    // The engine's staleness pass works on a restored state too.
    let last = kept.last_observation_at().unwrap_or_else(epoch);
    let later = plus(last, 120.0);
    let mut restored = saved_and_restored(&stored);
    prop_assert_eq!(
        kept.expire(last, later, &thresholds),
        restored.expire(last, later, &thresholds)
    );
    prop_assert_eq!(&kept, &restored);
    Ok(())
}

fn origin(segment: f64) -> Origin {
    Origin {
        epoch: epoch(),
        segment,
        latency: segment * 2.0,
        cache_ttl: 0.0,
        cache_phase: 0.0,
        window: 5,
        declared_target: None,
        publish_every: None,
        stalls: Vec::new(),
        slow: Vec::new(),
        steps: Vec::new(),
    }
}

proptest! {
    #![proptest_config(config(64))]

    #[test]
    fn a_restored_state_judges_a_simulated_stream_like_one_never_saved(
        segment in 1.0..8.0_f64,
        batch_every in 0.5..20.0_f64,
        stalled in any::<bool>(),
        slowed in any::<bool>(),
        stepped in prop::option::of(any::<bool>()),
    ) {
        let mut origin = origin(segment);
        if stalled {
            origin.stalls.push((120.0, 120.0 + segment * 6.0));
        }
        if slowed {
            origin.slow.push(Slow { from: 60.0, until: 300.0, rate: 0.6 });
        }
        // A clock step, signalled or not, so the memory of a timeline reset is restored too.
        if let Some(signalled) = stepped {
            origin.steps.push(ClockStep { at: 200.0, by: -30.0, signalled });
        }
        let reads = agent_reads(&origin, "v.m3u8", segment * 2.0, 360.0, 0.05);
        assert_same_judgement(&batches(epoch(), reads, batch_every, SignedDuration::ZERO))?;
    }

    /// Behind CDN edges out of step, so the memory of stale copies is restored too: that
    /// copies were seen out of step, the latest stale copy, where reads placed each newest
    /// segment, and each progress point's arrival bounds.
    #[test]
    fn a_restored_state_judges_a_stream_behind_edges_out_of_step_like_one_never_saved(
        segment in 1.0..8.0_f64,
        caches in prop::collection::vec((1.0..2.5_f64, 0.0..1.0_f64), 2..=4),
        shuffled in prop::option::of(any::<u64>()),
        batch_every in 0.5..20.0_f64,
        starved in any::<bool>(),
    ) {
        let mut origin = origin(segment);
        if starved {
            origin.slow.push(Slow { from: 120.0, until: f64::INFINITY, rate: 0.9 });
        }
        let copies = behind_edges(&origin, &caches);
        let spread = shuffled.map_or(Spread::Alternate, Spread::Shuffled);
        let reads = agent_reads_through(&copies, "v.m3u8", segment * 2.0, 360.0, 0.05, Pacing::Rfc, spread);
        assert_same_judgement(&batches(epoch(), reads, batch_every, SignedDuration::ZERO))?;
    }

    #[test]
    fn a_restored_state_judges_arbitrary_reports_like_one_never_saved(
        reports in prop::collection::vec(arbitrary_report(), 1..10),
    ) {
        assert_same_judgement(&reports)?;
    }
}

/// `origin` behind one CDN edge per entry of `caches`: its TTL in segments and its refill phase
/// as a share of the TTL.
fn behind_edges(origin: &Origin, caches: &[(f64, f64)]) -> Vec<Origin> {
    caches
        .iter()
        .map(|&(segments, phase)| {
            let cache_ttl = origin.segment * segments;
            Origin {
                cache_ttl,
                cache_phase: cache_ttl * phase,
                ..origin.clone()
            }
        })
        .collect()
}

/// The edge property above reaches the stale-copy memory: two edges whose caches refill at
/// different times, read at random, serve a stale copy within a few reads, and the state that
/// judged it reads back whole with that copy, the placed segment starts and the arrival bounds
/// in it.
#[test]
fn a_stale_copy_and_what_it_was_compared_with_survive_the_round_trip() {
    let origin = origin(2.0);
    let copies = behind_edges(&origin, &[(1.3, 0.0), (2.2, 0.4)]);
    let reads = agent_reads_through(
        &copies,
        "v.m3u8",
        4.0,
        300.0,
        0.05,
        Pacing::Rfc,
        Spread::Shuffled(7),
    );
    let mut state = EndpointState::new();
    let mut stale_copies = 0;
    for report in batches(epoch(), reads, 2.0, SignedDuration::ZERO) {
        state.apply(
            &report,
            &Judging::new(&CheckSet::transport(), &Thresholds::default()),
        );
        let rendition = state.history().rendition(&key("v.m3u8")).expect("read");
        if rendition.stale_copy().is_none() {
            continue;
        }
        stale_copies += 1;
        assert!(
            rendition
                .progress()
                .iter()
                .any(|point| point.arrived_after.is_some()),
            "no progress point has an arrival bound"
        );
        assert_eq!(saved_and_restored(&state), state);
    }
    assert!(stale_copies > 0, "no stale copy was served");
}

/// A timed-out download is recorded as an infinitely slow one. JSON has no infinity, so this
/// pins that the memory keeps it as such instead of reading it back as "not timed".
#[test]
fn a_timed_out_sample_survives_the_round_trip() {
    let start = epoch();
    let report = Observations {
        segment_samples: vec![
            sample("v.m3u8", 1, start, 7.0),
            sample_failed("v.m3u8", 2, plus(start, 6.0), FailureKind::Timeout),
        ],
        clock_offset: Some(SignedDuration::ZERO),
        ..Observations::default()
    };
    assert_same_judgement(&[report.clone(), report]).unwrap();
}

/// Pinned from the arbitrary-reports property: serde_json's default float parser can read a
/// number back one bit off (0.059802490596146916 came back as 0.05980249059614691), so the
/// workspace builds it with `float_roundtrip`.
#[test]
fn a_speed_ratio_reads_back_to_the_last_bit() {
    let mut sample = sample("b.m3u8", 1, epoch(), 0.0);
    sample.segment_duration = SignedDuration::new(6, 774_102_265);
    sample.outcome = SampleOutcome::Downloaded {
        time_to_first_byte: SignedDuration::new(0, 40_510_819),
        total: SignedDuration::new(0, 405_108_187),
        bytes: 1_000_000,
    };
    let report = Observations {
        segment_samples: vec![sample],
        ..Observations::default()
    };
    assert_same_judgement(&[report]).unwrap();
}

/// A state whose memory is not read back (stored in another format, or not decoding) starts
/// afresh rather than resuming on what it can no longer show: it reads unknown, never down,
/// and the move from the stored status is a recorded change. That change is stamped at the
/// last observation the lost memory had seen, so it comes before whatever the next report
/// judges.
#[test]
fn a_state_resumed_without_memory_reads_unknown_and_measures_afresh() {
    let since = epoch();
    let last = plus(since, 30.0);
    let now = plus(last, 5.0);
    let (mut state, change) = EndpointState::resume(Status::Down, Some(since), Some(last), now);
    let change = change.expect("leaving down is a change");
    assert_eq!(
        (change.from, change.to, change.at),
        (Status::Down, Status::Unknown, last)
    );
    assert!(
        change.reason.contains("measuring afresh"),
        "{}",
        change.reason
    );
    assert_eq!(state.status(), Status::Unknown);
    assert_eq!(state.status_since(), Some(last));
    assert_eq!(state.last_observation_at(), Some(last));
    assert!(!state.history().has_successful_read());
    assert_eq!(state.results().count(), 0);
    assert_eq!(state.reason(), "no successful read yet");

    let thresholds = Thresholds::default();
    let reads = vec![RenditionRead {
        rendition: key("v.m3u8"),
        started_at: plus(last, 2.0),
        elapsed: secs(0.1),
        outcome: ReadOutcome::Ok(healthy(10)),
    }];
    let changes = state.apply(
        &Observations {
            rendition_reads: reads,
            clock_offset: Some(SignedDuration::ZERO),
            ..Observations::default()
        },
        &Judging::new(&CheckSet::transport(), &thresholds),
    );
    assert_eq!(
        changes
            .iter()
            .map(|change: &StatusChange| (change.from, change.to))
            .collect::<Vec<_>>(),
        [(Status::Unknown, Status::Up)]
    );
    assert_eq!(state.reason(), "all checks pass");
}

/// An endpoint that was unknown already resumes without a change and keeps the age of its
/// status. Without any observation the change is stamped when the memory was found unreadable.
#[test]
fn resuming_an_unknown_endpoint_changes_nothing() {
    let since = epoch();
    let now = plus(since, 90.0);
    let (state, change) = EndpointState::resume(Status::Unknown, Some(since), None, now);
    assert_eq!(change, None);
    assert_eq!(state.status(), Status::Unknown);
    assert_eq!(state.status_since(), Some(since));

    let (_, change) = EndpointState::resume(Status::Degraded, None, None, now);
    assert_eq!(change.map(|change| change.at), Some(now));
    let (_, change) = EndpointState::resume(Status::Up, Some(since), None, now);
    assert_eq!(change.map(|change| change.at), Some(since));
}

/// A new probe configuration voids whatever was measured under the old one: the endpoint reads
/// unknown from when the configuration changed, never down or up on the old measurements, and
/// its next reads are judged from nothing. The change is never stamped before the status it
/// leaves began, and an endpoint unknown already changes nothing.
#[test]
fn a_reconfigured_state_reads_unknown_from_the_change_and_measures_afresh() {
    let since = epoch();
    let last = plus(since, 30.0);
    let changed_at = plus(last, 5.0);
    let (mut state, change) =
        EndpointState::reconfigured(Status::Down, Some(since), Some(last), changed_at);
    let change = change.expect("leaving down is a change");
    assert_eq!(
        (change.from, change.to, change.at),
        (Status::Down, Status::Unknown, changed_at)
    );
    assert!(
        change.reason.contains("probe configuration changed"),
        "{}",
        change.reason
    );
    assert_eq!(state.status(), Status::Unknown);
    assert_eq!(state.status_since(), Some(changed_at));
    assert_eq!(state.last_observation_at(), Some(last));
    assert!(!state.history().has_successful_read());
    assert_eq!(state.results().count(), 0);

    let reads = vec![RenditionRead {
        rendition: key("v.m3u8"),
        started_at: plus(changed_at, 2.0),
        elapsed: secs(0.1),
        outcome: ReadOutcome::Ok(healthy(10)),
    }];
    let changes = state.apply(
        &Observations {
            rendition_reads: reads,
            clock_offset: Some(SignedDuration::ZERO),
            ..Observations::default()
        },
        &Judging::new(&CheckSet::transport(), &Thresholds::default()),
    );
    assert_eq!(
        changes
            .iter()
            .map(|change: &StatusChange| (change.from, change.to))
            .collect::<Vec<_>>(),
        [(Status::Unknown, Status::Up)]
    );

    // Stored on a clock behind the status's start: stamped at that start instead.
    let later_since = plus(changed_at, 10.0);
    let (_, change) =
        EndpointState::reconfigured(Status::Up, Some(later_since), Some(last), changed_at);
    assert_eq!(change.map(|change| change.at), Some(later_since));
    let (state, change) =
        EndpointState::reconfigured(Status::Unknown, Some(since), Some(last), changed_at);
    assert_eq!(change, None);
    assert_eq!(state.status_since(), Some(since));
}

fn healthy(sequence: u64) -> RenditionSnapshot {
    RenditionSnapshot {
        target_duration: secs(6.0),
        newest_sequence: sequence,
        segment_count: 5,
        newest_segment_duration: secs(6.0),
        newest_segment_start: None,
        mean_segment_duration: secs(6.0),
        cadence_spread: Some(SignedDuration::ZERO),
        ended: false,
        gaps: None,
        timeline_breaks: Vec::new(),
        timeline_breaks_known_from: sequence.saturating_sub(4),
        spec_warnings: Vec::new(),
        longest_segment_duration: Some(secs(6.0)),
        skipped_segments: Some(0),
    }
}

fn failure() -> impl Strategy<Value = FetchFailure> {
    prop::sample::select(vec![
        FailureKind::HttpStatus(404),
        FailureKind::HttpStatus(503),
        FailureKind::Timeout,
        FailureKind::Network,
        FailureKind::Blocked,
        FailureKind::TooLarge,
        FailureKind::Invalid,
    ])
    .prop_map(|kind| FetchFailure::new(kind, "synthetic"))
}

fn arbitrary_snapshot() -> impl Strategy<Value = RenditionSnapshot> {
    (
        -2.0..12.0_f64,
        0_u64..40,
        0.0..12.0_f64,
        prop::option::of(-120.0..700.0_f64),
        any::<bool>(),
        prop::option::of(0.0..3.0_f64),
        prop::option::of((0_u64..40, 1_u32..4)),
        any::<bool>(),
        prop::collection::vec((0_u64..40, prop::option::of(-60.0..60.0_f64)), 0..3),
        0_u64..40,
        prop::option::of((0.0..12.0_f64, 0_u64..20)),
    )
        .prop_map(
            |(
                target,
                sequence,
                duration,
                start,
                ended,
                spread,
                gaps,
                warned,
                breaks,
                known,
                window,
            )| {
                RenditionSnapshot {
                    target_duration: secs(target),
                    newest_sequence: sequence,
                    segment_count: 5,
                    newest_segment_duration: secs(duration),
                    newest_segment_start: start.map(|start| plus(epoch(), start)),
                    mean_segment_duration: secs(duration),
                    cadence_spread: spread.map(secs),
                    ended,
                    gaps: gaps.map(|(newest_sequence, count)| SegmentGaps {
                        newest_sequence,
                        count,
                    }),
                    timeline_breaks: breaks
                        .into_iter()
                        .map(|(sequence, jump)| TimelineBreak {
                            sequence,
                            timestamp_jump: jump.map(secs),
                        })
                        .collect(),
                    timeline_breaks_known_from: known,
                    spec_warnings: if warned {
                        vec![SpecWarning {
                            line: Some(4),
                            message: "EXTINF 6.6 rounds above the target duration 6".to_owned(),
                            code: (sequence % 2 == 0).then(|| "segment_exceeds_target".to_owned()),
                        }]
                    } else {
                        Vec::new()
                    },
                    longest_segment_duration: window.map(|(longest, _)| secs(longest)),
                    skipped_segments: window.map(|(_, skipped)| skipped),
                }
            },
        )
}

fn arbitrary_report() -> impl Strategy<Value = Observations> {
    let rendition = || prop::sample::select(vec!["a.m3u8", "b.m3u8", "c.m3u8"]);
    let read = (
        rendition(),
        0.0..600.0_f64,
        0.0..3.0_f64,
        prop::result::maybe_ok(arbitrary_snapshot(), failure()),
    )
        .prop_map(|(rendition, offset, elapsed, outcome)| RenditionRead {
            rendition: key(rendition),
            started_at: plus(epoch(), offset),
            elapsed: secs(elapsed),
            outcome: match outcome {
                Ok(snapshot) => ReadOutcome::Ok(snapshot),
                Err(failure) => ReadOutcome::Failed(failure),
            },
        });
    let ladder = (
        0.0..600.0_f64,
        prop::collection::vec(rendition(), 0..3),
        prop::option::of(failure()),
    )
        .prop_map(|(offset, renditions, failed)| LadderRead {
            started_at: plus(epoch(), offset),
            outcome: match failed {
                Some(failure) => LadderOutcome::Failed(failure),
                None => LadderOutcome::Ok(LadderSnapshot {
                    renditions: renditions.into_iter().map(key).collect(),
                    spec_warnings: Vec::new(),
                }),
            },
        });
    let sample = (
        rendition(),
        0_u64..40,
        0.0..600.0_f64,
        0.0..12.0_f64,
        0.0..12.0_f64,
        prop::option::of(failure()),
    )
        .prop_map(
            |(rendition, sequence, offset, duration, download, failed)| SegmentSample {
                rendition: key(rendition),
                sequence,
                started_at: plus(epoch(), offset),
                segment_duration: secs(duration),
                outcome: match failed {
                    Some(failure) => SampleOutcome::Failed(failure),
                    None => SampleOutcome::Downloaded {
                        time_to_first_byte: secs(download / 10.0),
                        total: secs(download),
                        bytes: 1_000_000,
                    },
                },
            },
        );
    (
        prop::collection::vec(ladder, 0..3),
        prop::collection::vec(read, 0..8),
        prop::collection::vec(sample, 0..4),
        prop::option::of(-3.0..3.0_f64),
    )
        .prop_map(
            |(ladder_reads, rendition_reads, segment_samples, offset)| Observations {
                ladder_reads,
                rendition_reads,
                segment_samples,
                clock_offset: offset.map(secs),
            },
        )
}
