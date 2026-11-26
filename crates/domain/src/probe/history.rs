//! What the checks remember about an endpoint: the recent past of each rendition and of the
//! ladder. Recording is the only way to change it, so every check sees the same facts.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use jiff::{SignedDuration, Timestamp};

#[cfg(test)]
pub(in crate::probe) mod representative;

use super::{
    FailureKind, FetchFailure, LadderOutcome, LadderRead, ReadOutcome, RenditionKey, RenditionRead,
    RenditionSnapshot, SampleOutcome, SegmentSample, SpecWarning, Thresholds, TimelineBreak,
};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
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
        let rendition = self
            .renditions
            .entry(read.rendition.clone())
            .or_insert_with(|| RenditionHistory::new(read.started_at));
        rendition.record_read(read, clock_offset, thresholds);
        // The agent reads an endpoint's URL as a ladder until it knows what it is, so the
        // failures of a URL whose stream has not started are the ladder's. A URL that then
        // reads as one rendition's own playlist has no ladder, and no ladder read will ever end
        // them: a good read after them does, or the endpoint would read down while it plays.
        // Once a ladder has been read, only its next good read ends its failures.
        if self.ladder.baseline.is_none()
            && rendition.last_ok_at == Some(read.started_at)
            && self
                .ladder
                .failures
                .as_ref()
                .is_some_and(|run| run.last_at <= read.started_at)
        {
            self.ladder.failures = None;
        }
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenditionHistory {
    last_read_at: Timestamp,
    latest: Option<RenditionSnapshot>,
    last_ok_at: Option<Timestamp>,
    /// Whether a read has served a stale copy: the rendition is read through several copies
    /// of the playlist out of step (DNS round robin over CDN edges whose caches refill at
    /// different times), so a read may come from any copy, not only the one that served the
    /// read before it. Kept across restarts, since how the endpoint is delivered does not
    /// change with the encoder.
    copies_out_of_step: bool,
    newest_first_seen_at: Option<Timestamp>,
    newest_last_listed_at: Option<Timestamp>,
    advanced: bool,
    failures: Option<FailureRun>,
    progress: VecDeque<Progress>,
    restart: Option<Restart>,
    stale_copy: Option<StaleCopy>,
    /// Where the reads placed the newest segment of each, by sequence number, from a little
    /// further back than a stale copy may reach: what a step back is compared with.
    known_starts: BTreeMap<u64, Timestamp>,
    timeline_reset: Option<TimelineReset>,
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
            latest_lag: None,
            lag_samples: VecDeque::new(),
            segments: SegmentRuns::default(),
        }
    }

    /// Start of the latest read, successful or not.
    pub fn last_read_at(&self) -> Timestamp {
        self.last_read_at
    }

    /// The freshest successful read: the latest one that did not serve a stale copy (see
    /// [`Self::stale_copy`]), so its newest segment is the newest seen since the latest
    /// restart. Its target duration is always positive: a read without one is recorded as an
    /// invalid read instead, so every check may divide by it.
    pub fn latest(&self) -> Option<&RenditionSnapshot> {
        self.latest.as_ref()
    }

    /// Start of the latest successful read, stale copies included: each is a read that found
    /// nothing newer than what was already seen.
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

    /// Each read that first listed its newest segment, oldest first, since the latest
    /// restart and over the production rate's horizon.
    pub fn progress(&self) -> &VecDeque<Progress> {
        &self.progress
    }

    pub fn restart(&self) -> Option<&Restart> {
        self.restart.as_ref()
    }

    /// The latest read that served a stale copy since the latest restart.
    pub fn stale_copy(&self) -> Option<&StaleCopy> {
        self.stale_copy.as_ref()
    }

    /// What last started the live edge's measurement afresh on a read that listed new
    /// segments, unless a sequence restart did so since.
    pub fn timeline_reset(&self) -> Option<&TimelineReset> {
        self.timeline_reset.as_ref()
    }

    pub fn latest_lag(&self) -> Option<&LagReading> {
        self.latest_lag.as_ref()
    }

    /// Measured lags, oldest first, ending with the latest one, over the live edge's growth
    /// window (see [`Thresholds::lag_growth_window_for`]). Cleared on a sequence restart, and
    /// on a [`TimelineReset`]: when the playlist signals a timeline break across which its
    /// timestamps jump, or when a read cannot show whether they jump before a new segment. A
    /// stale copy adds none: its lag is how old the copy is, not how far the stream is behind.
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
        self.failures = None;
        self.last_ok_at = Some(at);
        // A time after which the copy that served this read last refreshed, when it took the
        // origin's playlist with the newest segment this read lists. Behind one cache, the
        // latest read that listed the newest segment seen so far: that copy did not hold this
        // one then (a stale copy in between says nothing of it), so it refreshed since. Once a
        // stale copy has shown copies out of step, the copy serving this read may not have
        // served that read, nor any read since its own refresh: DNS round robin over more
        // records than two, or a resolver that spreads requests at random, may hand out any
        // edge for any read. What still bounds its refresh then is how old a copy can be,
        // which holds whichever edge served the read and however many there are.
        let previously_listed = self.newest_last_listed_at;
        let arrived_after = if self.copies_out_of_step {
            previously_listed.and_then(|_| copy_refreshed_after(at, snapshot, thresholds))
        } else {
            previously_listed
        };
        let growth_window =
            thresholds.lag_growth_window_for(snapshot.target_duration, snapshot.segment_seconds());
        let newest = match self
            .latest
            .as_ref()
            .map(|freshest| freshest.newest_sequence)
        {
            None => Newest::First,
            Some(previous) if sequence > previous => Newest::Advanced(previous),
            Some(previous) if sequence < previous => {
                if self.is_stale_copy(snapshot, thresholds) {
                    Newest::StaleCopy(previous)
                } else {
                    Newest::Restarted(previous)
                }
            }
            Some(_) => Newest::Same,
        };
        match newest {
            Newest::First => self.newest_first_seen_at = Some(at),
            Newest::Advanced(previous) => {
                self.advanced = true;
                self.newest_first_seen_at = Some(at);
                // The playlist says the timeline broke among the segments this read lists
                // first, and the clock jumped there: an encoder that stepped its clock or a
                // failover to another pipeline. Or the read cannot show whether it did, and a
                // jump it hides would read as falling behind. Either way the lags before may
                // have measured another timeline, so the live edge is measured afresh, as after
                // a restart. A step the read shows explains more than segments it cannot.
                let reset = timeline_step(snapshot, previous, at, thresholds)
                    .map(TimelineReset::Step)
                    .or_else(|| unseen_segments(snapshot, previous, at).map(TimelineReset::Unseen));
                if let Some(reset) = reset {
                    self.lag_samples.clear();
                    self.timeline_reset = Some(reset);
                }
            }
            Newest::StaleCopy(previous) => {
                // A copy of the playlist as an earlier read saw it, from an edge whose cache
                // refilled earlier: no restart, and nothing newer than what is known. Its lag
                // is the copy's age, not the stream's latency; its newest segment neither
                // advances nor restarts the stall; and it shows no production. It only adds
                // where it places its newest segment, for the next copy to be compared with.
                self.copies_out_of_step = true;
                self.stale_copy = Some(StaleCopy {
                    at,
                    newest: sequence,
                    behind: previous - sequence,
                });
                self.remember_start(snapshot, thresholds);
                return;
            }
            Newest::Restarted(previous) => {
                self.restart = Some(Restart {
                    at,
                    from: previous,
                    to: sequence,
                });
                self.progress.clear();
                self.stale_copy = None;
                self.known_starts.clear();
                // A restart or a failover starts a new timeline, whose latency says nothing
                // about the old one's, so the live edge is measured afresh.
                self.lag_samples.clear();
                self.timeline_reset = None;
                self.advanced = false;
                self.newest_first_seen_at = Some(at);
            }
            Newest::Same => {}
        }
        self.newest_last_listed_at = Some(at);
        self.latest = Some(snapshot.clone());
        self.remember_start(snapshot, thresholds);

        let first_listed = match newest {
            Newest::First | Newest::Restarted(_) | Newest::Advanced(_) => true,
            Newest::Same | Newest::StaleCopy(_) => false,
        };
        if first_listed {
            self.progress.push_back(Progress {
                at,
                sequence,
                arrived_after,
                arrived_by: read.completed_at(),
            });
            let keep = progress_retention(snapshot, thresholds);
            while self
                .progress
                .front()
                .is_some_and(|oldest| at.duration_since(oldest.at) > keep)
            {
                self.progress.pop_front();
            }
        }

        let reading = measure_lag(read, snapshot, clock_offset, thresholds);
        if let LagReading::Measured {
            at: measured_at,
            lag,
        } = reading
        {
            let first_seen_within = arrived_after
                .filter(|_| matches!(newest, Newest::Advanced(_)))
                .map(|after| measured_at.duration_since(after));
            self.lag_samples.push_back(LagSample {
                at: measured_at,
                lag,
                first_seen_within,
            });
            while self
                .lag_samples
                .front()
                .is_some_and(|oldest| measured_at.duration_since(oldest.at) > growth_window)
            {
                self.lag_samples.pop_front();
            }
        }
        self.latest_lag = Some(reading);
    }

    /// Whether `copy`, whose newest segment is older than the freshest read's, is that
    /// playlist as it stood earlier, served by a CDN edge whose cache refilled before the one
    /// behind the freshest read, rather than a restart or a failover. A stale copy lists what
    /// earlier reads saw, so all of these hold:
    ///
    /// - its newest segment is within [`Thresholds::stale_copy_reach_for`] of the freshest
    ///   one, as far back as the stall tolerance holds; a restart usually renumbers from far
    ///   below, and an edge holding older copies than that is a fault, reported as a restart;
    /// - it signals the timeline breaks the freshest read signals among the segments both
    ///   describe, and no others: a failover that announces itself with a discontinuity adds
    ///   one where earlier reads listed none;
    /// - its newest segment sits where the reads placed it on the wall clock (see
    ///   [`Self::placed_as_known`]): a restart re-uses sequence numbers on a new timeline.
    ///
    /// A copy whose timestamps cannot be compared (none on either side, or a break between
    /// whose jump is unknown) is judged by the first two alone.
    fn is_stale_copy(&self, copy: &RenditionSnapshot, thresholds: &Thresholds) -> bool {
        let Some(freshest) = self.latest.as_ref() else {
            return false;
        };
        let behind = freshest
            .newest_sequence
            .saturating_sub(copy.newest_sequence);
        let reach =
            thresholds.stale_copy_reach_for(freshest.target_duration, freshest.segment_seconds());
        behind <= reach
            && breaks_agree(copy, freshest)
            && self.placed_as_known(copy, freshest, thresholds)
    }

    /// Whether the newest segment of `copy` starts where the reads placed it, within the
    /// largest timestamp jump the live edge measures through (0.25 TD by default). A segment
    /// some read listed as its newest must start where that read said. Any other must end
    /// where the next segment a read placed starts, less the segments in between (each at
    /// least nothing and at most a target duration and that tolerance long) and the jumps of
    /// the breaks the freshest read signals among them: the timeline runs on from one segment
    /// to the next except where the playlist says it breaks.
    fn placed_as_known(
        &self,
        copy: &RenditionSnapshot,
        freshest: &RenditionSnapshot,
        thresholds: &Thresholds,
    ) -> bool {
        let Some(start) = copy.newest_segment_start else {
            return true;
        };
        let tolerance = thresholds.timeline_jump_tolerance_for(freshest.target_duration);
        let sequence = copy.newest_sequence;
        if let Some(known) = self.known_starts.get(&sequence) {
            return start.duration_since(*known).unsigned_abs() <= tolerance.unsigned_abs();
        }
        let Some((&later, &later_start)) =
            self.known_starts.range(sequence.saturating_add(1)..).next()
        else {
            return true;
        };
        // The freshest read describes the breaks from `timeline_breaks_known_from` on; before
        // that, a jump between the two segments would be unseen, and nothing can be compared.
        if sequence.saturating_add(1) < freshest.timeline_breaks_known_from {
            return true;
        }
        let mut jumps = 0.0;
        for signalled in freshest
            .timeline_breaks
            .iter()
            .filter(|signalled| signalled.sequence > sequence && signalled.sequence <= later)
        {
            let Some(jump) = signalled.timestamp_jump else {
                return true;
            };
            jumps += jump.as_secs_f64();
        }
        let filled = later_start.duration_since(start).as_secs_f64()
            - copy.newest_segment_duration.as_secs_f64()
            - jumps;
        let between = f64::from(u32::try_from(later - sequence - 1).unwrap_or(u32::MAX));
        let tolerance = tolerance.as_secs_f64();
        let longest = freshest.target_duration.as_secs_f64() + tolerance;
        filled >= -tolerance && filled <= between * longest + tolerance
    }

    /// Records where `snapshot` places its newest segment, unless a read placed it already,
    /// and forgets the segments further back than any stale copy may reach.
    fn remember_start(&mut self, snapshot: &RenditionSnapshot, thresholds: &Thresholds) {
        if let Some(start) = snapshot.newest_segment_start {
            self.known_starts
                .entry(snapshot.newest_sequence)
                .or_insert(start);
        }
        if let Some(freshest) = self.latest.as_ref() {
            let reach = thresholds
                .stale_copy_reach_for(freshest.target_duration, freshest.segment_seconds());
            let oldest = freshest.newest_sequence.saturating_sub(reach);
            self.known_starts = self.known_starts.split_off(&oldest);
        }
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

/// How a successful read's newest segment relates to the freshest read's before it, whose
/// newest segment each variant carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Newest {
    /// No successful read before.
    First,
    /// Newer: the read lists segments first.
    Advanced(u64),
    /// The same segment.
    Same,
    /// Older, and the read is a copy of the playlist as an earlier read saw it.
    StaleCopy(u64),
    /// Older, and not a copy of anything seen: an encoder restart or a failover.
    Restarted(u64),
}

