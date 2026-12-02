//! Agents, assignments, probe tests and ingestion in memory, behaving like the PostgreSQL
//! adapters where the transport and the services can tell: tokens by hash, agent ids bound to
//! their token, fencing by generation, batches stored once, and the state machine run on the
//! stored state under one lock.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use async_trait::async_trait;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    AgentCap, AgentRecord, AgentRegistration, AgentRepository, AgentSeen, AgentToken,
    AgentTokenRepository, AssignedEndpoint, AssignedProfile, ClaimedProbeTest, CompleteOutcome,
    EndpointCredential, IdGenerator, IngestOutcome, IngestStore, IngestUnit, MemoryReset,
    MemoryResetCause, Page, PageRequest, ProbeTest, ProbeTestRepository, ProbeTestStatus,
    RegisterOutcome, RepoError, ReportJudge, Standing, TokenHash, WriteOutcome,
};
use stonefly_domain::agents::{AgentId, AgentTokenId, Requirements};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{AllowedHosts, Endpoint, EndpointId};
use stonefly_domain::probe::{CheckSeverities, EndpointState, ProfileKind, StatusChange};
use uuid::Uuid;

use super::{lock, unavailable};

/// One assignment, as the engine would have written it.
#[derive(Debug, Clone)]
struct Assigned {
    agent: Option<AgentId>,
    generation: i64,
    endpoint: Endpoint,
    auth_profile: Option<AssignedProfile>,
    probe_profile: ProfileKind,
}

/// What ingestion stored for one endpoint.
#[derive(Debug, Clone, Default)]
pub struct StoredEndpoint {
    pub state: EndpointState,
    pub batches: Vec<Uuid>,
    pub polls: usize,
    pub samples: usize,
    pub changes: Vec<StatusChange>,
    /// Every record stored, as the PostgreSQL adapter writes them: each round's ladder and
    /// rendition reads, then each sample's request and failure.
    pub records: Vec<Value>,
    /// Set by [`InMemoryAgentStore::make_memory_unreadable`]: the next report finds the
    /// memory unreadable for this reason, as the PostgreSQL adapter would a row of another
    /// format.
    unreadable: Option<(i64, MemoryResetCause)>,
    /// Set by [`InMemoryAgentStore::make_memory_newer`]: a newer build judges the endpoint,
    /// so reports are refused with this stored format until it is cleared.
    newer: Option<i64>,
}

#[derive(Debug, Default)]
struct State {
    tokens: HashMap<AgentTokenId, (AgentToken, TokenHash)>,
    agents: HashMap<AgentId, AgentRecord>,
    assignments: BTreeMap<EndpointId, Assigned>,
    tests: BTreeMap<Uuid, ProbeTest>,
    stored: HashMap<EndpointId, StoredEndpoint>,
    audit: Vec<AuditEntry>,
}

impl State {
    /// Whether the token was revoked; an unknown token counts as revoked.
    fn revoked(&self, token: AgentTokenId) -> bool {
        self.tokens
            .get(&token)
            .is_none_or(|(token, _)| token.revoked_at.is_some())
    }
}

#[derive(Debug)]
pub struct InMemoryAgentStore {
    state: Mutex<State>,
    available: Mutex<bool>,
}

impl Default for InMemoryAgentStore {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::default()),
            available: Mutex::new(true),
        }
    }
}

impl InMemoryAgentStore {
    pub fn set_available(&self, available: bool) {
        *lock(&self.available) = available;
    }

    fn check(&self) -> Result<(), RepoError> {
        if *lock(&self.available) {
            Ok(())
        } else {
            Err(unavailable())
        }
    }

    /// Assigns an endpoint to an agent at a generation, as the engine would.
    pub fn assign(
        &self,
        endpoint: Endpoint,
        agent: Option<AgentId>,
        generation: i64,
        auth_profile: Option<AssignedProfile>,
    ) {
        lock(&self.state).assignments.insert(
            endpoint.id(),
            Assigned {
                agent,
                generation,
                endpoint,
                auth_profile,
                probe_profile: ProfileKind::Standard,
            },
        );
    }

