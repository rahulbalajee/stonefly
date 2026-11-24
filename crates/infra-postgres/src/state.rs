//! The endpoint and channel state rows, shared by ingestion and the engine: locking a state
//! row with the state machine's memory, writing it back, recording status changes with their
//! notification, and keeping the channel's status in step.

use std::time::{Duration, Instant};

use jiff_sqlx::{Timestamp, ToSqlx};
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction};
use stonefly_application::ports::{IdGenerator, MemoryReset, MemoryResetCause, RepoError};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{ChannelId, EndpointId};
use stonefly_domain::probe::{EndpointState, ProfileKind, Status, StatusChange, channel_status};
use uuid::Uuid;

use crate::error::{corrupt, map_sqlx};

/// The channel every status change is announced on. The payload is a small JSON object with
/// the change's id and tenant; listeners read the row itself.
pub const STATUS_CHANNEL: &str = "stonefly_status";

/// The longest a transaction that may record status changes runs, from its first statement to
/// its commit: ingestion, the staleness pass, an endpoint update or delete (ADR 0015).
///
/// A change's id is a UUIDv7 minted inside the transaction, so the change commits at most this
/// long after its id's time. Ids are not committed in id order, so `id > X` is no cursor: a
/// reader resuming after event X reads from X's time less a lookback window (60 s, ADR 0017)
/// and drops what it already has, and that is safe only while no change commits later than
/// the window after its id's time. This bound, plus the clock skew between the replicas that
/// mint ids, must stay well inside the window.
///
/// PostgreSQL (17 and later) ends a transaction that runs past it (`transaction_timeout`,
/// set per transaction) by closing its session: nothing of it is stored, and the caller
/// retries (an agent sends its batch again, the engine's next pass takes the endpoint again,
/// an operator's write answers 503). How long commits really take after their ids is
/// `stonefly_status_change_commit_lag_seconds`.
pub const STATUS_TRANSACTION_TIMEOUT: Duration = Duration::from_secs(15);

/// Begins a transaction that may record status changes, bounded by `timeout` (in production
/// [`STATUS_TRANSACTION_TIMEOUT`]) from now: anything that holds it up (a queue of lock
/// waits, a stalled connection) ends it instead of letting it commit a change late.
pub(crate) async fn begin_bounded(
    pool: &PgPool,
    timeout: Duration,
) -> Result<Transaction<'static, Postgres>, RepoError> {
    // The BEGIN and the bound travel as one simple query, one round trip instead of two: this
    // starts every report's transaction. The bound is a whole number of milliseconds this
    // function computed, never input, so it is safe to put into the text; never 0, which
    // PostgreSQL reads as no limit.
    pool.begin_with(AssertSqlSafe(bounded_begin(timeout)))
        .await
        .map_err(map_sqlx)
}

/// The statement [`begin_bounded`] begins with.
fn bounded_begin(timeout: Duration) -> String {
    let millis = timeout.as_nanos().div_ceil(1_000_000).max(1);
    format!("begin; set local transaction_timeout = {millis}")
}

/// When each status change of a transaction got its id. Once the transaction commits, each
/// one's commit lag (commit minus id time, measured on this process's monotonic clock) goes to
/// `stonefly_status_change_commit_lag_seconds`: what the resume lookback must cover
/// ([`STATUS_TRANSACTION_TIMEOUT`]).
#[derive(Debug, Default)]
#[must_use = "call committed() once the transaction commits"]
pub(crate) struct Minted(Vec<Instant>);

impl Minted {
    pub(crate) fn committed(self) {
        for minted in self.0 {
            metrics::histogram!("stonefly_status_change_commit_lag_seconds")
                .record(minted.elapsed().as_secs_f64());
        }
    }
}

/// How many batch ids a state row remembers for recognising a retried batch.
const RECENT_BATCHES: usize = 32;

/// An endpoint's state row, locked for the rest of the transaction.
pub(crate) struct LockedState {
    pub(crate) tenant: TenantId,
    pub(crate) endpoint: EndpointId,
    pub(crate) channel: ChannelId,
    pub(crate) profile: ProfileKind,
    pub(crate) state: EndpointState,
    pub(crate) reason: String,
    /// When the server last heard an observation of the endpoint, on its own clock.
    pub(crate) heard_at: Option<jiff::Timestamp>,
    pub(crate) recent_batches: Vec<Uuid>,
    /// Set when the stored memory was set aside instead of decoded: why, and the change to
    /// unknown it caused, which the caller records before any other.
    pub(crate) reset: Option<(MemoryReset, Option<StatusChange>)>,
}

