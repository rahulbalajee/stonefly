use async_trait::async_trait;
use jiff_sqlx::{Timestamp, ToSqlx};
use sqlx::PgPool;
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{InsertOutcome, RepoError, UserRepository};
use stonefly_domain::identity::{DisplayName, Email, TenantId, User, UserId};
use uuid::Uuid;

use crate::audit;
use crate::error::{corrupt, map_sqlx};

#[derive(Debug, Clone)]
pub struct PgUserRepository {
    pool: PgPool,
}

impl PgUserRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

struct UserRow {
    id: Uuid,
    tenant_id: Uuid,
    email: String,
    display_name: String,
    role: String,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl TryFrom<UserRow> for User {
    type Error = RepoError;

    fn try_from(row: UserRow) -> Result<Self, Self::Error> {
        Ok(User::restore(
            UserId::from_uuid(row.id),
            TenantId::from_uuid(row.tenant_id),
            Email::parse(&row.email).map_err(corrupt)?,
            DisplayName::parse(&row.display_name).map_err(corrupt)?,
            row.role.parse().map_err(corrupt)?,
            row.created_at.to_jiff(),
            row.updated_at.to_jiff(),
            row.version,
        ))
    }
}

#[async_trait]
impl UserRepository for PgUserRepository {
    async fn get(&self, tenant: TenantId, id: UserId) -> Result<Option<User>, RepoError> {
        sqlx::query_as!(
            UserRow,
            "select id, tenant_id, email, display_name, role,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from users where tenant_id = $1 and id = $2",
            tenant.as_uuid(),
            id.as_uuid()
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(User::try_from)
        .transpose()
    }

    async fn find_by_email(
        &self,
        tenant: TenantId,
        email: &Email,
    ) -> Result<Option<User>, RepoError> {
        sqlx::query_as!(
            UserRow,
            "select id, tenant_id, email, display_name, role,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from users where tenant_id = $1 and email = $2",
            tenant.as_uuid(),
            email.as_str()
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(User::try_from)
        .transpose()
    }

    async fn insert(&self, user: &User, audit: &AuditEntry) -> Result<InsertOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let inserted = sqlx::query!(
            "insert into users
                (id, tenant_id, email, display_name, role, created_at, updated_at, version)
             values ($1, $2, $3, $4, $5, $6, $7, $8)
             on conflict (tenant_id, email) do nothing",
            user.id().as_uuid(),
            user.tenant_id().as_uuid(),
            user.email().as_str(),
            user.display_name().as_str(),
            user.role().as_str(),
            user.created_at().to_sqlx() as _,
            user.updated_at().to_sqlx() as _,
            user.version(),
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