    pub fn stored(&self, endpoint: EndpointId) -> Option<StoredEndpoint> {
        lock(&self.state).stored.get(&endpoint).cloned()
    }

    /// Makes the endpoint's stored memory unreadable for the next report, as if it had been
    /// stored in `format` by another build (or damaged, for [`MemoryResetCause::Undecodable`]).
    pub fn make_memory_unreadable(
        &self,
        endpoint: EndpointId,
        format: i64,
        cause: MemoryResetCause,
    ) {
        lock(&self.state)
            .stored
            .entry(endpoint)
            .or_default()
            .unreadable = Some((format, cause));
    }

    /// Makes the endpoint's memory one a newer build wrote just now (`Some(format)`), or
    /// gives it back to this build (`None`).
    pub fn make_memory_newer(&self, endpoint: EndpointId, format: Option<i64>) {
        lock(&self.state).stored.entry(endpoint).or_default().newer = format;
    }

    pub fn agents(&self) -> Vec<AgentRecord> {
        lock(&self.state).agents.values().cloned().collect()
    }

    pub fn audit_entries(&self) -> Vec<AuditEntry> {
        lock(&self.state).audit.clone()
    }

    /// The token rows, with their hashes, for tests that check what is stored.
    pub fn token_rows(&self) -> Vec<(AgentToken, TokenHash)> {
        lock(&self.state).tokens.values().cloned().collect()
    }
}

#[async_trait]
impl AgentTokenRepository for InMemoryAgentStore {
    async fn insert(
        &self,
        token: &AgentToken,
        hash: &TokenHash,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let taken = state.tokens.values().any(|(other, _)| {
            other.tenant_id == token.tenant_id
                && other.revoked_at.is_none()
                && other.name.as_str().to_lowercase() == token.name.as_str().to_lowercase()
        });
        if taken {
            return Ok(WriteOutcome::NameTaken);
        }
        state.tokens.insert(token.id, (token.clone(), hash.clone()));
        state.audit.push(audit.clone());
        Ok(WriteOutcome::Written)
    }

    async fn list(&self, tenant: TenantId) -> Result<Vec<AgentToken>, RepoError> {
        self.check()?;
        let mut tokens: Vec<_> = lock(&self.state)
            .tokens
            .values()
            .filter(|(token, _)| token.tenant_id == tenant)
            .map(|(token, _)| token.clone())
            .collect();
        tokens.sort_by_key(|token| (token.created_at, token.id.as_uuid()));
        Ok(tokens)
    }

    async fn revoke(
        &self,
        tenant: TenantId,
        id: AgentTokenId,
        at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        match state.tokens.get_mut(&id) {
            Some((token, _)) if token.tenant_id == tenant && token.revoked_at.is_none() => {
                token.revoked_at = Some(at);
                state.audit.push(audit.clone());
                Ok(WriteOutcome::Written)
            }
            Some(_) | None => Ok(WriteOutcome::NotFound),
        }
    }

    async fn find_live(&self, hash: &TokenHash) -> Result<Option<AgentToken>, RepoError> {
        self.check()?;
        Ok(lock(&self.state)
            .tokens
            .values()
            .find(|(token, stored)| stored == hash && token.revoked_at.is_none())
            .map(|(token, _)| token.clone()))
    }
}

