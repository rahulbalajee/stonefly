//! The agent's side of the control plane: registration, the assignments long poll (one check
//! per call; the transport repeats it until something changes), and probe-test results.

use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use stonefly_domain::agents::{AgentId, AgentName, Capabilities, Region};
use stonefly_domain::monitoring::{AllowedHosts, Credential, Endpoint, EndpointId};
use stonefly_domain::probe::ProbeProfile;
use uuid::Uuid;

use super::{AgentPrincipal, digest};
use crate::AppError;
use crate::monitoring::ProbeSecrets;
use crate::ports::{
    AgentRegistration, AgentRepository, AssignedEndpoint, AssignedProfile, Clock, CompleteOutcome,
    ProbeTest, ProbeTestRepository, RegisterOutcome,
};

/// Settings of the agent protocol that the server decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentSettings {
    /// An agent whose last poll is older than this is dead: its endpoints move.
    pub liveness_timeout: SignedDuration,
    /// Probe tests one agent claims per poll at most.
    pub probe_tests_per_poll: u32,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            liveness_timeout: SignedDuration::from_secs(15),
            probe_tests_per_poll: 4,
        }
    }
}

/// What an agent says about itself when it registers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub agent_id: AgentId,
    pub name: AgentName,
    pub agent_version: String,
    pub protocol_version: u32,
    pub capabilities: Capabilities,
}

/// The answer to a registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registered {
    pub region: Region,
    pub server_time: Timestamp,
    pub liveness_timeout: SignedDuration,
}

/// One endpoint as the agent probes it, credential opened.
#[derive(Debug)]
pub struct AgentAssignment {
    pub endpoint: Endpoint,
    pub generation: i64,
    pub config_version: String,
    pub credential: Option<Credential>,
    /// The hosts the credential may be sent to; `None` without a credential.
    pub allowed_hosts: Option<AllowedHosts>,
    pub probe: ProbeProfile,
}

/// A claimed probe test, credential opened.
#[derive(Debug)]
pub struct ProbeTestJobView {
    pub test: ProbeTest,
    pub credential: Option<Credential>,
    pub allowed_hosts: Option<AllowedHosts>,
}

/// One look at an agent's assignments.
#[derive(Debug)]
pub struct PollView {
    pub version: String,
    pub server_time: Timestamp,
    /// The whole set when it differs from the version the agent knows; `None` when unchanged.
    pub assignments: Option<Vec<AgentAssignment>>,
    /// Assigned endpoints left out because their credential could not be opened, with why. The
    /// endpoint turns unknown once its reports stop; the transport logs these loudly.
    pub withheld: Vec<(EndpointId, String)>,
    pub probe_tests: Vec<ProbeTestJobView>,
}

impl PollView {
    /// Whether the agent has something new to act on.
    pub fn has_news(&self) -> bool {
        self.assignments.is_some() || !self.probe_tests.is_empty()
    }
}

pub struct AgentService {
    agents: Arc<dyn AgentRepository>,
    probe_tests: Arc<dyn ProbeTestRepository>,
    secrets: Arc<ProbeSecrets>,
    clock: Arc<dyn Clock>,
    settings: AgentSettings,
}

