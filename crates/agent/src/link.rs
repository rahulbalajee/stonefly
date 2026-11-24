//! The registered connection to the control plane.
//!
//! Every call goes through here, so two rules hold everywhere: an answer `unknown_agent` (the
//! server forgot this agent, or never knew it) is followed by a registration and the call once
//! more, and every answer that carries the server's clock updates the agent's clock offset.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use stonefly_application::ports::Clock;
use stonefly_protocol::{
    AssignmentsResponse, BatchReceipt, ObservationBatch, ProbeTestResult, RegisterRequest,
    RegisterResponse,
};
use uuid::Uuid;

use crate::clock::{ClockOffset, Exchange, OffsetEstimator};
use crate::control::{ControlError, ControlPlane, PollQuery};

/// The liveness timeout until the server has said its own (ADR 0013's default).
const DEFAULT_LIVENESS: Duration = Duration::from_secs(15);

pub struct Link {
    plane: Arc<dyn ControlPlane>,
    clock: Arc<dyn Clock>,
    registration: RegisterRequest,
    offset: ClockOffset,
    estimator: Mutex<OffsetEstimator>,
    liveness: Mutex<Duration>,
    /// One registration at a time: two calls answered `unknown_agent` together register once
    /// each, which is harmless, but in turn.
    registering: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link")
            .field("agent_id", &self.registration.agent_id)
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
            registering: tokio::sync::Mutex::new(()),
        }
    }

    pub fn agent_id(&self) -> Uuid {
        self.registration.agent_id
    }

    pub fn offset(&self) -> &ClockOffset {
        &self.offset
    }

    /// The server's liveness timeout: unseen for longer, this agent is dead.
    pub fn liveness_timeout(&self) -> Duration {
        *lock(&self.liveness)
    }

    /// Registers (again). Registering with the same id updates the record.
    pub async fn register(&self) -> Result<RegisterResponse, ControlError> {
        let _turn = self.registering.lock().await;
        let sent = self.clock.now();
        let answer = self.plane.register(&self.registration).await?;
        self.measure(sent, answer.server_time);
        if let Ok(liveness) = Duration::try_from(answer.liveness_timeout)
            && !liveness.is_zero()
        {
            *lock(&self.liveness) = liveness;
        }
        tracing::info!(
            agent_id = %self.registration.agent_id,
            region = answer.region,
            clock_offset_ms = self.offset.millis(),
            "registered with the control plane"
        );
        Ok(answer)
    }

    /// One assignments poll, measuring the clock offset from its answer. After a registration
    /// the version is dropped, so the answer carries the whole set.
    pub async fn poll(&self, version: Option<&str>) -> Result<AssignmentsResponse, ControlError> {
        let query = PollQuery {
            agent_id: self.registration.agent_id,
            version: version.map(str::to_owned),
            clock_offset_ms: self.offset.millis(),
        };
        match self.timed_poll(&query).await {
            Err(ControlError::UnknownAgent) => {
                self.register().await?;
                let query = PollQuery {
                    version: None,
                    clock_offset_ms: self.offset.millis(),
                    ..query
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

    /// Posts a batch as it is: a retry after a lost answer must keep its batch id.
    pub async fn send_batch(&self, batch: &ObservationBatch) -> Result<BatchReceipt, ControlError> {
        match self.plane.observations(batch).await {
            Err(ControlError::UnknownAgent) => {
                self.register().await?;
                self.plane.observations(batch).await
            }
            other => other,
        }
    }

    pub async fn send_probe_test_result(
        &self,
        test: Uuid,
        result: &ProbeTestResult,
    ) -> Result<(), ControlError> {
        let agent = self.registration.agent_id;
        match self.plane.probe_test_result(agent, test, result).await {
            Err(ControlError::UnknownAgent) => {
                self.register().await?;
                self.plane.probe_test_result(agent, test, result).await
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