#[async_trait]
impl AgentRepository for InMemoryAgentStore {
    async fn register(
        &self,
        registration: &AgentRegistration,
        cap: AgentCap,
    ) -> Result<RegisterOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        if state.revoked(registration.token_id) {
            return Ok(RegisterOutcome::Revoked);
        }
        let live = state
            .agents
            .values()
            .filter(|agent| {
                agent.token_id == registration.token_id
                    && agent.last_seen_at >= cap.live_since
                    && agent.deregistered_at.is_none()
            })
            .count();
        if live >= usize::try_from(cap.max).unwrap_or(usize::MAX) {
            return Ok(RegisterOutcome::AtCapacity);
        }
        state.agents.insert(
            registration.id,
            AgentRecord {
                id: registration.id,
                tenant_id: registration.tenant_id,
                token_id: registration.token_id,
                region: registration.region.clone(),
                name: registration.name.clone(),
                agent_version: registration.agent_version.clone(),
                protocol_version: registration.protocol_version,
                capabilities: registration.capabilities.clone(),
                registered_at: registration.at,
                last_seen_at: registration.at,
                clock_offset: None,
                deregistered_at: None,
                assigned: 0,
            },
        );
        Ok(RegisterOutcome::Registered)
    }

    async fn touch(
        &self,
        token: AgentTokenId,
        agent: AgentId,
        at: Timestamp,
        clock_offset: Option<SignedDuration>,
    ) -> Result<bool, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let revoked = state.revoked(token);
        match state.agents.get_mut(&agent) {
            Some(record)
                if record.token_id == token && !revoked && record.deregistered_at.is_none() =>
            {
                record.last_seen_at = record.last_seen_at.max(at);
                if clock_offset.is_some() {
                    record.clock_offset = clock_offset;
                }
                Ok(true)
            }
            Some(_) | None => Ok(false),
        }
    }

    async fn standing(&self, token: AgentTokenId, agent: AgentId) -> Result<Standing, RepoError> {
        self.check()?;
        let state = lock(&self.state);
        Ok(match state.agents.get(&agent) {
            Some(record) if record.token_id == token => {
                if state.revoked(token) {
                    Standing::Revoked
                } else if record.deregistered_at.is_some() {
                    Standing::Unknown
                } else {
                    Standing::Current
                }
            }
            Some(_) | None => Standing::Unknown,
        })
    }

    async fn deregister(
        &self,
        token: AgentTokenId,
        agent: AgentId,
        at: Timestamp,
    ) -> Result<Standing, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let revoked = state.revoked(token);
        Ok(match state.agents.get_mut(&agent) {
            Some(record) if record.token_id == token => {
                if revoked {
                    Standing::Revoked
                } else {
                    // The first mark stays: a repeated call changes nothing.
                    record.deregistered_at.get_or_insert(at);
                    Standing::Current
                }
            }
            Some(_) | None => Standing::Unknown,
        })
    }

    async fn assignments(
        &self,
        tenant: TenantId,
        agent: AgentId,
    ) -> Result<Vec<AssignedEndpoint>, RepoError> {
        self.check()?;
        Ok(lock(&self.state)
            .assignments
            .values()
            .filter(|a| a.agent == Some(agent) && a.endpoint.tenant_id() == tenant)
            .map(|a| AssignedEndpoint {
                endpoint: a.endpoint.clone(),
                generation: a.generation,
                auth_profile: a.auth_profile.clone(),
                probe_profile: a.probe_profile,
            })
            .collect())
    }

    async fn list(
        &self,
        tenant: TenantId,
        seen: AgentSeen,
        page: PageRequest,
    ) -> Result<Page<AgentRecord>, RepoError> {
        self.check()?;
        let state = lock(&self.state);
        let mut agents: Vec<_> = state
            .agents
            .values()
            .filter(|agent| agent.tenant_id == tenant)
            .filter(|agent| match seen {
                AgentSeen::Any => true,
                AgentSeen::Live(at) => agent.last_seen_at >= at && agent.deregistered_at.is_none(),
                AgentSeen::Gone(at) => agent.last_seen_at < at || agent.deregistered_at.is_some(),
            })
            .filter(|agent| page.after.is_none_or(|after| agent.id.as_uuid() > after))
            .map(|agent| AgentRecord {
                assigned: i64::try_from(
                    state
                        .assignments
                        .values()
                        .filter(|a| a.agent == Some(agent.id))
                        .count(),
                )
                .unwrap_or(i64::MAX),
                ..agent.clone()
            })
            .collect();
        agents.sort_by_key(|agent| agent.id.as_uuid());
        let limit = usize::try_from(page.limit).unwrap_or(usize::MAX);
        let more = agents.len() > limit;
        agents.truncate(limit);
        Ok(Page {
            next_after: if more {
                agents.last().map(|agent| agent.id.as_uuid())
            } else {
                None
            },
            items: agents,
        })
    }
}

