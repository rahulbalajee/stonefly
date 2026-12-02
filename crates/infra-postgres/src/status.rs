//! Reads of the judged status and the observations behind it (PR 1.4.8).
//!
//! Every query filters on the tenant, and every one is served by an index: the channel and
//! endpoint keys, the state rows' primary keys, `status_changes (tenant_id, endpoint_id, at)`
//! and `(tenant_id, endpoint_id, to_status, at)`, and the observation tables' `(endpoint_id, observed_at)` and rollups' `(endpoint_id,
//! minute|hour)` within the time range (`crates/infra-postgres/tests/status.rs` checks the
//! plans on a seeded database).

use std::time::Duration;

use async_trait::async_trait;
use jiff::SignedDuration;
use jiff_sqlx::{Timestamp, ToSqlx};
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction};
use stonefly_application::ports::{
    Bucket, ChangeCursor, ChangeRow, ChangeSource, ChannelRows, ChannelStatusRow,
    EndpointDetailRow, EndpointStatusRow, LatestMeasures, OverviewFilter, OverviewRows, Page,
    PageRequest, PollCursor, PollRow, PollSummary, RepoError, Resolution, SampleCursor, SampleRow,
    StatusCounts, StatusStore, StripCell, Strips, TimeRange,
};
use stonefly_domain::ValidationError;
use stonefly_domain::agents::AgentId;
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{AuthProfileId, ChannelId, EndpointId, LabelSelector};
use stonefly_domain::probe::{CheckResult, Status};
use uuid::Uuid;

use crate::error::{corrupt, map_sqlx};
use crate::rows::{fetch_limit, labels_from_json, page, selector_to_json};
use crate::state::status_from;

/// The reason an endpoint has before its first report: what a fresh state row says.
const NO_READ_YET: &str = "no successful read yet";

/// The longest the overview's or a channel's snapshot is held open, from its first statement
/// to its end; each statement in it also has the pool's statement timeout. A snapshot holds
/// back vacuum's horizon while it is open, and the reads in it take milliseconds
/// (`overview_scale`), so a read held up past this (a lock queue, a stalled connection) is
/// ended, its connection closed by the server, and answered as unavailable for the console to
/// retry.
pub const STATUS_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct PgStatusStore {
    pool: PgPool,
    snapshot_timeout: Duration,
}

impl PgStatusStore {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            snapshot_timeout: STATUS_SNAPSHOT_TIMEOUT,
        }
    }

    /// Bounds each snapshot read by `timeout` instead of [`STATUS_SNAPSHOT_TIMEOUT`]: for
    /// tests, which cannot wait out the real bound.
    pub fn with_snapshot_timeout(mut self, timeout: Duration) -> Self {
        self.snapshot_timeout = timeout;
        self
    }

    /// Begins a read-only `REPEATABLE READ` transaction, so every statement in it reads the
    /// one snapshot its first statement takes: rows and counts read by separate statements
    /// then describe the same moment, whatever commits between them. Bounded as a whole by
    /// `transaction_timeout`.
    async fn begin_snapshot(&self) -> Result<Transaction<'static, Postgres>, RepoError> {
        // One simple query, one round trip, as ingestion's bounded begin. The bound is a whole
        // number of milliseconds computed here, never input, and never 0 (no limit).
        let millis = self.snapshot_timeout.as_nanos().div_ceil(1_000_000).max(1);
        self.pool
            .begin_with(AssertSqlSafe(format!(
                "begin isolation level repeatable read, read only; \
                 set local transaction_timeout = {millis}"
            )))
            .await
            .map_err(map_sqlx)
    }
}

fn uuids(ids: impl IntoIterator<Item = Uuid>) -> Vec<Uuid> {
    ids.into_iter().collect()
}

fn millis(ms: Option<i64>) -> Option<SignedDuration> {
    ms.map(SignedDuration::from_millis)
}

pub(crate) fn source_from(raw: &str) -> Result<ChangeSource, RepoError> {
    ChangeSource::parse(raw).ok_or_else(|| {
        corrupt(ValidationError::new(
            "source",
            "is not a known change source",
        ))
    })
}

/// The worst status of a bucket from its poll counts; `None` without polls (a bucket with
/// only segment samples was observed, but nothing in it was judged).
fn worst(
    up: i64,
    degraded: i64,
    down: i64,
    unknown: i64,
    stored: &str,
) -> Result<Option<Status>, RepoError> {
    if up + degraded + down + unknown == 0 {
        Ok(None)
    } else {
        status_from(stored).map(Some)
    }
}

/// A status from its rank in the rollup's aggregation (`down` 3, `degraded` 2, `up` 1).
fn status_of_rank(rank: i32) -> Status {
    match rank {
        3 => Status::Down,
        2 => Status::Degraded,
        1 => Status::Up,
        _ => Status::Unknown,
    }
}

