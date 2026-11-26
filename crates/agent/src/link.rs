//! The registered connection to the control plane.
//!
//! Every call goes through here, so these rules hold everywhere:
//!
//! * The server mints the agent's id at each registration (ADR 0013), and every request carries
//!   the id of the latest one, read when the request is built: a poll query or a batch built
//!   under an older registration is built again with the newer id before it goes again.
//! * An answer `unknown_agent` (the server forgot this agent) is followed by a registration
//!   and the call once more, under the new id; never once the agent has deregistered.
//! * Registration is single-flight. Each registration is a new agent that counts against the
//!   token's cap (`too_many_agents`), so a poll and an upload refused together must not mint
//!   two. Each registration has an epoch; a call answered `unknown_agent` registers only if no
//!   registration has replaced the one it was sent under, and otherwise takes the newer id.
//! * Every answer that carries the server's clock updates the agent's clock offset.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use stonefly_application::ports::Clock;
use stonefly_protocol::{
    AssignmentsResponse, BatchReceipt, DeregisterRequest, EndpointReport, ObservationBatch,
    ProbeTestResult, RegisterRequest,
};
use uuid::Uuid;

use crate::clock::{ClockOffset, Exchange, OffsetEstimator};
use crate::control::{ControlError, ControlPlane, PollQuery};

/// The liveness timeout until the server has said its own (ADR 0013's default).
const DEFAULT_LIVENESS: Duration = Duration::from_secs(15);

/// How much shorter than its liveness timeout the server holds a poll at most: its
/// configuration refuses a longer hold (ADR 0013), so the agent's next poll arrives before it
/// is counted dead. The longest hold is the liveness timeout less this (10 s for 15 s).
pub const HOLD_MARGIN: Duration = Duration::from_secs(5);

/// How long a poll may take past the server's longest hold before the agent gives up on it:
/// the answer's way back, and a recheck the server began just before its hold ended. With the
/// default liveness timeout of 15 s a poll times out after 20 s.
pub const POLL_SLACK: Duration = Duration::from_secs(10);

/// The least a configured poll timeout must leave past the server's longest hold; a shorter
/// one would fail quiet polls the server answers in time.
pub const MIN_POLL_SLACK: Duration = Duration::from_secs(2);

/// The timeout of an assignments poll, for the liveness timeout the server stated: the one
/// configured (`STONEFLY_AGENT_POLL_TIMEOUT`) when it leaves [`MIN_POLL_SLACK`] past the
/// longest hold, else the longest hold plus [`POLL_SLACK`].
pub fn poll_timeout_for(liveness: Duration, configured: Option<Duration>) -> Duration {
    let longest_hold = liveness.saturating_sub(HOLD_MARGIN);
    match configured {
        Some(configured) if configured >= longest_hold.saturating_add(MIN_POLL_SLACK) => configured,
        Some(_) | None => longest_hold.saturating_add(POLL_SLACK),
    }
}

/// One registration: the id the server minted for it, and its place among this process's
/// registrations (1 for the first).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Registered {
    pub agent_id: Uuid,
    pub epoch: u64,
}

pub struct Link {
    plane: Arc<dyn ControlPlane>,
    clock: Arc<dyn Clock>,
    registration: RegisterRequest,
    offset: ClockOffset,
    estimator: Mutex<OffsetEstimator>,
    liveness: Mutex<Duration>,
    /// The poll timeout configured, if any; checked against each liveness timeout stated.
    configured_poll_timeout: Option<Duration>,
    /// The latest registration; `None` before the first.
    current: Mutex<Option<Registered>>,
    /// One registration at a time, so a second caller sees the first's result before it
    /// decides whether to register.
    registering: tokio::sync::Mutex<()>,
    /// Set once the agent starts deregistering; it registers no more.
    deregistering: AtomicBool,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link")
            .field("registered", &self.registered())
            .field("offset", &self.offset.get())
            .finish_non_exhaustive()
    }
}

impl Link {
    pub fn new(
        plane: Arc<dyn ControlPlane>,
        clock: Arc<dyn Clock>,
        registration: RegisterRequest,
        offset: ClockOffset,
    ) -> Self {
        Self {
            plane,
            clock,
            registration,
            offset,
            estimator: Mutex::new(OffsetEstimator::default()),
            liveness: Mutex::new(DEFAULT_LIVENESS),
            configured_poll_timeout: None,
            current: Mutex::new(None),
            registering: tokio::sync::Mutex::new(()),
            deregistering: AtomicBool::new(false),
        }
    }