#[async_trait]
impl ProbeTestRepository for InMemoryAgentStore {
    async fn insert(
        &self,
        test: &ProbeTest,
        audit: &AuditEntry,
        max_open: u32,
    ) -> Result<WriteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let open = state
            .tests
            .values()
            .filter(|other| {
                other.tenant_id == test.tenant_id
                    && matches!(
                        other.status,
                        ProbeTestStatus::Pending | ProbeTestStatus::Running
                    )
                    && other.expires_at > test.created_at
            })
            .count();
        if open >= usize::try_from(max_open).unwrap_or(usize::MAX) {
            return Ok(WriteOutcome::LimitReached { limit: max_open });
        }
        state.tests.insert(test.id, test.clone());
        state.audit.push(audit.clone());
        Ok(WriteOutcome::Written)
    }

    async fn get(&self, tenant: TenantId, id: Uuid) -> Result<Option<ProbeTest>, RepoError> {
        self.check()?;
        Ok(lock(&self.state)
            .tests
            .get(&id)
            .filter(|test| test.tenant_id == tenant)
            .cloned())
    }

    async fn claim(
        &self,
        tenant: TenantId,
        agent: AgentId,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<ClaimedProbeTest>, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        // Only an agent of the tenant claims its tests, as the PostgreSQL claim joins them.
        let Some(capabilities) = state
            .agents
            .get(&agent)
            .filter(|record| record.tenant_id == tenant)
            .map(|record| record.capabilities.clone())
        else {
            return Ok(Vec::new());
        };
        let mut claimed = Vec::new();
        for test in state.tests.values_mut() {
            if claimed.len() >= usize::try_from(limit).unwrap_or(usize::MAX) {
                break;
            }
            let runnable = capabilities
                .supports(&Requirements {
                    source: test.source.kind(),
                    format: test.format,
                    credential: None,
                })
                .is_ok();
            if test.tenant_id == tenant
                && test.status == ProbeTestStatus::Pending
                && test.expires_at > now
                && runnable
            {
                test.status = ProbeTestStatus::Running;
                test.agent_id = Some(agent);
                test.claimed_at = Some(now);
                // This store holds no auth profiles: a test's profile allows the test's own
                // host, as one the configuration API accepted would.
                let auth_profile = test.auth_profile_id.map(|id| AssignedProfile {
                    id,
                    allowed_hosts: AllowedHosts::restore(vec![test.source.host().to_owned()]),
                    version: 1,
                });
                claimed.push(ClaimedProbeTest::new(test.clone(), auth_profile));
            }
        }
        Ok(claimed)
    }

    async fn complete(
        &self,
        tenant: TenantId,
        id: Uuid,
        agent: AgentId,
        result: &Value,
        at: Timestamp,
    ) -> Result<CompleteOutcome, RepoError> {
        self.check()?;
        let mut state = lock(&self.state);
        let Some(test) = state
            .tests
            .get_mut(&id)
            .filter(|test| test.tenant_id == tenant && test.agent_id == Some(agent))
        else {
            return Ok(CompleteOutcome::NotFound);
        };
        if test.status != ProbeTestStatus::Running || test.expires_at <= at {
            return Ok(CompleteOutcome::Closed);
        }
        test.status = ProbeTestStatus::Completed;
        test.result = Some(result.clone());
        test.completed_at = Some(at);
        Ok(CompleteOutcome::Completed)
    }

    async fn expire(&self, now: Timestamp) -> Result<u64, RepoError> {
        self.check()?;
        let mut expired = 0;
        for test in lock(&self.state).tests.values_mut() {
            if matches!(
                test.status,
                ProbeTestStatus::Pending | ProbeTestStatus::Running
            ) && test.expires_at <= now
            {
                test.status = ProbeTestStatus::Expired;
                expired += 1;
            }
        }
        Ok(expired)
    }
}

