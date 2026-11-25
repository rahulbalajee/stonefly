//! Probe tests: queued by the public API, claimed and completed by agents, expired by the
//! engine.

use async_trait::async_trait;
use jiff_sqlx::{Timestamp, ToSqlx};
use serde_json::Value;
use sqlx::PgPool;
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    AssignedProfile, ClaimedProbeTest, CompleteOutcome, ProbeTest, ProbeTestRepository,
    ProbeTestStatus, Reference, RepoError, WriteOutcome,
};
use stonefly_domain::ValidationError;
use stonefly_domain::agents::AgentId;
use stonefly_domain::identity::{TenantId, UserId};
use stonefly_domain::monitoring::{AllowedHosts, AuthProfileId, StreamFormat};
use uuid::Uuid;

use crate::audit;
use crate::error::{corrupt, map_sqlx};
use crate::rows::{source_from_columns, source_to_columns};

#[derive(Debug, Clone)]
pub struct PgProbeTestRepository {
    pool: PgPool,
}

impl PgProbeTestRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

struct TestRow {
    id: Uuid,
    tenant_id: Uuid,
    requested_by: Option<Uuid>,
    format: String,
    source_kind: String,
    source_config: Value,
    auth_profile_id: Option<Uuid>,
    status: String,
    agent_id: Option<Uuid>,
    result: Option<Value>,
    created_at: Timestamp,
    claimed_at: Option<Timestamp>,
    completed_at: Option<Timestamp>,
    expires_at: Timestamp,
}

impl TryFrom<TestRow> for ProbeTest {
    type Error = RepoError;

    fn try_from(row: TestRow) -> Result<Self, Self::Error> {
        Ok(ProbeTest {
            id: row.id,
            tenant_id: TenantId::from_uuid(row.tenant_id),
            requested_by: row.requested_by.map(UserId::from_uuid),
            format: StreamFormat::parse(&row.format).map_err(corrupt)?,
            source: source_from_columns(&row.source_kind, &row.source_config)?,
            auth_profile_id: row.auth_profile_id.map(AuthProfileId::from_uuid),
            status: ProbeTestStatus::parse(&row.status).ok_or_else(|| {
                corrupt(ValidationError::new("status", "is not a probe test status"))
            })?,
            agent_id: row.agent_id.map(AgentId::from_uuid),
            result: row.result,
            created_at: row.created_at.to_jiff(),
            claimed_at: row.claimed_at.map(|t| t.to_jiff()),
            completed_at: row.completed_at.map(|t| t.to_jiff()),
            expires_at: row.expires_at.to_jiff(),
        })
    }
}

#[async_trait]
impl ProbeTestRepository for PgProbeTestRepository {
    async fn insert(
        &self,
        test: &ProbeTest,
        audit: &AuditEntry,
        max_open: u32,
    ) -> Result<WriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // The tenant's row, locked so that concurrent requests count one after the other and
        // cannot pass the limit together. `no key update` leaves the foreign key checks of
        // other writes, which take `key share`, unblocked.
        sqlx::query!(
            "select id from tenants where id = $1 for no key update",
            test.tenant_id.as_uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        // A test past its deadline no longer counts, whether or not the engine has marked it
        // expired yet. Served by `probe_tests_open`, which holds only open tests.
        let open = sqlx::query_scalar!(
            "select count(*) as \"open!\" from probe_tests
              where tenant_id = $1 and status in ('pending', 'running') and expires_at > $2",
            test.tenant_id.as_uuid(),
            test.created_at.to_sqlx() as _,
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if open >= i64::from(max_open) {
            return Ok(WriteOutcome::LimitReached { limit: max_open });
        }
        if let Some(profile) = test.auth_profile_id {
            // Shared lock, as endpoint writes take: a concurrent change of the profile's hosts
            // waits for this test to be queued, and this test is checked against the hosts the
            // lock read.
            let hosts = sqlx::query_scalar!(
                "select allowed_hosts from auth_profiles
                  where tenant_id = $1 and id = $2 and deleted_at is null
                  for share",
                test.tenant_id.as_uuid(),
                profile.as_uuid(),
            )
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx)?;
            let Some(hosts) = hosts else {
                return Ok(WriteOutcome::MissingReference(Reference::AuthProfile));
            };
            if !AllowedHosts::restore(hosts).permits(test.source.host()) {
                return Ok(WriteOutcome::HostNotAllowed {
                    endpoint: stonefly_domain::monitoring::EndpointId::from_uuid(test.id),
                });
            }
        }
        let (source_kind, source_config) = source_to_columns(&test.source);
        sqlx::query!(
            "insert into probe_tests
                (id, tenant_id, requested_by, format, source_kind, source_config,
                 auth_profile_id, status, created_at, expires_at)
             values ($1, $2, $3, $4, $5, $6, $7, 'pending', $8, $9)",
            test.id,
            test.tenant_id.as_uuid(),
            test.requested_by.map(|user| user.as_uuid()),
            test.format.as_str(),
            source_kind,
            source_config,
            test.auth_profile_id.map(|id| id.as_uuid()),
            test.created_at.to_sqlx() as _,
            test.expires_at.to_sqlx() as _,
        )
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(WriteOutcome::Written)
    }

