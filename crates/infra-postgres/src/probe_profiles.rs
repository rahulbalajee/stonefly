use async_trait::async_trait;
use jiff_sqlx::ToSqlx;
use sqlx::{PgConnection, PgPool};
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    Page, PageRequest, ProbeProfileRepository, RepoError, WriteOutcome,
};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{
    NamedProbeProfile, ProbeProfileDescription, ProbeProfileId, ProbeProfileName,
    StoredProbeProfile,
};
use stonefly_domain::probe::ProfileKind;
use uuid::Uuid;

use crate::audit;
use crate::error::{corrupt, map_sqlx};
use crate::rows::{
    fetch_limit, page, severities_from_json, severities_to_json, severities_written, violates,
};

const LIVE_NAME: &str = "probe_profiles_live_name";

#[derive(Debug, Clone)]
pub struct PgProbeProfileRepository {
    pool: PgPool,
}

impl PgProbeProfileRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

struct ProbeProfileRow {
    id: Uuid,
    tenant_id: Option<Uuid>,
    name: String,
    description: String,
    kind: String,
    builtin: bool,
    check_severities: serde_json::Value,
    version: i64,
}

impl TryFrom<ProbeProfileRow> for NamedProbeProfile {
    type Error = RepoError;

    fn try_from(row: ProbeProfileRow) -> Result<Self, Self::Error> {
        Ok(NamedProbeProfile::restore(StoredProbeProfile {
            id: ProbeProfileId::from_uuid(row.id),
            tenant_id: row.tenant_id.map(TenantId::from_uuid),
            name: ProbeProfileName::restore(row.name),
            description: ProbeProfileDescription::restore(row.description),
            kind: ProfileKind::parse(&row.kind).map_err(corrupt)?,
            builtin: row.builtin,
            check_severities: severities_from_json(&row.check_severities)?,
            version: row.version,
        }))
    }
}

