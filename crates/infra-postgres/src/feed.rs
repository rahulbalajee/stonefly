//! The status changes as they commit, for the live event stream (PR 1.4.7, ADR 0017).
//!
//! Ingestion and the engine write a `status_changes` row and `pg_notify` on
//! [`STATUS_CHANNEL`] in the same transaction (state.rs), so an announcement arrives only for
//! a change that is stored. A listener holds one connection with `LISTEN` on it; the events
//! themselves are read back by id, with the endpoint's and channel's status as they are when
//! read.

use std::time::Duration;

use async_trait::async_trait;
use jiff_sqlx::Timestamp;
use serde::Deserialize;
use sqlx::PgPool;
use sqlx::postgres::PgListener;
use stonefly_application::ports::{
    Announcement, ChangeRow, ChannelChangeCause, ChannelChangeRow, ChannelEvent, FeedEvent,
    FeedScope, RepoError, StatusEvent, StatusFeed, StatusListener, StatusNow,
};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{ChannelId, EndpointId};
use uuid::Uuid;

use crate::error::{corrupt, map_sqlx};
use crate::state::{STATUS_CHANNEL, status_from};
use crate::status::source_from;

/// The connections the event hub keeps to itself (ADR 0017), outside the shared pool that
/// requests draw from: built by [`crate::feed_pools`].
#[derive(Debug, Clone)]
pub struct FeedPools {
    /// One connection, held by the listener for as long as it listens.
    pub listener: PgPool,
    /// A few connections for the hub's own reads: the changes it hears of, and its
    /// catch-ups. A flood of requests on the shared pool must not make these fail, or every
    /// follower of every tenant is sent a `resync` at once.
    pub hub: PgPool,
}

impl FeedPools {
    pub async fn close(&self) {
        self.listener.close().await;
        self.hub.close().await;
    }
}

#[derive(Debug, Clone)]
pub struct PgStatusFeed {
    /// Followers' resumes: requests like any other, on the shared pool.
    pool: PgPool,
    hub: PgPool,
    listener: PgPool,
    heartbeat: Duration,
}

impl PgStatusFeed {
    /// Everything on one pool, the listener's connection included: for tests and tools that
    /// serve no requests.
    ///
    /// `heartbeat`: after this long without an announcement the listener checks its
    /// connection with a query, so a connection that died without a word (a database failover,
    /// a dropped NAT entry) is found within about twice this, not when TCP gives up hours
    /// later.
    pub fn new(pool: PgPool, heartbeat: Duration) -> Self {
        Self {
            hub: pool.clone(),
            listener: pool.clone(),
            pool,
            heartbeat,
        }
    }

    /// The hub listening and reading on its own connections, and followers' resumes on the
    /// shared `pool`.
    pub fn with_pools(pool: PgPool, own: FeedPools, heartbeat: Duration) -> Self {
        Self {
            pool,
            hub: own.hub,
            listener: own.listener,
            heartbeat,
        }
    }
}

struct EventRecord {
    id: Uuid,
    tenant_id: Uuid,
    endpoint_id: Uuid,
    channel_id: Uuid,
    from_status: String,
    to_status: String,
    at: Timestamp,
    reason: String,
    source: String,
    recorded_at: Timestamp,
    endpoint_status: String,
    endpoint_since: Option<Timestamp>,
    endpoint_reason: String,
    endpoint_version: i64,
    channel_status: String,
    channel_since: Option<Timestamp>,
    channel_version: i64,
}

impl TryFrom<EventRecord> for StatusEvent {
    type Error = RepoError;

    fn try_from(row: EventRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            tenant_id: TenantId::from_uuid(row.tenant_id),
            change: ChangeRow {
                id: row.id,
                endpoint_id: EndpointId::from_uuid(row.endpoint_id),
                channel_id: ChannelId::from_uuid(row.channel_id),
                from: status_from(&row.from_status)?,
                to: status_from(&row.to_status)?,
                at: row.at.to_jiff(),
                reason: row.reason,
                source: source_from(&row.source)?,
                recorded_at: row.recorded_at.to_jiff(),
            },
            endpoint: StatusNow {
                status: status_from(&row.endpoint_status)?,
                since: row.endpoint_since.map(|t| t.to_jiff()),
                version: row.endpoint_version,
            },
            endpoint_reason: row.endpoint_reason,
            channel: StatusNow {
                status: status_from(&row.channel_status)?,
                since: row.channel_since.map(|t| t.to_jiff()),
                version: row.channel_version,
            },
        })
    }
}

