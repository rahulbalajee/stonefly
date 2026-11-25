//! The engine role (`stonefly-server engine`): everything driven by time instead of by a
//! request.
//!
//! Each loop is one method here, called on its own period by the binary's supervisor:
//!
//! | Loop | Every | Claims its work with |
//! |---|---|---|
//! | [`EngineService::rebalance`]: agent liveness and assignment | 2 s | an advisory lock (one replica per turn) |
//! | [`EngineService::expire_stale`]: no reports means unknown | 2 s | `FOR UPDATE SKIP LOCKED` per endpoint |
//! | [`EngineService::roll_up`]: minute and hour rollups | 30 s | `FOR UPDATE SKIP LOCKED` on each rollup's progress row |
//! | [`EngineService::maintain_partitions`]: create ahead, drop past retention | hourly and at start | an advisory lock |
//! | [`EngineService::expire_probe_tests`] | 10 s | one idempotent update |
//!
//! So two replicas are safe without leader election (master plan 4.2): each claim either skips
//! work the other holds or waits its turn, and every write is idempotent or guarded by a lock.

mod partitions;
mod planner;

pub use partitions::{Granularity, RetentionAt, RetentionPlan, TablePolicy};
pub use planner::{NO_LIVE_AGENT, NOT_PROBED, RendezvousPlanner};

use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::probe::{EndpointState, ProbeProfile, ProfileKind};

use crate::AppError;
use crate::ports::{
    AssignmentStore, Clock, Expiry, IdGenerator, PartitionStore, PartitionSummary,
    ProbeTestRepository, RebalanceSummary, RollupStore, RollupSummary, StaleJudge, StalenessStore,
    StalenessSummary,
};

/// The engine's timings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineSettings {
    /// An agent unseen for longer is dead.
    pub liveness_timeout: SignedDuration,
    /// Stale endpoints one claim takes; a pass repeats until a claim comes back short.
    pub staleness_batch: u32,
    /// A minute is rolled up once it has been closed this long.
    pub rollup_settle: SignedDuration,
    /// Buckets this far back from the last one done are recomputed every pass, for
    /// observations that arrive late (up to the ingestion window).
    pub rollup_recompute: SignedDuration,
    /// A dead agent stays listed this long (a day) for people looking into what happened,
    /// then is forgotten once it holds nothing.
    pub agent_retention: SignedDuration,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            liveness_timeout: SignedDuration::from_secs(15),
            staleness_batch: 500,
            rollup_settle: SignedDuration::from_mins(2),
            rollup_recompute: SignedDuration::from_mins(5),
            agent_retention: SignedDuration::from_hours(24),
        }
    }
}

/// The stores each loop works on.
pub struct EngineStores {
    pub assignments: Arc<dyn AssignmentStore>,
    pub staleness: Arc<dyn StalenessStore>,
    pub rollups: Arc<dyn RollupStore>,
    pub partitions: Arc<dyn PartitionStore>,
    pub probe_tests: Arc<dyn ProbeTestRepository>,
}

impl std::fmt::Debug for EngineStores {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineStores").finish_non_exhaustive()
    }
}

pub struct EngineService {
    stores: EngineStores,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
    settings: EngineSettings,
    retention: RetentionPlan,
}

impl std::fmt::Debug for EngineService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineService")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl EngineService {
    pub fn new(
        stores: EngineStores,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
        settings: EngineSettings,
        retention: RetentionPlan,
    ) -> Self {
        Self {
            stores,
            clock,
            ids,
            settings,
            retention,
        }
    }

    /// Gives every endpoint to a live agent that can probe it, by rendezvous hashing, and moves
    /// only what must move; then forgets the agents dead past the retention that hold nothing.
    /// `None` when the other replica took this turn.
    pub async fn rebalance(&self) -> Result<Option<RebalanceSummary>, AppError> {
        let now = self.clock.now();
        let live_since = now
            .checked_sub(self.settings.liveness_timeout)
            .unwrap_or(now);
        let Some(mut summary) = self
            .stores
            .assignments
            .rebalance(now, live_since, &RendezvousPlanner)
            .await?
        else {
            return Ok(None);
        };
        let unseen_since = now
            .checked_sub(self.settings.agent_retention)
            .unwrap_or(now);
        let forgotten = self.stores.assignments.forget_agents(unseen_since).await?;
        summary.forgotten = u32::try_from(forgotten).unwrap_or(u32::MAX);
        Ok(Some(summary))
    }

    /// Turns every endpoint whose reports stopped unknown, a batch at a time.
    pub async fn expire_stale(&self) -> Result<StalenessSummary, AppError> {
        let now = self.clock.now();
        let mut total = StalenessSummary::default();
        loop {
            let pass = self
                .stores
                .staleness
                .expire_stale(
                    now,
                    self.settings.staleness_batch,
                    &Expire,
                    self.ids.as_ref(),
                )
                .await?;
            total.examined += pass.examined;
            total.changed += pass.changed;
            total.memory_resets.extend(pass.memory_resets);
            if pass.examined < self.settings.staleness_batch {
                return Ok(total);
            }
        }
    }

    pub async fn roll_up(&self) -> Result<Option<RollupSummary>, AppError> {
        Ok(self
            .stores
            .rollups
            .roll_up(
                self.clock.now(),
                self.settings.rollup_settle,
                self.settings.rollup_recompute,
            )
            .await?)
    }

    pub async fn maintain_partitions(&self) -> Result<Option<PartitionSummary>, AppError> {
        let planner = self.retention.at(self.clock.now());
        Ok(self.stores.partitions.maintain(&planner).await?)
    }

    pub async fn expire_probe_tests(&self) -> Result<u64, AppError> {
        Ok(self.stores.probe_tests.expire(self.clock.now()).await?)
    }
}

/// The staleness step: [`EndpointState::expire`] with the endpoint's profile thresholds.
struct Expire;

impl StaleJudge for Expire {
    fn expire(
        &self,
        state: &mut EndpointState,
        profile: ProfileKind,
        heard_at: Option<Timestamp>,
        now: Timestamp,
    ) -> Expiry {
        let thresholds = ProbeProfile::builtin(profile).thresholds;
        let Some(heard_at) = heard_at else {
            // Never heard from: nothing to expire until a report arrives.
            return Expiry::Expired(None);
        };
        match state.stale_after(heard_at, &thresholds) {
            Some(stale_after) if now <= stale_after => Expiry::NotYet { stale_after },
            Some(_) | None => Expiry::Expired(state.expire(heard_at, now, &thresholds)),
        }
    }
}