/// Check results as the state row keeps them. A result this build cannot read (a check kind
/// a newer build added) is left out rather than failing the whole read.
fn checks_from(value: Option<Value>) -> Vec<CheckResult> {
    match value {
        Some(Value::Array(items)) => items
            .into_iter()
            .filter_map(|item| serde_json::from_value(item).ok())
            .collect(),
        Some(_) | None => Vec::new(),
    }
}

struct ChannelRecord {
    id: Uuid,
    name: String,
    labels: Value,
    status: String,
    since: Option<Timestamp>,
    version: i64,
}

impl TryFrom<ChannelRecord> for ChannelStatusRow {
    type Error = RepoError;

    fn try_from(row: ChannelRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            id: ChannelId::from_uuid(row.id),
            name: row.name,
            labels: labels_from_json(row.labels)?,
            status: status_from(&row.status)?,
            since: row.since.map(|t| t.to_jiff()),
            version: row.version,
        })
    }
}

struct EndpointRecord {
    id: Uuid,
    channel_id: Uuid,
    name: String,
    enabled: bool,
    status: String,
    since: Option<Timestamp>,
    reason: Option<String>,
    version: i64,
    last_observation_at: Option<Timestamp>,
    stale_after: Option<Timestamp>,
    checks: Option<Value>,
    agent_id: Option<Uuid>,
    unassigned_reason: Option<String>,
    generation: Option<i64>,
    assigned_at: Option<Timestamp>,
    auth_profile_id: Option<Uuid>,
}

impl TryFrom<EndpointRecord> for EndpointDetailRow {
    type Error = RepoError;

    fn try_from(row: EndpointRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            status: EndpointStatusRow {
                id: EndpointId::from_uuid(row.id),
                channel_id: ChannelId::from_uuid(row.channel_id),
                name: row.name,
                enabled: row.enabled,
                status: status_from(&row.status)?,
                since: row.since.map(|t| t.to_jiff()),
                reason: row.reason.unwrap_or_else(|| NO_READ_YET.to_owned()),
                version: row.version,
                last_observation_at: row.last_observation_at.map(|t| t.to_jiff()),
                agent: row.agent_id.map(AgentId::from_uuid),
                unassigned_reason: row.unassigned_reason,
            },
            checks: checks_from(row.checks),
            stale_after: row.stale_after.map(|t| t.to_jiff()),
            generation: row.generation,
            assigned_at: row.assigned_at.map(|t| t.to_jiff()),
            auth_profile_id: row.auth_profile_id.map(AuthProfileId::from_uuid),
        })
    }
}

struct PollRecord {
    observed_at: Timestamp,
    agent_id: Uuid,
    generation: i64,
    status: String,
    max_lag_ms: Option<i64>,
    failed_reads: i32,
    bytes: i64,
    ladder: Option<Value>,
    renditions: Value,
}

impl TryFrom<PollRecord> for PollRow {
    type Error = RepoError;

    fn try_from(row: PollRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            observed_at: row.observed_at.to_jiff(),
            agent: AgentId::from_uuid(row.agent_id),
            generation: row.generation,
            status: status_from(&row.status)?,
            max_lag: millis(row.max_lag_ms),
            failed_reads: i64::from(row.failed_reads),
            bytes: row.bytes,
            ladder: row.ladder,
            renditions: match row.renditions {
                Value::Array(reads) => reads,
                // Always an array as ingestion writes it; anything else is shown as one read.
                other @ (Value::Null
                | Value::Bool(_)
                | Value::Number(_)
                | Value::String(_)
                | Value::Object(_)) => vec![other],
            },
        })
    }
}

struct SampleRecord {
    observed_at: Timestamp,
    agent_id: Uuid,
    generation: i64,
    rendition: String,
    sequence: i64,
    segment_duration_ms: f64,
    failure: Option<Value>,
    time_to_first_byte_ms: Option<f64>,
    total_ms: Option<f64>,
    bytes: i64,
    speed_ratio: Option<f64>,
    request: Option<Value>,
}

impl From<SampleRecord> for SampleRow {
    fn from(row: SampleRecord) -> Self {
        Self {
            observed_at: row.observed_at.to_jiff(),
            agent: AgentId::from_uuid(row.agent_id),
            generation: row.generation,
            rendition: row.rendition,
            sequence: row.sequence,
            segment_duration_ms: row.segment_duration_ms,
            failure: row.failure,
            time_to_first_byte_ms: row.time_to_first_byte_ms,
            total_ms: row.total_ms,
            bytes: row.bytes,
            speed_ratio: row.speed_ratio,
            request: row.request,
        }
    }
}

