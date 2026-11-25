//! Changes of a channel's status that no change of an endpoint's status caused (migration
//! 0006, ADR 0017): the channel's set of endpoints changed instead. Recorded and announced in
//! the transaction that moved the status, as status changes are, so the live events carry it
//! and a resume replays it.

use jiff_sqlx::ToSqlx;
use sqlx::PgConnection;
use stonefly_application::ports::{ChannelChangeCause, RepoError};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{ChannelId, EndpointId};
use stonefly_domain::probe::Status;
use uuid::Uuid;

use crate::error::map_sqlx;
use crate::state::{STATUS_CHANNEL, status_from};

/// Locks the channel's state row and reads its status; `None` while nothing judged the
/// channel. Taken before the change that may move it, so the status before and after are
/// that change's alone: an ingestion moving the same channel waits for the lock.
pub(crate) async fn lock_status(
    conn: &mut PgConnection,
    tenant: TenantId,
    channel: ChannelId,
) -> Result<Option<Status>, RepoError> {
    let status = sqlx::query_scalar!(
        "select status from channel_state where tenant_id = $1 and channel_id = $2 for update",
        tenant.as_uuid(),
        channel.as_uuid(),
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    status.as_deref().map(status_from).transpose()
}

/// A channel whose status may have moved on its own, and why.
pub(crate) struct ChannelMove {
    /// The id the change takes if there is one: a UUIDv7, the event id of the live events.
    pub(crate) id: Uuid,
    pub(crate) tenant: TenantId,
    pub(crate) channel: ChannelId,
    /// Its status under [`lock_status`], before the move.
    pub(crate) before: Status,
    pub(crate) at: jiff::Timestamp,
    pub(crate) cause: ChannelChangeCause,
    pub(crate) endpoint: Option<EndpointId>,
}

/// Records and announces the channel's change if its status is no longer `before`. Call it in
/// the transaction that moved it, still holding the lock [`lock_status`] took.
pub(crate) async fn record_if_moved(
    conn: &mut PgConnection,
    moved: &ChannelMove,
) -> Result<(), RepoError> {
    let after = sqlx::query_scalar!(
        "select status from channel_state where tenant_id = $1 and channel_id = $2",
        moved.tenant.as_uuid(),
        moved.channel.as_uuid(),
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    let after = status_from(&after)?;
    if after == moved.before {
        return Ok(());
    }
    sqlx::query!(
        "insert into channel_changes
            (id, tenant_id, channel_id, from_status, to_status, at, cause, endpoint_id,
             recorded_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $6)",
        moved.id,
        moved.tenant.as_uuid(),
        moved.channel.as_uuid(),
        moved.before.as_str(),
        after.as_str(),
        moved.at.to_sqlx() as _,
        moved.cause.as_str(),
        moved.endpoint.map(|endpoint| endpoint.as_uuid()),
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    // On the status changes' channel, with their payload: delivered on commit, never before,
    // and not at all if the transaction rolls back.
    sqlx::query!(
        "select pg_notify($1, json_build_object('id', $2::uuid, 'tenant_id', $3::uuid)::text)",
        STATUS_CHANNEL,
        moved.id,
        moved.tenant.as_uuid(),
    )
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(())
}
