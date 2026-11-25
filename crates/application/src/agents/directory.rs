//! The console's view of the agents.

use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::identity::{Actor, Permission};

use crate::AppError;
use crate::ports::{AgentRecord, AgentRepository, AgentSeen, Clock, Page, PageRequest};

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

    /// A page of the tenant's agents in id order, each with whether it is alive now, as the
    /// engine judges it: seen within the liveness timeout and not deregistered (one that said
    /// it was stopping loses its endpoints at the engine's next pass, however recently it was
    /// seen). `live` keeps only the live (`Some(true)`) or the other (`Some(false)`) ones.
    pub async fn list(
        &self,
        actor: &Actor,
        live: Option<bool>,
        page: PageRequest,
    ) -> Result<(Timestamp, Page<(AgentRecord, bool)>), AppError> {
        actor.require(Permission::AgentsRead)?;
        let now = self.clock.now();
        let live_since = now.checked_sub(self.liveness_timeout).unwrap_or(now);
        let seen = match live {
            None => AgentSeen::Any,
            Some(true) => AgentSeen::Live(live_since),
            Some(false) => AgentSeen::Gone(live_since),
        };
        let Page { items, next_after } = self.agents.list(actor.tenant(), seen, page).await?;
        Ok((
            now,
            Page {
                items: items
                    .into_iter()
                    .map(|agent| {
                        let alive =
                            agent.last_seen_at >= live_since && agent.deregistered_at.is_none();
                        (agent, alive)
                    })
                    .collect(),
                next_after,
            },
        ))
    }
}