impl LockedState {
    pub(crate) fn has_batch(&self, batch: Uuid) -> bool {
        self.recent_batches.contains(&batch)
    }

    pub(crate) fn remember_batch(&mut self, batch: Uuid) {
        self.recent_batches.push(batch);
        let excess = self.recent_batches.len().saturating_sub(RECENT_BATCHES);
        self.recent_batches.drain(..excess);
    }
}

/// A state's memory as the text the row stores. Written straight from the state, with no
/// `serde_json::Value` between: the memory is the largest thing a report writes.
fn memory_text(state: &EndpointState) -> Result<String, RepoError> {
    serde_json::to_string(state).map_err(|err| RepoError::Other(Box::new(err)))
}

pub(crate) fn status_from(raw: &str) -> Result<Status, RepoError> {
    Status::ALL
        .into_iter()
        .find(|status| status.as_str() == raw)
        .ok_or_else(|| {
            corrupt(stonefly_domain::ValidationError::new(
                "status",
                "is not a known status",
            ))
        })
}

pub(crate) fn profile_from(raw: &str) -> Result<ProfileKind, RepoError> {
    ProfileKind::parse(raw).map_err(corrupt)
}

/// Locks the endpoint's state row, creating it first if it has none. `None` when the endpoint
/// does not exist in the tenant. Rows are created lazily, by the first report that needs them,
/// so creating an endpoint touches nothing here.
pub(crate) async fn lock_or_create(
    conn: &mut PgConnection,
    tenant: TenantId,
    endpoint: EndpointId,
    now: jiff::Timestamp,
) -> Result<Lock, RepoError> {
    // Every endpoint but a new one has its row: lock it at once, and pay for the insert (a
    // round trip, and a second lock) only on an endpoint's first report.
    match lock(conn, tenant, endpoint, now).await? {
        Lock::Missing => {}
        found @ (Lock::Held(_) | Lock::Newer { .. }) => return Ok(found),
    }
    sqlx::query!(
        "insert into endpoint_state
            (endpoint_id, tenant_id, channel_id, status, reason, memory, memory_format, updated_at)
         select id, tenant_id, channel_id, 'unknown', 'no successful read yet', $3::text::json,
                $4, $5
           from endpoints
          where tenant_id = $1 and id = $2
         on conflict (endpoint_id) do nothing",
        tenant.as_uuid(),
        endpoint.as_uuid(),
        memory_text(&EndpointState::new())?,
        i32::try_from(EndpointState::MEMORY_FORMAT).unwrap_or(i32::MAX),
        now.to_sqlx() as _,
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    lock(conn, tenant, endpoint, now).await
}

/// How long a memory a newer build wrote is left to it: while that build wrote the row this
/// recently it is running and judging the endpoint (a rollout), and this build stays away
/// rather than set the memory aside and have the newer build set it aside again in turn. A
/// row it has not written for longer is taken over as any other unreadable memory, so a
/// rollback never leaves endpoints frozen.
pub(crate) const NEWER_FORMAT_GRACE: jiff::SignedDuration = jiff::SignedDuration::from_secs(60);

/// What locking a state row found.
pub(crate) enum Lock {
    /// Boxed: the state is large, and the other outcomes are a word at most.
    Held(Box<LockedState>),
    /// No state row (and, for [`lock_or_create`], no endpoint in the tenant).
    Missing,
    /// A newer build wrote the row's memory, in this format, within [`NEWER_FORMAT_GRACE`]:
    /// nothing is read or written, and the lock is let go with the transaction.
    Newer { stored_format: i64 },
}

/// Locks an existing state row. `now` stamps the change to unknown when the stored memory is
/// set aside and the row has no observation to stamp it with, and judges the grace a newer
/// build's memory is given.
pub(crate) async fn lock(
    conn: &mut PgConnection,
    tenant: TenantId,
    endpoint: EndpointId,
    now: jiff::Timestamp,
) -> Result<Lock, RepoError> {
    let row = sqlx::query!(
        "select s.channel_id, s.status, s.status_since as \"status_since: Timestamp\",
                s.reason, s.last_observation_at as \"last_observation_at: Timestamp\",
                s.last_heard_at as \"last_heard_at: Timestamp\",
                s.updated_at as \"updated_at: Timestamp\",
                s.memory::text as \"memory!\", s.memory_format, s.recent_batches,
                p.kind as profile
           from endpoint_state s
           join endpoints e on e.id = s.endpoint_id
           join probe_profiles p on p.id = e.probe_profile_id
          where s.tenant_id = $1 and s.endpoint_id = $2
          for update of s",
        tenant.as_uuid(),
        endpoint.as_uuid(),
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    let Some(row) = row else {
        return Ok(Lock::Missing);
    };
    let status = status_from(&row.status)?;
    let stored_format = i64::from(row.memory_format);
    if newer_and_recent(stored_format, row.updated_at.to_jiff(), now) {
        return Ok(Lock::Newer { stored_format });
    }
    // Only a memory in this build's format is decoded: any other was written for another
    // shape, and decoding it anyway could misread a field instead of failing. Whatever cannot
    // be read is set aside and the endpoint measures afresh (ADR 0015); ingestion keeps
    // working, and only the measurements behind the status are lost.
    let cause = MemoryResetCause::of_format(stored_format, EndpointState::MEMORY_FORMAT);
    let decoded = match cause {
        // Straight from the stored text, with no `serde_json::Value` between.
        None => serde_json::from_str::<EndpointState>(&row.memory)
            .map_err(|_| MemoryResetCause::Undecodable),
        Some(cause) => Err(cause),
    };
    let (state, reason, reset) = match decoded {
        Ok(state) => (state, row.reason, None),
        Err(cause) => {
            // The decoding error is not kept: it can quote stored values, rendition URIs
            // among them, and those may carry a path token.
            let (state, change) = EndpointState::resume(
                status,
                row.status_since.map(|t| t.to_jiff()),
                row.last_observation_at.map(|t| t.to_jiff()),
                now,
            );
            let reason = change
                .as_ref()
                .map_or_else(|| state.reason(), |change| change.reason.clone());
            let reset = MemoryReset {
                endpoint,
                stored_format,
                cause,
            };
            (state, reason, Some((reset, change)))
        }
    };
    Ok(Lock::Held(Box::new(LockedState {
        tenant,
        endpoint,
        channel: ChannelId::from_uuid(row.channel_id),
        profile: profile_from(&row.profile)?,
        state,
        reason,
        heard_at: row.last_heard_at.map(|t| t.to_jiff()),
        recent_batches: row.recent_batches,
        reset,
    })))
}

/// Whether a memory stored in `stored_format`, last written at `updated_at`, belongs to a newer
/// build still writing it: a format above this build's, written within the grace.
pub(crate) fn newer_and_recent(
    stored_format: i64,
    updated_at: jiff::Timestamp,
    now: jiff::Timestamp,
) -> bool {
    stored_format > i64::from(EndpointState::MEMORY_FORMAT)
        && now
            .checked_sub(NEWER_FORMAT_GRACE)
            .is_ok_and(|since| updated_at >= since)
}

/// A locked state as the columns of its row: what [`write`] and ingestion's own write store.
pub(crate) struct StateColumns {
    pub(crate) status: &'static str,
    pub(crate) status_since: Option<Timestamp>,
    pub(crate) checks: Value,
    pub(crate) last_observation_at: Option<Timestamp>,
    pub(crate) stale_after: Option<Timestamp>,
    /// The memory as the text the row stores, bound as text and cast to json in the statement.
    pub(crate) memory: String,
    pub(crate) memory_format: i32,
    pub(crate) last_heard_at: Option<Timestamp>,
}

impl StateColumns {
    /// `stale_after` is when the engine should turn the endpoint unknown unless another report
    /// arrives; `None` once it has.
    pub(crate) fn of(
        locked: &LockedState,
        stale_after: Option<jiff::Timestamp>,
    ) -> Result<Self, RepoError> {
        let memory = memory_text(&locked.state)?;
        let checks = serde_json::to_value(locked.state.results().collect::<Vec<_>>())
            .map_err(|err| RepoError::Other(Box::new(err)))?;
        Ok(Self {
            status: locked.state.status().as_str(),
            status_since: locked.state.status_since().map(|t| t.to_sqlx()),
            checks,
            last_observation_at: locked.state.last_observation_at().map(|t| t.to_sqlx()),
            stale_after: stale_after.map(|t| t.to_sqlx()),
            memory,
            memory_format: i32::try_from(EndpointState::MEMORY_FORMAT).unwrap_or(i32::MAX),
            last_heard_at: locked.heard_at.map(|t| t.to_sqlx()),
        })
    }
}

/// Writes a locked state back. `stale_after` is when the engine should turn the endpoint
/// unknown unless another report arrives; `None` once it has.
pub(crate) async fn write(
    conn: &mut PgConnection,
    locked: &LockedState,
    stale_after: Option<jiff::Timestamp>,
    now: jiff::Timestamp,
) -> Result<(), RepoError> {
    let row = StateColumns::of(locked, stale_after)?;
    sqlx::query!(
        "update endpoint_state
            set status = $3, status_since = $4, reason = $5, checks = $6,
                last_observation_at = $7, stale_after = $8, memory = $9::text::json,
                memory_format = $10, recent_batches = $11, updated_at = $12, last_heard_at = $13
          where tenant_id = $1 and endpoint_id = $2",
        locked.tenant.as_uuid(),
        locked.endpoint.as_uuid(),
        row.status,
        row.status_since as _,
        locked.reason,
        row.checks,
        row.last_observation_at as _,
        row.stale_after as _,
        row.memory,
        row.memory_format,
        &locked.recent_batches,
        now.to_sqlx() as _,
        row.last_heard_at as _,
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(())
}

/// What judged a status change.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ChangeSource {
    Ingest,
    Staleness,
    /// An update of the endpoint's probe configuration started its measurements afresh.
    Config,
}

impl ChangeSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ingest => "ingest",
            Self::Staleness => "staleness",
            Self::Config => "config",
        }
    }
}

