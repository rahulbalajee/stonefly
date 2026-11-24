//! Where a stream's segments fall on the wall clock, and where its discontinuities are.
//!
//! Segment `n` covers `[epoch + n * d, epoch + (n + 1) * d)` and is listed once it is
//! complete, and the wraps of looping media are discontinuities: pure functions of the clock,
//! so a restarted origin serves the same playlist at the same moment. The one other kind of
//! discontinuity is a signalled step of the encoder's clock ([`ClockSteps`]), which is fault
//! history and lives in process memory with the faults.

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

/// The steps of the encoder's clock that signalled `pdt_skew` faults made, oldest first: from
/// segment `from` on, timestamps run `offset` off the timeline (until the next step), and
/// segment `from` carries `EXT-X-DISCONTINUITY`. Kept for as long as the origin runs, because
/// `EXT-X-DISCONTINUITY-SEQUENCE` counts every step a playlist has left behind; each takes a
/// few bytes and only a control API call makes one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ClockSteps {
    steps: Vec<ClockStep>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClockStep {
    from: u64,
    offset: SignedDuration,
}

impl ClockSteps {
    /// The encoder's clock runs `offset` off the timeline from segment `from` on: the segment
    /// being produced when the change is made, which never goes back, so every segment a
    /// playlist has listed keeps its timestamp. A change back to the offset already in force is
    /// no step. Two changes while one segment is produced make one step, the later offset
    /// winning; one that undoes the other leaves none, since no segment was produced on the
    /// stepped clock.
    pub(crate) fn step(&mut self, from: u64, offset: SignedDuration) {
        while self.steps.last().is_some_and(|last| last.from >= from) {
            self.steps.pop();
        }
        if self.offset(from) != offset {
            self.steps.push(ClockStep { from, offset });
        }
    }

    /// How far segment `index` is stamped off the timeline.
    pub(crate) fn offset(&self, index: u64) -> SignedDuration {
        self.steps
            .iter()
            .rev()
            .find(|step| step.from <= index)
            .map_or(SignedDuration::ZERO, |step| step.offset)
    }

    /// Whether segment `index` carries `EXT-X-DISCONTINUITY`: a wrap of looping media or the
    /// first segment of a step.
    pub(crate) fn tagged(&self, wraps: Discontinuities, index: u64) -> bool {
        wraps.has(index) || self.steps.iter().any(|step| step.from == index)
    }

    /// `EXT-X-DISCONTINUITY-SEQUENCE` of a playlist whose first segment is `first`: the wraps
    /// and the steps on segments before it, a step on a wrap counted once, as its one tag is.
    pub(crate) fn sequence(&self, wraps: Discontinuities, first: u64) -> u64 {
        let steps = self
            .steps
            .iter()
            .filter(|step| step.from < first && !wraps.has(step.from))
            .count();
        wraps
            .before(first)
            .saturating_add(u64::try_from(steps).unwrap_or(u64::MAX))
    }
}

/// The wraps of looping media, whose timestamps restart there: segments that carry
/// `EXT-X-DISCONTINUITY` whatever faults do. Faults leave no seam behind, because a seam kept
/// in memory would be lost on a restart and the next playlist would show a lower
/// `EXT-X-DISCONTINUITY-SEQUENCE`, which RFC 8216 section 6.2.2 forbids. The exception is the
/// fault that exists to make one, a signalled clock step ([`ClockSteps`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Discontinuities {
    /// Media that repeats every `loop_length` segments restarts its timestamps there.
    loop_length: Option<u64>,
}

impl Discontinuities {
    pub(crate) fn new(loop_length: Option<u64>) -> Self {
        Self {
            loop_length: loop_length.filter(|length| *length > 0),
        }
    }

    /// Whether segment `index` carries `EXT-X-DISCONTINUITY`.
    pub(crate) fn has(self, index: u64) -> bool {
        self.loop_length
            .is_some_and(|length| index > 0 && index.is_multiple_of(length))
    }

    /// `EXT-X-DISCONTINUITY-SEQUENCE` of a playlist whose first segment is `first`: the
    /// discontinuities on segments before it (RFC 8216 section 6.2.2).
    pub(crate) fn before(self, first: u64) -> u64 {
        match self.loop_length {
            // Wraps sit at length, 2 x length, and so on; segment 0 starts the stream.
            Some(length) => first.saturating_sub(1) / length,
            None => 0,
        }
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
    fn a_clock_step_tags_its_first_segment_and_moves_the_ones_after_it() {
        let back = SignedDuration::from_secs(-60);
        let mut steps = ClockSteps::default();
        steps.step(10, back);
        steps.step(20, SignedDuration::ZERO);
        let offsets: Vec<i64> = [9, 10, 19, 20]
            .into_iter()
            .map(|index| steps.offset(index).as_secs())
            .collect();
        assert_eq!(offsets, [0, -60, -60, 0]);
        let none = Discontinuities::new(None);
        let tagged: Vec<u64> = (0..30).filter(|index| steps.tagged(none, *index)).collect();
        assert_eq!(tagged, [10, 20]);
        let sequence: Vec<u64> = [10, 11, 20, 21]
            .into_iter()
            .map(|first| steps.sequence(none, first))
            .collect();
        assert_eq!(sequence, [0, 1, 1, 2]);
    }

    #[test]
    fn a_step_on_a_wrap_is_one_discontinuity() {
        let looping = Discontinuities::new(Some(8));
        let mut steps = ClockSteps::default();
        steps.step(16, SignedDuration::from_secs(5));
        assert!(steps.tagged(looping, 16));
        assert_eq!(steps.sequence(looping, 17), looping.before(17));
        assert_eq!(steps.sequence(looping, 17), 2);
    }

    #[test]
    fn changes_while_one_segment_is_produced_make_at_most_one_step() {
        let mut steps = ClockSteps::default();
        steps.step(10, SignedDuration::from_secs(-60));
        steps.step(10, SignedDuration::from_secs(-30));
        assert_eq!(steps.offset(10), SignedDuration::from_secs(-30));
        // Undone before the segment completes: no segment was stamped on the stepped clock.
        steps.step(10, SignedDuration::ZERO);
        assert_eq!(steps, ClockSteps::default());
        // The offset already in force is no step either.
        steps.step(12, SignedDuration::ZERO);
        assert_eq!(steps, ClockSteps::default());
        steps.step(12, SignedDuration::from_secs(7));
        steps.step(15, SignedDuration::from_secs(7));
        assert_eq!(steps.sequence(Discontinuities::new(None), 100), 1);
    }

    #[test]
    fn the_discontinuity_sequence_never_decreases_as_the_window_slides() {
        let looping = Discontinuities::new(Some(16));
        let mut previous = 0;
        for first in 0..1_000 {
            let sequence = looping.before(first);
            assert!(sequence >= previous, "{first}");
            previous = sequence;
        }
        assert_eq!(Discontinuities::new(Some(0)), Discontinuities::new(None));
    }
}