/// Whether two reads of a playlist signal the same timeline breaks among the segments both
/// describe in full: from the later of the segments each knows its breaks from, up to the
/// newest segment of `copy`. A copy of the playlist as it stood earlier lists the breaks it
/// listed then, which later reads keep listing while their window holds them.
fn breaks_agree(copy: &RenditionSnapshot, freshest: &RenditionSnapshot) -> bool {
    let shared = copy
        .timeline_breaks_known_from
        .max(freshest.timeline_breaks_known_from)..=copy.newest_sequence;
    let signalled = |snapshot: &RenditionSnapshot| {
        snapshot
            .timeline_breaks
            .iter()
            .map(|signalled| signalled.sequence)
            .filter(|sequence| shared.contains(sequence))
            .collect::<Vec<_>>()
    };
    signalled(copy) == signalled(freshest)
}

/// The break among the segments this read lists first, those after `previous` (the newest
/// segment of the previous successful read), across which the timestamps jump by more than
/// the tolerance either way; the newest such break when there are several. Only the read that
/// first lists the segment after a break may act on it: the playlist keeps listing the break
/// for as long as its window holds that segment, and the measurement must not start again on
/// every read. A break whose jump is not known is no evidence of a new timeline; one whose
/// earlier side this read no longer lists is left to [`unseen_segments`].
fn timeline_step(
    snapshot: &RenditionSnapshot,
    previous: u64,
    at: Timestamp,
    thresholds: &Thresholds,
) -> Option<TimelineStep> {
    let tolerance = thresholds
        .timeline_jump_tolerance_for(snapshot.target_duration)
        .unsigned_abs();
    snapshot
        .timeline_breaks
        .iter()
        .filter(|signalled| signalled.sequence > previous)
        .filter_map(
            |&TimelineBreak {
                 sequence,
                 timestamp_jump,
             }| {
                let jump = timestamp_jump.filter(|jump| jump.unsigned_abs() > tolerance)?;
                Some(TimelineStep { at, sequence, jump })
            },
        )
        .next_back()
}