/// Sets an endpoint's stored memory aside because its probe configuration changed (ADR 0015),
/// inside the update's transaction: the endpoint turns unknown with a recorded change stamped
/// `at` and measures afresh from its next report; nothing is expired until then. The memory is
/// never decoded, whatever its format, since nothing in it holds for the new configuration.
/// `None` when the endpoint has no state row yet (no report so far): nothing to set aside.
pub(crate) async fn reconfigure(
    conn: &mut PgConnection,
    tenant: TenantId,
    endpoint: EndpointId,
    at: jiff::Timestamp,
    ids: &dyn IdGenerator,
) -> Result<(Option<MemoryReset>, Minted), RepoError> {
    // The probe profile is read through the endpoint row this transaction just updated: the
    // new one, which the row's next judgement uses.
    let row = sqlx::query!(
        "select s.channel_id, s.status, s.status_since as \"status_since: Timestamp\",
                s.last_observation_at as \"last_observation_at: Timestamp\",
                s.last_heard_at as \"last_heard_at: Timestamp\",
                s.memory_format, s.recent_batches, p.kind as profile
           from endpoint_state s
           join endpoints e on e.id = s.endpoint_id
           join probe_profiles p on p.id = e.probe_profile_id
          where s.tenant_id = $1 and s.endpoint_id = $2
          for update of s",
        tenant.as_uuid(),
        endpoint.as_uuid(),
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    let Some(row) = row else {
        return Ok((None, Minted::default()));
    };
    let (state, change) = EndpointState::reconfigured(
        status_from(&row.status)?,
        row.status_since.map(|t| t.to_jiff()),
        row.last_observation_at.map(|t| t.to_jiff()),
        at,
    );
    let locked = LockedState {
        tenant,
        endpoint,
        channel: ChannelId::from_uuid(row.channel_id),
        profile: profile_from(&row.profile)?,
        reason: change
            .as_ref()
            .map_or_else(|| state.reason(), |change| change.reason.clone()),
        state,
        heard_at: row.last_heard_at.map(|t| t.to_jiff()),
        recent_batches: row.recent_batches,
        reset: None,
    };
    write(conn, &locked, None, at).await?;
    let minted = record_changes(
        conn,
        &locked,
        change.as_slice(),
        ChangeSource::Config,
        ids,
        at,
    )
    .await?;
    let reset = MemoryReset {
        endpoint,
        stored_format: i64::from(row.memory_format),
        cause: MemoryResetCause::ConfigChanged,
    };
    Ok((Some(reset), minted))
}

/// Records each change, announces it on commit, and brings the channel's status in step. Run
/// it inside a transaction [`begin_bounded`] began, and call [`Minted::committed`] once that
/// commits.
pub(crate) async fn record_changes(
    conn: &mut PgConnection,
    locked: &LockedState,
    changes: &[StatusChange],
    source: ChangeSource,
    ids: &dyn IdGenerator,
    now: jiff::Timestamp,
) -> Result<Minted, RepoError> {
    let mut minted = Minted::default();
    for change in changes {
        let id = ids.new_id();
        minted.0.push(Instant::now());
        sqlx::query!(
            "insert into status_changes
                (id, tenant_id, endpoint_id, channel_id, from_status, to_status, at, reason,
                 source, recorded_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            id,
            locked.tenant.as_uuid(),
            locked.endpoint.as_uuid(),
            locked.channel.as_uuid(),
            change.from.as_str(),
            change.to.as_str(),
            change.at.to_sqlx() as _,
            change.reason,
            source.as_str(),
            now.to_sqlx() as _,
        )
        .execute(&mut *conn)
        .await
        .map_err(map_sqlx)?;
        // Delivered when the transaction commits, never before, and not at all if it rolls
        // back: a listener only hears of changes that are stored.
        sqlx::query!(
            "select pg_notify($1, json_build_object('id', $2::uuid, 'tenant_id', $3::uuid)::text)",
            STATUS_CHANNEL,
            id,
            locked.tenant.as_uuid(),
        )
        .execute(&mut *conn)
        .await
        .map_err(map_sqlx)?;
    }
    if let Some(last) = changes.last() {
        update_channel(conn, locked.tenant, locked.channel, last.at, now).await?;
    }
    Ok(minted)
}

/// Brings a channel's status in step with its live endpoints after one of them left it (an
/// endpoint deleted), stamped `at`. Does nothing for a channel no endpoint has judged yet.
pub(crate) async fn refresh_channel(
    conn: &mut PgConnection,
    tenant: TenantId,
    channel: ChannelId,
    at: jiff::Timestamp,
) -> Result<(), RepoError> {
    let judged = sqlx::query_scalar!(
        "select exists (select 1 from channel_state where tenant_id = $1 and channel_id = $2)
             as \"judged!\"",
        tenant.as_uuid(),
        channel.as_uuid(),
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    if judged {
        update_channel(conn, tenant, channel, at, at).await?;
    }
    Ok(())
}

/// Brings a channel's status in step with its live endpoints after one of them left it (an
/// endpoint deleted), stamped `at`. Does nothing for a channel no endpoint has judged yet.
pub(crate) async fn refresh_channel(
    conn: &mut PgConnection,
    tenant: TenantId,
    channel: ChannelId,
    at: jiff::Timestamp,
) -> Result<(), RepoError> {
    let judged = sqlx::query_scalar!(
        "select exists (select 1 from channel_state where tenant_id = $1 and channel_id = $2)
             as \"judged!\"",
        tenant.as_uuid(),
        channel.as_uuid(),
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    if judged {
        update_channel(conn, tenant, channel, at, at).await?;
    }
    Ok(())
}

/// Recomputes a channel's status from its live endpoints' states, under the channel state
/// row's lock, so two endpoints of one channel changing at once leave it right: the second
/// waits for the first and reads its committed status.
async fn update_channel(
    conn: &mut PgConnection,
    tenant: TenantId,
    channel: ChannelId,
    at: jiff::Timestamp,
    now: jiff::Timestamp,
) -> Result<(), RepoError> {
    sqlx::query!(
        "insert into channel_state (channel_id, tenant_id, status, updated_at)
         values ($1, $2, 'unknown', $3)
         on conflict (channel_id) do nothing",
        channel.as_uuid(),
        tenant.as_uuid(),
        now.to_sqlx() as _,
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    let current = sqlx::query_scalar!(
        "select status from channel_state where tenant_id = $1 and channel_id = $2 for update",
        tenant.as_uuid(),
        channel.as_uuid(),
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    let statuses = sqlx::query_scalar!(
        "select s.status
           from endpoint_state s
           join endpoints e on e.id = s.endpoint_id and e.deleted_at is null
          where s.tenant_id = $1 and s.channel_id = $2",
        tenant.as_uuid(),
        channel.as_uuid(),
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    let statuses = statuses
        .iter()
        .map(|raw| status_from(raw))
        .collect::<Result<Vec<_>, _>>()?;
    let next = channel_status(statuses);
    if status_from(&current)? != next {
        sqlx::query!(
            "update channel_state set status = $3, status_since = $4, updated_at = $5
              where tenant_id = $1 and channel_id = $2",
            tenant.as_uuid(),
            channel.as_uuid(),
            next.as_str(),
            at.to_sqlx() as _,
            now.to_sqlx() as _,
        )
        .execute(&mut *conn)
        .await
        .map_err(map_sqlx)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bound goes into the BEGIN's text in whole milliseconds, rounded up and never 0,
    /// which PostgreSQL would read as no limit at all.
    #[test]
    fn the_bounded_begin_states_whole_milliseconds_and_never_zero() {
        assert_eq!(
            bounded_begin(Duration::from_secs(15)),
            "begin; set local transaction_timeout = 15000"
        );
        assert_eq!(
            bounded_begin(Duration::from_micros(1_500)),
            "begin; set local transaction_timeout = 2"
        );
        assert_eq!(
            bounded_begin(Duration::from_nanos(1)),
            "begin; set local transaction_timeout = 1"
        );
        assert_eq!(
            bounded_begin(Duration::ZERO),
            "begin; set local transaction_timeout = 1"
        );
    }
}
