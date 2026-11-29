//! Ingestion's transaction (ADR 0015): fence, lock, judge, write, announce.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jiff_sqlx::ToSqlx;
use sqlx::{PgConnection, PgPool};
use stonefly_application::ports::{
    EndpointCredential, IdGenerator, IngestOutcome, IngestStore, IngestUnit, JudgedPoll,
    JudgedSample, RepoError, ReportJudge,
};
use stonefly_domain::agents::AgentId;
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{AuthProfileId, EndpointId};
use tokio::sync::{Semaphore, SemaphorePermit};
use uuid::Uuid;

use crate::error::map_sqlx;
use crate::state::{self, ChangeSource, Lock};

#[derive(Debug, Clone)]
pub struct PgIngestStore {
    pool: PgPool,
    transaction_timeout: Duration,
    connections: Option<Arc<Connections>>,
}

/// How many ingestion transactions may hold a connection at once, across every batch of the
/// process, and how long a report waits for one of them.
#[derive(Debug)]
struct Connections {
    permits: Semaphore,
    wait: Duration,
}

impl Connections {
    /// A permit to run one report's transaction. A report that cannot get one within the wait
    /// is answered as unavailable, so its agent sends the batch again later, instead of queueing
    /// without end behind a burst (a backlog from every agent at once).
    async fn acquire(&self) -> Result<SemaphorePermit<'_>, RepoError> {
        match tokio::time::timeout(self.wait, self.permits.acquire()).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(closed)) => Err(RepoError::Unavailable(Box::new(closed))),
            Err(elapsed) => Err(RepoError::Unavailable(Box::new(elapsed))),
        }
    }
}

impl PgIngestStore {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            transaction_timeout: state::STATUS_TRANSACTION_TIMEOUT,
            connections: None,
        }
    }

    /// Bounds each ingestion transaction by `timeout` instead of
    /// [`STATUS_TRANSACTION_TIMEOUT`](crate::STATUS_TRANSACTION_TIMEOUT): for tests, which
    /// cannot wait out the real bound.
    pub fn with_transaction_timeout(mut self, timeout: Duration) -> Self {
        self.transaction_timeout = timeout;
        self
    }

    /// Runs at most `connections` ingestion transactions at once, whichever batches they come
    /// from, a report waiting at most `wait` for its turn. Keep it below the pool's size: what
    /// is left serves everything else the process does with the database (the public API, the
    /// agents' polls and heartbeats), which ingestion would otherwise starve under a backlog.
    /// Without it, ingestion is bounded by the pool alone.
    pub fn with_connections(mut self, connections: NonZeroUsize, wait: Duration) -> Self {
        self.connections = Some(Arc::new(Connections {
            permits: Semaphore::new(connections.get()),
            wait,
        }));
        self
    }
}