/// Whether `name` is a built-in's, as the database folds it. The built-ins are written by
/// migrations only, so no write races this read; the tenant's own names are the unique index's.
async fn builtin_name(conn: &mut PgConnection, name: &ProbeProfileName) -> Result<bool, RepoError> {
    sqlx::query_scalar!(
        "select exists (select 1 from probe_profiles where builtin and lower(name) = lower($1))
             as \"taken!\"",
        name.as_str(),
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(map_sqlx)
}

fn version_check(current: Option<i64>, expected: i64) -> Option<WriteOutcome> {
    match current {
        None => Some(WriteOutcome::NotFound),
        Some(current) if current != expected => Some(WriteOutcome::VersionConflict { current }),
        Some(_) => None,
    }
}

#[async_trait]
impl ProbeProfileRepository for PgProbeProfileRepository {
    /// The built-ins first, lightest first (their fixed ids sort that way), then the tenant's
    /// in id order: the order of the pair (not a built-in, id). Nothing makes a tenant's id sort
    /// after a built-in's, so the cursor's side of that pair is read from the table: on a
    /// built-in, the page goes on with the built-ins after it and then the tenant's own; on any
    /// other id (one of the tenant's, deleted since or not), with the tenant's own after it.
    /// Only the built-ins are looked up, so another tenant's id reads like any id that is no
    /// built-in.
    async fn list(
        &self,
        tenant: TenantId,
        request: PageRequest,
    ) -> Result<Page<NamedProbeProfile>, RepoError> {
        let rows = sqlx::query_as!(
            ProbeProfileRow,
            "select id, tenant_id, name, description, kind, builtin, check_severities, version
               from probe_profiles
              where (tenant_id is null or tenant_id = $1) and deleted_at is null
                and ($2::uuid is null
                     or (not builtin, id)
                        > (not exists (select 1 from probe_profiles cursor_row
                                        where cursor_row.builtin and cursor_row.id = $2),
                           $2))
              order by not builtin, id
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
            .map(|row| Ok((row.id, NamedProbeProfile::try_from(row)?)))
            .collect::<Result<Vec<_>, RepoError>>()?;
        Ok(page(rows, request.limit))
    }

    async fn get(
        &self,
        tenant: TenantId,
        id: ProbeProfileId,
    ) -> Result<Option<NamedProbeProfile>, RepoError> {
        sqlx::query_as!(
            ProbeProfileRow,
            "select id, tenant_id, name, description, kind, builtin, check_severities, version
               from probe_profiles
              where id = $2 and (tenant_id is null or tenant_id = $1) and deleted_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(NamedProbeProfile::try_from)
        .transpose()
    }

    async fn insert(
        &self,
        profile: &NamedProbeProfile,
        at: jiff::Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        if builtin_name(&mut tx, profile.name()).await? {
            return Ok(WriteOutcome::NameTaken);
        }
        // Never a built-in: a row without a tenant fails the table's own check.
        let inserted = sqlx::query!(
            "insert into probe_profiles
                (id, tenant_id, name, description, kind, builtin, check_severities, version,
                 created_at)
             values ($1, $2, $3, $4, $5, false, $6, $7, $8)",
            profile.id().as_uuid(),
            profile.tenant_id().map(|tenant| tenant.as_uuid()),
            profile.name().as_str(),
            profile.description().as_str(),
            profile.kind().as_str(),
            severities_to_json(profile.check_severities()),
            profile.version(),
            at.to_sqlx() as _,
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
        profile: &NamedProbeProfile,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        // A built-in has no tenant, and so no row any tenant's write can reach.
        let Some(tenant) = profile.tenant_id() else {
            return Ok(WriteOutcome::NotFound);
        };
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // NO KEY UPDATE: endpoint writes that name the profile hold it FOR KEY SHARE, and a
        // change of judgement need not wait for them, nor they for it. Only a delete must.
        let current = sqlx::query!(
            "select version, check_severities from probe_profiles
              where tenant_id = $1 and id = $2 and deleted_at is null
              for no key update",
            tenant.as_uuid(),
            profile.id().as_uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if let Some(outcome) =
            version_check(current.as_ref().map(|row| row.version), expected_version)
        {
            return Ok(outcome);
        }
        let severities = current
            .map(|row| severities_written(&row.check_severities, profile.check_severities()))
            .transpose()?
            .flatten();
        if builtin_name(&mut tx, profile.name()).await? {
            return Ok(WriteOutcome::NameTaken);
        }
        // Scoped by tenant again, after the lock that already was. The kind is not written:
        // it is fixed (the table refuses a change), so nothing an agent fetches changes, and
        // no assignment or stored measurement is touched. The severities are written only when
        // they change, and then keep what this build cannot read (`severities_written`).
        let updated = sqlx::query!(
            "update probe_profiles
                set name = $3, description = $4,
                    check_severities = coalesce($5, check_severities), version = $6
              where tenant_id = $1 and id = $2 and deleted_at is null",
            tenant.as_uuid(),
            profile.id().as_uuid(),
            profile.name().as_str(),
            profile.description().as_str(),
            severities,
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
        id: ProbeProfileId,
        expected_version: i64,
        at: jiff::Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // Locked first, FOR UPDATE: an endpoint write naming this profile holds it FOR KEY
        // SHARE, so the count below runs only after such a write has committed and sees its
        // endpoint, and none can join until this commits.
        let current = sqlx::query_scalar!(
            "select version from probe_profiles
              where tenant_id = $1 and id = $2 and deleted_at is null
              for update",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if let Some(outcome) = version_check(current, expected_version) {
            return Ok(outcome);
        }
        let users = sqlx::query_scalar!(
            "select count(*) as \"count!\" from endpoints
              where tenant_id = $1 and probe_profile_id = $2 and deleted_at is null",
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
            "update probe_profiles set deleted_at = $3, version = version + 1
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
}
