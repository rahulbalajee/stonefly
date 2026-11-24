//! Where a stream's segments fall on the wall clock, and where its discontinuities are.
//!
//! The timeline is a pure function of the clock. Segment `n` covers
//! `[epoch + n * d, epoch + (n + 1) * d)` and is listed once it is complete, so a restarted
//! origin, or a second replica, serves the same playlist at the same moment.

use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};

/// The segment clock of one stream: an epoch and a segment duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeline {
    epoch: Timestamp,
    segment: SignedDuration,
}

impl Timeline {
    /// `None` unless `segment` is positive: a zero or negative segment cannot pace a stream.
    pub fn new(epoch: Timestamp, segment: SignedDuration) -> Option<Self> {
        segment.is_positive().then_some(Self { epoch, segment })
    }

    pub fn epoch(&self) -> Timestamp {
        self.epoch
    }

    pub fn segment_duration(&self) -> SignedDuration {
        self.segment
    }

    /// `EXT-X-TARGETDURATION`: the segment duration rounded up to whole seconds.
    pub fn target_duration(&self) -> u64 {
        let nanos = self.segment.as_nanos();
        let seconds = nanos / NANOS_PER_SECOND + i128::from(nanos % NANOS_PER_SECOND != 0);
        u64::try_from(seconds).unwrap_or(u64::MAX)
    }

    /// How many segments are complete at `at`: `floor((at - epoch) / d)`, zero before the
    /// epoch. It is also the sequence number of the segment being recorded at `at`.
    pub fn completed(&self, at: Timestamp) -> u64 {
        let elapsed = at.as_nanosecond() - self.epoch.as_nanosecond();
        if elapsed <= 0 {
            return 0;
        }
        u64::try_from(elapsed / self.segment.as_nanos()).unwrap_or(u64::MAX)
    }

    /// The newest complete segment at `at`; `None` until the first one completes.
    pub fn newest(&self, at: Timestamp) -> Option<u64> {
        self.completed(at).checked_sub(1)
    }

    /// When segment `index` starts. `None` beyond the range of time jiff represents.
    pub fn start_of(&self, index: u64) -> Option<Timestamp> {
        let offset = self.segment.as_nanos().checked_mul(i128::from(index))?;
        let nanos = self.epoch.as_nanosecond().checked_add(offset)?;
        Timestamp::from_nanosecond(nanos).ok()
    }
}

const NANOS_PER_SECOND: i128 = 1_000_000_000;

/// The segments that carry `EXT-X-DISCONTINUITY`: every wrap of looping media, whose
/// timestamps restart, and the seams faults leave behind (a stall cleared).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Discontinuities {
    /// Media that repeats every `loop_length` segments restarts its timestamps there.
    loop_length: Option<u64>,
    /// Seams from faults, by timeline index.
    events: BTreeSet<u64>,
    /// Seams from faults that were dropped from `events` once far behind every window, and
    /// were not on a loop wrap (so they are not counted twice).
    retired: u64,
}

impl Discontinuities {
    pub(crate) fn new(loop_length: Option<u64>) -> Self {
        Self {
            loop_length: loop_length.filter(|length| *length > 0),
            events: BTreeSet::new(),
            retired: 0,
        }
    }

    /// Marks segment `index` as starting after a discontinuity.
    pub(crate) fn mark(&mut self, index: u64) {
        self.events.insert(index);
    }

    /// Whether segment `index` carries `EXT-X-DISCONTINUITY`.
    pub(crate) fn has(&self, index: u64) -> bool {
        self.is_wrap(index) || self.events.contains(&index)
    }

    /// `EXT-X-DISCONTINUITY-SEQUENCE` of a playlist whose first segment is `first`: the
    /// discontinuities on segments before it (RFC 8216 section 6.2.2).
    pub(crate) fn before(&self, first: u64) -> u64 {
        let wraps = match self.loop_length {
            // Wraps sit at length, 2 x length, and so on; segment 0 starts the stream.
            Some(length) => first.saturating_sub(1) / length,
            None => 0,
        };
        let seams = self
            .events
            .range(..first)
            .filter(|index| !self.is_wrap(**index))
            .count();
        wraps
            .saturating_add(u64::try_from(seams).unwrap_or(u64::MAX))
            .saturating_add(self.retired)
    }

    /// Folds the seams before `index` into a count, so the set stays small however many
    /// faults a soak test clears. Answers for playlists starting at or after `index` do not
    /// change.
    pub(crate) fn retire_before(&mut self, index: u64) {
        let kept = self.events.split_off(&index);
        let retired = std::mem::replace(&mut self.events, kept);
        let counted = retired.iter().filter(|seam| !self.is_wrap(**seam)).count();
        self.retired = self
            .retired
            .saturating_add(u64::try_from(counted).unwrap_or(u64::MAX));
    }

