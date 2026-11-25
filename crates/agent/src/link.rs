//! The registered connection to the control plane.
//!
//! Every call goes through here, so these rules hold everywhere:
//!
//! * The server mints the agent's id at each registration (ADR 0013), and every request carries
//!   the id of the latest one, read when the request is built: a poll query or a batch built
//!   under an older registration is built again with the newer id before it goes again.
//! * An answer `unknown_agent` (the server forgot this agent, or it deregistered) is followed by
//!   a registration and the call once more, under the new id.
//! * Registration is single-flight. Each registration is a new agent that counts against the
//!   token's cap (`too_many_agents`), so a poll and an upload refused together must not mint
//!   two. Each registration has an epoch; a call answered `unknown_agent` registers only if no
//!   registration has replaced the one it was sent under, and otherwise takes the newer id.
//! * Every answer that carries the server's clock updates the agent's clock offset.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use stonefly_application::ports::Clock;
use stonefly_protocol::{
    AssignmentsResponse, BatchReceipt, EndpointReport, ObservationBatch, ProbeTestResult,
    RegisterRequest,
};
use uuid::Uuid;

use crate::clock::{ClockOffset, Exchange, OffsetEstimator};
use crate::control::{ControlError, ControlPlane, PollQuery};

/// The liveness timeout until the server has said its own (ADR 0013's default).
const DEFAULT_LIVENESS: Duration = Duration::from_secs(15);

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
    /// The latest registration; `None` before the first.
    current: Mutex<Option<Registered>>,
    /// One registration at a time, so a second caller sees the first's result before it
    /// decides whether to register.
    registering: tokio::sync::Mutex<()>,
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
            current: Mutex::new(None),
            registering: tokio::sync::Mutex::new(()),
        }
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
    /// finds the first's registration.
    pub async fn register_replacing(&self, replacing: u64) -> Result<Registered, ControlError> {
        let _turn = self.registering.lock().await;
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
        };
        match self.timed_poll(&query).await {
            Err(ControlError::UnknownAgent) => {
                let renewed = self.register_replacing(current.epoch).await?;
                let query = PollQuery {
                    agent_id: renewed.agent_id,
                    version: None,
                    clock_offset_ms: self.offset.millis(),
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
