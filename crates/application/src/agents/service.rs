//! The agent's side of the control plane: registration, the assignments long poll (one check
//! per call; the transport repeats it until something changes), and probe-test results.

use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use stonefly_domain::agents::{AgentId, AgentName, Capabilities, Region};
use stonefly_domain::monitoring::{AllowedHosts, AuthProfileId, Credential, Endpoint, EndpointId};
use stonefly_domain::probe::ProbeProfile;
use uuid::Uuid;

use super::{AgentPrincipal, digest};
use crate::AppError;
use crate::monitoring::ProbeSecrets;
use crate::ports::{
    AgentCap, AgentRegistration, AgentRepository, AssignedEndpoint, CipherError, Clock,
    CompleteOutcome, IdGenerator, ProbeTest, ProbeTestRepository, RegisterOutcome, RepoError,
    RequestedProfile, Standing,
};

/// Settings of the agent protocol that the server decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentSettings {
    /// An agent whose last request is older than this is dead: its endpoints move.
    pub liveness_timeout: SignedDuration,
    /// Probe tests one agent claims per poll at most.
    pub probe_tests_per_poll: u32,
    /// Live agents one token may have at most (16 by default): a leaked token can field only
    /// this many agents, and one deployment's replicas sit well below it.
    pub max_agents_per_token: u32,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            liveness_timeout: SignedDuration::from_secs(15),
            probe_tests_per_poll: 4,
            max_agents_per_token: 16,
        }
    }
}

/// What an agent says about itself when it registers. Not its id: the server mints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub name: AgentName,
    pub agent_version: String,
    pub protocol_version: u32,
    pub capabilities: Capabilities,
}

/// A registration that was recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registered {
    /// Minted for this registration; the agent keeps it for the rest of its process.
    pub agent_id: AgentId,
    pub region: Region,
    pub server_time: Timestamp,
    pub liveness_timeout: SignedDuration,
}

/// The answer to a registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterAnswer {
    Registered(Registered),
    /// The token already has `max` live agents: the agent retries later, once one that
    /// stopped has aged out, or the operator raises the cap.
    AtCapacity {
        max: u32,
    },
    /// The token was revoked while the request was under way.
    Revoked,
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
    /// Assigned endpoints left out because their credential could not be opened (a sealed
    /// value this server's keys do not open, or that does not decode), with why, never the
    /// value. The endpoint turns unknown once its reports stop; the transport logs and counts
    /// these. They are tried again at the agent's next poll: the version says some were left
    /// out, so the agent never holds a version that claims the whole set.
    pub withheld: Vec<(EndpointId, String)>,
    pub probe_tests: Vec<ProbeTestJobView>,
    /// Probe tests claimed but not handed out because their credential could not be opened:
    /// each is completed as failed with the reason, for the console, and listed here for the
    /// transport to log and count.
    pub failed_probe_tests: Vec<FailedProbeTest>,
}

/// A claimed probe test that was failed instead of run, because its credential could not be
/// opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedProbeTest {
    pub id: Uuid,
    pub auth_profile: Option<AuthProfileId>,
    pub reason: String,
}

/// Which look at the assignments this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look {
    /// A poll that just arrived: everything is opened afresh, withheld assignments included.
    Arrival,
    /// A held poll looking again: a set that differs from the agent's only by what was
    /// withheld is not opened again until the agent's next poll, so a lasting failure costs
    /// one attempt per poll, not one per recheck.
    Recheck,
}

/// Why a credential was not opened.
enum Unopened {
    /// The stored value cannot be opened or decoded by this server (no key for it, another
    /// key, tampering, a stored form it does not read), or the profile is gone (deleted before
    /// the read, or between the read and the opening). Retrying soon will not help; the rest
    /// of the set is still served.
    Withheld(String),
    /// A dependency could not answer (the database, the key source). Retrying may help, so
    /// the poll fails with 503 and the agent retries it, instead of being served a set
    /// without the endpoint.
    Unavailable(AppError),
}

