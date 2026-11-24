//! What the checks remember about an endpoint: the recent past of each rendition and of the
//! ladder. Recording is the only way to change it, so every check sees the same facts.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use jiff::{SignedDuration, Timestamp};

use super::{
    FailureKind, FetchFailure, LadderOutcome, LadderRead, ReadOutcome, RenditionKey, RenditionRead,
    RenditionSnapshot, SampleOutcome, SegmentSample, SpecWarning, Thresholds,
};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EndpointHistory {
    renditions: BTreeMap<RenditionKey, RenditionHistory>,
    ladder: LadderHistory,
}

impl EndpointHistory {
    /// Renditions in key order, so every check walks them the same way.
    pub fn renditions(&self) -> impl Iterator<Item = (&RenditionKey, &RenditionHistory)> {
        self.renditions.iter()
    }

    pub fn rendition(&self, key: &RenditionKey) -> Option<&RenditionHistory> {
        self.renditions.get(key)
    }

    pub fn ladder(&self) -> &LadderHistory {
        &self.ladder
    }

    pub fn has_successful_read(&self) -> bool {
        self.ladder.last_ok_at.is_some()
            || self
                .renditions
                .values()
                .any(|rendition| rendition.last_ok_at.is_some())
    }

    pub fn longest_target_duration(&self) -> Option<SignedDuration> {
        self.renditions
            .values()
            .filter_map(|rendition| rendition.latest.as_ref())
            .map(|snapshot| snapshot.target_duration)
            .max()
    }

    pub(crate) fn record_ladder(&mut self, read: &LadderRead, thresholds: &Thresholds) {
        self.ladder.record(read, thresholds);
    }

    pub(crate) fn record_rendition(
        &mut self,
        read: &RenditionRead,
        clock_offset: Option<SignedDuration>,
        thresholds: &Thresholds,
    ) {
        self.renditions
            .entry(read.rendition.clone())
            .or_insert_with(|| RenditionHistory::new(read.started_at))
            .record_read(read, clock_offset, thresholds);
    }

    pub(crate) fn record_sample(&mut self, sample: &SegmentSample, thresholds: &Thresholds) {
        self.renditions
            .entry(sample.rendition.clone())
            .or_insert_with(|| RenditionHistory::new(sample.started_at))
            .record_sample(sample, thresholds);
    }

    /// Drops renditions with no read since `cutoff`: the agent stopped reading them, usually
    /// because they left the ladder.
    pub(crate) fn forget_renditions_idle_since(&mut self, cutoff: Timestamp) {
        self.renditions
            .retain(|_, rendition| rendition.last_read_at >= cutoff);
    }

    /// Forgets everything measured across a gap in observations. Time with no read is unknown,
    /// so no run, trend or stall may span it, and a success or a breach seen before the gap is
    /// no evidence about after it. The ladder baseline survives: which renditions a stream has
    /// does not change because the monitor looked away. So does the time of the last ladder
    /// read, which keeps a late older read from rewinding the ladder.
    pub(crate) fn reset_after_gap(&mut self) {
        self.renditions.clear();
        self.ladder = LadderHistory {
            baseline: self.ladder.baseline.take(),
            last_read_at: self.ladder.last_read_at,
            ..LadderHistory::default()
        };
    }
}

/// The recent past of one rendition.
#[derive(Debug, Clone, PartialEq)]
pub struct RenditionHistory {
    last_read_at: Timestamp,
    latest: Option<RenditionSnapshot>,
    last_ok_at: Option<Timestamp>,
    newest_first_seen_at: Option<Timestamp>,
    advanced: bool,
    failures: Option<FailureRun>,
    progress: VecDeque<Progress>,
    restart: Option<Restart>,
    latest_lag: Option<LagReading>,
    lag_samples: VecDeque<LagSample>,
    segments: SegmentRuns,
}

impl RenditionHistory {
    fn new(first_seen: Timestamp) -> Self {
        Self {
            last_read_at: first_seen,
            latest: None,
            last_ok_at: None,
            newest_first_seen_at: None,
            advanced: false,
            failures: None,
            progress: VecDeque::new(),
            restart: None,
            latest_lag: None,
            lag_samples: VecDeque::new(),
            segments: SegmentRuns::default(),
        }
    }

    /// Start of the latest read, successful or not.
    pub fn last_read_at(&self) -> Timestamp {
        self.last_read_at
    }