/// The segments this read lists first (those after `previous`, the newest segment of the
/// previous successful read) for which it cannot show whether the timestamps jump before them:
/// those older than [`RenditionSnapshot::timeline_breaks_known_from`]. They reached the
/// playlist after the previous read and before this one, which no longer lists what came
/// before them (its window moved past, or an HLS delta update skipped them with their tags).
/// No read saw them whole, so a break there, however far the clock jumped, is unknown rather
/// than absent. Reads that keep up never meet this: the previous read's newest segment is
/// still listed.
fn unseen_segments(
    snapshot: &RenditionSnapshot,
    previous: u64,
    at: Timestamp,
) -> Option<UnseenSegments> {
    let first = previous.checked_add(1)?;
    let last = snapshot
        .timeline_breaks_known_from
        .checked_sub(1)?
        .min(snapshot.newest_sequence);
    (first <= last).then_some(UnseenSegments { at, first, last })
}

/// A time after which the copy of the playlist that served a read starting `at` last
/// refreshed, whichever CDN edge served it: no copy on a healthy stream is older than
/// [`Thresholds::copy_age_max_for`] when it answers, so it refreshed after the read started
/// less that. `None` when that reaches back past any time there is (an absurd target
/// duration): then nothing bounds the refresh, as for a first read.
///
/// This is where a read's own account of its copy's age belongs: the HTTP `Age` header (ADR
/// 0012), once the agent carries it on each read, dates the refresh of the copy that answered,
/// for one edge or many, and replaces the tolerance here.
fn copy_refreshed_after(
    at: Timestamp,
    snapshot: &RenditionSnapshot,
    thresholds: &Thresholds,
) -> Option<Timestamp> {
    at.checked_sub(thresholds.copy_age_max_for(snapshot.target_duration))
        .ok()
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
    if !thresholds.trusts_clock_offset(clock_offset) {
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// A read that first listed its newest segment, and when the copy of the playlist the read came
/// from took that segment, as closely as the reads show: the copy last refreshed after
/// `arrived_after`, taking the origin's playlist with this segment as its newest, so the origin
/// had not yet completed the next one; and it held the segment by `arrived_by`. Behind one CDN
/// cache the copy changes only when it refreshes, so it refreshed after an earlier read that
/// listed an older newest segment. The production rate and the live edge are judged on these
/// bounds rather than on when the reads happened to look.
///
/// Stored compactly as an array of nanoseconds: each rendition keeps a few minutes of these,
/// and every report reads and writes them all (see [`StoredProgress`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "StoredProgress", try_from = "StoredProgress")]
pub struct Progress {
    /// Start of the read.
    pub at: Timestamp,
    /// Its newest segment.
    pub sequence: u64,
    /// A time after which the copy that served the read last refreshed: the start of the
    /// latest read before it that listed the newest segment then known, whose copy did not
    /// hold this one yet; or, once stale copies have shown copies out of step, so that any
    /// edge may serve any read, the start of this read less the oldest a copy may be
    /// ([`Thresholds::copy_age_max_for`]). `None` for the first read, whose copy may be any
    /// age.
    pub arrived_after: Option<Timestamp>,
    /// End of the read.
    pub arrived_by: Timestamp,
}

/// [`Progress`] as stored: `[at, sequence, before, took]`, with `at` in nanoseconds since the
/// Unix epoch, `before` the nanoseconds from `arrived_after` to `at` (`null` when unset) and
/// `took` the nanoseconds from `at` to `arrived_by`. Ingestion rewrites an endpoint's whole
/// memory with every report (ADR 0015), and the progress points and lag samples are most of
/// it; as numbers in a short array they take under half the bytes of named fields with ISO
/// 8601 strings, at the same nanosecond precision. The two arrival bounds lie a few target
/// durations before the read and a fraction of a second after its start, so as distances
/// from `at` they take about half the digits of two more epoch times, and they read back to
/// the nanosecond all the same.
#[derive(Serialize, Deserialize)]
struct StoredProgress(i128, u64, Option<i128>, i128);

impl From<Progress> for StoredProgress {
    fn from(progress: Progress) -> Self {
        let at = progress.at;
        Self(
            at.as_nanosecond(),
            progress.sequence,
            progress
                .arrived_after
                .map(|after| at.duration_since(after).as_nanos()),
            progress.arrived_by.duration_since(at).as_nanos(),
        )
    }
}

impl TryFrom<StoredProgress> for Progress {
    type Error = &'static str;

    fn try_from(
        StoredProgress(at, sequence, before, took): StoredProgress,
    ) -> Result<Self, Self::Error> {
        let at = stored_timestamp(at)?;
        let arrived_after = before
            .map(|before| {
                at.checked_sub(stored_duration(before)?)
                    .map_err(|_| TIMESTAMP_OUT_OF_RANGE)
            })
            .transpose()?;
        let arrived_by = at
            .checked_add(stored_duration(took)?)
            .map_err(|_| TIMESTAMP_OUT_OF_RANGE)?;
        Ok(Self {
            at,
            sequence,
            arrived_after,
            arrived_by,
        })
    }
}

const TIMESTAMP_OUT_OF_RANGE: &str = "a stored timestamp is out of range";

/// A stored timestamp, in nanoseconds since the Unix epoch.
fn stored_timestamp(nanos: i128) -> Result<Timestamp, &'static str> {
    Timestamp::from_nanosecond(nanos).map_err(|_| TIMESTAMP_OUT_OF_RANGE)
}

/// A stored duration, in nanoseconds.
fn stored_duration(nanos: i128) -> Result<SignedDuration, &'static str> {
    SignedDuration::try_from_nanos_i128(nanos).ok_or("a stored duration is out of range")
}