    async fn get(&self, tenant: TenantId, id: Uuid) -> Result<Option<ProbeTest>, RepoError> {
        sqlx::query_as!(
            TestRow,
            "select id, tenant_id, requested_by, format, source_kind, source_config,
                    auth_profile_id, status, agent_id, result,
                    created_at as \"created_at: Timestamp\",
                    claimed_at as \"claimed_at: Timestamp\",
                    completed_at as \"completed_at: Timestamp\",
                    expires_at as \"expires_at: Timestamp\"
               from probe_tests
              where tenant_id = $1 and id = $2",
            tenant.as_uuid(),
            id,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?
        .map(ProbeTest::try_from)
        .transpose()
    }

    async fn claim(
        &self,
        tenant: TenantId,
        agent: AgentId,
        now: jiff::Timestamp,
        limit: u32,
    ) -> Result<Vec<ClaimedProbeTest>, RepoError> {
        // SKIP LOCKED: two agents polling at once each take different tests, never the same.
        let rows = sqlx::query!(
            "with next as (
                select t.id
                  from probe_tests t
                  join agents g on g.id = $2 and g.tenant_id = t.tenant_id
                  left join auth_profiles ap
                         on ap.id = t.auth_profile_id and ap.tenant_id = t.tenant_id
                 where t.tenant_id = $1 and t.status = 'pending' and t.expires_at > $3
                   and t.format = any(g.formats) and t.source_kind = any(g.source_kinds)
                   and (t.auth_profile_id is null or ap.credential_kind = any(g.credential_kinds))
                 order by t.created_at, t.id
                 limit $4
                   for update of t skip locked
             )
             update probe_tests t
                set status = 'running', agent_id = $2, claimed_at = $3
               from next
              where t.id = next.id
             returning t.id, t.tenant_id, t.requested_by, t.format, t.source_kind,
                       t.source_config, t.auth_profile_id, t.status, t.agent_id, t.result,
                       t.created_at as \"created_at: Timestamp\",
                       t.claimed_at as \"claimed_at: Timestamp\",
                       t.completed_at as \"completed_at: Timestamp\",
                       t.expires_at as \"expires_at: Timestamp\",
                       (select ap.allowed_hosts from auth_profiles ap
                         where ap.id = t.auth_profile_id and ap.deleted_at is null)
                           as \"allowed_hosts?\",
                       (select ap.version from auth_profiles ap
                         where ap.id = t.auth_profile_id and ap.deleted_at is null)
                           as \"profile_version?\"",
            tenant.as_uuid(),
            agent.as_uuid(),
            now.to_sqlx() as _,
            i64::from(limit),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        let mut claimed: Vec<ClaimedProbeTest> = rows
            .into_iter()
            .map(|row| {
                // A profile deleted after the test was queued is not found here, and the test,
                // which names it, is then claimed as one whose profile is gone (failed, never
                // run without it). The foreign key keeps the profile in the test's tenant.
                let found = row
                    .auth_profile_id
                    .zip(row.allowed_hosts.zip(row.profile_version))
                    .map(|(id, (hosts, version))| AssignedProfile {
                        id: AuthProfileId::from_uuid(id),
                        allowed_hosts: AllowedHosts::restore(hosts),
                        version,
                    });
                let test = ProbeTest::try_from(TestRow {
                    id: row.id,
                    tenant_id: row.tenant_id,
                    requested_by: row.requested_by,
                    format: row.format,
                    source_kind: row.source_kind,
                    source_config: row.source_config,
                    auth_profile_id: row.auth_profile_id,
                    status: row.status,
                    agent_id: row.agent_id,
                    result: row.result,
                    created_at: row.created_at,
                    claimed_at: row.claimed_at,
                    completed_at: row.completed_at,
                    expires_at: row.expires_at,
                })?;
                Ok(ClaimedProbeTest::new(test, found))
            })
            .collect::<Result<_, RepoError>>()?;
        claimed.sort_by_key(|claimed| (claimed.test.created_at, claimed.test.id));
        Ok(claimed)
    }

    async fn complete(
        &self,
        tenant: TenantId,
        id: Uuid,
        agent: AgentId,
        result: &Value,
        at: jiff::Timestamp,
    ) -> Result<CompleteOutcome, RepoError> {
        let done = sqlx::query!(
            "update probe_tests
                set status = 'completed', result = $4, completed_at = $5
              where tenant_id = $1 and id = $2 and agent_id = $3
                and status = 'running' and expires_at > $5",
            tenant.as_uuid(),
            id,
            agent.as_uuid(),
            result,
            at.to_sqlx() as _,
        )
        .execute(&self.pool)
        .await
        .map_err(map_sqlx)?;
        if done.rows_affected() == 1 {
            return Ok(CompleteOutcome::Completed);
        }
        let holder = sqlx::query_scalar!(
            "select agent_id from probe_tests where tenant_id = $1 and id = $2",
            tenant.as_uuid(),
            id,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(match holder {
            Some(Some(holder)) if holder == agent.as_uuid() => CompleteOutcome::Closed,
            Some(_) | None => CompleteOutcome::NotFound,
        })
    }

    async fn expire(&self, now: jiff::Timestamp) -> Result<u64, RepoError> {
        let expired = sqlx::query!(
            "update probe_tests set status = 'expired'
              where status in ('pending', 'running') and expires_at <= $1",
            now.to_sqlx() as _,
        )
        .execute(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(expired.rows_affected())
    }
}