struct ChannelEventRecord {
    id: Uuid,
    tenant_id: Uuid,
    channel_id: Uuid,
    from_status: String,
    to_status: String,
    at: Timestamp,
    cause: String,
    endpoint_id: Option<Uuid>,
    recorded_at: Timestamp,
    channel_status: String,
    channel_since: Option<Timestamp>,
    channel_version: i64,
}

impl TryFrom<ChannelEventRecord> for ChannelEvent {
    type Error = RepoError;

    fn try_from(row: ChannelEventRecord) -> Result<Self, Self::Error> {
        let cause = ChannelChangeCause::parse(&row.cause).ok_or_else(|| {
            corrupt(stonefly_domain::ValidationError::new(
                "cause",
                "is not a known channel change cause",
            ))
        })?;
        Ok(Self {
            tenant_id: TenantId::from_uuid(row.tenant_id),
            change: ChannelChangeRow {
                id: row.id,
                channel_id: ChannelId::from_uuid(row.channel_id),
                from: status_from(&row.from_status)?,
                to: status_from(&row.to_status)?,
                at: row.at.to_jiff(),
                cause,
                endpoint_id: row.endpoint_id.map(EndpointId::from_uuid),
                recorded_at: row.recorded_at.to_jiff(),
            },
            channel: StatusNow {
                status: status_from(&row.channel_status)?,
                since: row.channel_since.map(|t| t.to_jiff()),
                version: row.channel_version,
            },
        })
    }
}

#[async_trait]
impl StatusFeed for PgStatusFeed {
    async fn listen(&self) -> Result<Box<dyn StatusListener>, RepoError> {
        let mut listener = PgListener::connect_with(&self.listener)
            .await
            .map_err(map_sqlx)?;
        // A listener must never reconnect by itself: the caller replays what committed while
        // nobody listened, which it can only do once it knows the new `LISTEN` is in place.
        // Without this, sqlx reconnects inside `try_recv`, and when a heartbeat timeout cancels
        // that, the heartbeat's own query reconnects silently and the gap goes unnoticed.
        listener.eager_reconnect(false);
        listener.listen(STATUS_CHANNEL).await.map_err(map_sqlx)?;
        Ok(Box::new(PgStatusListener {
            listener,
            heartbeat: self.heartbeat,
        }))
    }

    async fn events(&self, ids: &[Uuid]) -> Result<Vec<FeedEvent>, RepoError> {
        let changes = sqlx::query_as!(
            EventRecord,
            "select c.id, c.tenant_id, c.endpoint_id, c.channel_id, c.from_status, c.to_status,
                    c.at as \"at: Timestamp\", c.reason, c.source,
                    c.recorded_at as \"recorded_at: Timestamp\",
                    coalesce(s.status, 'unknown') as \"endpoint_status!\",
                    s.status_since as \"endpoint_since?: Timestamp\",
                    coalesce(s.reason, '') as \"endpoint_reason!\",
                    coalesce(s.version, 0) as \"endpoint_version!\",
                    coalesce(cs.status, 'unknown') as \"channel_status!\",
                    cs.status_since as \"channel_since?: Timestamp\",
                    coalesce(cs.version, 0) as \"channel_version!\"
               from status_changes c
               left join endpoint_state s on s.endpoint_id = c.endpoint_id
               left join channel_state cs on cs.channel_id = c.channel_id
              where c.id = any($1)
              order by c.id",
            ids,
        )
        .fetch_all(&self.hub)
        .await
        .map_err(map_sqlx)?;
        let channels = sqlx::query_as!(
            ChannelEventRecord,
            "select c.id, c.tenant_id, c.channel_id, c.from_status, c.to_status,
                    c.at as \"at: Timestamp\", c.cause, c.endpoint_id,
                    c.recorded_at as \"recorded_at: Timestamp\",
                    coalesce(cs.status, 'unknown') as \"channel_status!\",
                    cs.status_since as \"channel_since?: Timestamp\",
                    coalesce(cs.version, 0) as \"channel_version!\"
               from channel_changes c
               left join channel_state cs on cs.channel_id = c.channel_id
              where c.id = any($1)
              order by c.id",
            ids,
        )
        .fetch_all(&self.hub)
        .await
        .map_err(map_sqlx)?;
        merged(changes, channels, u32::MAX)
    }