/// The newest sequence went backwards: an encoder restart or a failover to another pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restart {
    pub at: Timestamp,
    pub from: u64,
    pub to: u64,
}

/// A read whose newest segment was older than the newest already seen, taken for a copy of
/// the playlist as an earlier read saw it: DNS round robin over CDN edges whose caches refill
/// at different times hands out such copies on a healthy stream. Not a restart; the checks
/// ignore what it lists, since it shows the past, not the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleCopy {
    /// Start of the read.
    pub at: Timestamp,
    /// Its newest segment.
    pub newest: u64,
    /// How many segments that is behind the newest already seen.
    pub behind: u64,
}

/// A timeline break the playlist signalled, across which its timestamps jumped by more than
/// [`Thresholds::timeline_jump_tolerance_for`]: the live edge's measurement started afresh at
/// the read that first listed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineStep {
    /// Start of the read that first listed the segment after the break.
    pub at: Timestamp,
    /// Sequence number of the first segment after the break.
    pub sequence: u64,
    /// How far the timestamps jumped: negative when the clock stepped back.
    pub jump: SignedDuration,
}

/// Why the live edge's measurement last started afresh at a read that listed new segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineReset {
    /// The playlist signalled a timeline break across which its timestamps jumped.
    Step(TimelineStep),
    /// The read could not show whether the timestamps jump before some of the segments it
    /// listed first.
    Unseen(UnseenSegments),
}