    /// The latest successful read. Its target duration is always positive: a read without
    /// one is recorded as an invalid read instead, so every check may divide by it.
    pub fn latest(&self) -> Option<&RenditionSnapshot> {
        self.latest.as_ref()
    }

    pub fn last_ok_at(&self) -> Option<Timestamp> {
        self.last_ok_at
    }

    /// Start of the successful read that first listed the current newest segment.
    pub fn newest_first_seen_at(&self) -> Option<Timestamp> {
        self.newest_first_seen_at
    }

    /// Whether the newest segment has changed at least once while we watched.
    pub fn has_advanced(&self) -> bool {
        self.advanced
    }

    /// The failed reads since the last successful one.
    pub fn failures(&self) -> Option<&FailureRun> {
        self.failures.as_ref()
    }

    /// Newest sequence per successful read, oldest first.
    pub fn progress(&self) -> &VecDeque<Progress> {
        &self.progress
    }

    pub fn restart(&self) -> Option<&Restart> {
        self.restart.as_ref()
    }

    pub fn latest_lag(&self) -> Option<&LagReading> {
        self.latest_lag.as_ref()
    }

    /// Measured lags, oldest first, ending with the latest one, over the live edge's growth
    /// window (see [`Thresholds::lag_growth_window_for`]). Cleared on a sequence restart.
    pub fn lag_samples(&self) -> &VecDeque<LagSample> {
        &self.lag_samples
    }

    pub fn segments(&self) -> &SegmentRuns {
        &self.segments
    }

    fn record_read(
        &mut self,
        read: &RenditionRead,
        clock_offset: Option<SignedDuration>,
        thresholds: &Thresholds,
    ) {
        // A late, older read must not rewind what newer reads established.
        if read.started_at < self.last_read_at {
            return;
        }
        self.last_read_at = read.started_at;
        match &read.outcome {
            ReadOutcome::Failed(failure) => {
                extend_run(&mut self.failures, read.started_at, failure);
            }
            // Every rule is timed in target durations, so a playlist without one cannot be
            // judged, and no player can pace its reloads: it is an invalid read, whichever
            // reader let it through.
            ReadOutcome::Ok(snapshot) if snapshot.target_duration <= SignedDuration::ZERO => {
                let failure = FetchFailure::new(
                    FailureKind::Invalid,
                    "the playlist's target duration is not positive, so its reloads cannot be \
                     paced",
                );
                extend_run(&mut self.failures, read.started_at, &failure);
            }
            ReadOutcome::Ok(snapshot) => {
                self.record_snapshot(read, snapshot, clock_offset, thresholds);
            }
        }
    }

    fn record_snapshot(
        &mut self,
        read: &RenditionRead,
        snapshot: &RenditionSnapshot,
        clock_offset: Option<SignedDuration>,
        thresholds: &Thresholds,
    ) {
        let at = read.started_at;
        let sequence = snapshot.newest_sequence;
        // The start of the previous successful read: it did not list the segment this read
        // lists first, so that segment reached the playlist after it.
        let previous_ok = self.last_ok_at;
        let mut first_listed = false;
        self.failures = None;
        match self
            .latest
            .as_ref()
            .map(|previous| previous.newest_sequence)
        {
            None => self.newest_first_seen_at = Some(at),
            Some(previous) if sequence > previous => {
                self.advanced = true;
                self.newest_first_seen_at = Some(at);
                first_listed = true;
            }
            Some(previous) if sequence < previous => {
                self.restart = Some(Restart {
                    at,
                    from: previous,
                    to: sequence,
                });
                self.progress.clear();
                // A restart or a failover starts a new timeline, whose latency says nothing
                // about the old one's, so the live edge is measured afresh.
                self.lag_samples.clear();
                self.advanced = false;
                self.newest_first_seen_at = Some(at);
            }
            Some(_) => {}
        }

        self.progress.push_back(Progress { at, sequence });
        let keep = progress_retention(snapshot, thresholds);
        while self
            .progress
            .front()
            .is_some_and(|oldest| at.duration_since(oldest.at) > keep)
        {
            self.progress.pop_front();
        }

        let reading = measure_lag(read, snapshot, clock_offset, thresholds);
        if let LagReading::Measured {
            at: measured_at,
            lag,
        } = reading
        {
            let first_seen_within = previous_ok
                .filter(|_| first_listed)
                .map(|previous| measured_at.duration_since(previous));
            self.lag_samples.push_back(LagSample {
                at: measured_at,
                lag,
                first_seen_within,
            });
            let window = thresholds
                .lag_growth_window_for(snapshot.target_duration, snapshot.segment_seconds());
            while self
                .lag_samples
                .front()
                .is_some_and(|oldest| measured_at.duration_since(oldest.at) > window)
            {
                self.lag_samples.pop_front();
            }
        }
        self.latest_lag = Some(reading);
        self.last_ok_at = Some(at);
        self.latest = Some(snapshot.clone());
    }

