use async_trait::async_trait;
use jiff_sqlx::{Timestamp, ToSqlx};
use serde_json::Value;
use sqlx::PgPool;
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    AlertingWriteOutcome, MuteRepository, Page, PageRequest, RepoError,
};
use stonefly_domain::alerting::{Mute, MuteId, MuteReason, MuteSpan, StoredMute};
use stonefly_domain::identity::{TenantId, UserId};
use uuid::Uuid;

use crate::audit;
use crate::error::map_sqlx;
use crate::rows::{
    alerting_version_check, fetch_limit, page, selector_from_json, selector_to_json,
};

#[derive(Debug, Clone)]
pub struct PgMuteRepository {
    pool: PgPool,
}

impl PgMuteRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

struct MuteRow {
    id: Uuid,
    tenant_id: Uuid,
    selector: Value,
    starts_at: Timestamp,
    ends_at: Timestamp,
    reason: String,
    created_by: Option<Uuid>,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl TryFrom<MuteRow> for Mute {
    type Error = RepoError;

    fn try_from(row: MuteRow) -> Result<Self, Self::Error> {
        Ok(Mute::restore(StoredMute {
            id: MuteId::from_uuid(row.id),
            tenant_id: TenantId::from_uuid(row.tenant_id),
            selector: selector_from_json(row.selector)?,
            span: MuteSpan::restore(row.starts_at.to_jiff(), row.ends_at.to_jiff()),
            reason: MuteReason::restore(row.reason),
            created_by: row.created_by.map(UserId::from_uuid),
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
            version: row.version,
        }))
    }
}

#[async_trait]
impl MuteRepository for PgMuteRepository {
    async fn get(&self, tenant: TenantId, id: MuteId) -> Result<Option<Mute>, RepoError> {
        sqlx::query_as!(
            MuteRow,
            "select id, tenant_id, selector,
                    starts_at as \"starts_at: Timestamp\", ends_at as \"ends_at: Timestamp\",
                    reason, created_by,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from mutes
              where tenant_id = $1 and id = $2 and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(Mute::try_from)
        .transpose()
    }

    async fn list(&self, tenant: TenantId, request: PageRequest) -> Result<Page<Mute>, RepoError> {
        let rows = sqlx::query_as!(
            MuteRow,
            "select id, tenant_id, selector,
                    starts_at as \"starts_at: Timestamp\", ends_at as \"ends_at: Timestamp\",
                    reason, created_by,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from mutes
              where tenant_id = $1 and deleted_at is null
                and ($2::uuid is null or id > $2)
              order by id
              limit $3",
            tenant.as_uuid(),
            request.after,
            fetch_limit(request.limit),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        let rows = rows
            .into_iter()
            .map(|row| Ok((row.id, Mute::try_from(row)?)))
            .collect::<Result<Vec<_>, RepoError>>()?;
        Ok(page(rows, request.limit))
    }

    async fn current(&self, tenant: TenantId, at: jiff::Timestamp) -> Result<Vec<Mute>, RepoError> {
        sqlx::query_as!(
            MuteRow,
            "select id, tenant_id, selector,
                    starts_at as \"starts_at: Timestamp\", ends_at as \"ends_at: Timestamp\",
                    reason, created_by,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from mutes
              where tenant_id = $1 and deleted_at is null and ends_at > $2
              order by id",
            tenant.as_uuid(),
            at.to_sqlx() as _,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?
        .into_iter()
        .map(Mute::try_from)
        .collect()
    }

    async fn insert(
        &self,
        mute: &Mute,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // Mutes have no names, so nothing here can clash.
        sqlx::query!(
            "insert into mutes
                (id, tenant_id, selector, starts_at, ends_at, reason, created_by, created_at,
                 updated_at, version)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            mute.id().as_uuid(),
            mute.tenant_id().as_uuid(),
            selector_to_json(mute.selector()),
            mute.span().starts_at().to_sqlx() as _,
            mute.span().ends_at().to_sqlx() as _,
            mute.reason().as_str(),
            mute.created_by().map(|user| user.as_uuid()),
            mute.created_at().to_sqlx() as _,
            mute.updated_at().to_sqlx() as _,
            mute.version(),
        )
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(AlertingWriteOutcome::Written)
    }

    async fn update(
        &self,
        mute: &Mute,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let current = sqlx::query_scalar!(
            "select version from mutes
              where tenant_id = $1 and id = $2 and deleted_at is null
              for no key update",
            mute.tenant_id().as_uuid(),
            mute.id().as_uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if let Some(outcome) = alerting_version_check(current, expected_version) {
            return Ok(outcome);
        }
        // Scoped by tenant again, after the lock that already was. The author never changes.
        let updated = sqlx::query!(
            "update mutes
                set selector = $3, starts_at = $4, ends_at = $5, reason = $6, updated_at = $7,
                    version = $8
              where tenant_id = $1 and id = $2 and deleted_at is null",
            mute.tenant_id().as_uuid(),
            mute.id().as_uuid(),
            selector_to_json(mute.selector()),
            mute.span().starts_at().to_sqlx() as _,
            mute.span().ends_at().to_sqlx() as _,
            mute.reason().as_str(),
            mute.updated_at().to_sqlx() as _,
            mute.version(),
        )
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if updated.rows_affected() != 1 {
            return Ok(AlertingWriteOutcome::NotFound);
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(AlertingWriteOutcome::Written)
    }

    async fn delete(
        &self,
        tenant: TenantId,
        id: MuteId,
        expected_version: i64,
        at: jiff::Timestamp,
        audit: &AuditEntry,
    ) -> Result<AlertingWriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let current = sqlx::query_scalar!(
            "select version from mutes
              where tenant_id = $1 and id = $2 and deleted_at is null
              for update",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if let Some(outcome) = alerting_version_check(current, expected_version) {
            return Ok(outcome);
        }
        let deleted = sqlx::query!(
            "update mutes
                set deleted_at = $3, updated_at = $3, version = version + 1
              where tenant_id = $1 and id = $2 and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
            at.to_sqlx() as _,
        )
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if deleted.rows_affected() != 1 {
            return Ok(AlertingWriteOutcome::NotFound);
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(AlertingWriteOutcome::Written)
    }
}
