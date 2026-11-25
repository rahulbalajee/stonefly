//! Agent tokens, agents and what they are assigned.

use std::collections::BTreeSet;

use async_trait::async_trait;
use jiff::SignedDuration;
use jiff_sqlx::{Timestamp, ToSqlx};
use sqlx::PgPool;
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    AgentCap, AgentRecord, AgentRegistration, AgentRepository, AgentSeen, AgentToken,
    AgentTokenRepository, AssignedEndpoint, AssignedProfile, Page, PageRequest, RegisterOutcome,
    RepoError, Standing, TokenHash, WriteOutcome,
};
use stonefly_domain::agents::{AgentId, AgentName, AgentTokenId, Capabilities, Region};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{
    AllowedHosts, AuthProfileId, CredentialKind, Endpoint, SourceKind, StreamFormat,
};
use uuid::Uuid;

use crate::audit;
use crate::endpoints::EndpointRow;
use crate::error::map_sqlx;
use crate::rows::{fetch_limit, page, violates};
use crate::state::profile_from;

const LIVE_TOKEN_NAME: &str = "agent_tokens_live_name";

#[derive(Debug, Clone)]
pub struct PgAgentTokenRepository {
    pool: PgPool,
}

impl PgAgentTokenRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

struct TokenRow {
    id: Uuid,
    tenant_id: Uuid,
    name: String,
    region: String,
    created_at: Timestamp,
    revoked_at: Option<Timestamp>,
}

impl From<TokenRow> for AgentToken {
    fn from(row: TokenRow) -> Self {
        Self {
            id: AgentTokenId::from_uuid(row.id),
            tenant_id: TenantId::from_uuid(row.tenant_id),
            name: AgentName::restore(row.name),
            region: Region::restore(row.region),
            created_at: row.created_at.to_jiff(),
            revoked_at: row.revoked_at.map(|t| t.to_jiff()),
        }
    }
}

