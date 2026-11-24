//! The stream's media clock: where the stream's own time stands at each moment.
//!
//! Without a drift it is the wall clock. A drift applied or replaced starts a piece that runs
//! at its rate from where the clock stood, and a drift cleared starts one back on the wall
//! clock (the catch-up burst). Earlier pieces stay, so a moment a frozen playlist or a cached
//! copy still shows is read with the rate in force at that moment, never with the one that
//! replaced it: replacing or clearing a drift never moves what a client already saw.
//!
//! Moments, not bare instants, because the control API can change faults several times at
//! one instant (a test clock does not move between calls). A playlist frozen, or a cache
//! filled, at an instant shows the stream as the changes made before it left it, and a change
//! made later at the same instant does not reach back into it.

use jiff::{SignedDuration, Timestamp};

/// A point in a stream's history: a wall-clock instant, and how many fault changes had been
/// made by then. Ordered by the instant, then by the changes, so of two moments at one
/// instant the one taken before a change comes first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Moment {
    pub(crate) at: Timestamp,
    /// The changes made before it, counted from the origin's start.
    pub(crate) changes: u64,
}

impl Moment {
    /// `at`, after every change made at it: what a live playlist shows.
    pub(crate) fn live(at: Timestamp) -> Self {
        Self {
            at,
            changes: u64::MAX,
        }
    }

