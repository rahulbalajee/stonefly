//! Ingestion's transaction (ADR 0015): fence, lock, judge, write, announce.

use async_trait::async_trait;
use jiff_sqlx::ToSqlx;
use sqlx::{PgConnection, PgPool};
use stonefly_application::ports::{
    IdGenerator, IngestOutcome, IngestStore, IngestUnit, JudgedPoll, JudgedSample, RepoError,
    ReportJudge,
};
use stonefly_domain::agents::AgentId;
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::EndpointId;

use crate::error::map_sqlx;
use crate::state::{self, ChangeSource, Lock};

#[derive(Debug, Clone)]
pub struct PgIngestStore {
    pool: PgPool,
    transaction_timeout: std::time::Duration,
}

impl PgIngestStore {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            transaction_timeout: state::STATUS_TRANSACTION_TIMEOUT,
        }
    }

    /// Bounds each ingestion transaction by `timeout` instead of
    /// [`STATUS_TRANSACTION_TIMEOUT`](crate::STATUS_TRANSACTION_TIMEOUT): for tests, which
    /// cannot wait out the real bound.
    pub fn with_transaction_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.transaction_timeout = timeout;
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
    async fn ingest(
        &self,
        unit: IngestUnit<'_>,
        judge: &dyn ReportJudge,
        ids: &dyn IdGenerator,
    ) -> Result<IngestOutcome, RepoError> {
        let report = unit.report;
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
        let judgement = judge.judge(&mut locked.state, locked.profile);
        changes.extend(judgement.changes);
        locked.remember_batch(unit.batch_id);
        locked.reason = locked.state.reason();
        // The newest heard wins: a delayed batch never moves the endpoint's staleness back.
        locked.heard_at = Some(
            locked
                .heard_at
                .map_or(unit.heard_at, |heard| heard.max(unit.heard_at)),
        );
        insert_polls(&mut tx, &unit, &judgement.polls).await?;
        insert_samples(&mut tx, &unit, &judgement.samples).await?;
        let stale_after = stale_after(&locked);
        state::write(&mut tx, &locked, stale_after, unit.received_at).await?;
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

/// Every poll of the report in one statement.
async fn insert_polls(
    conn: &mut PgConnection,
    unit: &IngestUnit<'_>,
    polls: &[JudgedPoll],
) -> Result<(), RepoError> {
    if polls.is_empty() {
        return Ok(());
    }
    let observed_at: Vec<jiff_sqlx::Timestamp> = polls
        .iter()
        .map(|poll| poll.observed_at.to_sqlx())
        .collect();
    let status: Vec<&str> = polls.iter().map(|poll| poll.status.as_str()).collect();
    let max_lag: Vec<Option<i64>> = polls
        .iter()
        .map(|poll| poll.max_lag.map(lag_millis))
        .collect();
    let failed: Vec<i32> = polls
        .iter()
        .map(|poll| i32::try_from(poll.failed_reads).unwrap_or(i32::MAX))
        .collect();
    let bytes: Vec<i64> = polls
        .iter()
        .map(|poll| i64::try_from(poll.bytes).unwrap_or(i64::MAX))
        .collect();
    let ladder: Vec<Option<serde_json::Value>> =
        polls.iter().map(|poll| poll.ladder.clone()).collect();
    let renditions: Vec<serde_json::Value> = polls
        .iter()
        .map(|poll| serde_json::Value::Array(poll.renditions.clone()))
        .collect();
    sqlx::query!(
        "insert into probe_polls
            (tenant_id, endpoint_id, observed_at, agent_id, generation, status, max_lag_ms,
             failed_reads, bytes, ladder, renditions, received_at)
         select $1, $2, observed_at, $3, $4, status, max_lag_ms, failed_reads, bytes, ladder,
                renditions, $5
           from unnest($6::timestamptz[], $7::text[], $8::bigint[], $9::int[], $10::bigint[],
                       $11::jsonb[], $12::jsonb[])
                as p (observed_at, status, max_lag_ms, failed_reads, bytes, ladder, renditions)",
        unit.tenant.as_uuid(),
        unit.report.endpoint_id.as_uuid(),
        unit.agent.as_uuid(),
        unit.report.generation,
        unit.received_at.to_sqlx() as _,
        &observed_at as _,
        &status as _,
        &max_lag as _,
        &failed,
        &bytes,
        &ladder as _,
        &renditions,
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(())
}

/// Every sample of the report in one statement.
async fn insert_samples(
    conn: &mut PgConnection,
    unit: &IngestUnit<'_>,
    samples: &[JudgedSample],
) -> Result<(), RepoError> {
    if samples.is_empty() {
        return Ok(());
    }
    let observed_at: Vec<jiff_sqlx::Timestamp> = samples
        .iter()
        .map(|sample| sample.observed_at.to_sqlx())
        .collect();
    let rendition: Vec<&str> = samples.iter().map(|s| s.rendition.as_str()).collect();
    let sequence: Vec<i64> = samples
        .iter()
        .map(|s| i64::try_from(s.sequence).unwrap_or(i64::MAX))
        .collect();
    let duration: Vec<f64> = samples.iter().map(|s| millis(s.segment_duration)).collect();
    let outcome: Vec<&str> = samples
        .iter()
        .map(|s| {
            if s.failure.is_some() {
                "failed"
            } else {
                "downloaded"
            }
        })
        .collect();
    let failure: Vec<Option<serde_json::Value>> =
        samples.iter().map(|s| s.failure.clone()).collect();
    let ttfb: Vec<Option<f64>> = samples
        .iter()
        .map(|s| s.time_to_first_byte.map(millis))
        .collect();
    let total: Vec<Option<f64>> = samples.iter().map(|s| s.total.map(millis)).collect();
    let bytes: Vec<i64> = samples
        .iter()
        .map(|s| i64::try_from(s.bytes).unwrap_or(i64::MAX))
        .collect();
    let ratio: Vec<Option<f64>> = samples
        .iter()
        .map(|s| s.speed_ratio.filter(|ratio| ratio.is_finite()))
        .collect();
    let request: Vec<Option<serde_json::Value>> =
        samples.iter().map(|s| s.request.clone()).collect();
    sqlx::query!(
        "insert into segment_samples
            (tenant_id, endpoint_id, observed_at, agent_id, generation, rendition, sequence,
             segment_duration_ms, outcome, failure, time_to_first_byte_ms, total_ms, bytes,
             speed_ratio, request, received_at)
         select $1, $2, observed_at, $3, $4, rendition, sequence, segment_duration_ms, outcome,
                failure, time_to_first_byte_ms, total_ms, bytes, speed_ratio, request, $5
           from unnest($6::timestamptz[], $7::text[], $8::bigint[], $9::float8[], $10::text[],
                       $11::jsonb[], $12::float8[], $13::float8[], $14::bigint[], $15::float8[],
                       $16::jsonb[])
                as s (observed_at, rendition, sequence, segment_duration_ms, outcome, failure,
                      time_to_first_byte_ms, total_ms, bytes, speed_ratio, request)",
        unit.tenant.as_uuid(),
        unit.report.endpoint_id.as_uuid(),
        unit.agent.as_uuid(),
        unit.report.generation,
        unit.received_at.to_sqlx() as _,
        &observed_at as _,
        &rendition as _,
        &sequence,
        &duration,
        &outcome as _,
        &failure as _,
        &ttfb as _,
        &total as _,
        &bytes,
        &ratio as _,
        &request as _,
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(())
}
