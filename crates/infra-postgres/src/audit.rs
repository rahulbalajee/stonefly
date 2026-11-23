use jiff_sqlx::ToSqlx;
use sqlx::PgConnection;
use stonefly_application::audit::AuditEntry;

/// Appends an audit entry inside the caller's transaction.
pub(crate) async fn append(conn: &mut PgConnection, entry: &AuditEntry) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "insert into audit_log
            (id, tenant_id, occurred_at, actor_kind, actor_user_id, actor_system,
             action, target_kind, target_id, details)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        entry.id,
        entry.tenant_id.as_uuid(),
        entry.occurred_at.to_sqlx() as _,
        entry.actor.kind(),
        entry.actor.user_id().map(|id| id.as_uuid()),
        entry.actor.system_name(),
        entry.action,
        entry.target_kind,
        entry.target_id,
        entry.details,
    )
    .execute(conn)
    .await?;
    Ok(())
}