#[async_trait]
impl IngestStore for InMemoryAgentStore {
    /// This store holds no auth profiles: an assigned endpoint's profile stands for them, its
    /// version for the sealed secret's generation (a replaced credential moves both).
    async fn credential_keys(
        &self,
        tenant: TenantId,
        endpoints: &[EndpointId],
    ) -> Result<Vec<EndpointCredential>, RepoError> {
        self.check()?;
        let state = lock(&self.state);
        Ok(endpoints
            .iter()
            .filter_map(|endpoint| state.assignments.get(endpoint))
            .filter(|assigned| assigned.endpoint.tenant_id() == tenant)
            .filter_map(|assigned| {
                assigned
                    .auth_profile
                    .as_ref()
                    .map(|profile| EndpointCredential {
                        endpoint: assigned.endpoint.id(),
                        profile: profile.id,
                        generation: profile.version,
                    })
            })
            .collect())
    }

    async fn ingest(
        &self,
        unit: IngestUnit<'_>,
        judge: &dyn ReportJudge,
        _ids: &dyn IdGenerator,
    ) -> Result<IngestOutcome, RepoError> {
        self.check()?;
        let report = unit.report;
        // One lock for the whole step: what the row lock gives the PostgreSQL adapter.
        let mut state = lock(&self.state);
        // Another tenant's endpoint is one nobody has: its generation is not told, as the
        // PostgreSQL fence reads assignments of the caller's tenant only.
        let Some(assigned) = state
            .assignments
            .get(&report.endpoint_id)
            .filter(|assigned| assigned.endpoint.tenant_id() == unit.tenant)
            .cloned()
        else {
            return Ok(IngestOutcome::Fenced {
                current_generation: None,
            });
        };
        if assigned.agent != Some(unit.agent) || assigned.generation != report.generation {
            return Ok(IngestOutcome::Fenced {
                current_generation: assigned.agent.map(|_| assigned.generation),
            });
        }
        let stored = state.stored.entry(report.endpoint_id).or_default();
        if let Some(stored_format) = stored.newer {
            return Ok(IngestOutcome::NewerFormat { stored_format });
        }
        if stored.batches.contains(&unit.batch_id) {
            return Ok(IngestOutcome::Duplicate);
        }
        let mut changes = Vec::new();
        let memory_reset = stored.unreadable.take().map(|(stored_format, cause)| {
            let (fresh, change) = EndpointState::resume(
                stored.state.status(),
                stored.state.status_since(),
                stored.state.last_observation_at(),
                unit.received_at,
            );
            stored.state = fresh;
            changes.extend(change);
            MemoryReset {
                endpoint: report.endpoint_id,
                stored_format,
                cause,
            }
        });
        // The fake assigns built-in profiles only, so every kind is judged at its default.
        let judgement = judge.judge(
            &mut stored.state,
            assigned.probe_profile,
            CheckSeverities::defaults(),
        );
        changes.extend(judgement.changes);
        stored.batches.push(unit.batch_id);
        stored.polls += judgement.polls.len();
        stored.samples += judgement.samples.len();
        for poll in judgement.polls {
            stored.records.extend(poll.ladder);
            stored.records.extend(poll.renditions);
        }
        for sample in judgement.samples {
            stored.records.extend(sample.request);
            stored.records.extend(sample.failure);
        }
        stored.changes.extend(changes.iter().cloned());
        Ok(IngestOutcome::Stored {
            changes,
            memory_reset,
        })
    }
}