pub(crate) struct ChangeRecord {
    pub(crate) id: Uuid,
    pub(crate) endpoint_id: Uuid,
    pub(crate) channel_id: Uuid,
    pub(crate) from_status: String,
    pub(crate) to_status: String,
    pub(crate) at: Timestamp,
    pub(crate) reason: String,
    pub(crate) source: String,
    pub(crate) recorded_at: Timestamp,
}

impl TryFrom<ChangeRecord> for ChangeRow {
    type Error = RepoError;

    fn try_from(row: ChangeRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            endpoint_id: EndpointId::from_uuid(row.endpoint_id),
            channel_id: ChannelId::from_uuid(row.channel_id),
            from: status_from(&row.from_status)?,
            to: status_from(&row.to_status)?,
            at: row.at.to_jiff(),
            reason: row.reason,
            source: source_from(&row.source)?,
            recorded_at: row.recorded_at.to_jiff(),
        })
    }
}

struct BucketRecord {
    endpoint_id: Uuid,
    start: Timestamp,
    worst_status: String,
    polls_up: i64,
    polls_degraded: i64,
    polls_down: i64,
    polls_unknown: i64,
    failed_reads: i64,
    samples: i64,
    failed_samples: i64,
    max_lag_ms: Option<i64>,
    max_speed_ratio: Option<f64>,
    bytes: i64,
}

impl BucketRecord {
    fn into_bucket(self, provisional: bool) -> Result<Bucket, RepoError> {
        Ok(Bucket {
            endpoint: EndpointId::from_uuid(self.endpoint_id),
            start: self.start.to_jiff(),
            worst: worst(
                self.polls_up,
                self.polls_degraded,
                self.polls_down,
                self.polls_unknown,
                &self.worst_status,
            )?,
            polls_up: self.polls_up,
            polls_degraded: self.polls_degraded,
            polls_down: self.polls_down,
            polls_unknown: self.polls_unknown,
            failed_reads: self.failed_reads,
            samples: self.samples,
            failed_samples: self.failed_samples,
            max_lag: millis(self.max_lag_ms),
            max_speed_ratio: self.max_speed_ratio,
            bytes: self.bytes,
            provisional,
        })
    }
}

impl PgStatusStore {
    /// How far the rollup has got: every bucket starting before this was computed at least
    /// once. `None` before its first pass.
    async fn done_through(&self, rollup: &str) -> Result<Option<jiff::Timestamp>, RepoError> {
        let done = sqlx::query_scalar!(
            "select done_through as \"done_through: Timestamp\"
               from rollup_progress where rollup = $1",
            rollup,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(done.map(|t| t.to_jiff()))
    }

    async fn minute_buckets(
        &self,
        tenant: TenantId,
        endpoints: &[Uuid],
        range: TimeRange,
    ) -> Result<Vec<Bucket>, RepoError> {
        let done = self.done_through("minute").await?;
        // Rolled up: [from, min(to, done)). Not yet: [max(from, done), to), from the raw rows.
        let rolled_to = done.map_or(range.from, |done| done.min(range.to));
        let fresh_from = done.map_or(range.from, |done| done.max(range.from));
        let mut buckets = Vec::new();
        if rolled_to > range.from {
            let rows = sqlx::query_as!(
                BucketRecord,
                "select endpoint_id, minute as \"start: Timestamp\", worst_status,
                        polls_up::bigint as \"polls_up!\",
                        polls_degraded::bigint as \"polls_degraded!\",
                        polls_down::bigint as \"polls_down!\",
                        polls_unknown::bigint as \"polls_unknown!\",
                        failed_reads::bigint as \"failed_reads!\", samples::bigint as \"samples!\",
                        failed_samples::bigint as \"failed_samples!\", max_lag_ms,
                        max_speed_ratio, bytes
                   from endpoint_minute
                  where tenant_id = $1 and endpoint_id = any($2)
                    and minute >= $3 and minute < $4",
                tenant.as_uuid(),
                endpoints,
                range.from.to_sqlx() as _,
                rolled_to.to_sqlx() as _,
            )
            .fetch_all(&self.pool)
            .await
            .map_err(map_sqlx)?;
            for row in rows {
                buckets.push(row.into_bucket(false)?);
            }
        }
        if range.to > fresh_from {
            // The rollup's own aggregation, read instead of written (engine.rs).
            let rows = sqlx::query_as!(
                BucketRecord,
                "with polls as (
                    select endpoint_id, date_trunc('minute', observed_at, 'UTC') as minute,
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
                     where tenant_id = $1 and endpoint_id = any($2)
                       and observed_at >= $3 and observed_at < $4
                     group by 1, 2
                 ), samples as (
                    select endpoint_id, date_trunc('minute', observed_at, 'UTC') as minute,
                           count(*) as samples,
                           count(*) filter (where outcome = 'failed') as failed_samples,
                           max(speed_ratio) as max_speed_ratio,
                           sum(bytes) as bytes
                      from segment_samples
                     where tenant_id = $1 and endpoint_id = any($2)
                       and observed_at >= $3 and observed_at < $4
                     group by 1, 2
                 )
                 select coalesce(p.endpoint_id, s.endpoint_id) as \"endpoint_id!\",
                        coalesce(p.minute, s.minute) as \"start!: Timestamp\",
                        case coalesce(p.worst, 0) when 3 then 'down' when 2 then 'degraded'
                                                  when 1 then 'up' else 'unknown' end
                            as \"worst_status!\",
                        coalesce(p.up, 0)::bigint as \"polls_up!\",
                        coalesce(p.degraded, 0)::bigint as \"polls_degraded!\",
                        coalesce(p.down, 0)::bigint as \"polls_down!\",
                        coalesce(p.unknown, 0)::bigint as \"polls_unknown!\",
                        coalesce(p.failed_reads, 0)::bigint as \"failed_reads!\",
                        coalesce(s.samples, 0)::bigint as \"samples!\",
                        coalesce(s.failed_samples, 0)::bigint as \"failed_samples!\",
                        p.max_lag_ms as \"max_lag_ms?\", s.max_speed_ratio as \"max_speed_ratio?\",
                        (coalesce(p.bytes, 0) + coalesce(s.bytes, 0))::bigint as \"bytes!\"
                   from polls p
                   full outer join samples s
                     on s.endpoint_id = p.endpoint_id and s.minute = p.minute",
                tenant.as_uuid(),
                endpoints,
                fresh_from.to_sqlx() as _,
                range.to.to_sqlx() as _,
            )
            .fetch_all(&self.pool)
            .await
            .map_err(map_sqlx)?;
            for row in rows {
                buckets.push(row.into_bucket(true)?);
            }
        }
        Ok(buckets)
    }

