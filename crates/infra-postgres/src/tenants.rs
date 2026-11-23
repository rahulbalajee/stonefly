use async_trait::async_trait;
use jiff_sqlx::{Timestamp, ToSqlx};
use sqlx::PgPool;
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{InsertOutcome, RepoError, TenantRepository};
use stonefly_domain::identity::{Tenant, TenantId, TenantName, TenantSlug};
use uuid::Uuid;

use crate::audit;
use crate::error::{corrupt, map_sqlx};

#[derive(Debug, Clone)]
pub struct PgTenantRepository {
    pool: PgPool,
}

impl PgTenantRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

struct TenantRow {
    id: Uuid,
    slug: String,
    name: String,
    created_at: Timestamp,
}

impl TryFrom<TenantRow> for Tenant {
    type Error = RepoError;

    fn try_from(row: TenantRow) -> Result<Self, Self::Error> {
        Ok(Tenant::new(
            TenantId::from_uuid(row.id),
            TenantSlug::parse(&row.slug).map_err(corrupt)?,
            TenantName::parse(&row.name).map_err(corrupt)?,
            row.created_at.to_jiff(),
        ))
    }
}

#[async_trait]
impl TenantRepository for PgTenantRepository {
    async fn find_by_slug(&self, slug: &TenantSlug) -> Result<Option<Tenant>, RepoError> {
        sqlx::query_as!(
            TenantRow,
            "select id, slug, name, created_at as \"created_at: Timestamp\"
               from tenants where slug = $1",
            slug.as_str()
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(Tenant::try_from)
        .transpose()
    }

    async fn insert(
        &self,
        tenant: &Tenant,
        audit: &AuditEntry,
    ) -> Result<InsertOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let inserted = sqlx::query!(
            "insert into tenants (id, slug, name, created_at) values ($1, $2, $3, $4)
             on conflict (slug) do nothing",
            tenant.id().as_uuid(),
            tenant.slug().as_str(),
            tenant.name().as_str(),
            tenant.created_at().to_sqlx() as _,
        )
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?
        .rows_affected();
        if inserted == 0 {
            tx.rollback().await.map_err(map_sqlx)?;
            return Ok(InsertOutcome::AlreadyExists);
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(InsertOutcome::Inserted)
    }
}
