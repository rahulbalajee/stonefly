//! The engine's stores: assignment, staleness, rollups and partitions (ADR 0013, ADR 0015).
//!
//! Each method is one turn of one engine loop, safe to run from two replicas at once: a turn
//! that works on the whole fleet takes a transaction-scoped advisory lock and is skipped by the
//! replica that does not get it; a turn that works row by row claims rows with
//! `FOR UPDATE SKIP LOCKED`.

use async_trait::async_trait;
use jiff::{SignedDuration, Timestamp};
use jiff_sqlx::ToSqlx;
use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use stonefly_application::ports::{
    AssignmentPlanner, AssignmentStore, Expiry, IdGenerator, LiveAgent, PartitionPlanner,
    PartitionStore, PartitionSummary, PlaceableEndpoint, Placement, RebalanceSummary, RepoError,
    RollupStore, RollupSummary, StaleJudge, StalenessStore, StalenessSummary,
};
use stonefly_domain::ValidationError;
use stonefly_domain::agents::{AgentId, Region, Requirements};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{
    ChannelId, CredentialKind, EndpointId, SourceKind, StreamFormat,
};
use stonefly_domain::probe::{EndpointState, StatusChange};

use crate::agents::capabilities_from;
use crate::error::{corrupt, map_sqlx};
use crate::state::{self, ChangeSource};

/// Keys of the transaction-scoped advisory locks, one per fleet-wide turn. Arbitrary but
/// fixed: every replica and release must use the same ones.
const REBALANCE_LOCK: i64 = 0x5f0f_1a01;
const PARTITIONS_LOCK: i64 = 0x5f0f_1a02;

#[derive(Debug, Clone)]
pub struct PgEngineStore {
    pool: PgPool,
    transaction_timeout: std::time::Duration,
}

impl PgEngineStore {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            transaction_timeout: state::STATUS_TRANSACTION_TIMEOUT,
        }
    }

    /// Bounds each staleness transaction by `timeout` instead of
    /// [`STATUS_TRANSACTION_TIMEOUT`](crate::STATUS_TRANSACTION_TIMEOUT): for tests, which
    /// cannot wait out the real bound.
    pub fn with_transaction_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.transaction_timeout = timeout;
        self
    }
}