    fn record_sample(&mut self, sample: &SegmentSample, thresholds: &Thresholds) {
        let runs = &mut self.segments;
        // A late, older sample must not end or extend a run that newer samples established.
        if runs
            .last_sample_at
            .is_some_and(|last| sample.started_at < last)
        {
            return;
        }
        runs.last_sample_at = Some(sample.started_at);
        runs.sampled = true;
        match &sample.outcome {
            SampleOutcome::Downloaded { .. } => {
                runs.missing = 0;
                runs.last_missing = None;
                if let Some(ratio) = sample.speed_ratio() {
                    runs.observe_ratio(ratio, thresholds);
                }
            }
            SampleOutcome::Failed(failure) if failure.kind == FailureKind::Timeout => {
                // A segment that cannot arrive in time is the slowest download there is. It was
                // not refused either, so a run of missing segments ends here.
                runs.missing = 0;
                runs.last_missing = None;
                runs.observe_ratio(f64::INFINITY, thresholds);
            }
            SampleOutcome::Failed(failure) => {
                // Nothing was timed, so a run of slow downloads ends here.
                runs.slow_warn = 0;
                runs.slow_fail = 0;
                runs.last_ratio = None;
                runs.missing = runs.missing.saturating_add(1);
                runs.last_missing = Some(MissingSegment {
                    sequence: sample.sequence,
                    failure: failure.clone(),
                });
            }
        }
    }
}

/// How long progress points are kept: as far back as the production-rate check looks.
fn progress_retention(snapshot: &RenditionSnapshot, thresholds: &Thresholds) -> SignedDuration {
    thresholds.rate_horizon_for(snapshot.target_duration)
}

fn measure_lag(
    read: &RenditionRead,
    snapshot: &RenditionSnapshot,
    clock_offset: Option<SignedDuration>,
    thresholds: &Thresholds,
) -> LagReading {
    let Some(edge) = snapshot.live_edge() else {
        return LagReading::NoTimestamps;
    };
    let trusted = clock_offset.is_some_and(|offset| offset.abs() <= thresholds.clock_offset_max);
    if !trusted {
        return LagReading::ClockUntrusted {
            offset: clock_offset,
        };
    }
    let at = read.completed_at();
    LagReading::Measured {
        at,
        lag: at.duration_since(edge),
    }
}

fn extend_run(run: &mut Option<FailureRun>, at: Timestamp, failure: &FetchFailure) {
    if let Some(run) = run.as_mut() {
        run.last_at = at;
        run.count = run.count.saturating_add(1);
        run.last = failure.clone();
    } else {
        *run = Some(FailureRun {
            first_at: at,
            last_at: at,
            count: 1,
            last: failure.clone(),
        });
    }
}

/// Consecutive failed reads. Its span runs from the first to the latest failed read, never to
/// "now": time with no read at all says nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureRun {
    pub first_at: Timestamp,
    pub last_at: Timestamp,
    pub count: u32,
    pub last: FetchFailure,
}

impl FailureRun {
    pub fn span(&self) -> SignedDuration {
        self.last_at.duration_since(self.first_at)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub at: Timestamp,
    pub sequence: u64,
}

/// The newest sequence went backwards: an encoder restart or a failover to another pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Restart {
    pub at: Timestamp,
    pub from: u64,
    pub to: u64,
}

/// The live-edge lag of one successful read, or why it could not be measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LagReading {
    /// `lag` is the read's completion time minus the end of the newest segment. Negative when
    /// the playlist's timestamps run ahead of the clock.
    Measured { at: Timestamp, lag: SignedDuration },
    /// The playlist carries no usable `EXT-X-PROGRAM-DATE-TIME`.
    NoTimestamps,
    /// The agent's clock offset is unknown or too large for the lag to mean anything.
    ClockUntrusted { offset: Option<SignedDuration> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LagSample {
    pub at: Timestamp,
    pub lag: SignedDuration,
    /// Set when this read was the first to list its newest segment: the time from the start
    /// of the previous successful read, which did not list it, to the end of this one. The
    /// segment reached the playlist (and any cache in front of it) somewhere in that time, so
    /// it bounds how much of the lag is the playlist's staleness rather than the stream's.
    pub first_seen_within: Option<SignedDuration>,
}

/// Runs over sampled segment downloads.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SegmentRuns {
    pub sampled: bool,
    /// Consecutive samples that could not be downloaded.
    pub missing: u32,
    pub last_missing: Option<MissingSegment>,
    /// Consecutive samples at or above the warning speed ratio.
    pub slow_warn: u32,
    /// Consecutive samples at or above the failing speed ratio.
    pub slow_fail: u32,
    /// Speed ratio of the latest sample when it was timed; infinite for a timeout, `None`
    /// when the latest sample could not be downloaded.
    pub last_ratio: Option<f64>,
    /// Start of the latest sample recorded; an older one arriving later is ignored.
    last_sample_at: Option<Timestamp>,
}