impl Unopened {
    fn of(err: AppError) -> Self {
        match err {
            AppError::Unavailable(_) | AppError::Secrets(CipherError::Unavailable(_)) => {
                Self::Unavailable(err)
            }
            // A storage error that is not a broken row: answered as unavailable, as the
            // database's own outages are.
            AppError::Internal(err @ (RepoError::Other(_) | RepoError::Unavailable(_))) => {
                Self::Unavailable(AppError::Unavailable(err))
            }
            AppError::Internal(RepoError::Conflict(_) | RepoError::Corrupt(_))
            | AppError::Secrets(
                CipherError::NotConfigured
                | CipherError::UnknownKey(_)
                | CipherError::Open
                | CipherError::Malformed(_)
                | CipherError::Seal,
            )
            | AppError::NotFound { .. }
            | AppError::Validation(_)
            | AppError::Forbidden(_)
            | AppError::VersionConflict { .. }
            | AppError::TooManyProbeTests { .. }
            | AppError::Conflict(_) => Self::Withheld(err.to_string()),
        }
    }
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
    ids: Arc<dyn IdGenerator>,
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
        ids: Arc<dyn IdGenerator>,
        settings: AgentSettings,
    ) -> Self {
        Self {
            agents,
            probe_tests,
            secrets,
            clock,
            ids,
            settings,
        }
    }

    pub fn settings(&self) -> AgentSettings {
        self.settings
    }

    /// Records a new agent under the caller's token, with an id minted here: an agent cannot
    /// pick an id to win the endpoints it wants (rendezvous weights are public), and a token
    /// can field at most `max_agents_per_token` live agents.
    pub async fn register(
        &self,
        who: &AgentPrincipal,
        registration: Registration,
    ) -> Result<RegisterAnswer, AppError> {
        let now = self.clock.now();
        let record = AgentRegistration {
            id: AgentId::from_uuid(self.ids.new_id()),
            tenant_id: who.tenant,
            token_id: who.token_id,
            region: who.region.clone(),
            name: registration.name,
            agent_version: registration.agent_version,
            protocol_version: registration.protocol_version,
            capabilities: registration.capabilities,
            at: now,
        };
        let cap = AgentCap {
            live_since: now
                .checked_sub(self.settings.liveness_timeout)
                .unwrap_or(now),
            max: self.settings.max_agents_per_token,
        };
        Ok(match self.agents.register(&record, cap).await? {
            RegisterOutcome::Registered => RegisterAnswer::Registered(Registered {
                agent_id: record.id,
                region: who.region.clone(),
                server_time: now,
                liveness_timeout: self.settings.liveness_timeout,
            }),
            RegisterOutcome::AtCapacity => RegisterAnswer::AtCapacity {
                max: self.settings.max_agents_per_token,
            },
            RegisterOutcome::Revoked => RegisterAnswer::Revoked,
        })
    }

    /// A heartbeat: a request of the agent's arrived (a poll, a batch, a probe-test result).
    /// Only arrivals count, never a held poll's rechecks, so an agent that stops sending is
    /// dead one liveness timeout after its last request. `NotFound` (entity `agent`) when the
    /// agent must register first, or its token was revoked.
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

    /// A poll as it arrives: a heartbeat, then one look at the agent's assignments: the full
    /// set (credentials opened) when it differs from `known_version`, and any probe tests it
    /// can claim now.
    pub async fn poll(
        &self,
        who: &AgentPrincipal,
        agent: AgentId,
        known_version: Option<&str>,
        clock_offset: Option<SignedDuration>,
    ) -> Result<PollView, AppError> {
        self.heartbeat(who, agent, clock_offset).await?;
        self.look(who, agent, known_version, Look::Arrival).await
    }

    /// The agent stops: it hands its endpoints over now instead of one liveness timeout after
    /// its last request (ADR 0013). It is marked gone, so it is no longer live for the engine,
    /// whose next pass moves its endpoints with a new generation (fencing anything it sends
    /// late), and every later request of it is an unknown agent's. Nothing else is touched:
    /// the endpoints keep their stored state, and the new owner's reports resume from it.
    ///
    /// Repeating it is harmless (a lost answer is retried). Bound to the agent's token like
    /// every other call: `NotFound` (entity `agent`) for an id no agent of this token has,
    /// another tenant's included, or a token revoked meanwhile, as a heartbeat answers.
    pub async fn deregister(&self, who: &AgentPrincipal, agent: AgentId) -> Result<(), AppError> {
        match self
            .agents
            .deregister(who.token_id, agent, self.clock.now())
            .await?
        {
            Standing::Current => Ok(()),
            Standing::Revoked | Standing::Unknown => Err(AppError::NotFound { entity: "agent" }),
        }
    }

    /// A held poll looking again. Not a heartbeat: only a request's arrival is one, so a held
    /// poll cannot keep a frozen or partitioned agent alive (ADR 0013). A set that differs
    /// from the agent's only by the endpoints withheld from it is left for its next poll.
    /// `None` when the agent's token was revoked during the hold: the transport answers 401,
    /// as it does to any request of that token from now on.
    pub async fn recheck(
        &self,
        who: &AgentPrincipal,
        agent: AgentId,
        known_version: Option<&str>,
    ) -> Result<Option<PollView>, AppError> {
        match self.agents.standing(who.token_id, agent).await? {
            Standing::Current => self
                .look(who, agent, known_version, Look::Recheck)
                .await
                .map(Some),
            Standing::Revoked => Ok(None),
            Standing::Unknown => Err(AppError::NotFound { entity: "agent" }),
        }
    }

    async fn look(
        &self,
        who: &AgentPrincipal,
        agent: AgentId,
        known_version: Option<&str>,
        look: Look,
    ) -> Result<PollView, AppError> {
        let assigned = self.agents.assignments(who.tenant, agent).await?;
        let whole = set_version(&assigned);
        // The agent holds the set less what was withheld when it knows `<whole>+<withheld>`.
        let lacks_withheld = known_version
            .and_then(|known| known.strip_prefix(whole.as_str()))
            .is_some_and(|rest| rest.starts_with('+'));
        let unchanged =
            known_version == Some(whole.as_str()) || (look == Look::Recheck && lacks_withheld);
        let mut withheld = Vec::new();
        let (version, assignments) = if unchanged {
            (known_version.unwrap_or(&whole).to_owned(), None)
        } else {
            let mut out = Vec::with_capacity(assigned.len());
            for assignment in assigned {
                // The profile the endpoint names, so an endpoint whose profile the read did not
                // find is withheld rather than probed without its credential.
                let profile = RequestedProfile::resolve(
                    assignment.endpoint.auth_profile_id(),
                    assignment.auth_profile.clone(),
                );
                match self.open(who, &profile).await {
                    Ok(credential) => out.push(AgentAssignment {
                        config_version: config_version(&assignment),
                        allowed_hosts: profile.found().map(|found| found.allowed_hosts.clone()),
                        probe: ProbeProfile::builtin(assignment.probe_profile),
                        generation: assignment.generation,
                        credential,
                        endpoint: assignment.endpoint,
                    }),
                    Err(Unopened::Withheld(reason)) => {
                        withheld.push((assignment.endpoint.id(), reason));
                    }
                    Err(Unopened::Unavailable(err)) => return Err(err),
                }
            }
            let version = withheld_version(&whole, &withheld);
            // The same set less the same withheld endpoints: nothing new for the agent.
            if known_version == Some(version.as_str()) {
                (version, None)
            } else {
                (version, Some(out))
            }
        };
        let mut probe_tests = Vec::new();
        let mut failed_probe_tests = Vec::new();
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
            let opened = match self.open(who, claimed.profile()).await {
                Ok(credential) => Ok(credential),
                Err(Unopened::Withheld(reason)) => Err(format!(
                    "not run: the server could not open the auth profile's credential \
                     ({reason}), so the URL was not fetched"
                )),
                Err(Unopened::Unavailable(err)) => Err(format!(
                    "not run: the auth profile's credential could not be read just now \
                     ({err}); run the test again"
                )),
            };
            match opened {
                Ok(credential) => probe_tests.push(ProbeTestJobView {
                    allowed_hosts: claimed
                        .profile()
                        .found()
                        .map(|profile| profile.allowed_hosts.clone()),
                    credential,
                    test: claimed.test,
                }),
                Err(reason) => {
                    // Never handed out without its credential: the test would report what the
                    // URL answers to a request the operator did not ask for.
                    let now = self.clock.now();
                    self.probe_tests
                        .complete(
                            who.tenant,
                            claimed.test.id,
                            agent,
                            &failed_result(now, &reason),
                            now,
                        )
                        .await?;
                    failed_probe_tests.push(FailedProbeTest {
                        id: claimed.test.id,
                        auth_profile: claimed.test.auth_profile_id,
                        reason,
                    });
                }
            }
        }
        Ok(PollView {
            version,
            server_time: self.clock.now(),
            assignments,
            withheld,
            probe_tests,
            failed_probe_tests,
        })
    }

    /// Stores a probe test's result from the agent that claimed it. The result is a request of
    /// the agent's, so it is a heartbeat, and the agent must be registered under the token
    /// that presents it: another token's agents cannot complete its tests.
    pub async fn complete_probe_test(
        &self,
        who: &AgentPrincipal,
        agent: AgentId,
        test: Uuid,
        result: &Value,
    ) -> Result<(), AppError> {
        self.heartbeat(who, agent, None).await?;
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
        profile: &RequestedProfile,
    ) -> Result<Option<Credential>, Unopened> {
        let profile = match profile {
            RequestedProfile::None => return Ok(None),
            RequestedProfile::Found(profile) => profile,
            // Deleted before this read (a probe test queued earlier): never sent without it.
            RequestedProfile::Gone(_) => return Err(Unopened::Withheld(PROFILE_GONE.to_owned())),
        };
        match self.secrets.credential(who.tenant, profile.id).await {
            Ok(Some(credential)) => Ok(Some(credential)),
            // Deleted between the read and now: the next look finds it gone.
            Ok(None) => Err(Unopened::Withheld(PROFILE_GONE.to_owned())),
            Err(err) => Err(Unopened::of(err)),
        }
    }
}

/// Why an endpoint or a probe test named an auth profile the server does not hand out.
const PROFILE_GONE: &str = "the auth profile no longer exists";

/// A probe test's result when the server failed it before an agent ran it, in the agent
/// protocol's form (`ProbeTestResult` with a `blocked` failure: nothing was sent).
fn failed_result(at: Timestamp, reason: &str) -> Value {
    json!({
        "started_at": at,
        "requests": [],
        "outcome": { "failed": { "kind": "blocked", "detail": reason } },
    })
}

/// The version of a set some of which was withheld: the whole set's version and a digest of
/// what was left out. It differs from the whole set's, so the agent's next poll is answered
/// with the set again, and the withheld endpoints are tried again then.
fn withheld_version(whole: &str, withheld: &[(EndpointId, String)]) -> String {
    if withheld.is_empty() {
        return whole.to_owned();
    }
    let mut ids: Vec<String> = withheld.iter().map(|(id, _)| id.to_string()).collect();
    ids.sort();
    format!("{whole}+{}", digest(ids))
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