async fn try_lock(conn: &mut PgConnection, key: i64) -> Result<bool, RepoError> {
    sqlx::query_scalar!("select pg_try_advisory_xact_lock($1) as \"locked!\"", key)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_sqlx)
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[async_trait]
impl AssignmentStore for PgEngineStore {
    async fn rebalance(
        &self,
        now: Timestamp,
        live_since: Timestamp,
        planner: &dyn AssignmentPlanner,
    ) -> Result<Option<RebalanceSummary>, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        if !try_lock(&mut tx, REBALANCE_LOCK).await? {
            return Ok(None);
        }
        // An agent of a revoked token is not live, however recently it was seen: its
        // endpoints move at once and it is never handed another credential. Nor is one that
        // deregistered as it stopped: its endpoints move at this pass, not a liveness timeout
        // after its last request.
        let agents: Vec<LiveAgent> = sqlx::query!(
            "select g.id, g.tenant_id, g.region, g.source_kinds, g.credential_kinds, g.formats
               from agents g
               join agent_tokens t on t.tenant_id = g.tenant_id and t.id = g.token_id
              where g.last_seen_at >= $1 and g.deregistered_at is null
                and t.revoked_at is null",
            live_since.to_sqlx() as _,
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?
        .into_iter()
        .map(|row| LiveAgent {
            id: AgentId::from_uuid(row.id),
            tenant_id: TenantId::from_uuid(row.tenant_id),
            region: Region::restore(row.region),
            capabilities: capabilities_from(&row.source_kinds, &row.credential_kinds, &row.formats),
        })
        .collect();
        // Every live endpoint, and every deleted one still assigned to somebody.
        let endpoints = sqlx::query!(
            "select e.id, e.tenant_id, e.channel_id, e.enabled,
                    (e.deleted_at is not null) as \"deleted!\", e.source_kind, e.format,
                    ap.credential_kind as \"credential_kind?\",
                    a.agent_id as \"current_agent?\", a.generation as \"generation?\",
                    a.unassigned_reason as \"reason?\"
               from endpoints e
               left join assignments a on a.endpoint_id = e.id
               left join auth_profiles ap on ap.id = e.auth_profile_id and ap.tenant_id = e.tenant_id
              where e.deleted_at is null or a.agent_id is not null
              order by e.id",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        let mut summary = RebalanceSummary {
            live_agents: count(agents.len()),
            ..RebalanceSummary::default()
        };
        for row in endpoints {
            let credential = row
                .credential_kind
                .as_deref()
                .map(CredentialKind::parse)
                .transpose()
                .map_err(corrupt)?;
            let endpoint = PlaceableEndpoint {
                id: EndpointId::from_uuid(row.id),
                tenant_id: TenantId::from_uuid(row.tenant_id),
                channel_id: ChannelId::from_uuid(row.channel_id),
                probed: row.enabled && !row.deleted,
                requirements: Requirements {
                    source: SourceKind::parse(&row.source_kind).map_err(corrupt)?,
                    format: StreamFormat::parse(&row.format).map_err(corrupt)?,
                    credential,
                },
            };
            let (agent, reason) = match planner.place(&agents, &endpoint) {
                Placement::Agent(agent) => (Some(agent.as_uuid()), None),
                Placement::Nobody(reason) => (None, Some(reason)),
            };
            if agent.is_none() {
                summary.unassigned += 1;
            }
            match row.generation {
                None => {
                    sqlx::query!(
                        "insert into assignments
                            (endpoint_id, tenant_id, agent_id, generation, changed_at,
                             unassigned_reason)
                         values ($1, $2, $3, $4, $5, $6)",
                        row.id,
                        row.tenant_id,
                        agent,
                        i64::from(agent.is_some()),
                        now.to_sqlx() as _,
                        reason,
                    )
                    .execute(&mut *tx)
                    .await
                    .map_err(map_sqlx)?;
                    if agent.is_some() {
                        summary.moved += 1;
                    }
                }
                Some(_) if row.current_agent != agent => {
                    // Waits for every ingestion holding the row's share lock, so no report
                    // of the old generation is written after this commits.
                    sqlx::query!(
                        "update assignments
                            set agent_id = $2, generation = generation + 1, changed_at = $3,
                                unassigned_reason = $4
                          where endpoint_id = $1",
                        row.id,
                        agent,
                        now.to_sqlx() as _,
                        reason,
                    )
                    .execute(&mut *tx)
                    .await
                    .map_err(map_sqlx)?;
                    summary.moved += 1;
                }
                Some(_) if row.reason != reason => {
                    // Still nobody's, for another reason: no new generation is needed.
                    sqlx::query!(
                        "update assignments set unassigned_reason = $2 where endpoint_id = $1",
                        row.id,
                        reason,
                    )
                    .execute(&mut *tx)
                    .await
                    .map_err(map_sqlx)?;
                }
                Some(_) => {}
            }
        }
        tx.commit().await.map_err(map_sqlx)?;
        Ok(Some(summary))
    }