    async fn events_since(
        &self,
        scope: FeedScope<'_>,
        from: Uuid,
        limit: u32,
    ) -> Result<Vec<FeedEvent>, RepoError> {
        // Only the newest change of each endpoint (and of each channel) is read: each event
        // carries the status now, so an older change of the same endpoint adds nothing, and
        // an incident that flips endpoints many times reads as one row each, bounded by the
        // endpoint count instead of the change count. Picked by id, which per endpoint is
        // the order of its changes but for clock skew between replicas; the status it
        // carries is read now either way.
        //
        // Statements of their own for one tenant and for several, both on (tenant_id, id): a
        // follower's resume is a request and draws on the shared pool; the fan-out's catch-up
        // is the hub's, has connections of its own, and reads only the tenants it has
        // followers of. Each table gives at most `limit`, so the first `limit` of the two
        // together are among them.
        let (changes, channels) = match scope {
            FeedScope::Tenant(tenant) => (
                sqlx::query_as!(
                    EventRecord,
                    "select c.id, c.tenant_id, c.endpoint_id, c.channel_id, c.from_status,
                            c.to_status, c.at as \"at: Timestamp\", c.reason, c.source,
                            c.recorded_at as \"recorded_at: Timestamp\",
                            coalesce(s.status, 'unknown') as \"endpoint_status!\",
                            s.status_since as \"endpoint_since?: Timestamp\",
                            coalesce(s.reason, '') as \"endpoint_reason!\",
                            coalesce(s.version, 0) as \"endpoint_version!\",
                            coalesce(cs.status, 'unknown') as \"channel_status!\",
                            cs.status_since as \"channel_since?: Timestamp\",
                            coalesce(cs.version, 0) as \"channel_version!\"
                       from status_changes c
                       left join endpoint_state s on s.endpoint_id = c.endpoint_id
                       left join channel_state cs on cs.channel_id = c.channel_id
                      where c.tenant_id = $1 and c.id >= $2
                        and not exists (select 1 from status_changes n
                                         where n.tenant_id = c.tenant_id
                                           and n.endpoint_id = c.endpoint_id and n.id > c.id)
                      order by c.id
                      limit $3",
                    tenant.as_uuid(),
                    from,
                    i64::from(limit),
                )
                .fetch_all(&self.pool)
                .await
                .map_err(map_sqlx)?,
                sqlx::query_as!(
                    ChannelEventRecord,
                    "select c.id, c.tenant_id, c.channel_id, c.from_status, c.to_status,
                            c.at as \"at: Timestamp\", c.cause, c.endpoint_id,
                            c.recorded_at as \"recorded_at: Timestamp\",
                            coalesce(cs.status, 'unknown') as \"channel_status!\",
                            cs.status_since as \"channel_since?: Timestamp\",
                            coalesce(cs.version, 0) as \"channel_version!\"
                       from channel_changes c
                       left join channel_state cs on cs.channel_id = c.channel_id
                      where c.tenant_id = $1 and c.id >= $2
                        and not exists (select 1 from channel_changes n
                                         where n.tenant_id = c.tenant_id
                                           and n.channel_id = c.channel_id and n.id > c.id)
                      order by c.id
                      limit $3",
                    tenant.as_uuid(),
                    from,
                    i64::from(limit),
                )
                .fetch_all(&self.pool)
                .await
                .map_err(map_sqlx)?,
            ),
            FeedScope::Tenants(tenants) => {
                let ids: Vec<Uuid> = tenants.iter().map(TenantId::as_uuid).collect();
                (
                    sqlx::query_as!(
                        EventRecord,
                        "select c.id, c.tenant_id, c.endpoint_id, c.channel_id, c.from_status,
                            c.to_status, c.at as \"at: Timestamp\", c.reason, c.source,
                            c.recorded_at as \"recorded_at: Timestamp\",
                            coalesce(s.status, 'unknown') as \"endpoint_status!\",
                            s.status_since as \"endpoint_since?: Timestamp\",
                            coalesce(s.reason, '') as \"endpoint_reason!\",
                            coalesce(s.version, 0) as \"endpoint_version!\",
                            coalesce(cs.status, 'unknown') as \"channel_status!\",
                            cs.status_since as \"channel_since?: Timestamp\",
                            coalesce(cs.version, 0) as \"channel_version!\"
                       from status_changes c
                       left join endpoint_state s on s.endpoint_id = c.endpoint_id
                       left join channel_state cs on cs.channel_id = c.channel_id
                      where c.tenant_id = any($1) and c.id >= $2
                        and not exists (select 1 from status_changes n
                                         where n.tenant_id = c.tenant_id
                                           and n.endpoint_id = c.endpoint_id and n.id > c.id)
                      order by c.id
                      limit $3",
                        &ids,
                        from,
                        i64::from(limit),
                    )
                    .fetch_all(&self.hub)
                    .await
                    .map_err(map_sqlx)?,
                    sqlx::query_as!(
                        ChannelEventRecord,
                        "select c.id, c.tenant_id, c.channel_id, c.from_status, c.to_status,
                            c.at as \"at: Timestamp\", c.cause, c.endpoint_id,
                            c.recorded_at as \"recorded_at: Timestamp\",
                            coalesce(cs.status, 'unknown') as \"channel_status!\",
                            cs.status_since as \"channel_since?: Timestamp\",
                            coalesce(cs.version, 0) as \"channel_version!\"
                       from channel_changes c
                       left join channel_state cs on cs.channel_id = c.channel_id
                      where c.tenant_id = any($1) and c.id >= $2
                        and not exists (select 1 from channel_changes n
                                         where n.tenant_id = c.tenant_id
                                           and n.channel_id = c.channel_id and n.id > c.id)
                      order by c.id
                      limit $3",
                        &ids,
                        from,
                        i64::from(limit),
                    )
                    .fetch_all(&self.hub)
                    .await
                    .map_err(map_sqlx)?,
                )
            }
        };
        merged(changes, channels, limit)
    }
}