    fn is_wrap(&self, index: u64) -> bool {
        self.loop_length
            .is_some_and(|length| index > 0 && index.is_multiple_of(length))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: SignedDuration = SignedDuration::from_secs(4);

    fn epoch() -> Timestamp {
        "2026-01-01T00:00:00Z".parse().unwrap()
    }

    fn timeline() -> Timeline {
        Timeline::new(epoch(), D).unwrap()
    }

    fn at(offset: SignedDuration) -> Timestamp {
        epoch().checked_add(offset).unwrap()
    }

    #[test]
    fn a_segment_is_listed_once_it_is_complete() {
        let timeline = timeline();
        assert_eq!(timeline.completed(epoch()), 0);
        assert_eq!(timeline.newest(epoch()), None);
        assert_eq!(timeline.completed(at(D - SignedDuration::from_nanos(1))), 0);
        assert_eq!(timeline.completed(at(D)), 1);
        assert_eq!(timeline.newest(at(D)), Some(0));
        assert_eq!(
            timeline.completed(at(SignedDuration::from_millis(42_000))),
            10
        );
        assert_eq!(
            timeline.newest(at(SignedDuration::from_millis(42_000))),
            Some(9)
        );
    }

    #[test]
    fn before_the_epoch_nothing_is_complete() {
        let timeline = timeline();
        assert_eq!(timeline.completed(at(SignedDuration::from_secs(-3600))), 0);
        assert_eq!(timeline.newest(at(SignedDuration::from_secs(-3600))), None);
    }

    #[test]
    fn segments_start_on_multiples_of_the_duration_from_the_epoch() {
        let timeline = timeline();
        assert_eq!(timeline.start_of(0), Some(epoch()));
        assert_eq!(
            timeline.start_of(10),
            Some(at(SignedDuration::from_secs(40)))
        );
        // Consistent with `completed`: segment n is complete exactly when n + 1 have finished.
        let start = timeline.start_of(123).unwrap();
        assert_eq!(timeline.completed(start), 123);
    }

    #[test]
    fn far_future_indices_do_not_panic() {
        let timeline = timeline();
        assert_eq!(timeline.start_of(u64::MAX), None);
        assert!(timeline.completed(Timestamp::MAX) > 0);
    }

    #[test]
    fn target_duration_rounds_the_segment_duration_up() {
        let cases = [(4_000, 4), (1_500, 2), (6_006, 7), (2_000, 2), (500, 1)];
        for (millis, target) in cases {
            let timeline = Timeline::new(epoch(), SignedDuration::from_millis(millis)).unwrap();
            assert_eq!(timeline.target_duration(), target, "{millis} ms");
        }
    }

    #[test]
    fn a_segment_duration_must_be_positive() {
        assert!(Timeline::new(epoch(), SignedDuration::ZERO).is_none());
        assert!(Timeline::new(epoch(), SignedDuration::from_secs(-4)).is_none());
    }

    #[test]
    fn two_timelines_from_the_same_settings_agree_at_every_instant() {
        // What restarts and replicas rely on: nothing but the clock decides the sequence.
        let first = timeline();
        let second = Timeline::new(epoch(), D).unwrap();
        for seconds in [0, 3, 4, 5, 3_999, 86_400 * 365] {
            let now = at(SignedDuration::from_secs(seconds));
            assert_eq!(first.completed(now), second.completed(now));
        }
    }

    #[test]
    fn without_loops_or_seams_there_are_no_discontinuities() {
        let none = Discontinuities::new(None);
        assert!(!none.has(0));
        assert!(!none.has(15));
        assert_eq!(none.before(1_000), 0);
    }

    #[test]
    fn looping_media_has_a_discontinuity_at_every_wrap_but_the_first_segment() {
        let looping = Discontinuities::new(Some(3));
        let tagged: Vec<u64> = (0..10).filter(|index| looping.has(*index)).collect();
        assert_eq!(tagged, [3, 6, 9]);
        // The playlist starting at a tagged segment still shows the tag, so that one is not
        // counted yet; it is once the segment slides out.
        let sequence: Vec<u64> = (0..8).map(|first| looping.before(first)).collect();
        assert_eq!(sequence, [0, 0, 0, 0, 1, 1, 1, 2]);
    }

    #[test]
    fn seams_add_to_wraps_and_a_seam_on_a_wrap_counts_once() {
        let mut discontinuities = Discontinuities::new(Some(3));
        discontinuities.mark(5);
        discontinuities.mark(6);
        assert!(discontinuities.has(5));
        // Wraps at 3 and 6, seams at 5 and 6: three distinct tagged segments before 7.
        assert_eq!(discontinuities.before(7), 3);
        assert_eq!(discontinuities.before(6), 2);
    }

    #[test]
    fn retiring_old_seams_keeps_every_later_answer() {
        let mut discontinuities = Discontinuities::new(Some(4));
        for seam in [2, 5, 8, 11, 13] {
            discontinuities.mark(seam);
        }
        let before: Vec<u64> = (11..20)
            .map(|first| discontinuities.before(first))
            .collect();
        let tags: Vec<bool> = (11..20).map(|index| discontinuities.has(index)).collect();
        discontinuities.retire_before(11);
        let after: Vec<u64> = (11..20)
            .map(|first| discontinuities.before(first))
            .collect();
        let tags_after: Vec<bool> = (11..20).map(|index| discontinuities.has(index)).collect();
        assert_eq!(before, after);
        assert_eq!(tags, tags_after);
        assert_eq!(discontinuities.events.len(), 2, "{discontinuities:?}");
    }
}