    async fn forget_agents(&self, unseen_since: Timestamp) -> Result<u64, RepoError> {
        // Under READ COMMITTED a heartbeat that lands meanwhile is seen again before the row
        // goes (the condition is rechecked on the newest row), so a returning agent is kept.
        // The probe tests it finished keep their results; their agent_id is set to null.
        let forgotten = sqlx::query!(
            "delete from agents g
              where g.last_seen_at < $1
                and not exists (select 1 from assignments a where a.agent_id = g.id)
                and not exists (select 1 from probe_tests t
                                 where t.agent_id = g.id and t.status = 'running')",
            unseen_since.to_sqlx() as _,
        )
        .execute(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(forgotten.rows_affected())
    }
}

#[async_trait]
impl StalenessStore for PgEngineStore {
    async fn expire_stale(
        &self,
        now: Timestamp,
        limit: u32,
        judge: &dyn StaleJudge,
        ids: &dyn IdGenerator,
    ) -> Result<StalenessSummary, RepoError> {
        let mut summary = StalenessSummary::default();
        for _ in 0..limit {
            // One row per transaction, so the channel lock a status change takes is held for
            // one endpoint only, never for a whole batch of them. Bounded like ingestion's, as
            // it may record a change (ADR 0015).
            let mut tx = state::begin_bounded(&self.pool, self.transaction_timeout).await?;
            // SKIP LOCKED: a row the other engine or an ingestion holds is left to it. A row an
            // ingestion refreshed no longer matches once its lock is released. Strictly before
            // now, as the domain expires strictly after the window.
            // A row a newer build wrote within the grace is its engine's to expire: left out
            // here, or it would be claimed again on every turn of this loop.
            let claimed = sqlx::query!(
                "select tenant_id, endpoint_id
                   from endpoint_state
                  where stale_after < $1
                    and (memory_format <= $2 or updated_at < $3)
                  order by stale_after
                  limit 1
                    for update skip locked",
                now.to_sqlx() as _,
                i32::try_from(EndpointState::MEMORY_FORMAT).unwrap_or(i32::MAX),
                now.checked_sub(state::NEWER_FORMAT_GRACE)
                    .unwrap_or(now)
                    .to_sqlx() as _,
            )
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx)?;
            let Some(row) = claimed else {
                break;
            };
            summary.examined += 1;
            let tenant = TenantId::from_uuid(row.tenant_id);
            let endpoint = EndpointId::from_uuid(row.endpoint_id);
            let mut locked = match state::lock(&mut tx, tenant, endpoint, now).await? {
                state::Lock::Held(locked) => locked,
                state::Lock::Missing | state::Lock::Newer { .. } => continue,
            };
            // A memory set aside turned the endpoint unknown already; that change is recorded
            // here, first, whatever the expiry finds.
            let mut changes: Vec<StatusChange> = Vec::new();
            if let Some((reset, change)) = locked.reset.take() {
                summary.memory_resets.push(reset);
                changes.extend(change);
            }
            let stale_after =
                match judge.expire(&mut locked.state, locked.profile, locked.heard_at, now) {
                    Expiry::NotYet { stale_after } => Some(stale_after),
                    Expiry::Expired(change) => {
                        if let Some(change) = &change {
                            locked.reason.clone_from(&change.reason);
                        }
                        changes.extend(change);
                        None
                    }
                };
            state::write(&mut tx, &locked, stale_after, now).await?;
            let minted = if changes.is_empty() {
                state::Minted::default()
            } else {
                summary.changed += 1;
                state::record_changes(
                    &mut tx,
                    &locked,
                    &changes,
                    ChangeSource::Staleness,
                    ids,
                    now,
                )
                .await?
            };
            tx.commit().await.map_err(map_sqlx)?;
            minted.committed();
        }
        Ok(summary)
    }
}

fn floor_minute(at: Timestamp) -> Timestamp {
    let seconds = at.as_second();
    Timestamp::from_second(seconds - seconds.rem_euclid(60)).unwrap_or(at)
}

fn floor_hour(at: Timestamp) -> Timestamp {
    let seconds = at.as_second();
    Timestamp::from_second(seconds - seconds.rem_euclid(3600)).unwrap_or(at)
}

fn buckets(from: Timestamp, to: Timestamp, size: i64) -> u32 {
    let seconds = to.as_second() - from.as_second();
    u32::try_from((seconds / size).max(0)).unwrap_or(u32::MAX)
}