impl TimelineReset {
    /// Start of the read that started the measurement afresh.
    pub fn at(&self) -> Timestamp {
        match self {
            Self::Step(step) => step.at,
            Self::Unseen(unseen) => unseen.at,
        }
    }
}

/// Segments that reached the playlist after one successful read, before which the next one
/// could not show whether the timestamps jump: it no longer listed what came before them (the
/// window moved past, or an HLS delta update skipped them). The live edge's measurement
/// started afresh at that read, since a clock step there cannot be ruled out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnseenSegments {
    /// Start of the next successful read after they reached the playlist, which started the
    /// measurement afresh.
    pub at: Timestamp,
    /// Sequence numbers of the first and last of them.
    pub first: u64,
    pub last: u64,
}

/// The live-edge lag of one successful read, or why it could not be measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LagReading {
    /// `lag` is the read's completion time minus the end of the newest segment. Negative when
    /// the playlist's timestamps run ahead of the clock.
    Measured { at: Timestamp, lag: SignedDuration },
    /// The playlist carries no usable `EXT-X-PROGRAM-DATE-TIME`.
    NoTimestamps,
    /// The agent's clock offset is unknown or too large for the lag to mean anything.
    ClockUntrusted { offset: Option<SignedDuration> },
}

/// Stored as `[at, lag, first_seen_within]` in nanoseconds, `at` since the Unix epoch and the
/// last `null` when unset, for the reason [`StoredProgress`] gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "StoredLagSample", try_from = "StoredLagSample")]
pub struct LagSample {
    pub at: Timestamp,
    pub lag: SignedDuration,
    /// Set when this read was the first to list its newest segment: the time from
    /// [`Progress::arrived_after`] to the end of this read. Behind one cache that starts at
    /// the latest earlier read that listed the newest segment then known (and so not this
    /// one; a stale copy in between does not count), and behind copies out of step at the
    /// oldest a copy may be before this read. The copy read refreshed within it, taking this
    /// segment as the origin's newest, so it bounds how much of the lag is the playlist's
    /// staleness rather than the stream's.
    pub first_seen_within: Option<SignedDuration>,
}