    async fn hour_buckets(
        &self,
        tenant: TenantId,
        endpoints: &[Uuid],
        range: TimeRange,
    ) -> Result<Vec<Bucket>, RepoError> {
        let done = self.done_through("hour").await?;
        let rolled_to = done.map_or(range.from, |done| done.min(range.to));
        let fresh_from = done.map_or(range.from, |done| done.max(range.from));
        let mut buckets = Vec::new();
        if rolled_to > range.from {
            let rows = sqlx::query_as!(
                BucketRecord,
                "select endpoint_id, hour as \"start: Timestamp\", worst_status,
                        polls_up::bigint as \"polls_up!\",
                        polls_degraded::bigint as \"polls_degraded!\",
                        polls_down::bigint as \"polls_down!\",
                        polls_unknown::bigint as \"polls_unknown!\",
                        failed_reads::bigint as \"failed_reads!\", samples::bigint as \"samples!\",
                        failed_samples::bigint as \"failed_samples!\", max_lag_ms,
                        max_speed_ratio, bytes
                   from endpoint_hour
                  where tenant_id = $1 and endpoint_id = any($2)
                    and hour >= $3 and hour < $4",
                tenant.as_uuid(),
                endpoints,
                range.from.to_sqlx() as _,
                rolled_to.to_sqlx() as _,
            )
            .fetch_all(&self.pool)
            .await
            .map_err(map_sqlx)?;
            for row in rows {
                buckets.push(row.into_bucket(false)?);
            }
        }
        if range.to > fresh_from {
            // The hours the engine has not closed yet, from the minutes rolled up so far.
            let rows = sqlx::query_as!(
                BucketRecord,
                "select endpoint_id, date_trunc('hour', minute, 'UTC') as \"start!: Timestamp\",
                        case max(case worst_status when 'down' then 3 when 'degraded' then 2
                                                   when 'up' then 1 else 0 end)
                             when 3 then 'down' when 2 then 'degraded' when 1 then 'up'
                             else 'unknown' end as \"worst_status!\",
                        sum(polls_up)::bigint as \"polls_up!\",
                        sum(polls_degraded)::bigint as \"polls_degraded!\",
                        sum(polls_down)::bigint as \"polls_down!\",
                        sum(polls_unknown)::bigint as \"polls_unknown!\",
                        sum(failed_reads)::bigint as \"failed_reads!\",
                        sum(samples)::bigint as \"samples!\",
                        sum(failed_samples)::bigint as \"failed_samples!\",
                        max(max_lag_ms) as max_lag_ms, max(max_speed_ratio) as max_speed_ratio,
                        sum(bytes)::bigint as \"bytes!\"
                   from endpoint_minute
                  where tenant_id = $1 and endpoint_id = any($2)
                    and minute >= $3 and minute < $4
                  group by endpoint_id, date_trunc('hour', minute, 'UTC')",
                tenant.as_uuid(),
                endpoints,
                fresh_from.to_sqlx() as _,
                range.to.to_sqlx() as _,
            )
            .fetch_all(&self.pool)
            .await
            .map_err(map_sqlx)?;
            for row in rows {
                buckets.push(row.into_bucket(true)?);
            }
        }
        Ok(buckets)
    }
}