impl std::fmt::Debug for AgentService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentService")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl AgentService {
    pub fn new(
        agents: Arc<dyn AgentRepository>,
        probe_tests: Arc<dyn ProbeTestRepository>,
        secrets: Arc<ProbeSecrets>,
        clock: Arc<dyn Clock>,
        settings: AgentSettings,
    ) -> Self {
        Self {
            agents,
            probe_tests,
            secrets,
            clock,
            settings,
        }
    }

    pub fn settings(&self) -> AgentSettings {
        self.settings
    }

    pub async fn register(
        &self,
        who: &AgentPrincipal,
        registration: Registration,
    ) -> Result<Registered, AppError> {
        let now = self.clock.now();
        let record = AgentRegistration {
            id: registration.agent_id,
            tenant_id: who.tenant,
            token_id: who.token_id,
            region: who.region.clone(),
            name: registration.name,
            agent_version: registration.agent_version,
            protocol_version: registration.protocol_version,
            capabilities: registration.capabilities,
            at: now,
        };
        match self.agents.register(&record).await? {
            RegisterOutcome::Registered => Ok(Registered {
                region: who.region.clone(),
                server_time: now,
                liveness_timeout: self.settings.liveness_timeout,
            }),
            RegisterOutcome::TokenMismatch => Err(AppError::Conflict(
                "this agent id is registered under another agent token; restart the agent so \
                 it picks a new id"
                    .to_owned(),
            )),
        }
    }

    /// A heartbeat. `NotFound` (entity `agent`) when the agent must register first.
    pub async fn heartbeat(
        &self,
        who: &AgentPrincipal,
        agent: AgentId,
        clock_offset: Option<SignedDuration>,
    ) -> Result<(), AppError> {
        let now = self.clock.now();
        if self
            .agents
            .touch(who.token_id, agent, now, clock_offset)
            .await?
        {
            Ok(())
        } else {
            Err(AppError::NotFound { entity: "agent" })
        }
    }

    /// One look at the agent's assignments, after a heartbeat: the full set (credentials
    /// opened) when it differs from `known_version`, and any probe tests it can claim now.
    pub async fn poll(
        &self,
        who: &AgentPrincipal,
        agent: AgentId,
        known_version: Option<&str>,
        clock_offset: Option<SignedDuration>,
    ) -> Result<PollView, AppError> {
        self.heartbeat(who, agent, clock_offset).await?;
        let assigned = self.agents.assignments(who.tenant, agent).await?;
        let version = set_version(&assigned);
        let mut withheld = Vec::new();
        let assignments = if known_version == Some(version.as_str()) {
            None
        } else {
            let mut out = Vec::with_capacity(assigned.len());
            for assignment in assigned {
                match self.open(who, assignment.auth_profile.as_ref()).await {
                    Ok(credential) => out.push(AgentAssignment {
                        config_version: config_version(&assignment),
                        allowed_hosts: assignment
                            .auth_profile
                            .as_ref()
                            .map(|profile| profile.allowed_hosts.clone()),
                        probe: ProbeProfile::builtin(assignment.probe_profile),
                        generation: assignment.generation,
                        credential,
                        endpoint: assignment.endpoint,
                    }),
                    Err(err) => withheld.push((assignment.endpoint.id(), err.to_string())),
                }
            }
            Some(out)
        };
        let mut probe_tests = Vec::new();
        let claimed = self
            .probe_tests
            .claim(
                who.tenant,
                agent,
                self.clock.now(),
                self.settings.probe_tests_per_poll,
            )
            .await?;
        for claimed in claimed {
            // A test whose credential cannot be opened is still handed out without it: the
            // agent reports what the URL answers, which is what the operator needs to see.
            let credential = self
                .open(who, claimed.auth_profile.as_ref())
                .await
                .ok()
                .flatten();
            probe_tests.push(ProbeTestJobView {
                allowed_hosts: claimed.auth_profile.map(|profile| profile.allowed_hosts),
                credential,
                test: claimed.test,
            });
        }
        Ok(PollView {
            version,
            server_time: self.clock.now(),
            assignments,
            withheld,
            probe_tests,
        })
    }

    /// Stores a probe test's result from the agent that claimed it.
    pub async fn complete_probe_test(
        &self,
        who: &AgentPrincipal,
        agent: AgentId,
        test: Uuid,
        result: &Value,
    ) -> Result<(), AppError> {
        let now = self.clock.now();
        match self
            .probe_tests
            .complete(who.tenant, test, agent, result, now)
            .await?
        {
            CompleteOutcome::Completed => Ok(()),
            CompleteOutcome::NotFound => Err(AppError::NotFound {
                entity: "probe test",
            }),
            CompleteOutcome::Closed => Err(AppError::Conflict(
                "the probe test is no longer running: it expired or already has a result"
                    .to_owned(),
            )),
        }
    }

    async fn open(
        &self,
        who: &AgentPrincipal,
        profile: Option<&AssignedProfile>,
    ) -> Result<Option<Credential>, AppError> {
        match profile {
            None => Ok(None),
            Some(profile) => match self.secrets.credential(who.tenant, profile.id).await? {
                Some(credential) => Ok(Some(credential)),
                None => Err(AppError::NotFound {
                    entity: "auth profile",
                }),
            },
        }
    }
}

/// What shapes an endpoint's session: its own version (URL, format, profiles chosen), its
/// auth profile's (hosts, credential) and its probe profile.
fn config_version(assignment: &AssignedEndpoint) -> String {
    let profile = assignment
        .auth_profile
        .as_ref()
        .map_or(0, |profile| profile.version);
    format!(
        "{}.{}.{}",
        assignment.endpoint.version(),
        profile,
        assignment.probe_profile.as_str()
    )
}

/// The version of a whole set: changes when an endpoint joins or leaves it, moves to a new
/// generation, or changes its configuration.
fn set_version(assigned: &[AssignedEndpoint]) -> String {
    let mut lines: Vec<String> = assigned
        .iter()
        .map(|assignment| {
            format!(
                "{}:{}:{}",
                assignment.endpoint.id(),
                assignment.generation,
                config_version(assignment)
            )
        })
        .collect();
    lines.sort();
    digest(lines)
}
