//! Builders shared by the probe tests. Synthetic data only: no customer stream appears here.

#![allow(
    dead_code,
    reason = "each test binary uses a different part of the support module"
)]

pub mod sim;

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::probe::{
    CheckKind, CheckResult, CheckSet, CheckSeverities, EndpointState, FailureKind, FetchFailure,
    Judging, LadderOutcome, LadderRead, LadderSnapshot, Observations, ReadOutcome, RenditionKey,
    RenditionRead, RenditionSnapshot, SampleOutcome, SegmentSample, Status, StatusChange,
    Thresholds, TimelineBreak, Verdict,
};

pub const KEY: &str = "720p.m3u8";

pub fn key(raw: &str) -> RenditionKey {
    RenditionKey::parse(raw).unwrap()
}

pub fn ts(raw: &str) -> Timestamp {
    raw.parse().unwrap()
}

/// `base` plus a (possibly fractional, possibly negative) number of seconds.
pub fn plus(base: Timestamp, seconds: f64) -> Timestamp {
    base.checked_add(SignedDuration::from_secs_f64(seconds))
        .unwrap()
}

pub fn secs(seconds: f64) -> SignedDuration {
    SignedDuration::from_secs_f64(seconds)
}

/// A healthy 6 s rendition listing five segments, the newest being `sequence`, without
/// timestamps. Its timeline breaks are known from the oldest segment it lists.
pub fn snapshot(sequence: u64) -> RenditionSnapshot {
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

/// The same snapshot with timestamps placing the live edge `lag` seconds before a read that
/// completes at `completed`.
pub fn with_lag(
    mut snapshot: RenditionSnapshot,
    completed: Timestamp,
    lag: f64,
) -> RenditionSnapshot {
    let segment = snapshot.newest_segment_duration.as_secs_f64();
    snapshot.newest_segment_start = Some(plus(completed, -(lag + segment)));
    snapshot
}

/// The same snapshot listing a timeline break before segment `sequence`, across which the
/// timestamps jump `jump` seconds (`None` when they are not known on both sides), if the
/// snapshot's window still lists that segment. A break before the oldest segment listed is
/// known from the segment after it, as a reader reports it: the jump into it starts in a
/// segment the window no longer lists.
pub fn with_break(
    mut snapshot: RenditionSnapshot,
    sequence: u64,
    jump: Option<f64>,
) -> RenditionSnapshot {
    let oldest = snapshot
        .newest_sequence
        .saturating_sub(u64::from(snapshot.segment_count.saturating_sub(1)));
    if (oldest..=snapshot.newest_sequence).contains(&sequence) {
        snapshot.timeline_breaks.push(TimelineBreak {
            sequence,
            timestamp_jump: jump.map(secs),
        });
        if sequence == oldest {
            snapshot.timeline_breaks_known_from = oldest + 1;
        }
    }
    snapshot
}

/// The same snapshot with its timeline breaks known only from segment `from` on: an HLS delta
/// update skipped the segments before it, or they left the window.
pub fn known_from(mut snapshot: RenditionSnapshot, from: u64) -> RenditionSnapshot {
    snapshot.timeline_breaks_known_from = from;
    snapshot
}

pub const READ_TIME: f64 = 0.1;

pub fn ok_read(
    rendition: &str,
    started_at: Timestamp,
    snapshot: RenditionSnapshot,
) -> RenditionRead {
    RenditionRead {
        rendition: key(rendition),
        started_at,
        elapsed: secs(READ_TIME),
        outcome: ReadOutcome::Ok(snapshot),
    }
}

pub fn failed_read(rendition: &str, started_at: Timestamp, kind: FailureKind) -> RenditionRead {
    RenditionRead {
        rendition: key(rendition),
        started_at,
        elapsed: secs(READ_TIME),
        outcome: ReadOutcome::Failed(FetchFailure::new(kind, "")),
    }
}

pub fn ladder(started_at: Timestamp, renditions: &[&str]) -> LadderRead {
    LadderRead {
        started_at,
        outcome: LadderOutcome::Ok(LadderSnapshot {
            renditions: renditions.iter().map(|raw| key(raw)).collect(),
            spec_warnings: Vec::new(),
        }),
    }
}

pub fn ladder_failed(started_at: Timestamp, kind: FailureKind) -> LadderRead {
    LadderRead {
        started_at,
        outcome: LadderOutcome::Failed(FetchFailure::new(kind, "")),
    }
}

pub fn sample(
    rendition: &str,
    sequence: u64,
    started_at: Timestamp,
    download: f64,
) -> SegmentSample {
    SegmentSample {
        rendition: key(rendition),
        sequence,
        started_at,
        segment_duration: secs(6.0),
        outcome: SampleOutcome::Downloaded {
            time_to_first_byte: secs(download / 10.0),
            total: secs(download),
            bytes: 2_000_000,
        },
    }
}

pub fn sample_failed(
    rendition: &str,
    sequence: u64,
    started_at: Timestamp,
    kind: FailureKind,
) -> SegmentSample {
    SegmentSample {
        rendition: key(rendition),
        sequence,
        started_at,
        segment_duration: secs(6.0),
        outcome: SampleOutcome::Failed(FetchFailure::new(kind, "")),
    }
}

/// An endpoint under test with the transport checks, default thresholds and severities, and a
/// trusted agent clock unless a test says otherwise.
pub struct Probe {
    pub state: EndpointState,
    pub checks: CheckSet,
    pub thresholds: Thresholds,
    pub severities: CheckSeverities,
    pub clock_offset: Option<SignedDuration>,
    pub changes: Vec<StatusChange>,
}

impl Default for Probe {
    fn default() -> Self {
        Self {
            state: EndpointState::new(),
            checks: CheckSet::transport(),
            thresholds: Thresholds::default(),
            severities: CheckSeverities::default(),
            clock_offset: Some(SignedDuration::ZERO),
            changes: Vec::new(),
        }
    }
}

impl Probe {
    pub fn report(&mut self, observations: &Observations) -> Vec<StatusChange> {
        let judging = Judging {
            checks: &self.checks,
            thresholds: &self.thresholds,
            severities: &self.severities,
        };
        let change = self.state.apply(observations, &judging);
        self.changes.extend(change.iter().cloned());
        change
    }

    pub fn reads(&mut self, reads: Vec<RenditionRead>) -> Vec<StatusChange> {
        self.report(&Observations {
            rendition_reads: reads,
            clock_offset: self.clock_offset,
            ..Observations::default()
        })
    }

    pub fn read(&mut self, read: RenditionRead) -> Vec<StatusChange> {
        self.reads(vec![read])
    }

    pub fn ladder(&mut self, read: LadderRead) -> Vec<StatusChange> {
        self.report(&Observations {
            ladder_reads: vec![read],
            clock_offset: self.clock_offset,
            ..Observations::default()
        })
    }

    pub fn samples(&mut self, samples: Vec<SegmentSample>) -> Vec<StatusChange> {
        self.report(&Observations {
            segment_samples: samples,
            clock_offset: self.clock_offset,
            ..Observations::default()
        })
    }

    pub fn verdict(&self, kind: CheckKind) -> &Verdict {
        &self.result(kind).verdict
    }

    /// The check's result, with the severity it was judged at.
    pub fn result(&self, kind: CheckKind) -> &CheckResult {
        self.state.result(kind).unwrap()
    }

    pub fn status(&self) -> Status {
        self.state.status()
    }

    pub fn reason(&self) -> String {
        self.state.reason()
    }
}

/// Asserts a verdict's level and that its summary mentions `words`.
#[track_caller]
pub fn assert_verdict(verdict: &Verdict, level: stonefly_domain::probe::Level, words: &str) {
    assert_eq!(verdict.level, level, "{verdict:?}");
    assert!(
        verdict.summary.contains(words),
        "summary {:?} lacks {words:?}",
        verdict.summary
    );
}