/// A page of live channels in id order with their status.
async fn channels_page(
    conn: &mut PgConnection,
    tenant: TenantId,
    filter: &OverviewFilter,
    request: PageRequest,
) -> Result<Page<ChannelStatusRow>, RepoError> {
    let statuses: Vec<&str> = filter.statuses.iter().map(|s| s.as_str()).collect();
    let rows = sqlx::query_as!(
        ChannelRecord,
        "select c.id, c.name, c.labels,
                coalesce(cs.status, 'unknown') as \"status!\",
                cs.status_since as \"since?: Timestamp\",
                coalesce(cs.version, 0) as \"version!\"
           from channels c
           left join channel_state cs on cs.channel_id = c.id
          where c.tenant_id = $1 and c.deleted_at is null
            and ($2::uuid is null or c.id > $2)
            and c.labels @> $3
            and (cardinality($4::text[]) = 0 or coalesce(cs.status, 'unknown') = any($4))
          order by c.id
          limit $5",
        tenant.as_uuid(),
        request.after,
        selector_to_json(&filter.labels),
        &statuses as _,
        fetch_limit(request.limit),
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    let rows = rows
        .into_iter()
        .map(|row| Ok((row.id, ChannelStatusRow::try_from(row)?)))
        .collect::<Result<Vec<_>, RepoError>>()?;
    Ok(page(rows, request.limit))
}

/// How many live channels matching `labels` are at each status.
async fn channel_counts(
    conn: &mut PgConnection,
    tenant: TenantId,
    labels: &LabelSelector,
) -> Result<StatusCounts, RepoError> {
    let rows = sqlx::query!(
        "select coalesce(cs.status, 'unknown') as \"status!\", count(*) as \"count!\"
           from channels c
           left join channel_state cs on cs.channel_id = c.id
          where c.tenant_id = $1 and c.deleted_at is null and c.labels @> $2
          group by 1",
        tenant.as_uuid(),
        selector_to_json(labels),
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    let mut counts = StatusCounts::default();
    for row in rows {
        counts.add(
            status_from(&row.status)?,
            u64::try_from(row.count).unwrap_or(0),
        );
    }
    Ok(counts)
}

async fn channel_row(
    conn: &mut PgConnection,
    tenant: TenantId,
    id: ChannelId,
) -> Result<Option<ChannelStatusRow>, RepoError> {
    sqlx::query_as!(
        ChannelRecord,
        "select c.id, c.name, c.labels,
                coalesce(cs.status, 'unknown') as \"status!\",
                cs.status_since as \"since?: Timestamp\",
                coalesce(cs.version, 0) as \"version!\"
           from channels c
           left join channel_state cs on cs.channel_id = c.id
          where c.tenant_id = $1 and c.id = $2 and c.deleted_at is null",
        tenant.as_uuid(),
        id.as_uuid(),
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_sqlx)?
    .map(ChannelStatusRow::try_from)
    .transpose()
}

/// The live endpoints of these channels, by channel and then id, with every check when
/// `with_checks`. Otherwise only the results that warn or fail, which is all the overview needs
/// (it counts the advisories among them) and keeps its read small: the filter reads the
/// stored structure only, so a result's severity is still decided by the domain, defaults for
/// older rows included.
async fn endpoint_rows(
    conn: &mut PgConnection,
    tenant: TenantId,
    channels: &[ChannelId],
    with_checks: bool,
) -> Result<Vec<EndpointDetailRow>, RepoError> {
    let channels = uuids(channels.iter().map(ChannelId::as_uuid));
    let rows = sqlx::query_as!(
        EndpointRecord,
        "select e.id, e.channel_id, e.name, e.enabled,
                coalesce(s.status, 'unknown') as \"status!\",
                s.status_since as \"since?: Timestamp\", s.reason as \"reason?\",
                coalesce(s.version, 0) as \"version!\",
                s.last_observation_at as \"last_observation_at?: Timestamp\",
                s.stale_after as \"stale_after?: Timestamp\",
                case when $3 then s.checks
                     else jsonb_path_query_array(s.checks,
                              '$[*] ? (@.verdict.level == \"warn\" || @.verdict.level == \"fail\")')
                end as \"checks?\",
                a.agent_id as \"agent_id?\", a.unassigned_reason as \"unassigned_reason?\",
                a.generation as \"generation?\",
                a.changed_at as \"assigned_at?: Timestamp\", e.auth_profile_id
           from endpoints e
           left join endpoint_state s on s.endpoint_id = e.id
           left join assignments a on a.endpoint_id = e.id
          where e.tenant_id = $1 and e.channel_id = any($2) and e.deleted_at is null
          order by e.channel_id, e.id",
        tenant.as_uuid(),
        &channels,
        with_checks,
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    rows.into_iter().map(EndpointDetailRow::try_from).collect()
}

#[async_trait]
impl StatusStore for PgStatusStore {
    async fn overview(
        &self,
        tenant: TenantId,
        filter: &OverviewFilter,
        request: PageRequest,
    ) -> Result<OverviewRows, RepoError> {
        let mut tx = self.begin_snapshot().await?;
        let channels = channels_page(&mut tx, tenant, filter, request).await?;
        let counts = channel_counts(&mut tx, tenant, &filter.labels).await?;
        let ids: Vec<ChannelId> = channels.items.iter().map(|channel| channel.id).collect();
        let endpoints = if ids.is_empty() {
            Vec::new()
        } else {
            endpoint_rows(&mut tx, tenant, &ids, false).await?
        };
        tx.commit().await.map_err(map_sqlx)?;
        Ok(OverviewRows {
            channels,
            counts,
            endpoints,
        })
    }

    async fn channel(
        &self,
        tenant: TenantId,
        id: ChannelId,
    ) -> Result<Option<ChannelRows>, RepoError> {
        let mut tx = self.begin_snapshot().await?;
        let Some(channel) = channel_row(&mut tx, tenant, id).await? else {
            return Ok(None);
        };
        let endpoints = endpoint_rows(&mut tx, tenant, &[id], true).await?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(Some(ChannelRows { channel, endpoints }))
    }

    async fn endpoint(
        &self,
        tenant: TenantId,
        id: EndpointId,
    ) -> Result<Option<EndpointDetailRow>, RepoError> {
        sqlx::query_as!(
            EndpointRecord,
            "select e.id, e.channel_id, e.name, e.enabled,
                    coalesce(s.status, 'unknown') as \"status!\",
                    s.status_since as \"since?: Timestamp\", s.reason as \"reason?\",
                    coalesce(s.version, 0) as \"version!\",
                    s.last_observation_at as \"last_observation_at?: Timestamp\",
                    s.stale_after as \"stale_after?: Timestamp\",
                    s.checks as \"checks?\",
                    a.agent_id as \"agent_id?\", a.unassigned_reason as \"unassigned_reason?\",
                    a.generation as \"generation?\",
                    a.changed_at as \"assigned_at?: Timestamp\", e.auth_profile_id
               from endpoints e
               left join endpoint_state s on s.endpoint_id = e.id
               left join assignments a on a.endpoint_id = e.id
              where e.tenant_id = $1 and e.id = $2 and e.deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(EndpointDetailRow::try_from)
        .transpose()
    }

    async fn latest_measures(
        &self,
        tenant: TenantId,
        endpoints: &[EndpointId],
        since: jiff::Timestamp,
    ) -> Result<Vec<(EndpointId, LatestMeasures)>, RepoError> {
        let ids = uuids(endpoints.iter().map(EndpointId::as_uuid));
        // One backward index probe per endpoint and table: the newest row since `since`.
        let rows = sqlx::query!(
            "select e.id as \"id!\",
                    (select p.max_lag_ms from probe_polls p
                      where p.tenant_id = $1 and p.endpoint_id = e.id and p.observed_at >= $3
                      order by p.observed_at desc limit 1) as lag_ms,
                    (select s.speed_ratio from segment_samples s
                      where s.tenant_id = $1 and s.endpoint_id = e.id and s.observed_at >= $3
                      order by s.observed_at desc limit 1) as speed_ratio
               from unnest($2::uuid[]) as e (id)",
            tenant.as_uuid(),
            &ids,
            since.to_sqlx() as _,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(rows
            .into_iter()
            .filter(|row| row.lag_ms.is_some() || row.speed_ratio.is_some())
            .map(|row| {
                (
                    EndpointId::from_uuid(row.id),
                    LatestMeasures {
                        lag: millis(row.lag_ms),
                        speed_ratio: row.speed_ratio,
                    },
                )
            })
            .collect())
    }

    async fn buckets(
        &self,
        tenant: TenantId,
        endpoints: &[EndpointId],
        resolution: Resolution,
        range: TimeRange,
    ) -> Result<Vec<Bucket>, RepoError> {
        let ids = uuids(endpoints.iter().map(EndpointId::as_uuid));
        let mut buckets = match resolution {
            Resolution::Minute => self.minute_buckets(tenant, &ids, range).await?,
            Resolution::Hour => self.hour_buckets(tenant, &ids, range).await?,
        };
        buckets.sort_by_key(|bucket| (bucket.endpoint.as_uuid(), bucket.start));
        Ok(buckets)
    }

    async fn strips(
        &self,
        tenant: TenantId,
        endpoints: &[EndpointId],
        range: TimeRange,
        raw_from: jiff::Timestamp,
    ) -> Result<Strips, RepoError> {
        let done = self.done_through("minute").await?;
        let ids = uuids(endpoints.iter().map(EndpointId::as_uuid));
        let mut cells = Vec::new();
        if ids.is_empty() {
            return Ok(Strips {
                cells,
                rolled_up_to: done,
            });
        }
        // Rolled up: [from, min(to, done)), the worst status alone.
        let rolled_to = done.map_or(range.from, |done| done.min(range.to));
        if rolled_to > range.from {
            let rows = sqlx::query!(
                "select endpoint_id, minute as \"minute: Timestamp\", worst_status
                   from endpoint_minute
                  where tenant_id = $1 and endpoint_id = any($2)
                    and minute >= $3 and minute < $4
                    and polls_up + polls_degraded + polls_down + polls_unknown > 0",
                tenant.as_uuid(),
                &ids,
                range.from.to_sqlx() as _,
                rolled_to.to_sqlx() as _,
            )
            .fetch_all(&self.pool)
            .await
            .map_err(map_sqlx)?;
            for row in rows {
                cells.push(StripCell {
                    endpoint: EndpointId::from_uuid(row.endpoint_id),
                    minute: row.minute.to_jiff(),
                    worst: status_from(&row.worst_status)?,
                });
            }
        }
        // Not rolled up yet: only from `raw_from` on, from the rounds' statuses alone (the
        // rollup's aggregation, without the samples and sums a strip does not show).
        let fresh_from = done
            .map_or(raw_from, |done| done.max(raw_from))
            .max(range.from);
        if range.to > fresh_from {
            let rows = sqlx::query!(
                "select endpoint_id,
                        date_trunc('minute', observed_at, 'UTC') as \"minute!: Timestamp\",
                        max(case status when 'down' then 3 when 'degraded' then 2
                                        when 'up' then 1 else 0 end) as \"worst!\"
                   from probe_polls
                  where tenant_id = $1 and endpoint_id = any($2)
                    and observed_at >= $3 and observed_at < $4
                  group by 1, 2",
                tenant.as_uuid(),
                &ids,
                fresh_from.to_sqlx() as _,
                range.to.to_sqlx() as _,
            )
            .fetch_all(&self.pool)
            .await
            .map_err(map_sqlx)?;
            for row in rows {
                cells.push(StripCell {
                    endpoint: EndpointId::from_uuid(row.endpoint_id),
                    minute: row.minute.to_jiff(),
                    worst: status_of_rank(row.worst),
                });
            }
        }
        cells.sort_by_key(|cell| (cell.endpoint.as_uuid(), cell.minute));
        Ok(Strips {
            cells,
            rolled_up_to: done,
        })
    }

    async fn polls(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        range: TimeRange,
        after: Option<PollCursor>,
        limit: u32,
    ) -> Result<Vec<PollRow>, RepoError> {
        // `observed_at <= cursor` keeps the index range; the row comparison breaks ties.
        let rows = sqlx::query_as!(
            PollRecord,
            "select observed_at as \"observed_at: Timestamp\", agent_id, generation, status,
                    max_lag_ms, failed_reads, bytes, ladder, renditions
               from probe_polls
              where tenant_id = $1 and endpoint_id = $2
                and observed_at >= $3 and observed_at < $4
                and ($5::timestamptz is null or observed_at <= $5)
                and ($5::timestamptz is null
                     or (observed_at, agent_id, generation) < ($5, $6::uuid, $7::bigint))
              order by observed_at desc, agent_id desc, generation desc
              limit $8",
            tenant.as_uuid(),
            endpoint.as_uuid(),
            range.from.to_sqlx() as _,
            range.to.to_sqlx() as _,
            after.map(|c| c.observed_at.to_sqlx()) as _,
            after.map(|c| c.agent),
            after.map(|c| c.generation),
            i64::from(limit),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        rows.into_iter().map(PollRow::try_from).collect()
    }

    async fn poll_summaries(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        range: TimeRange,
        limit: u32,
    ) -> Result<Vec<PollSummary>, RepoError> {
        // In the request log's order, without the ladder and rendition records.
        let rows = sqlx::query!(
            "select observed_at as \"observed_at: Timestamp\", status, max_lag_ms, failed_reads,
                    bytes
               from probe_polls
              where tenant_id = $1 and endpoint_id = $2
                and observed_at >= $3 and observed_at < $4
              order by observed_at desc, agent_id desc, generation desc
              limit $5",
            tenant.as_uuid(),
            endpoint.as_uuid(),
            range.from.to_sqlx() as _,
            range.to.to_sqlx() as _,
            i64::from(limit),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        rows.into_iter()
            .map(|row| {
                Ok(PollSummary {
                    observed_at: row.observed_at.to_jiff(),
                    status: status_from(&row.status)?,
                    max_lag: millis(row.max_lag_ms),
                    failed_reads: i64::from(row.failed_reads),
                    bytes: row.bytes,
                })
            })
            .collect()
    }

    async fn newest_polls(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        since: jiff::Timestamp,
    ) -> Result<(Option<PollRow>, Option<PollRow>), RepoError> {
        let newest = sqlx::query_as!(
            PollRecord,
            "select observed_at as \"observed_at: Timestamp\", agent_id, generation, status,
                    max_lag_ms, failed_reads, bytes, ladder, renditions
               from probe_polls
              where tenant_id = $1 and endpoint_id = $2 and observed_at >= $3
              order by observed_at desc
              limit 1",
            tenant.as_uuid(),
            endpoint.as_uuid(),
            since.to_sqlx() as _,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(PollRow::try_from)
        .transpose()?;
        // Ladder reads come every 30 s or so: a short walk back the same index.
        let ladder = sqlx::query_as!(
            PollRecord,
            "select observed_at as \"observed_at: Timestamp\", agent_id, generation, status,
                    max_lag_ms, failed_reads, bytes, ladder, renditions
               from probe_polls
              where tenant_id = $1 and endpoint_id = $2 and observed_at >= $3
                and ladder is not null
              order by observed_at desc
              limit 1",
            tenant.as_uuid(),
            endpoint.as_uuid(),
            since.to_sqlx() as _,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(PollRow::try_from)
        .transpose()?;
        Ok((newest, ladder))
    }

    async fn samples(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        range: TimeRange,
        after: Option<SampleCursor>,
        limit: u32,
    ) -> Result<Vec<SampleRow>, RepoError> {
        let cursor_at = after.as_ref().map(|c| c.observed_at.to_sqlx());
        let rows = sqlx::query_as!(
            SampleRecord,
            "select observed_at as \"observed_at: Timestamp\", agent_id, generation, rendition,
                    sequence, segment_duration_ms, failure, time_to_first_byte_ms, total_ms,
                    bytes, speed_ratio, request
               from segment_samples
              where tenant_id = $1 and endpoint_id = $2
                and observed_at >= $3 and observed_at < $4
                and ($5::timestamptz is null or observed_at <= $5)
                and ($5::timestamptz is null
                     or (observed_at, agent_id, rendition, sequence)
                        < ($5, $6::uuid, $7::text, $8::bigint))
              order by observed_at desc, agent_id desc, rendition desc, sequence desc
              limit $9",
            tenant.as_uuid(),
            endpoint.as_uuid(),
            range.from.to_sqlx() as _,
            range.to.to_sqlx() as _,
            cursor_at as _,
            after.as_ref().map(|c| c.agent),
            after.as_ref().map(|c| c.rendition.as_str()),
            after.as_ref().map(|c| c.sequence),
            i64::from(limit),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(rows.into_iter().map(SampleRow::from).collect())
    }

    async fn changes(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        range: TimeRange,
        after: Option<ChangeCursor>,
        limit: u32,
    ) -> Result<Vec<ChangeRow>, RepoError> {
        let rows = sqlx::query_as!(
            ChangeRecord,
            "select id, endpoint_id, channel_id, from_status, to_status,
                    at as \"at: Timestamp\", reason, source,
                    recorded_at as \"recorded_at: Timestamp\"
               from status_changes
              where tenant_id = $1 and endpoint_id = $2 and at >= $3 and at < $4
                and ($5::timestamptz is null or at <= $5)
                and ($5::timestamptz is null or (at, id) < ($5, $6::uuid))
              order by at desc, id desc
              limit $7",
            tenant.as_uuid(),
            endpoint.as_uuid(),
            range.from.to_sqlx() as _,
            range.to.to_sqlx() as _,
            after.map(|c| c.at.to_sqlx()) as _,
            after.map(|c| c.id),
            i64::from(limit),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        rows.into_iter().map(ChangeRow::try_from).collect()
    }

    async fn reasons_before(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        before: jiff::Timestamp,
    ) -> Result<Vec<(Status, String)>, RepoError> {
        // Per status, one probe of `status_changes_reason` for the newest change into it, also
        // for a status the endpoint never entered (no walk of its whole history).
        let rows = sqlx::query!(
            "select s.status as \"status!\", c.reason as \"reason!\"
               from unnest(array['up', 'degraded', 'down', 'unknown']) as s (status)
               cross join lateral (
                   select reason from status_changes
                    where tenant_id = $1 and endpoint_id = $2 and to_status = s.status
                      and at < $3
                    order by at desc
                    limit 1
               ) c",
            tenant.as_uuid(),
            endpoint.as_uuid(),
            before.to_sqlx() as _,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        rows.into_iter()
            .map(|row| Ok((status_from(&row.status)?, row.reason)))
            .collect()
    }
}
