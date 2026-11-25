//! The console's view of the agents.

use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::identity::{Actor, Permission};

use crate::AppError;
use crate::ports::{AgentRecord, AgentRepository, Clock};

pub struct AgentDirectory {
    agents: Arc<dyn AgentRepository>,
    clock: Arc<dyn Clock>,
    liveness_timeout: SignedDuration,
}

impl std::fmt::Debug for AgentDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentDirectory").finish_non_exhaustive()
    }
}

impl AgentDirectory {
    pub fn new(
        agents: Arc<dyn AgentRepository>,
        clock: Arc<dyn Clock>,
        liveness_timeout: SignedDuration,
    ) -> Self {
        Self {
            agents,
            clock,
            liveness_timeout,
        }
    }

    /// Every agent of the actor's tenant, most recently seen first, with whether it is alive
    /// now (seen within the liveness timeout), as the engine judges it.
    pub async fn list(
        &self,
        actor: &Actor,
    ) -> Result<(Timestamp, Vec<(AgentRecord, bool)>), AppError> {
        actor.require(Permission::AgentsRead)?;
        let now = self.clock.now();
        let live_since = now.checked_sub(self.liveness_timeout).unwrap_or(now);
        let agents = self.agents.list(actor.tenant()).await?;
        Ok((
            now,
            agents
                .into_iter()
                .map(|agent| {
                    let alive = agent.last_seen_at >= live_since;
                    (agent, alive)
                })
                .collect(),
        ))
    }
}
