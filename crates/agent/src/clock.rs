//! The agent's clock offset: its clock minus the server's (ADR 0013).
//!
//! Observations carry the agent's timestamps, and the live-edge check judges lag only while the
//! offset is within the probe profile's `clock_offset_max` (1 s), so a drifting agent clock (a
//! Docker VM after the host slept) reads `unknown` instead of a stream falling behind.
//!
//! Every answer of the agent listener carries `server_time`, stamped as the server answers. For
//! an answer given at once the classic midpoint rule holds (NTP's: the agent's clock halfway
//! through the exchange, minus the server's). The assignments long poll is different: the
//! server holds it up to 25 s and stamps `server_time` when it lets go, so the midpoint of a
//! held poll is off by half the hold. What follows the stamp is only the answer's trip back, so
//! the estimate is the receipt time less half the shortest round trip seen, the trip back of an
//! exchange that waited for nothing. For an answer given at once that is the midpoint rule
//! exactly; for a held poll it is off by no more than the difference between the trips there
//! and back.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use jiff::{SignedDuration, Timestamp};

/// The latest measured offset, shared by the poll loop that measures it and the uploader and
/// the polls that report it. `None` until the first answer.
#[derive(Debug, Clone, Default)]
pub struct ClockOffset(Arc<Mutex<Option<SignedDuration>>>);

impl ClockOffset {
    pub fn get(&self) -> Option<SignedDuration> {
        *lock(&self.0)
    }

    /// As the poll's `clock_offset_ms` query parameter sends it.
    pub fn millis(&self) -> Option<i64> {
        self.get()
            .map(|offset| i64::try_from(offset.as_millis()).unwrap_or(i64::MAX))
    }

    pub fn set(&self, offset: SignedDuration) {
        *lock(&self.0) = Some(offset);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding this lock cannot leave the value half written: it is one Copy.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One answer of the server, timed on the agent's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exchange {
    /// When the request left, on the agent's clock.
    pub sent: Timestamp,
    /// When the answer arrived, on the agent's clock.
    pub received: Timestamp,
    /// The server's clock when it answered.
    pub server_time: Timestamp,
}

/// Turns exchanges into offsets (see the module documentation).
#[derive(Debug, Clone, Default)]
pub struct OffsetEstimator {
    shortest_round_trip: Option<SignedDuration>,
}

impl OffsetEstimator {
    /// The offset one exchange shows, remembering its round trip if it is the shortest yet.
    pub fn observe(&mut self, exchange: Exchange) -> SignedDuration {
        // A clock stepped back mid-request makes the difference negative: no time passed.
        let round_trip = exchange
            .received
            .duration_since(exchange.sent)
            .max(SignedDuration::ZERO);
        let shortest = self
            .shortest_round_trip
            .map_or(round_trip, |shortest| shortest.min(round_trip));
        self.shortest_round_trip = Some(shortest);
        let trip_back = shortest / 2;
        exchange
            .received
            .duration_since(exchange.server_time)
            .saturating_sub(trip_back)
    }

    pub fn shortest_round_trip(&self) -> Option<SignedDuration> {
        self.shortest_round_trip
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;

    fn at(seconds: f64) -> Timestamp {
        Timestamp::constant(1_800_000_000, 0)
            .checked_add(SignedDuration::from_secs_f64(seconds))
            .unwrap()
    }

    fn ms(millis: i64) -> SignedDuration {
        SignedDuration::from_millis(millis)
    }

    #[test]
    fn an_answer_given_at_once_is_judged_at_the_midpoint() {
        let mut estimator = OffsetEstimator::default();
        // The agent's clock runs 3 s ahead; the answer took 40 ms there and back.
        let offset = estimator.observe(Exchange {
            sent: at(3.0),
            received: at(3.040),
            server_time: at(0.020),
        });
        assert_eq!(offset, ms(3_000));
        assert_eq!(estimator.shortest_round_trip(), Some(ms(40)));
    }

    #[test]
    fn a_held_poll_is_judged_by_its_receipt_not_its_midpoint() {
        let mut estimator = OffsetEstimator::default();
        // Registration: answered at once, 20 ms round trip, clocks agree.
        assert_eq!(
            estimator.observe(Exchange {
                sent: at(0.0),
                received: at(0.020),
                server_time: at(0.010),
            }),
            ms(0)
        );
        // A poll held 25 s: the server stamps its answer as it lets go, 10 ms before it arrives.
        let offset = estimator.observe(Exchange {
            sent: at(1.0),
            received: at(26.010),
            server_time: at(26.0),
        });
        assert_eq!(offset, ms(0));
        // The midpoint rule would have read the hold as a 12.5 s offset.
        assert_eq!(estimator.shortest_round_trip(), Some(ms(20)));
    }

    #[test]
    fn a_skewed_clock_is_measured_through_a_held_poll() {
        let mut estimator = OffsetEstimator::default();
        estimator.observe(Exchange {
            sent: at(10.0),
            received: at(10.030),
            server_time: at(0.015),
        });
        // The agent's clock has since drifted to 12 s behind: it reads 12 s less than it should.
        let offset = estimator.observe(Exchange {
            sent: at(8.0),
            received: at(33.015),
            server_time: at(45.0),
        });
        assert_eq!(offset, ms(-12_000));
    }

    #[test]
    fn a_clock_stepped_back_mid_request_counts_as_no_time() {
        let mut estimator = OffsetEstimator::default();
        let offset = estimator.observe(Exchange {
            sent: at(5.0),
            received: at(4.0),
            server_time: at(4.0),
        });
        assert_eq!(offset, ms(0));
        assert_eq!(estimator.shortest_round_trip(), Some(SignedDuration::ZERO));
    }

    #[test]
    fn the_shared_offset_reads_back_in_milliseconds() {
        let offset = ClockOffset::default();
        assert_eq!(offset.get(), None);
        assert_eq!(offset.millis(), None);
        let shared = offset.clone();
        shared.set(ms(-1_250));
        assert_eq!(offset.get(), Some(ms(-1_250)));
        assert_eq!(offset.millis(), Some(-1_250));
    }
}