/// Locks a rollup's progress row, creating it at `start` first if it has none. `None` when
/// the other replica holds it.
async fn claim_progress(
    conn: &mut PgConnection,
    rollup: &str,
    start: Timestamp,
) -> Result<Option<Timestamp>, RepoError> {
    sqlx::query!(
        "insert into rollup_progress (rollup, done_through) values ($1, $2)
         on conflict (rollup) do nothing",
        rollup,
        start.to_sqlx() as _,
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    let done = sqlx::query_scalar!(
        "select done_through as \"done_through: jiff_sqlx::Timestamp\"
           from rollup_progress where rollup = $1
           for update skip locked",
        rollup,
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(done.map(|t| t.to_jiff()))
}

async fn set_progress(
    conn: &mut PgConnection,
    rollup: &str,
    done: Timestamp,
) -> Result<(), RepoError> {
    sqlx::query!(
        "update rollup_progress set done_through = greatest(done_through, $2) where rollup = $1",
        rollup,
        done.to_sqlx() as _,
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(())
}

/// The most minutes one pass moves the minute rollup on, after the recompute window behind
/// them. A pass reads every endpoint's raw rows of its minutes in one statement, under the
/// statement timeout (10 s by default): at the plan's scale, 2,000 endpoints, an hour of
/// minutes took 5 to 9 s on a laptop, too close to it, while this quarter hour and the
/// 5-minute recompute window take under 2 s. After an outage the passes (every 30 s) catch up
/// 15 minutes each, 30 times real time, and every pass moves on, whatever the recompute
/// window (ADR 0015).
pub const MAX_PASS_ADVANCE: SignedDuration = SignedDuration::from_mins(15);

#[async_trait]
impl RollupStore for PgEngineStore {
    async fn roll_up(
        &self,
        now: Timestamp,
        settle: SignedDuration,
        recompute: SignedDuration,
    ) -> Result<Option<RollupSummary>, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // A minute is final once it closed `settle` ago.
        let closed = floor_minute(now.checked_sub(settle).unwrap_or(now));
        // A first pass starts one recompute window back: nothing older exists on a fresh
        // install, and finding the oldest row would scan every partition.
        let start = floor_minute(closed.checked_sub(recompute).unwrap_or(closed));
        let Some(minutes_done) = claim_progress(&mut tx, "minute", start).await? else {
            return Ok(None);
        };
        let Some(hours_done) = claim_progress(&mut tx, "hour", floor_hour(start)).await? else {
            return Ok(None);
        };
        // Late observations land up to the ingestion window back: recompute that far, and move
        // on by a bounded number of minutes.
        let from = floor_minute(minutes_done.checked_sub(recompute).unwrap_or(minutes_done));
        let to = closed.min(minutes_done.checked_add(MAX_PASS_ADVANCE).unwrap_or(closed));
        let mut summary = RollupSummary::default();
        let mut done = minutes_done;
        if to > from {
            roll_up_minutes(&mut tx, from, to, now).await?;
            set_progress(&mut tx, "minute", to).await?;
            summary.minutes = buckets(from, to, 60);
            done = done.max(to);
        }
        // An hour is final once every minute in it is; recompute the hours whose minutes were.
        let hours_to = floor_hour(done);
        let hours_from = floor_hour(hours_done.min(from));
        if hours_to > hours_from {
            roll_up_hours(&mut tx, hours_from, hours_to, now).await?;
            set_progress(&mut tx, "hour", hours_to).await?;
            summary.hours = buckets(hours_from, hours_to, 3600);
        }
        tx.commit().await.map_err(map_sqlx)?;
        Ok(Some(summary))
    }
}

/// Recomputes every endpoint's minutes in `[from, to)` from the raw rows. Minutes are UTC
/// whatever the session's time zone.
async fn roll_up_minutes(
    conn: &mut PgConnection,
    from: Timestamp,
    to: Timestamp,
    now: Timestamp,
) -> Result<(), RepoError> {
    sqlx::query!(
        "with polls as (
            select tenant_id, endpoint_id, date_trunc('minute', observed_at, 'UTC') as minute,
                   max(case status when 'down' then 3 when 'degraded' then 2
                                   when 'up' then 1 else 0 end) as worst,
                   count(*) filter (where status = 'up') as up,
                   count(*) filter (where status = 'degraded') as degraded,
                   count(*) filter (where status = 'down') as down,
                   count(*) filter (where status = 'unknown') as unknown,
                   sum(failed_reads) as failed_reads,
                   max(max_lag_ms) as max_lag_ms,
                   sum(bytes) as bytes
              from probe_polls
             where observed_at >= $1 and observed_at < $2
             group by 1, 2, 3
         ), samples as (
            select tenant_id, endpoint_id, date_trunc('minute', observed_at, 'UTC') as minute,
                   count(*) as samples,
                   count(*) filter (where outcome = 'failed') as failed_samples,
                   max(speed_ratio) as max_speed_ratio,
                   sum(bytes) as bytes
              from segment_samples
             where observed_at >= $1 and observed_at < $2
             group by 1, 2, 3
         )
         insert into endpoint_minute
            (tenant_id, endpoint_id, minute, worst_status, polls_up, polls_degraded,
             polls_down, polls_unknown, failed_reads, samples, failed_samples, max_lag_ms,
             max_speed_ratio, bytes, computed_at)
         select coalesce(p.tenant_id, s.tenant_id), coalesce(p.endpoint_id, s.endpoint_id),
                coalesce(p.minute, s.minute),
                case coalesce(p.worst, 0) when 3 then 'down' when 2 then 'degraded'
                                          when 1 then 'up' else 'unknown' end,
                coalesce(p.up, 0)::int, coalesce(p.degraded, 0)::int, coalesce(p.down, 0)::int,
                coalesce(p.unknown, 0)::int, coalesce(p.failed_reads, 0)::int,
                coalesce(s.samples, 0)::int, coalesce(s.failed_samples, 0)::int,
                p.max_lag_ms, s.max_speed_ratio,
                (coalesce(p.bytes, 0) + coalesce(s.bytes, 0))::bigint, $3
           from polls p
           full outer join samples s on s.endpoint_id = p.endpoint_id and s.minute = p.minute
         on conflict (endpoint_id, minute) do update
            set worst_status = excluded.worst_status, polls_up = excluded.polls_up,
                polls_degraded = excluded.polls_degraded, polls_down = excluded.polls_down,
                polls_unknown = excluded.polls_unknown, failed_reads = excluded.failed_reads,
                samples = excluded.samples, failed_samples = excluded.failed_samples,
                max_lag_ms = excluded.max_lag_ms, max_speed_ratio = excluded.max_speed_ratio,
                bytes = excluded.bytes, computed_at = excluded.computed_at",
        from.to_sqlx() as _,
        to.to_sqlx() as _,
        now.to_sqlx() as _,
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(())
}

/// Recomputes every endpoint's hours in `[from, to)` from its minutes.
async fn roll_up_hours(
    conn: &mut PgConnection,
    from: Timestamp,
    to: Timestamp,
    now: Timestamp,
) -> Result<(), RepoError> {
    sqlx::query!(
        "insert into endpoint_hour
            (tenant_id, endpoint_id, hour, worst_status, polls_up, polls_degraded, polls_down,
             polls_unknown, failed_reads, samples, failed_samples, max_lag_ms, max_speed_ratio,
             bytes, computed_at)
         select tenant_id, endpoint_id, date_trunc('hour', minute, 'UTC'),
                case max(case worst_status when 'down' then 3 when 'degraded' then 2
                                           when 'up' then 1 else 0 end)
                     when 3 then 'down' when 2 then 'degraded' when 1 then 'up'
                     else 'unknown' end,
                sum(polls_up)::int, sum(polls_degraded)::int, sum(polls_down)::int,
                sum(polls_unknown)::int, sum(failed_reads)::int, sum(samples)::int,
                sum(failed_samples)::int, max(max_lag_ms), max(max_speed_ratio),
                sum(bytes)::bigint, $3
           from endpoint_minute
          where minute >= $1 and minute < $2
          group by tenant_id, endpoint_id, date_trunc('hour', minute, 'UTC')
         on conflict (endpoint_id, hour) do update
            set worst_status = excluded.worst_status, polls_up = excluded.polls_up,
                polls_degraded = excluded.polls_degraded, polls_down = excluded.polls_down,
                polls_unknown = excluded.polls_unknown, failed_reads = excluded.failed_reads,
                samples = excluded.samples, failed_samples = excluded.failed_samples,
                max_lag_ms = excluded.max_lag_ms, max_speed_ratio = excluded.max_speed_ratio,
                bytes = excluded.bytes, computed_at = excluded.computed_at",
        from.to_sqlx() as _,
        to.to_sqlx() as _,
        now.to_sqlx() as _,
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(())
}

/// A partition or table name this module may put into DDL: lowercase letters, digits and
/// underscores only. Names come from the planner, never from a request; this keeps a bug
/// there from becoming SQL.
fn safe_identifier(name: &str) -> Result<&str, RepoError> {
    if !name.is_empty()
        && name.len() <= 63
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        Ok(name)
    } else {
        Err(corrupt(ValidationError::new(
            "partition",
            "a partition name must be lowercase letters, digits and underscores",
        )))
    }
}

/// How long partition upkeep waits for any lock before it leaves the step to its next pass.
/// Nothing upkeep does asks for a lock that inserts or reads of a partitioned table conflict
/// with, so ingestion never queues behind it; this bounds how long upkeep itself waits (for a
/// long reader, a DBA's DDL, the other engine), instead of holding a session open for as long
/// as they last.
pub const PARTITION_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// `lock_not_available`: a lock was not granted within `lock_timeout`.
fn lock_not_granted(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .and_then(|db| db.code())
        .is_some_and(|code| code == "55P03")
}

/// Whether an upkeep step ran or waited past the lock timeout and was left for later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Done,
    Deferred,
}

/// Runs one DDL statement on its own (outside any transaction block). Every name in it passed
/// `safe_identifier`, and any bound is a timestamp the planner computed, in RFC 3339.
async fn ddl(conn: &mut PgConnection, sql: String) -> Result<Step, RepoError> {
    match sqlx::query(AssertSqlSafe(sql)).execute(&mut *conn).await {
        Ok(_) => Ok(Step::Done),
        Err(err) if lock_not_granted(&err) => Ok(Step::Deferred),
        Err(err) => Err(map_sqlx(err)),
    }
}

/// Creates the table's missing partitions in one short transaction: each as a table of its
/// own, then attached. Attaching takes SHARE UPDATE EXCLUSIVE on the parent, which neither
/// inserts nor reads conflict with; `CREATE TABLE ... PARTITION OF` would take ACCESS
/// EXCLUSIVE, wait behind any long reader and hold every insert behind itself meanwhile.
async fn create_partitions(
    conn: &mut PgConnection,
    table: &str,
    specs: &[stonefly_application::ports::PartitionSpec],
) -> Result<Step, RepoError> {
    let mut tx = sqlx::Connection::begin(&mut *conn)
        .await
        .map_err(map_sqlx)?;
    for spec in specs {
        let name = safe_identifier(&spec.name)?;
        // `if not exists`: a table left detached inside its range is attached again.
        for sql in [
            format!(
                "create table if not exists {name} (like {table} including all excluding indexes)"
            ),
            format!(
                "alter table {table} attach partition {name} for values from ('{}') to ('{}')",
                spec.from, spec.to,
            ),
        ] {
            if ddl(&mut tx, sql).await? == Step::Deferred {
                tx.rollback().await.map_err(map_sqlx)?;
                return Ok(Step::Deferred);
            }
        }
    }
    tx.commit().await.map_err(map_sqlx)?;
    Ok(Step::Done)
}

/// Detaches a partition and drops it. `DETACH ... CONCURRENTLY` takes SHARE UPDATE EXCLUSIVE
/// and then waits for every transaction using the table to end, without blocking new ones; a
/// plain detach or a `DROP` of a partition would take ACCESS EXCLUSIVE on the parent. A wait
/// that runs past the lock timeout leaves the partition pending detach, which the next pass
/// finishes with `FINALIZE` (`finalize`).
async fn drop_partition(
    conn: &mut PgConnection,
    table: &str,
    name: &str,
    finalize: bool,
) -> Result<Step, RepoError> {
    let name = safe_identifier(name)?;
    let mode = if finalize { "finalize" } else { "concurrently" };
    if ddl(
        conn,
        format!("alter table {table} detach partition {name} {mode}"),
    )
    .await?
        == Step::Deferred
    {
        return Ok(Step::Deferred);
    }
    // Detached, the table stands alone: dropping it locks nothing that ingestion uses. Should
    // this wait or fail, the next pass finds it among the detached tables.
    ddl(conn, format!("drop table if exists {name}")).await
}

/// Drops tables named as the table's partitions but no longer attached, once their range is
/// past retention: what a pass interrupted between detaching and dropping leaves.
async fn drop_detached(
    conn: &mut PgConnection,
    table: &'static str,
    planner: &dyn PartitionPlanner,
    summary: &mut PartitionSummary,
) -> Result<(), RepoError> {
    let detached = sqlx::query_scalar!(
        "select c.relname as \"name!\"
           from pg_class c
          where c.relkind = 'r' and not c.relispartition
            and starts_with(c.relname, $1 || '_p')
            and c.relnamespace = (select relnamespace from pg_class
                                   where relname = $1 and relkind = 'p')
          order by c.relname",
        table,
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    if detached.is_empty() {
        return Ok(());
    }
    // The planner parses each name and keeps only this table's partitions past retention.
    for name in planner.actions(table, &detached).drop {
        let step = ddl(
            conn,
            format!("drop table if exists {}", safe_identifier(&name)?),
        )
        .await?;
        match step {
            Step::Done => summary.dropped.push(name),
            Step::Deferred => summary.deferred.push(name),
        }
    }
    Ok(())
}

/// One table's upkeep: finish a detach an earlier pass left pending, create what is missing,
/// detach and drop what is past retention, then drop what an interrupted pass left detached.
async fn maintain_table(
    conn: &mut PgConnection,
    table: &'static str,
    planner: &dyn PartitionPlanner,
    summary: &mut PartitionSummary,
) -> Result<(), RepoError> {
    let parent = safe_identifier(table)?;
    let partitions = sqlx::query!(
        "select c.relname as \"name!\", i.inhdetachpending as \"pending!\"
           from pg_inherits i
           join pg_class c on c.oid = i.inhrelid
           join pg_class p on p.oid = i.inhparent
          where p.relname = $1
          order by c.relname",
        table,
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    let existing: Vec<String> = partitions.iter().map(|row| row.name.clone()).collect();
    let actions = planner.actions(table, &existing);
    // A table has at most one partition pending detach, and no other can be detached until it
    // is finished. Upkeep only ever detaches what it drops: one that is not (a DBA's) is left
    // alone, and so are this table's drops until it is finished.
    let pending = partitions
        .iter()
        .find(|row| row.pending)
        .map(|row| &row.name);
    let mut drops_wait = false;
    if let Some(pending) = pending {
        if actions.drop.contains(pending) {
            match drop_partition(conn, parent, pending, true).await? {
                Step::Done => summary.dropped.push(pending.clone()),
                Step::Deferred => {
                    summary.deferred.push(pending.clone());
                    drops_wait = true;
                }
            }
        } else {
            drops_wait = true;
        }
    }
    if !actions.create.is_empty() {
        let names = actions.create.iter().map(|spec| spec.name.clone());
        match create_partitions(conn, parent, &actions.create).await? {
            Step::Done => summary.created.extend(names),
            Step::Deferred => summary.deferred.extend(names),
        }
    }
    for name in actions.drop {
        if pending == Some(&name) {
            continue;
        }
        if drops_wait {
            summary.deferred.push(name);
            continue;
        }
        match drop_partition(conn, parent, &name, false).await? {
            Step::Done => summary.dropped.push(name),
            Step::Deferred => {
                // Either pending detach now, which holds back the table's other drops, or
                // detached and not dropped, which the sweep below or the next pass drops.
                summary.deferred.push(name);
                drops_wait = true;
            }
        }
    }
    drop_detached(conn, table, planner, summary).await
}

#[async_trait]
impl PartitionStore for PgEngineStore {
    async fn maintain(
        &self,
        planner: &dyn PartitionPlanner,
    ) -> Result<Option<PartitionSummary>, RepoError> {
        // A connection of its own, taken out of the pool and closed at the end: DETACH
        // CONCURRENTLY cannot run inside a transaction block, so the lock timeout and the
        // advisory lock are the session's, and neither may reach a pooled connection, even
        // when this future is dropped halfway (its connection is then simply closed).
        let mut conn = self.pool.acquire().await.map_err(map_sqlx)?.detach();
        let outcome = maintain_on(&mut conn, planner).await;
        sqlx::Connection::close(conn).await.ok();
        outcome
    }
}

async fn maintain_on(
    conn: &mut PgConnection,
    planner: &dyn PartitionPlanner,
) -> Result<Option<PartitionSummary>, RepoError> {
    // One engine at a time, for the whole pass across its transactions.
    let locked = sqlx::query_scalar!(
        "select pg_try_advisory_lock($1) as \"locked!\"",
        PARTITIONS_LOCK
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    if !locked {
        return Ok(None);
    }
    sqlx::query!(
        "select set_config('lock_timeout', $1, false)",
        format!("{}ms", PARTITION_LOCK_TIMEOUT.as_millis()),
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    let mut summary = PartitionSummary::default();
    for table in planner.tables() {
        maintain_table(conn, table, planner, &mut summary).await?;
    }
    Ok(Some(summary))
}
