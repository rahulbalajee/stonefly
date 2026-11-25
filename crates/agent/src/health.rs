//! What the agent's readiness says: registered, polling, not stopping; and its liveness:
//! whether every part it cannot work without is still running.
//!
//! The operations port serves it as `/readyz`. An agent that cannot reach the control plane
//! keeps probing (its sessions run on), but its reports cannot land and the server will soon
//! count it dead, so it is not ready: Kubernetes then shows the pod as the one in trouble.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

#[derive(Debug, Clone, Default)]
pub struct Health(Arc<Inner>);

#[derive(Debug, Default)]
struct Inner {
    stopping: AtomicBool,
    state: Mutex<State>,
}

/// The answer `/livez` gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Liveness {
    Alive,
    /// A part of the agent it cannot work without has ended, with why.
    Broken(String),
}

#[derive(Debug, Default)]
struct State {
    registered: bool,
    last_poll: Option<Instant>,
    /// Whether the latest poll that ended was answered (not failed).
    answered_last: bool,
    /// A poll is in flight that went out right after an answer.
    held: bool,
    liveness: Option<Duration>,
    last_error: Option<String>,
    /// Why a part the agent cannot work without ended, the first time one did.
    broken: Option<String>,
}

/// The answer `/readyz` gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    NotReady(String),
}

impl Health {
    pub fn registered(&self, liveness: Duration) {
        let mut state = self.lock();
        state.registered = true;
        state.liveness = Some(liveness);
    }

    /// An assignments poll went out. Right after an answer it counts as contact while it is
    /// held: the server has the request and answers it within its hold, so readiness does not
    /// lapse during a quiet hold longer than the liveness timeout. One that never comes back
    /// stops counting when it times out and fails; one sent after a failure counts only once
    /// it is answered.
    pub fn poll_sent(&self) {
        let mut state = self.lock();
        state.held = state.answered_last;
    }

    /// An assignments poll was answered.
    pub fn polled(&self) {
        let mut state = self.lock();
        state.last_poll = Some(Instant::now());
        state.answered_last = true;
        state.held = false;
        state.last_error = None;
    }

    /// A call to the control plane failed, with why (never a secret: control errors hold
    /// none).
    pub fn failed(&self, reason: String) {
        let mut state = self.lock();
        state.answered_last = false;
        state.held = false;
        state.last_error = Some(reason);
    }

    /// A part the agent cannot work without (the assignments poll, the supervisor, the
    /// uploader) ended while it was not stopping.
    pub fn broken(&self, why: String) {
        self.lock().broken.get_or_insert(why);
    }

    /// What `/livez` answers. Only a part of the agent ending makes it fail, never the
    /// control plane being out of reach: the sessions keep probing through an outage, and a
    /// restart would not bring the control plane back.
    pub fn liveness(&self) -> Liveness {
        match &self.lock().broken {
            Some(why) => Liveness::Broken(why.clone()),
            None => Liveness::Alive,
        }
    }

    /// From now on the agent is not ready: it is shutting down.
    pub fn stopping(&self) {
        self.0.stopping.store(true, Ordering::SeqCst);
    }

    pub fn readiness(&self) -> Readiness {
        if let Liveness::Broken(why) = self.liveness() {
            return Readiness::NotReady(why);
        }
        if self.0.stopping.load(Ordering::SeqCst) {
            return Readiness::NotReady("shutting down".to_owned());
        }
        let state = self.lock();
        let why = |what: &str| match &state.last_error {
            Some(error) => format!("{what}: {error}"),
            None => what.to_owned(),
        };
        if !state.registered {
            return Readiness::NotReady(why("not registered with the control plane"));
        }
        let liveness = state.liveness.unwrap_or(Duration::from_secs(15));
        if state.held {
            return Readiness::Ready;
        }
        match state.last_poll {
            Some(at) if at.elapsed() <= liveness => Readiness::Ready,
            Some(_) => Readiness::NotReady(why(&format!(
                "no assignments poll answered for over {} s",
                liveness.as_secs()
            ))),
            None => Readiness::NotReady(why("no assignments poll answered yet")),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Every field is replaced whole, so a panic cannot leave the state half written.
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn ready_only_while_registered_and_polling_in_time() {
        let health = Health::default();
        assert_eq!(
            health.readiness(),
            Readiness::NotReady("not registered with the control plane".to_owned())
        );
        health.failed("the control plane is unavailable: connection refused".to_owned());
        let Readiness::NotReady(reason) = health.readiness() else {
            panic!("ready before registering");
        };
        assert!(reason.contains("connection refused"), "{reason}");

        health.registered(Duration::from_secs(15));
        assert!(matches!(health.readiness(), Readiness::NotReady(_)));
        health.polled();
        assert_eq!(health.readiness(), Readiness::Ready);

        tokio::time::sleep(Duration::from_secs(16)).await;
        let Readiness::NotReady(reason) = health.readiness() else {
            panic!("ready without polls");
        };
        assert!(reason.contains("over 15 s"), "{reason}");

        health.polled();
        assert_eq!(health.readiness(), Readiness::Ready);
        health.clone().stopping();
        assert_eq!(
            health.readiness(),
            Readiness::NotReady("shutting down".to_owned())
        );
    }
}

#[cfg(test)]
mod broken {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_poll_in_flight_after_an_answer_counts_and_one_after_a_failure_does_not() {
        let health = Health::default();
        health.registered(Duration::from_secs(15));
        health.poll_sent();
        assert!(
            matches!(health.readiness(), Readiness::NotReady(_)),
            "the first poll is not answered yet"
        );
        health.polled();
        // The next poll goes out at once and the server holds it longer than the liveness
        // timeout: the server has seen the agent, which is waiting on it.
        health.poll_sent();
        tokio::time::sleep(Duration::from_secs(40)).await;
        assert_eq!(health.readiness(), Readiness::Ready);
        // It fails (a timeout, the connection lost): nothing answered for 40 s.
        health.failed("the control plane is unavailable: timed out".to_owned());
        assert!(matches!(health.readiness(), Readiness::NotReady(_)));
        // A poll after a failure is not contact until it is answered.
        health.poll_sent();
        assert!(matches!(health.readiness(), Readiness::NotReady(_)));
        health.polled();
        assert_eq!(health.readiness(), Readiness::Ready);
    }

    #[test]
    fn a_broken_agent_is_neither_alive_nor_ready() {
        let health = Health::default();
        health.registered(Duration::from_secs(15));
        health.polled();
        assert_eq!(health.liveness(), Liveness::Alive);
        health.broken("the uploader ended: it panicked".to_owned());
        assert_eq!(
            health.liveness(),
            Liveness::Broken("the uploader ended: it panicked".to_owned())
        );
        let Readiness::NotReady(reason) = health.readiness() else {
            panic!("ready while broken");
        };
        assert!(reason.contains("the uploader ended"), "{reason}");
        // Stopping changes neither: the process still has to exit as failed.
        health.stopping();
        assert!(matches!(health.liveness(), Liveness::Broken(_)));
    }
}