/// [`LagSample`] as stored.
#[derive(Serialize, Deserialize)]
struct StoredLagSample(i128, i128, Option<i128>);

impl From<LagSample> for StoredLagSample {
    fn from(sample: LagSample) -> Self {
        Self(
            sample.at.as_nanosecond(),
            sample.lag.as_nanos(),
            sample.first_seen_within.map(|within| within.as_nanos()),
        )
    }
}

impl TryFrom<StoredLagSample> for LagSample {
    type Error = &'static str;

    fn try_from(StoredLagSample(at, lag, within): StoredLagSample) -> Result<Self, Self::Error> {
        Ok(Self {
            at: stored_timestamp(at)?,
            lag: stored_duration(lag)?,
            first_seen_within: within.map(stored_duration).transpose()?,
        })
    }
}

/// Runs over sampled segment downloads.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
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
    #[serde(with = "ratio")]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingSegment {
    pub sequence: u64,
    pub failure: FetchFailure,
}

/// The recent past of the ladder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// How a speed ratio is kept in the state's memory. A timed-out download counts as infinitely
/// slow, and JSON has no infinity (serde_json writes it as `null`, which would read back as
/// "not timed"), so infinity is written as the word `"infinity"`. Ratios are download time over
/// a positive duration, so no other value that is not a finite number arises.
mod ratio {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum Stored {
        Finite(f64),
        Word(String),
    }

    const INFINITY: &str = "infinity";

    #[allow(
        clippy::ref_option,
        reason = "serde's `with` hands the field over by reference"
    )]
    pub(super) fn serialize<S: Serializer>(ratio: &Option<f64>, s: S) -> Result<S::Ok, S::Error> {
        match ratio {
            None => s.serialize_none(),
            Some(value) if value.is_finite() => s.serialize_some(&Stored::Finite(*value)),
            Some(_) => s.serialize_some(&Stored::Word(INFINITY.to_owned())),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
        match Option::<Stored>::deserialize(d)? {
            None => Ok(None),
            Some(Stored::Finite(value)) => Ok(Some(value)),
            Some(Stored::Word(word)) if word == INFINITY => Ok(Some(f64::INFINITY)),
            Some(Stored::Word(_)) => Err(serde::de::Error::custom(
                "a speed ratio is a number or \"infinity\"",
            )),
        }
    }
}