/// Endpoint and channel changes as one list of events in id order, at most `limit`.
fn merged(
    changes: Vec<EventRecord>,
    channels: Vec<ChannelEventRecord>,
    limit: u32,
) -> Result<Vec<FeedEvent>, RepoError> {
    let mut events = changes
        .into_iter()
        .map(|row| StatusEvent::try_from(row).map(FeedEvent::Status))
        .chain(
            channels
                .into_iter()
                .map(|row| ChannelEvent::try_from(row).map(FeedEvent::Channel)),
        )
        .collect::<Result<Vec<_>, _>>()?;
    events.sort_by_key(FeedEvent::id);
    events.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    Ok(events)
}

/// The payload ingestion sends (state.rs): `{"id": ..., "tenant_id": ...}`.
#[derive(Deserialize)]
struct Payload {
    id: Uuid,
    tenant_id: Uuid,
}

fn announcement(payload: &str) -> Announcement {
    match serde_json::from_str::<Payload>(payload) {
        Ok(payload) => Announcement::Change {
            id: payload.id,
            tenant: TenantId::from_uuid(payload.tenant_id),
        },
        // Something was committed that cannot be named: catch up from what is stored.
        Err(_) => Announcement::Missed,
    }
}

struct PgStatusListener {
    listener: PgListener,
    heartbeat: Duration,
}

impl PgStatusListener {
    /// Announcements already received and not yet handed out.
    fn drain(&mut self, into: &mut Vec<Announcement>) {
        while let Some(notification) = self.listener.next_buffered() {
            into.push(announcement(notification.payload()));
        }
    }
}

#[async_trait]
impl StatusListener for PgStatusListener {
    async fn next(&mut self) -> Result<Vec<Announcement>, RepoError> {
        // `try_recv` is cancel safe: a timeout never loses a half-read message.
        match tokio::time::timeout(self.heartbeat, self.listener.try_recv()).await {
            Ok(Ok(Some(notification))) => {
                let mut heard = vec![announcement(notification.payload())];
                self.drain(&mut heard);
                Ok(heard)
            }
            // The connection was lost. Done with this listener: the caller listens anew and
            // then reads back what was committed in between, announced to nobody.
            Ok(Ok(None)) => Err(RepoError::Unavailable(
                "lost the listening connection".into(),
            )),
            Ok(Err(err)) => Err(map_sqlx(err)),
            Err(_quiet) => {
                // A query on the listening connection: it answers only if the connection is
                // alive, and the server sends any announcement pending before it does.
                let checked = tokio::time::timeout(
                    self.heartbeat,
                    sqlx::query("select 1").execute(&mut self.listener),
                )
                .await;
                match checked {
                    Ok(Ok(_)) => {
                        let mut heard = Vec::new();
                        self.drain(&mut heard);
                        heard.push(Announcement::Alive);
                        Ok(heard)
                    }
                    Ok(Err(err)) => Err(map_sqlx(err)),
                    Err(_) => Err(RepoError::Unavailable(
                        "the listening connection did not answer its heartbeat".into(),
                    )),
                }
            }
        }
    }
}