/// Whether `agent` holds the endpoint's assignment at `generation`. The row stays share-locked
/// until the transaction ends, so the engine cannot move the endpoint while this report is
/// written, and a report cannot be written once it has moved: the engine's update waits for
/// this transaction, and a later ingestion sees the new generation.
async fn fence(
    conn: &mut PgConnection,
    tenant: TenantId,
    endpoint: EndpointId,
    agent: AgentId,
    generation: i64,
) -> Result<Option<IngestOutcome>, RepoError> {
    let row = sqlx::query!(
        "select agent_id, generation from assignments
          where tenant_id = $1 and endpoint_id = $2
          for share",
        tenant.as_uuid(),
        endpoint.as_uuid(),
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(match row {
        Some(row) if row.agent_id == Some(agent.as_uuid()) && row.generation == generation => None,
        Some(row) => Some(IngestOutcome::Fenced {
            current_generation: row.agent_id.map(|_| row.generation),
        }),
        None => Some(IngestOutcome::Fenced {
            current_generation: None,
        }),
    })
}

#[async_trait]
impl IngestStore for PgIngestStore {
    async fn credential_keys(
        &self,
        tenant: TenantId,
        endpoints: &[EndpointId],
    ) -> Result<Vec<EndpointCredential>, RepoError> {
        if endpoints.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = endpoints
            .iter()
            .map(|endpoint| endpoint.as_uuid())
            .collect();
        // A read of the batch's endpoints by primary key, outside ingestion's connection limit:
        // it holds no lock and no transaction, and comes once per batch, not per report.
        let rows = sqlx::query!(
            "select e.id, p.id as profile_id, p.secret_generation as \"generation!\"
               from endpoints e
               join auth_profiles p on p.tenant_id = e.tenant_id and p.id = e.auth_profile_id
              where e.tenant_id = $1 and e.id = any($2) and p.deleted_at is null",
            tenant.as_uuid(),
            &ids,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(rows
            .into_iter()
            .map(|row| EndpointCredential {
                endpoint: EndpointId::from_uuid(row.id),
                profile: AuthProfileId::from_uuid(row.profile_id),
                generation: row.generation,
            })
            .collect())
    }

    async fn ingest(
        &self,
        unit: IngestUnit<'_>,
        judge: &dyn ReportJudge,
        ids: &dyn IdGenerator,
    ) -> Result<IngestOutcome, RepoError> {
        let report = unit.report;
        // Held until the transaction ends, so the bound counts connections in use.
        let _permit = match &self.connections {
            Some(connections) => Some(connections.acquire().await?),
            None => None,
        };
        // Bounded: a change minted here must commit within the bound or not at all, which the
        // event stream's resume relies on (ADR 0015).
        let mut tx = state::begin_bounded(&self.pool, self.transaction_timeout).await?;
        if let Some(fenced) = fence(
            &mut tx,
            unit.tenant,
            report.endpoint_id,
            unit.agent,
            report.generation,
        )
        .await?
        {
            return Ok(fenced);
        }
        let mut locked =
            match state::lock_or_create(&mut tx, unit.tenant, report.endpoint_id, unit.received_at)
                .await?
            {
                Lock::Held(locked) => locked,
                Lock::Missing => {
                    return Ok(IngestOutcome::Fenced {
                        current_generation: None,
                    });
                }
                // Left to the newer build: rolled back untouched, and the agent retries.
                Lock::Newer { stored_format } => {
                    return Ok(IngestOutcome::NewerFormat { stored_format });
                }
            };
        if locked.has_batch(unit.batch_id) {
            // Nothing is written, so a memory set aside here stays as stored, for the next
            // new batch to set aside and report.
            return Ok(IngestOutcome::Duplicate);
        }
        let (memory_reset, mut changes) = match locked.reset.take() {
            Some((reset, change)) => (Some(reset), change.into_iter().collect()),
            None => (None, Vec::new()),
        };
        let judgement = judge.judge(&mut locked.state, locked.profile, &locked.severities);
        changes.extend(judgement.changes);
        locked.remember_batch(unit.batch_id);
        locked.reason = locked.state.reason();
        // The newest heard wins: a delayed batch never moves the endpoint's staleness back.
        locked.heard_at = Some(
            locked
                .heard_at
                .map_or(unit.heard_at, |heard| heard.max(unit.heard_at)),
        );
        let stale_after = stale_after(&locked);
        write_report(
            &mut tx,
            &unit,
            (&judgement.polls, &judgement.samples),
            &locked,
            stale_after,
        )
        .await?;
        let minted = state::record_changes(
            &mut tx,
            &locked,
            &changes,
            ChangeSource::Ingest,
            ids,
            unit.received_at,
        )
        .await?;
        tx.commit().await.map_err(map_sqlx)?;
        minted.committed();
        Ok(IngestOutcome::Stored {
            changes,
            memory_reset,
        })
    }
}

/// When the endpoint turns unknown unless another report arrives: when the server last heard
/// from it plus its staleness window (the larger of 15 s and three target durations, by
/// default), all on the server's clock, which the engine compares it with.
fn stale_after(locked: &state::LockedState) -> Option<jiff::Timestamp> {
    let thresholds = stonefly_domain::probe::ProbeProfile::builtin(locked.profile).thresholds;
    locked
        .heard_at
        .and_then(|heard| locked.state.stale_after(heard, &thresholds))
}

fn millis(duration: jiff::SignedDuration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn lag_millis(duration: jiff::SignedDuration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// The report's polls as columns, one array per column, for `unnest`.
struct PollColumns {
    observed_at: Vec<jiff_sqlx::Timestamp>,
    status: Vec<&'static str>,
    max_lag: Vec<Option<i64>>,
    failed: Vec<i32>,
    bytes: Vec<i64>,
    ladder: Vec<Option<serde_json::Value>>,
    renditions: Vec<serde_json::Value>,
}

impl PollColumns {
    fn of(polls: &[JudgedPoll]) -> Self {
        Self {
            observed_at: polls
                .iter()
                .map(|poll| poll.observed_at.to_sqlx())
                .collect(),
            status: polls.iter().map(|poll| poll.status.as_str()).collect(),
            max_lag: polls
                .iter()
                .map(|poll| poll.max_lag.map(lag_millis))
                .collect(),
            failed: polls
                .iter()
                .map(|poll| i32::try_from(poll.failed_reads).unwrap_or(i32::MAX))
                .collect(),
            bytes: polls
                .iter()
                .map(|poll| i64::try_from(poll.bytes).unwrap_or(i64::MAX))
                .collect(),
            ladder: polls.iter().map(|poll| poll.ladder.clone()).collect(),
            renditions: polls
                .iter()
                .map(|poll| serde_json::Value::Array(poll.renditions.clone()))
                .collect(),
        }
    }
}

/// The report's samples as columns, one array per column, for `unnest`.
struct SampleColumns<'a> {
    observed_at: Vec<jiff_sqlx::Timestamp>,
    rendition: Vec<&'a str>,
    sequence: Vec<i64>,
    duration: Vec<f64>,
    outcome: Vec<&'static str>,
    failure: Vec<Option<serde_json::Value>>,
    ttfb: Vec<Option<f64>>,
    total: Vec<Option<f64>>,
    bytes: Vec<i64>,
    ratio: Vec<Option<f64>>,
    request: Vec<Option<serde_json::Value>>,
}

impl<'a> SampleColumns<'a> {
    fn of(samples: &'a [JudgedSample]) -> Self {
        Self {
            observed_at: samples
                .iter()
                .map(|sample| sample.observed_at.to_sqlx())
                .collect(),
            rendition: samples.iter().map(|s| s.rendition.as_str()).collect(),
            sequence: samples
                .iter()
                .map(|s| i64::try_from(s.sequence).unwrap_or(i64::MAX))
                .collect(),
            duration: samples.iter().map(|s| millis(s.segment_duration)).collect(),
            outcome: samples
                .iter()
                .map(|s| {
                    if s.failure.is_some() {
                        "failed"
                    } else {
                        "downloaded"
                    }
                })
                .collect(),
            failure: samples.iter().map(|s| s.failure.clone()).collect(),
            ttfb: samples
                .iter()
                .map(|s| s.time_to_first_byte.map(millis))
                .collect(),
            total: samples.iter().map(|s| s.total.map(millis)).collect(),
            bytes: samples
                .iter()
                .map(|s| i64::try_from(s.bytes).unwrap_or(i64::MAX))
                .collect(),
            ratio: samples
                .iter()
                .map(|s| s.speed_ratio.filter(|ratio| ratio.is_finite()))
                .collect(),
            request: samples.iter().map(|s| s.request.clone()).collect(),
        }
    }
}

/// The report's polls and samples and the endpoint's new state, in one statement and so one
/// round trip, where they took three. Every data-modifying CTE runs to completion whatever the
/// statement returns, and all of them or none are stored, as before; an empty array inserts
/// nothing.
async fn write_report(
    conn: &mut PgConnection,
    unit: &IngestUnit<'_>,
    (polls, samples): (&[JudgedPoll], &[JudgedSample]),
    locked: &state::LockedState,
    stale_after: Option<jiff::Timestamp>,
) -> Result<(), RepoError> {
    let polls = PollColumns::of(polls);
    let samples = SampleColumns::of(samples);
    let row = state::StateColumns::of(locked, stale_after)?;
    sqlx::query!(
        "with polls as (
            insert into probe_polls
                (tenant_id, endpoint_id, observed_at, agent_id, generation, status, max_lag_ms,
                 failed_reads, bytes, ladder, renditions, received_at)
            select $1, $2, observed_at, $3, $4, status, max_lag_ms, failed_reads, bytes, ladder,
                   renditions, $5
              from unnest($6::timestamptz[], $7::text[], $8::bigint[], $9::int[], $10::bigint[],
                          $11::jsonb[], $12::jsonb[])
                   as p (observed_at, status, max_lag_ms, failed_reads, bytes, ladder,
                         renditions)
         ), samples as (
            insert into segment_samples
                (tenant_id, endpoint_id, observed_at, agent_id, generation, rendition, sequence,
                 segment_duration_ms, outcome, failure, time_to_first_byte_ms, total_ms, bytes,
                 speed_ratio, request, received_at)
            select $1, $2, observed_at, $3, $4, rendition, sequence, segment_duration_ms,
                   outcome, failure, time_to_first_byte_ms, total_ms, bytes, speed_ratio, request,
                   $5
              from unnest($13::timestamptz[], $14::text[], $15::bigint[], $16::float8[],
                          $17::text[], $18::jsonb[], $19::float8[], $20::float8[], $21::bigint[],
                          $22::float8[], $23::jsonb[])
                   as s (observed_at, rendition, sequence, segment_duration_ms, outcome, failure,
                         time_to_first_byte_ms, total_ms, bytes, speed_ratio, request)
         )
         update endpoint_state
            set status = $24, status_since = $25, reason = $26, checks = $27,
                last_observation_at = $28, stale_after = $29, memory = $30::text::json,
                memory_format = $31, recent_batches = $32, updated_at = $5, last_heard_at = $33
          where tenant_id = $1 and endpoint_id = $2",
        unit.tenant.as_uuid(),
        unit.report.endpoint_id.as_uuid(),
        unit.agent.as_uuid(),
        unit.report.generation,
        unit.received_at.to_sqlx() as _,
        &polls.observed_at as _,
        &polls.status as _,
        &polls.max_lag as _,
        &polls.failed,
        &polls.bytes,
        &polls.ladder as _,
        &polls.renditions,
        &samples.observed_at as _,
        &samples.rendition as _,
        &samples.sequence,
        &samples.duration,
        &samples.outcome as _,
        &samples.failure as _,
        &samples.ttfb as _,
        &samples.total as _,
        &samples.bytes,
        &samples.ratio as _,
        &samples.request as _,
        row.status,
        row.status_since as _,
        locked.reason,
        row.checks,
        row.last_observation_at as _,
        row.stale_after as _,
        row.memory,
        row.memory_format,
        &locked.recent_batches,
        row.last_heard_at as _,
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(())
}