    /// Polls time out after `timeout` instead of the one derived from the liveness timeout,
    /// when it is long enough for the liveness timeout the server states.
    #[must_use]
    pub fn with_poll_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.configured_poll_timeout = timeout;
        self
    }

    /// The timeout of the next assignments poll ([`poll_timeout_for`]).
    pub fn poll_timeout(&self) -> Duration {
        poll_timeout_for(self.liveness_timeout(), self.configured_poll_timeout)
    }

    /// The latest registration, `None` before the first.
    pub fn registered(&self) -> Option<Registered> {
        *lock(&self.current)
    }

    /// The id of the latest registration, `None` before the first.
    pub fn agent_id(&self) -> Option<Uuid> {
        self.registered().map(|registered| registered.agent_id)
    }

    pub fn offset(&self) -> &ClockOffset {
        &self.offset
    }

    /// The server's liveness timeout: unseen for longer, this agent is dead.
    pub fn liveness_timeout(&self) -> Duration {
        *lock(&self.liveness)
    }

    /// Registers unless this process has registered already; the start of the agent.
    pub async fn register(&self) -> Result<Registered, ControlError> {
        self.register_replacing(0).await
    }

    /// Registers again because a call sent under the registration of epoch `replacing` (0 for
    /// none) was answered `unknown_agent`; unless another call has registered since, whose
    /// registration is then the answer. Single-flight: callers take turns, and the second
    /// finds the first's registration. Once the agent deregisters it is refused with
    /// `unknown_agent`: the server answers so because the agent said it stops, and a new
    /// registration would be a live agent the engine hands endpoints to while the process
    /// exits, which then wait out the liveness timeout deregistering was meant to spare them.
    pub async fn register_replacing(&self, replacing: u64) -> Result<Registered, ControlError> {
        let _turn = self.registering.lock().await;
        if self.deregistering.load(Ordering::SeqCst) {
            return Err(ControlError::UnknownAgent);
        }
        let epoch = self.registered().map_or(0, |current| current.epoch);
        if epoch != replacing
            && let Some(current) = self.registered()
        {
            return Ok(current);
        }
        let sent = self.clock.now();
        let answer = self.plane.register(&self.registration).await?;
        self.measure(sent, answer.server_time);
        if let Ok(liveness) = Duration::try_from(answer.liveness_timeout)
            && !liveness.is_zero()
        {
            *lock(&self.liveness) = liveness;
            if let Some(configured) = self.configured_poll_timeout
                && poll_timeout_for(liveness, Some(configured)) != configured
            {
                tracing::warn!(
                    configured = ?configured,
                    liveness_timeout = ?liveness,
                    using = ?self.poll_timeout(),
                    "STONEFLY_AGENT_POLL_TIMEOUT is too short for the server's liveness timeout: \
                     it holds a poll up to that less 5 s, so quiet polls would fail; using the \
                     derived timeout instead"
                );
            }
        }
        let registered = Registered {
            agent_id: answer.agent_id,
            epoch: epoch.saturating_add(1),
        };
        *lock(&self.current) = Some(registered);
        // The first moment this process has an id to log.
        tracing::info!(
            agent_id = %registered.agent_id,
            epoch = registered.epoch,
            region = answer.region,
            clock_offset_ms = self.offset.millis(),
            "registered with the control plane"
        );
        Ok(registered)
    }

    /// The registration calls go under, registering first if there is none yet.
    async fn current(&self) -> Result<Registered, ControlError> {
        match self.registered() {
            Some(current) => Ok(current),
            None => self.register().await,
        }
    }

    /// One assignments poll under the current id, measuring the clock offset from its answer.
    /// After a registration the query is built again with the new id and without the version,
    /// which named the old agent's set, so the answer carries the new agent's whole set.
    pub async fn poll(&self, version: Option<&str>) -> Result<AssignmentsResponse, ControlError> {
        let current = self.current().await?;
        let query = PollQuery {
            agent_id: current.agent_id,
            version: version.map(str::to_owned),
            clock_offset_ms: self.offset.millis(),
            timeout: self.poll_timeout(),
        };
        match self.timed_poll(&query).await {
            Err(ControlError::UnknownAgent) => {
                let renewed = self.register_replacing(current.epoch).await?;
                let query = PollQuery {
                    agent_id: renewed.agent_id,
                    version: None,
                    clock_offset_ms: self.offset.millis(),
                    timeout: self.poll_timeout(),
                };
                self.timed_poll(&query).await
            }
            other => other,
        }
    }

    async fn timed_poll(&self, query: &PollQuery) -> Result<AssignmentsResponse, ControlError> {
        let sent = self.clock.now();
        let answer = self.plane.assignments(query).await?;
        self.measure(sent, answer.server_time);
        Ok(answer)
    }

    /// Posts a batch under the current id. Its batch id is kept whatever happens, so a batch
    /// sent again after a lost answer is recognised and stored once (ADR 0013); after
    /// `unknown_agent` it goes again under the new registration's id.
    pub async fn send_batch(
        &self,
        batch_id: Uuid,
        reports: Vec<EndpointReport>,
    ) -> Result<BatchReceipt, ControlError> {
        let current = self.current().await?;
        let mut batch = ObservationBatch {
            agent_id: current.agent_id,
            batch_id,
            reports,
        };
        match self.plane.observations(&batch).await {
            Err(ControlError::UnknownAgent) => {
                batch.agent_id = self.register_replacing(current.epoch).await?.agent_id;
                self.plane.observations(&batch).await
            }
            other => other,
        }
    }

    /// Posts a probe test's result under the current id, again under a new one after
    /// `unknown_agent`.
    pub async fn send_probe_test_result(
        &self,
        test: Uuid,
        result: &ProbeTestResult,
    ) -> Result<(), ControlError> {
        let current = self.current().await?;
        match self
            .plane
            .probe_test_result(current.agent_id, test, result)
            .await
        {
            Err(ControlError::UnknownAgent) => {
                let renewed = self.register_replacing(current.epoch).await?;
                self.plane
                    .probe_test_result(renewed.agent_id, test, result)
                    .await
            }
            other => other,
        }
    }

    /// Tells the server this agent stops, so its endpoints move at the engine's next pass
    /// instead of one liveness timeout after its last request. The id deregistered, `None`
    /// when the agent never registered (nothing to hand over). From the first attempt on, the
    /// link registers no more ([`Self::register_replacing`]).
    pub async fn deregister(&self) -> Result<Option<Uuid>, ControlError> {
        self.deregistering.store(true, Ordering::SeqCst);
        // A registration under way ends first, so the id deregistered is the newest.
        let _turn = self.registering.lock().await;
        let Some(current) = self.registered() else {
            return Ok(None);
        };
        self.plane
            .deregister(&DeregisterRequest {
                agent_id: current.agent_id,
            })
            .await?;
        Ok(Some(current.agent_id))
    }

    fn measure(&self, sent: jiff::Timestamp, server_time: jiff::Timestamp) {
        let received = self.clock.now();
        let offset = lock(&self.estimator).observe(Exchange {
            sent,
            received,
            server_time,
        });
        self.offset.set(offset);
        metrics::gauge!("stonefly_agent_clock_offset_seconds").set(offset.as_secs_f64());
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Each guarded value is replaced whole, so a panic cannot leave it half written.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn a_poll_outlasts_the_servers_longest_hold() {
        // The server holds a poll at most its liveness timeout less 5 s; the agent waits 10 s
        // more for the answer: 20 s for the default 15 s.
        assert_eq!(poll_timeout_for(secs(15), None), secs(20));
        assert_eq!(poll_timeout_for(secs(30), None), secs(35));
        assert_eq!(poll_timeout_for(secs(6), None), secs(11));
        // Configured: kept when it leaves 2 s past the longest hold, else the derived one.
        assert_eq!(poll_timeout_for(secs(15), Some(secs(12))), secs(12));
        assert_eq!(poll_timeout_for(secs(15), Some(secs(60))), secs(60));
        assert_eq!(poll_timeout_for(secs(15), Some(secs(11))), secs(20));
        assert_eq!(poll_timeout_for(secs(30), Some(secs(20))), secs(35));
        // A liveness timeout shorter than the margin cannot come from a server that starts.
        assert_eq!(poll_timeout_for(secs(3), None), secs(10));
    }
}
