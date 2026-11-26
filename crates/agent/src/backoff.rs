//! Retry waits: exponential, capped, with jitter so a fleet of agents that lost the control
//! plane together does not come back in step.

use std::time::Duration;

#[derive(Debug, Clone)]
pub(crate) struct Backoff {
    base: Duration,
    max: Duration,
    step: Duration,
}

impl Backoff {
    pub(crate) fn new(base: Duration, max: Duration) -> Self {
        let base = base.max(Duration::from_millis(1));
        Self {
            base,
            max: max.max(base),
            step: base,
        }
    }

    /// The next wait: between half the current step and all of it, chosen at random; then the
    /// step doubles, up to the cap.
    pub(crate) fn next_wait(&mut self) -> Duration {
        let step = self.step;
        self.step = self.step.saturating_mul(2).min(self.max);
        let half = step / 2;
        half + spread(step - half)
    }

    /// Back to the first step, after a success.
    pub(crate) fn reset(&mut self) {
        self.step = self.base;
    }
}

/// A random duration from zero to `range`. Without randomness (the system refused it) the
/// whole range: waits are then plain exponential, which is safe, only less spread.
fn spread(range: Duration) -> Duration {
    let Ok(random) = getrandom::u64() else {
        return range;
    };
    let nanos = u64::try_from(range.as_nanos()).unwrap_or(u64::MAX);
    match nanos.checked_add(1) {
        Some(modulus) => Duration::from_nanos(random % modulus),
        None => Duration::from_nanos(random),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_double_up_to_the_cap_with_jitter_in_the_upper_half() {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(30));
        let steps = [1, 2, 4, 8, 16, 30, 30];
        for step in steps {
            let step = Duration::from_secs(step);
            let wait = backoff.next_wait();
            assert!(wait >= step / 2 && wait <= step, "{wait:?} for {step:?}");
        }
        backoff.reset();
        let wait = backoff.next_wait();
        assert!(wait <= Duration::from_secs(1), "{wait:?}");
    }

    #[test]
    fn a_zero_base_still_waits_and_a_cap_below_the_base_is_the_base() {
        let mut backoff = Backoff::new(Duration::ZERO, Duration::ZERO);
        assert!(backoff.next_wait() <= Duration::from_millis(1));
        assert_eq!(backoff.max, Duration::from_millis(1));
    }
}