    /// `at`, before any change made at it: a cache's scheduled fill, which happens as the
    /// instant begins.
    pub(crate) fn opening(at: Timestamp) -> Self {
        Self { at, changes: 0 }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct MediaClock {
    /// In the order they started, which is the order of their `since`.
    pieces: Vec<Piece>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Piece {
    /// The change that started the piece; it shapes the moments after it.
    since: Moment,
    /// The media clock at `since`.
    base: Timestamp,
    pace: Pace,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Pace {
    /// The wall clock itself, after a drift is cleared.
    WallClock,
    /// `rate` seconds of media per second of wall clock: a drift, with `0 < rate < 1`.
    Rate(f64),
}

impl MediaClock {
    /// The media clock at `moment`. Never decreasing from one moment to a later one, and
    /// never ahead of the wall clock.
    pub(crate) fn at(&self, moment: Moment) -> Timestamp {
        let started = self.pieces.partition_point(|piece| piece.since < moment);
        match started
            .checked_sub(1)
            .and_then(|last| self.pieces.get(last))
        {
            Some(piece) => piece.at(moment.at),
            // Before the first piece the clock ran at real speed into that piece's base: the
            // wall clock itself, unless older pieces were forgotten, and those only shaped
            // moments no playlist shows any more.
            None => self.pieces.first().map_or(moment.at, |first| {
                first
                    .base
                    .checked_sub(first.since.at.duration_since(moment.at))
                    .unwrap_or(moment.at)
            }),
        }
    }

    /// A drift of `rate` from the change at `since` on, continuing from where the clock
    /// stands: no jump.
    pub(crate) fn drift(&mut self, rate: f64, since: Moment) {
        let base = self.at(since);
        self.pieces.push(Piece {
            since,
            base,
            pace: Pace::Rate(rate),
        });
    }

    /// The wall clock again after the change at `since`: the media clock catches up with it
    /// at once.
    pub(crate) fn resume(&mut self, since: Moment) {
        self.pieces.push(Piece {
            since,
            base: since.at,
            pace: Pace::WallClock,
        });
    }

    /// Forgets the pieces that only shape moments before `earliest`, the earliest moment a
    /// playlist can still show (views only move forward), so a long run of drifts does not
    /// grow the clock without bound. Readings at `earliest` and after do not change.
    pub(crate) fn forget_before(&mut self, earliest: Moment) {
        // The piece in force at `earliest` stays: it shapes the moments after its start.
        let started = self.pieces.partition_point(|piece| piece.since < earliest);
        self.pieces.drain(..started.saturating_sub(1));
        // A first piece on the wall clock reads the same as no piece at all.
        if self
            .pieces
            .first()
            .is_some_and(|first| first.pace == Pace::WallClock && first.since < earliest)
        {
            self.pieces.remove(0);
        }
    }
}

impl Piece {
    fn at(self, real: Timestamp) -> Timestamp {
        match self.pace {
            Pace::WallClock => real,
            Pace::Rate(rate) => {
                let elapsed = real.duration_since(self.since.at);
                SignedDuration::try_from_secs_f64(elapsed.as_secs_f64() * rate)
                    .ok()
                    .and_then(|scaled| self.base.checked_add(scaled).ok())
                    .unwrap_or(real)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH
            .checked_add(SignedDuration::from_secs(seconds))
            .unwrap()
    }

    fn live(seconds: i64) -> Moment {
        Moment::live(at(seconds))
    }

    /// The `changes`-th change, made at `seconds`.
    fn change(seconds: i64, changes: u64) -> Moment {
        Moment {
            at: at(seconds),
            changes,
        }
    }

    #[test]
    fn moments_order_by_instant_then_by_the_changes_before_them() {
        assert!(change(10, 5) < change(11, 1));
        assert!(Moment::opening(at(10)) < change(10, 1));
        assert!(change(10, 1) < change(10, 2));
        assert!(change(10, 2) < live(10));
        assert!(live(10) < Moment::opening(at(11)));
    }

    #[test]
    fn without_a_drift_the_media_clock_is_the_wall_clock() {
        let clock = MediaClock::default();
        assert_eq!(clock.at(live(0)), at(0));
        assert_eq!(clock.at(live(12_345)), at(12_345));
    }

    #[test]
    fn a_drift_slows_the_media_clock_continuously() {
        let mut clock = MediaClock::default();
        clock.drift(0.5, change(100, 1));
        assert_eq!(clock.at(live(100)), at(100));
        assert_eq!(clock.at(live(140)), at(120));
        // Before it was applied, the wall clock.
        assert_eq!(clock.at(live(99)), at(99));
        let mut previous = clock.at(live(0));
        for second in 0..1_000 {
            let media = clock.at(live(second));
            assert!(media >= previous && media <= at(second), "{second}");
            previous = media;
        }
    }

    #[test]
    fn replacing_a_drift_keeps_the_old_rate_for_the_moments_before_it() {
        // Half speed from 0, a quarter from 20: at 10 the stream stood at 5, and it still does.
        let mut clock = MediaClock::default();
        clock.drift(0.5, change(0, 1));
        assert_eq!(clock.at(live(10)), at(5));
        clock.drift(0.25, change(20, 2));
        assert_eq!(clock.at(live(10)), at(5));
        assert_eq!(clock.at(live(20)), at(10));
        assert_eq!(clock.at(live(60)), at(20));
    }

    #[test]
    fn clearing_a_drift_catches_up_at_once_and_keeps_the_moments_before_it() {
        let mut clock = MediaClock::default();
        clock.drift(0.5, change(0, 1));
        clock.resume(change(40, 2));
        assert_eq!(clock.at(live(10)), at(5));
        // Just before the clear the stream stands where the drift left it; just after, on the
        // wall clock.
        assert_eq!(clock.at(change(40, 2)), at(20));
        assert_eq!(clock.at(live(40)), at(40));
        assert_eq!(clock.at(live(50)), at(50));
    }

    #[test]
    fn a_moment_taken_before_a_change_at_the_same_instant_keeps_its_reading() {
        // A playlist frozen at 10 after the first change; then a drift replaced, cleared and
        // applied again, all at 10.
        let mut clock = MediaClock::default();
        clock.drift(0.5, change(0, 1));
        let frozen = change(10, 2);
        assert_eq!(clock.at(frozen), at(5));
        clock.drift(0.25, change(10, 3));
        assert_eq!(clock.at(frozen), at(5));
        assert_eq!(clock.at(live(10)), at(5));
        clock.resume(change(10, 4));
        assert_eq!(clock.at(frozen), at(5));
        assert_eq!(clock.at(live(10)), at(10));
        clock.drift(0.1, change(10, 5));
        assert_eq!(clock.at(frozen), at(5));
        // A tenth of real speed from where the clear left the stream.
        assert_eq!(clock.at(live(20)), at(11));
    }

    #[test]
    fn forgetting_old_pieces_changes_no_reading_from_the_earliest_view_on() {
        let mut clock = MediaClock::default();
        let changes = [
            (0, Some(0.5)),
            (20, Some(0.25)),
            (30, None),
            (45, Some(0.9)),
            (60, None),
            (60, Some(0.5)),
            (70, Some(0.3)),
        ];
        for (number, (second, rate)) in (1..).zip(changes) {
            match rate {
                Some(rate) => clock.drift(rate, change(second, number)),
                None => clock.resume(change(second, number)),
            }
        }
        let mut views = vec![Moment::opening(at(60)), change(60, 5), change(60, 6)];
        views.extend((0..200).map(live));
        for earliest in views.clone() {
            let mut forgetful = clock.clone();
            forgetful.forget_before(earliest);
            for view in views.iter().filter(|view| **view >= earliest) {
                assert_eq!(
                    forgetful.at(*view),
                    clock.at(*view),
                    "earliest {earliest:?}, at {view:?}"
                );
            }
        }
        // Once only the wall clock is left, nothing is kept.
        let mut cleared = MediaClock::default();
        cleared.drift(0.5, change(0, 1));
        cleared.resume(change(10, 2));
        cleared.forget_before(live(11));
        assert_eq!(cleared, MediaClock::default());
    }
}