#[async_trait]
impl AgentTokenRepository for PgAgentTokenRepository {
    async fn insert(
        &self,
        token: &AgentToken,
        hash: &TokenHash,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let inserted = sqlx::query!(
            "insert into agent_tokens (id, tenant_id, name, region, token_hash, created_at)
             values ($1, $2, $3, $4, $5, $6)",
            token.id.as_uuid(),
            token.tenant_id.as_uuid(),
            token.name.as_str(),
            token.region.as_str(),
            &hash.0[..],
            token.created_at.to_sqlx() as _,
        )
        .execute(&mut *tx)
        .await;
        match inserted {
            Ok(_) => {}
            Err(err) if violates(&err, LIVE_TOKEN_NAME) => return Ok(WriteOutcome::NameTaken),
            Err(err) => return Err(map_sqlx(err)),
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(WriteOutcome::Written)
    }

    async fn list(&self, tenant: TenantId) -> Result<Vec<AgentToken>, RepoError> {
        let rows = sqlx::query_as!(
            TokenRow,
            "select id, tenant_id, name, region,
                    created_at as \"created_at: Timestamp\",
                    revoked_at as \"revoked_at: Timestamp\"
               from agent_tokens
              where tenant_id = $1
              order by created_at, id",
            tenant.as_uuid(),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(rows.into_iter().map(AgentToken::from).collect())
    }

    async fn revoke(
        &self,
        tenant: TenantId,
        id: AgentTokenId,
        at: jiff::Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let revoked = sqlx::query!(
            "update agent_tokens set revoked_at = $3
              where tenant_id = $1 and id = $2 and revoked_at is null",
            tenant.as_uuid(),
            id.as_uuid(),
            at.to_sqlx() as _,
        )
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if revoked.rows_affected() != 1 {
            return Ok(WriteOutcome::NotFound);
        }
        audit::append(&mut tx, audit).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(WriteOutcome::Written)
    }

    async fn find_live(&self, hash: &TokenHash) -> Result<Option<AgentToken>, RepoError> {
        let row = sqlx::query_as!(
            TokenRow,
            "select id, tenant_id, name, region,
                    created_at as \"created_at: Timestamp\",
                    revoked_at as \"revoked_at: Timestamp\"
               from agent_tokens
              where token_hash = $1 and revoked_at is null",
            &hash.0[..],
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(row.map(AgentToken::from))
    }
}

#[derive(Debug, Clone)]
pub struct PgAgentRepository {
    pool: PgPool,
}

impl PgAgentRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// The kinds by their stored names. Names this build does not know are kept in the row but
/// left out here, so an agent newer than the server is still served what the server knows.
pub(crate) fn capabilities_from(
    source_kinds: &[String],
    credential_kinds: &[String],
    formats: &[String],
) -> Capabilities {
    Capabilities {
        source_kinds: source_kinds
            .iter()
            .filter_map(|name| SourceKind::parse(name).ok())
            .collect(),
        credential_kinds: credential_kinds
            .iter()
            .filter_map(|name| CredentialKind::parse(name).ok())
            .collect(),
        formats: formats
            .iter()
            .filter_map(|name| StreamFormat::parse(name).ok())
            .collect(),
    }
}

fn names<T: Copy>(kinds: &BTreeSet<T>, name: fn(T) -> &'static str) -> Vec<String> {
    kinds.iter().map(|kind| name(*kind).to_owned()).collect()
}

#[async_trait]
impl AgentRepository for PgAgentRepository {
    async fn register(
        &self,
        registration: &AgentRegistration,
        cap: AgentCap,
    ) -> Result<RegisterOutcome, RepoError> {
        let capabilities = &registration.capabilities;
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        // The token row's lock serialises the token's registrations, so two at once cannot
        // both take the last place under the cap. NO KEY UPDATE: it does not wait for the
        // key-share locks heartbeats and inserts of other tokens take.
        let live_token = sqlx::query_scalar!(
            "select id from agent_tokens
              where tenant_id = $1 and id = $2 and revoked_at is null
                for no key update",
            registration.tenant_id.as_uuid(),
            registration.token_id.as_uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if live_token.is_none() {
            return Ok(RegisterOutcome::Revoked);
        }
        // An agent that deregistered frees its place at once: a replica restarted cleanly is
        // never refused for the one it replaces.
        let live = sqlx::query_scalar!(
            "select count(*) as \"live!\" from agents
              where token_id = $1 and last_seen_at >= $2 and deregistered_at is null",
            registration.token_id.as_uuid(),
            cap.live_since.to_sqlx() as _,
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if live >= i64::from(cap.max) {
            return Ok(RegisterOutcome::AtCapacity);
        }
        sqlx::query!(
            "insert into agents
                (id, tenant_id, token_id, region, name, agent_version, protocol_version,
                 source_kinds, credential_kinds, formats, registered_at, last_seen_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11)",
            registration.id.as_uuid(),
            registration.tenant_id.as_uuid(),
            registration.token_id.as_uuid(),
            registration.region.as_str(),
            registration.name.as_str(),
            registration.agent_version,
            i32::try_from(registration.protocol_version).unwrap_or(i32::MAX),
            &names(&capabilities.source_kinds, SourceKind::as_str),
            &names(&capabilities.credential_kinds, CredentialKind::as_str),
            &names(&capabilities.formats, StreamFormat::as_str),
            registration.at.to_sqlx() as _,
        )
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(RegisterOutcome::Registered)
    }

    async fn touch(
        &self,
        token: AgentTokenId,
        agent: AgentId,
        at: jiff::Timestamp,
        clock_offset: Option<SignedDuration>,
    ) -> Result<bool, RepoError> {
        let offset = clock_offset.map(|offset| i64::try_from(offset.as_millis()).unwrap_or(0));
        // Revocation is checked here too, not only when the request was authenticated: a
        // token revoked while its agent is live stops it at its next request. A deregistered
        // agent is gone: a late request of it never makes it live again.
        let touched = sqlx::query!(
            "update agents g
                set last_seen_at = greatest(g.last_seen_at, $3),
                    clock_offset_ms = coalesce($4, g.clock_offset_ms)
               from agent_tokens t
              where g.token_id = $1 and g.id = $2 and g.deregistered_at is null
                and t.tenant_id = g.tenant_id and t.id = g.token_id and t.revoked_at is null",
            token.as_uuid(),
            agent.as_uuid(),
            at.to_sqlx() as _,
            offset,
        )
        .execute(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(touched.rows_affected() == 1)
    }

    async fn standing(&self, token: AgentTokenId, agent: AgentId) -> Result<Standing, RepoError> {
        let row = sqlx::query!(
            "select t.revoked_at is not null as \"revoked!\",
                    g.deregistered_at is not null as \"gone!\"
               from agents g
               join agent_tokens t on t.tenant_id = g.tenant_id and t.id = g.token_id
              where g.token_id = $1 and g.id = $2",
            token.as_uuid(),
            agent.as_uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(match row {
            Some(row) if row.revoked => Standing::Revoked,
            // Deregistered: it must register again to act, as an agent nobody knows.
            Some(row) if row.gone => Standing::Unknown,
            Some(_) => Standing::Current,
            None => Standing::Unknown,
        })
    }

    async fn deregister(
        &self,
        token: AgentTokenId,
        agent: AgentId,
        at: jiff::Timestamp,
    ) -> Result<Standing, RepoError> {
        // Bound to the token like a heartbeat, so another token's agent (another tenant's
        // included) is never marked. The first mark is kept: a repeated call writes the same
        // value, and answers as the first did.
        let marked = sqlx::query!(
            "update agents g
                set deregistered_at = coalesce(g.deregistered_at, $3)
               from agent_tokens t
              where g.token_id = $1 and g.id = $2
                and t.tenant_id = g.tenant_id and t.id = g.token_id and t.revoked_at is null",
            token.as_uuid(),
            agent.as_uuid(),
            at.to_sqlx() as _,
        )
        .execute(&self.pool)
        .await
        .map_err(map_sqlx)?;
        if marked.rows_affected() == 1 {
            return Ok(Standing::Current);
        }
        // Nothing written: a token revoked meanwhile, or no such agent of this token.
        Ok(match self.standing(token, agent).await? {
            Standing::Revoked => Standing::Revoked,
            Standing::Current | Standing::Unknown => Standing::Unknown,
        })
    }

    async fn assignments(
        &self,
        tenant: TenantId,
        agent: AgentId,
    ) -> Result<Vec<AssignedEndpoint>, RepoError> {
        let rows = sqlx::query!(
            "select e.id, e.tenant_id, e.channel_id, e.name, e.labels, e.format, e.source_kind,
                    e.source_config, e.auth_profile_id, e.probe_profile_id, e.enabled,
                    e.created_at as \"created_at: Timestamp\",
                    e.updated_at as \"updated_at: Timestamp\", e.version,
                    a.generation, p.kind as probe_kind,
                    ap.allowed_hosts as \"allowed_hosts?\", ap.version as \"profile_version?\"
               from assignments a
               join endpoints e on e.id = a.endpoint_id and e.tenant_id = a.tenant_id
               join probe_profiles p on p.id = e.probe_profile_id
               left join auth_profiles ap
                      on ap.id = e.auth_profile_id and ap.tenant_id = e.tenant_id
                     and ap.deleted_at is null
              where a.tenant_id = $1 and a.agent_id = $2
                and e.deleted_at is null and e.enabled
              order by e.id",
            tenant.as_uuid(),
            agent.as_uuid(),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        rows.into_iter()
            .map(|row| {
                // A profile deleted under the endpoint is not found here. The endpoint still names
                // it, so the agent service withholds the endpoint rather than send it without its
                // credential (`RequestedProfile::Gone`); a deletion refuses a profile that live
                // endpoints use, so only a broken row gets here.
                let auth_profile = row
                    .auth_profile_id
                    .zip(row.allowed_hosts.zip(row.profile_version))
                    .map(|(id, (hosts, version))| AssignedProfile {
                        id: AuthProfileId::from_uuid(id),
                        allowed_hosts: AllowedHosts::restore(hosts),
                        version,
                    });
                let endpoint = Endpoint::try_from(EndpointRow {
                    id: row.id,
                    tenant_id: row.tenant_id,
                    channel_id: row.channel_id,
                    name: row.name,
                    labels: row.labels,
                    format: row.format,
                    source_kind: row.source_kind,
                    source_config: row.source_config,
                    auth_profile_id: row.auth_profile_id,
                    probe_profile_id: row.probe_profile_id,
                    enabled: row.enabled,
                    created_at: row.created_at,
                    updated_at: row.updated_at,
                    version: row.version,
                })?;
                Ok(AssignedEndpoint {
                    endpoint,
                    generation: row.generation,
                    auth_profile,
                    probe_profile: profile_from(&row.probe_kind)?,
                })
            })
            .collect()
    }

    async fn list(
        &self,
        tenant: TenantId,
        seen: AgentSeen,
        request: PageRequest,
    ) -> Result<Page<AgentRecord>, RepoError> {
        let (since, before) = match seen {
            AgentSeen::Any => (None, None),
            AgentSeen::Live(at) => (Some(at.to_sqlx()), None),
            AgentSeen::Gone(at) => (None, Some(at.to_sqlx())),
        };
        // Keyset paging on the (tenant_id, id) key; the count of each agent's assignments
        // uses the partial index on assignments (agent_id). Liveness is a filter on that
        // scan, never an index of its own: a heartbeat moves last_seen_at, and an index on it
        // would make every heartbeat a non-HOT update (0003). The scan reads at most the
        // tenant's agents of the last day, since the engine forgets older dead ones.
        let rows = sqlx::query!(
            "select g.id, g.tenant_id, g.token_id, g.region, g.name, g.agent_version,
                    g.protocol_version, g.source_kinds, g.credential_kinds, g.formats,
                    g.registered_at as \"registered_at: Timestamp\",
                    g.last_seen_at as \"last_seen_at: Timestamp\", g.clock_offset_ms,
                    g.deregistered_at as \"deregistered_at: Timestamp\",
                    (select count(*) from assignments a where a.agent_id = g.id)
                        as \"assigned!\"
               from agents g
              where g.tenant_id = $1
                and ($2::uuid is null or g.id > $2)
                and ($3::timestamptz is null
                     or (g.last_seen_at >= $3 and g.deregistered_at is null))
                and ($4::timestamptz is null
                     or g.last_seen_at < $4 or g.deregistered_at is not null)
              order by g.id
              limit $5",
            tenant.as_uuid(),
            request.after,
            since as _,
            before as _,
            fetch_limit(request.limit),
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        let rows = rows
            .into_iter()
            .map(|row| {
                (
                    row.id,
                    AgentRecord {
                        id: AgentId::from_uuid(row.id),
                        tenant_id: TenantId::from_uuid(row.tenant_id),
                        token_id: AgentTokenId::from_uuid(row.token_id),
                        region: Region::restore(row.region),
                        name: AgentName::restore(row.name),
                        agent_version: row.agent_version,
                        protocol_version: u32::try_from(row.protocol_version).unwrap_or(0),
                        capabilities: capabilities_from(
                            &row.source_kinds,
                            &row.credential_kinds,
                            &row.formats,
                        ),
                        registered_at: row.registered_at.to_jiff(),
                        last_seen_at: row.last_seen_at.to_jiff(),
                        clock_offset: row.clock_offset_ms.map(SignedDuration::from_millis),
                        deregistered_at: row.deregistered_at.map(|t| t.to_jiff()),
                        assigned: row.assigned,
                    },
                )
            })
            .collect();
        Ok(page(rows, request.limit))
    }
}
