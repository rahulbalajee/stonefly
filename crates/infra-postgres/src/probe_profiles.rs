use async_trait::async_trait;
use sqlx::PgPool;
use stonefly_application::ports::{ProbeProfileRepository, RepoError};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{NamedProbeProfile, ProbeProfileId};
use stonefly_domain::probe::ProfileKind;
use uuid::Uuid;

use crate::error::{corrupt, map_sqlx};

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
}

impl TryFrom<ProbeProfileRow> for NamedProbeProfile {
    type Error = RepoError;

    fn try_from(row: ProbeProfileRow) -> Result<Self, Self::Error> {
        Ok(NamedProbeProfile::restore(
            ProbeProfileId::from_uuid(row.id),
            row.tenant_id.map(TenantId::from_uuid),
            row.name,
            row.description,
            ProfileKind::parse(&row.kind).map_err(corrupt)?,
            row.builtin,
        ))
    }
}

#[async_trait]
impl ProbeProfileRepository for PgProbeProfileRepository {
    /// The built-ins first, lightest first (their fixed ids sort that way), then the tenant's.
    async fn list(&self, tenant: TenantId) -> Result<Vec<NamedProbeProfile>, RepoError> {
        sqlx::query_as!(
            ProbeProfileRow,
            "select id, tenant_id, name, description, kind, builtin
               from probe_profiles
              where tenant_id is null or tenant_id = $1
              order by builtin desc, id",
            tenant.as_uuid(),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?
        .into_iter()
        .map(NamedProbeProfile::try_from)
        .collect()
    }

    async fn get(
        &self,
        tenant: TenantId,
        id: ProbeProfileId,
    ) -> Result<Option<NamedProbeProfile>, RepoError> {
        sqlx::query_as!(
            ProbeProfileRow,
            "select id, tenant_id, name, description, kind, builtin
               from probe_profiles
              where id = $2 and (tenant_id is null or tenant_id = $1)",
            tenant.as_uuid(),
            id.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(NamedProbeProfile::try_from)
        .transpose()
    }
}
