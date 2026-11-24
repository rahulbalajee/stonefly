use async_trait::async_trait;
use jiff_sqlx::{Timestamp, ToSqlx};
use sqlx::{PgConnection, PgPool};
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    AuthProfileRepository, Page, PageRequest, RepoError, SealedSecret, StoredSecret, WriteOutcome,
};
use stonefly_domain::ValidationError;
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{
    AllowedHosts, AuthProfile, AuthProfileId, AuthProfileName, StoredAuthProfile,
};
use uuid::Uuid;

use crate::audit;
use crate::error::{corrupt, map_sqlx};
use crate::rows::{
    fetch_limit, page, source_from_columns, summary_from_columns, summary_to_columns, violates,
};

const LIVE_NAME: &str = "auth_profiles_live_name";

#[derive(Debug, Clone)]
pub struct PgAuthProfileRepository {
    pool: PgPool,
}

impl PgAuthProfileRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

struct ProfileRow {
    id: Uuid,
    tenant_id: Uuid,
    name: String,
    allowed_hosts: Vec<String>,
    credential_kind: String,
    credential_summary: serde_json::Value,
    secret_generation: Option<i64>,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl TryFrom<ProfileRow> for AuthProfile {
    type Error = RepoError;

    fn try_from(row: ProfileRow) -> Result<Self, Self::Error> {
        Ok(AuthProfile::restore(StoredAuthProfile {
            id: AuthProfileId::from_uuid(row.id),
            tenant_id: TenantId::from_uuid(row.tenant_id),
            name: AuthProfileName::restore(row.name),
            allowed_hosts: AllowedHosts::restore(row.allowed_hosts),
            summary: summary_from_columns(&row.credential_kind, row.credential_summary)?,
            credential_generation: row.secret_generation.ok_or_else(|| {
                corrupt(ValidationError::new(
                    "credential",
                    "a live auth profile has no credential generation",
                ))
            })?,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
            version: row.version,
        }))
    }
}

async fn lock_for_write(
    conn: &mut PgConnection,
    tenant: TenantId,
    id: AuthProfileId,
    expected_version: i64,
) -> Result<Option<WriteOutcome>, RepoError> {
    let current = sqlx::query_scalar!(
        "select version from auth_profiles
          where tenant_id = $1 and id = $2 and deleted_at is null
          for update",
        tenant.as_uuid(),
        id.as_uuid(),
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_sqlx)?;
    Ok(match current {
        None => Some(WriteOutcome::NotFound),
        Some(current) if current != expected_version => {
            Some(WriteOutcome::VersionConflict { current })
        }
        Some(_) => None,
    })
}

#[async_trait]
impl AuthProfileRepository for PgAuthProfileRepository {
    async fn get(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
    ) -> Result<Option<AuthProfile>, RepoError> {
        sqlx::query_as!(
            ProfileRow,
            "select id, tenant_id, name, allowed_hosts, credential_kind, credential_summary,
                    secret_generation,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from auth_profiles
              where tenant_id = $1 and id = $2 and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(AuthProfile::try_from)
        .transpose()
    }

    async fn list(
        &self,
        tenant: TenantId,
        request: PageRequest,
    ) -> Result<Page<AuthProfile>, RepoError> {
        let rows = sqlx::query_as!(
            ProfileRow,
            "select id, tenant_id, name, allowed_hosts, credential_kind, credential_summary,
                    secret_generation,
                    created_at as \"created_at: Timestamp\",
                    updated_at as \"updated_at: Timestamp\", version
               from auth_profiles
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
            .map(|row| Ok((row.id, AuthProfile::try_from(row)?)))
            .collect::<Result<Vec<_>, RepoError>>()?;
        Ok(page(rows, request.limit))
    }

    async fn insert(
        &self,
        profile: &AuthProfile,
        credential: &SealedSecret,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        let (kind, summary) = summary_to_columns(profile.summary());
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let inserted = sqlx::query!(
            "insert into auth_profiles
                (id, tenant_id, name, allowed_hosts, credential_kind, credential_summary,
                 secret_key_id, secret_ciphertext, secret_generation,
                 created_at, updated_at, version)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
            profile.id().as_uuid(),
            profile.tenant_id().as_uuid(),
            profile.name().as_str(),
            &profile.allowed_hosts().to_strings(),
            kind,
            summary,
            credential.key_id,
            credential.ciphertext,
            profile.credential_generation(),
            profile.created_at().to_sqlx() as _,
            profile.updated_at().to_sqlx() as _,
            profile.version(),
        )
        .execute(&mut *tx)
        .await;
        match inserted {
            Ok(_) => {}
            Err(err) if violates(&err, LIVE_NAME) => return Ok(WriteOutcome::NameTaken),
            Err(err) => return Err(map_sqlx(err)),
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(WriteOutcome::Written)
    }

    async fn update(
        &self,
        profile: &AuthProfile,
        credential: Option<&SealedSecret>,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        let (kind, summary) = summary_to_columns(profile.summary());
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        if let Some(outcome) =
            lock_for_write(&mut tx, profile.tenant_id(), profile.id(), expected_version).await?
        {
            return Ok(outcome);
        }
        // Endpoint writes with this profile hold it FOR SHARE, so with the row locked FOR
        // UPDATE every endpoint that uses it is visible here, and none can join until commit.
        let users = sqlx::query!(
            "select source_kind, source_config from endpoints
              where tenant_id = $1 and auth_profile_id = $2 and deleted_at is null",
            profile.tenant_id().as_uuid(),
            profile.id().as_uuid(),
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        let mut left_out: i64 = 0;
        for user in users {
            let source = source_from_columns(&user.source_kind, &user.source_config)?;
            if !profile.allowed_hosts().permits(source.host()) {
                left_out += 1;
            }
        }
        if left_out > 0 {
            return Ok(WriteOutcome::HostsInUse {
                endpoints: left_out,
            });
        }
        // Scoped by tenant again, after the lock that already was.
        let updated = sqlx::query!(
            "update auth_profiles
                set name = $3, allowed_hosts = $4, credential_kind = $5, credential_summary = $6,
                    secret_key_id = coalesce($7, secret_key_id),
                    secret_ciphertext = coalesce($8, secret_ciphertext),
                    secret_generation = coalesce($9, secret_generation),
                    updated_at = $10, version = $11
              where tenant_id = $1 and id = $2",
            profile.tenant_id().as_uuid(),
            profile.id().as_uuid(),
            profile.name().as_str(),
            &profile.allowed_hosts().to_strings(),
            kind,
            summary,
            credential.map(|c| c.key_id.as_str()),
            credential.map(|c| c.ciphertext.as_slice()),
            credential.map(|_| profile.credential_generation()),
            profile.updated_at().to_sqlx() as _,
            profile.version(),
        )
        .execute(&mut *tx)
        .await;
        match updated {
            Ok(done) if done.rows_affected() == 1 => {}
            Ok(_) => return Ok(WriteOutcome::NotFound),
            Err(err) if violates(&err, LIVE_NAME) => return Ok(WriteOutcome::NameTaken),
            Err(err) => return Err(map_sqlx(err)),
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(WriteOutcome::Written)
    }

    async fn delete(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
        expected_version: i64,
        at: jiff::Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // Locked first: an endpoint write naming this profile holds it FOR SHARE, so the count
        // below runs only after such a write has committed and sees its endpoint.
        if let Some(outcome) = lock_for_write(&mut tx, tenant, id, expected_version).await? {
            return Ok(outcome);
        }
        let users = sqlx::query_scalar!(
            "select count(*) as \"count!\" from endpoints
              where tenant_id = $1 and auth_profile_id = $2 and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if users > 0 {
            return Ok(WriteOutcome::InUse { endpoints: users });
        }
        let deleted = sqlx::query!(
            "update auth_profiles
                set deleted_at = $3, updated_at = $3, version = version + 1,
                    secret_key_id = null, secret_ciphertext = null, secret_generation = null
              where tenant_id = $1 and id = $2",
            tenant.as_uuid(),
            id.as_uuid(),
            at.to_sqlx() as _,
        )
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if deleted.rows_affected() != 1 {
            return Ok(WriteOutcome::NotFound);
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(WriteOutcome::Written)
    }

    async fn sealed_credential(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
    ) -> Result<Option<StoredSecret>, RepoError> {
        let row = sqlx::query!(
            "select secret_key_id, secret_ciphertext, secret_generation from auth_profiles
              where tenant_id = $1 and id = $2 and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?;
        match row {
            None => Ok(None),
            Some(row) => match (
                row.secret_key_id,
                row.secret_ciphertext,
                row.secret_generation,
            ) {
                (Some(key_id), Some(ciphertext), Some(generation)) => Ok(Some(StoredSecret {
                    sealed: SealedSecret { key_id, ciphertext },
                    generation,
                })),
                (None, _, _) | (_, None, _) | (_, _, None) => Err(corrupt(ValidationError::new(
                    "credential",
                    "a live auth profile has no sealed credential",
                ))),
            },
        }
    }
}