impl SegmentRuns {
    fn observe_ratio(&mut self, ratio: f64, thresholds: &Thresholds) {
        self.last_ratio = Some(ratio);
        if ratio >= thresholds.speed_fail_ratio {
            self.slow_fail = self.slow_fail.saturating_add(1);
            self.slow_warn = self.slow_warn.saturating_add(1);
        } else if ratio >= thresholds.speed_warn_ratio {
            self.slow_warn = self.slow_warn.saturating_add(1);
            self.slow_fail = 0;
        } else {
            self.slow_warn = 0;
            self.slow_fail = 0;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingSegment {
    pub sequence: u64,
    pub failure: FetchFailure,
}

/// The recent past of the ladder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LadderHistory {
    baseline: Option<BTreeSet<RenditionKey>>,
    gap: Option<LadderGap>,
    failures: Option<FailureRun>,
    last_read_at: Option<Timestamp>,
    last_ok_at: Option<Timestamp>,
    spec_warnings: Vec<SpecWarning>,
}

impl LadderHistory {
    /// Specification breaches in the latest successful read.
    pub fn spec_warnings(&self) -> &[SpecWarning] {
        &self.spec_warnings
    }

    /// The renditions the stream is known to have.
    pub fn baseline(&self) -> Option<&BTreeSet<RenditionKey>> {
        self.baseline.as_ref()
    }

    /// Renditions of the baseline missing from the latest read.
    pub fn gap(&self) -> Option<&LadderGap> {
        self.gap.as_ref()
    }

    pub fn failures(&self) -> Option<&FailureRun> {
        self.failures.as_ref()
    }

    pub fn last_read_at(&self) -> Option<Timestamp> {
        self.last_read_at
    }

    fn record(&mut self, read: &LadderRead, thresholds: &Thresholds) {
        if self.last_read_at.is_some_and(|last| read.started_at < last) {
            return;
        }
        let at = read.started_at;
        self.last_read_at = Some(at);
        match &read.outcome {
            LadderOutcome::Failed(failure) => extend_run(&mut self.failures, at, failure),
            LadderOutcome::Ok(snapshot) => {
                self.failures = None;
                self.last_ok_at = Some(at);
                self.spec_warnings.clone_from(&snapshot.spec_warnings);
                let current: BTreeSet<RenditionKey> = snapshot.renditions.iter().cloned().collect();
                let previously = self.gap.take().map(|gap| gap.missing).unwrap_or_default();
                let baseline = match self.baseline.take() {
                    None => current,
                    Some(mut baseline) => {
                        // Each rendition keeps the time it was first missed, so one coming back
                        // never lends its time to another going missing.
                        let missing: BTreeMap<RenditionKey, Timestamp> = baseline
                            .difference(&current)
                            .map(|key| (key.clone(), previously.get(key).copied().unwrap_or(at)))
                            .filter(|(_, since)| {
                                at.duration_since(*since) < thresholds.ladder_change_accept
                            })
                            .collect();
                        // Missing for long enough: no longer part of the stream's ladder.
                        baseline.retain(|key| current.contains(key) || missing.contains_key(key));
                        baseline.extend(current);
                        self.gap = (!missing.is_empty()).then_some(LadderGap { missing });
                        baseline
                    }
                };
                self.baseline = Some(baseline);
            }
        }
    }
}

/// Renditions of the baseline missing from the latest ladder read. Never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LadderGap {
    /// Each missing rendition with the start of the first read that missed it.
    pub missing: BTreeMap<RenditionKey, Timestamp>,
}

impl LadderGap {
    /// When the longest-missing rendition was first missed.
    pub fn since(&self) -> Option<Timestamp> {
        self.missing.values().min().copied()
    }
}
