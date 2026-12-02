//! Ports for the probe agents, ingestion and the engine (PR 1.4).
//!
//! Re-exported from [`crate::ports`]; kept in a file of their own because they form one
//! family: who an agent is, what it is assigned, how its reports are judged and stored, and
//! the time-driven work the engine does over the same tables.

use std::fmt;

use async_trait::async_trait;
use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use serde_json::Value;
use stonefly_domain::agents::{
    AgentId, AgentName, AgentTokenId, Capabilities, Region, Requirements,
};
use stonefly_domain::identity::{TenantId, UserId};
use stonefly_domain::monitoring::{
    AllowedHosts, AuthProfileId, ChannelId, Endpoint, EndpointId, EndpointSource, StreamFormat,
};
use stonefly_domain::probe::{CheckSeverities, EndpointState, ProfileKind, Status, StatusChange};
use uuid::Uuid;

use super::{IdGenerator, Page, PageRequest, RepoError, WriteOutcome};
use crate::audit::AuditEntry;

// --- agent tokens -----------------------------------------------------------------------------

/// The SHA-256 of an agent token: all the server keeps of it.
#[derive(Clone, PartialEq, Eq)]
pub struct TokenHash(pub [u8; 32]);

impl fmt::Debug for TokenHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Not secret, but nothing reads it either; a log line has no use for it.
        f.write_str("TokenHash(..)")
    }
}

/// The operating system's random number generator failed, so no token was minted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the operating system's random number generator is unavailable")]
pub struct EntropyUnavailable;

/// Mints agent tokens and hashes the ones agents present. An adapter, because it needs the
/// operating system's random number generator and a hash function.
pub trait TokenMinter: Send + Sync {
    /// A new token: `sfa_` followed by 256 random bits as 64 lowercase hexadecimal characters,
    /// the form [`has_agent_token_form`] accepts (ADR 0013). The prefix lets secret scanners
    /// recognise a leaked token.
    ///
    /// [`has_agent_token_form`]: stonefly_domain::agents::has_agent_token_form
    fn mint(&self) -> Result<SecretString, EntropyUnavailable>;

    /// What the server keeps of a token: a hash of the whole string as presented, prefix
    /// included, so that the stored row is found only by the exact token.
    fn hash(&self, token: &str) -> TokenHash;
}

/// An agent token as stored, without its hash. The agents that present it probe from its
/// region, for its tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentToken {
    pub id: AgentTokenId,
    pub tenant_id: TenantId,
    pub name: AgentName,
    pub region: Region,
    pub created_at: Timestamp,
    pub revoked_at: Option<Timestamp>,
}

/// Agent tokens. Every write stores its audit entry in the same transaction.
#[async_trait]
pub trait AgentTokenRepository: Send + Sync {
    /// `NameTaken` when a live token of the tenant has the name.
    async fn insert(
        &self,
        token: &AgentToken,
        hash: &TokenHash,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError>;

    /// Every token of the tenant, revoked ones included, oldest first.
    async fn list(&self, tenant: TenantId) -> Result<Vec<AgentToken>, RepoError>;

    /// `NotFound` when there is no live token with this id in the tenant.
    async fn revoke(
        &self,
        tenant: TenantId,
        id: AgentTokenId,
        at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError>;

    /// The live (not revoked) token with this hash.
    async fn find_live(&self, hash: &TokenHash) -> Result<Option<AgentToken>, RepoError>;
}

// --- agents and assignments -------------------------------------------------------------------

/// An agent process as it registers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRegistration {
    pub id: AgentId,
    pub tenant_id: TenantId,
    pub token_id: AgentTokenId,
    pub region: Region,
    pub name: AgentName,
    pub agent_version: String,
    pub protocol_version: u32,
    pub capabilities: Capabilities,
    pub at: Timestamp,
}

/// How many live agents one token may have: agents seen since `live_since` and not
/// deregistered, at most `max`. A leaked token can then field a bounded number of agents, not
/// as many as it likes, and a replica that stopped cleanly frees its place at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentCap {
    pub live_since: Timestamp,
    pub max: u32,
}

/// What a registration did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterOutcome {
    Registered,
    /// The token already has `AgentCap::max` live agents; nothing was written.
    AtCapacity,
    /// The token was revoked after the request was authenticated; nothing was written.
    Revoked,
}

/// An agent as the console lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRecord {
    pub id: AgentId,
    pub tenant_id: TenantId,
    pub token_id: AgentTokenId,
    pub region: Region,
    pub name: AgentName,
    pub agent_version: String,
    pub protocol_version: u32,
    pub capabilities: Capabilities,
    pub registered_at: Timestamp,
    pub last_seen_at: Timestamp,
    pub clock_offset: Option<SignedDuration>,
    /// When it deregistered as it stopped; `None` while it runs, or after it stopped without a
    /// word (then only `last_seen_at` tells).
    pub deregistered_at: Option<Timestamp>,
    /// Endpoints assigned to it now.
    pub assigned: i64,
}

/// The auth profile of an assigned endpoint, without its secret: which one to open, where its
/// credential may go, and its version (a new version can mean new hosts or a new credential).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignedProfile {
    pub id: AuthProfileId,
    pub allowed_hosts: AllowedHosts,
    pub version: i64,
}

/// The auth profile an endpoint or a probe test names, as the read that hands it to an agent
/// found it. What was named decides, so something that named a profile is never one without:
/// a profile the read did not find (deleted after a test was queued, since a deletion checks
/// the endpoints that use a profile and not the tests waiting for it) is [`Self::Gone`], and
/// whatever runs it is withheld or failed. Sent without the credential, a probe would report
/// what the URL answers to a request nobody asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestedProfile {
    /// Named none: it runs without a credential.
    None,
    /// The profile it names, live when read.
    Found(AssignedProfile),
    /// It names this profile, which the read did not find.
    Gone(AuthProfileId),
}

impl RequestedProfile {
    /// `named` is the profile the endpoint or test names, `found` what the read found for it.
    /// A profile found for something that named none, or one with another id, is never used.
    pub fn resolve(named: Option<AuthProfileId>, found: Option<AssignedProfile>) -> Self {
        match (named, found) {
            (None, _) => Self::None,
            (Some(id), Some(profile)) if profile.id == id => Self::Found(profile),
            (Some(id), _) => Self::Gone(id),
        }
    }

    /// The profile, when it was found.
    pub fn found(&self) -> Option<&AssignedProfile> {
        match self {
            Self::Found(profile) => Some(profile),
            Self::None | Self::Gone(_) => None,
        }
    }
}

/// One endpoint assigned to an agent, with everything its assignment payload needs except the
/// opened credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignedEndpoint {
    pub endpoint: Endpoint,
    pub generation: i64,
    pub auth_profile: Option<AssignedProfile>,
    pub probe_profile: ProfileKind,
}

/// Where an agent stands with the token it registered under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// Registered under the token, which is not revoked.
    Current,
    /// Registered under the token, which was revoked: the agent is refused from now on.
    Revoked,
    /// No agent with this id belongs to the token, or it deregistered: it must register again
    /// to act.
    Unknown,
}

#[async_trait]
pub trait AgentRepository: Send + Sync {
    /// Records a new agent under its token, unless the token already has as many live agents
    /// as `cap` allows. Registrations of one token are serialised, so two at once cannot both
    /// take the last place.
    async fn register(
        &self,
        registration: &AgentRegistration,
        cap: AgentCap,
    ) -> Result<RegisterOutcome, RepoError>;

    /// A heartbeat. `false` when no agent with this id belongs to this token, the token was
    /// revoked, or the agent deregistered: it must register (again), which a revoked token
    /// cannot.
    async fn touch(
        &self,
        token: AgentTokenId,
        agent: AgentId,
        at: Timestamp,
        clock_offset: Option<SignedDuration>,
    ) -> Result<bool, RepoError>;

    /// Whether the agent may still act under the token, without touching it: what a held poll
    /// checks before each look, since only a request's arrival is a heartbeat.
    async fn standing(&self, token: AgentTokenId, agent: AgentId) -> Result<Standing, RepoError>;

    /// Marks the token's agent gone, as it stops (ADR 0013): from then on it is not live (the
    /// engine's next pass moves its endpoints, each with a new generation), it no longer counts
    /// against the token's cap, and its requests are refused as an unknown agent's. Its
    /// endpoints' stored state is untouched. `Current` when the agent is now marked, the first
    /// mark kept, so a repeated call changes nothing; otherwise where it stands, nothing written:
    /// `Revoked` for a token revoked meanwhile, `Unknown` for an id no agent of this token has.
    async fn deregister(
        &self,
        token: AgentTokenId,
        agent: AgentId,
        at: Timestamp,
    ) -> Result<Standing, RepoError>;

    /// The endpoints assigned to the agent now, in endpoint id order.
    async fn assignments(
        &self,
        tenant: TenantId,
        agent: AgentId,
    ) -> Result<Vec<AssignedEndpoint>, RepoError>;

    /// The tenant's agents in id order, a page at a time: every agent process that ever
    /// registered, since a restarted process is a new agent, so the list grows.
    async fn list(
        &self,
        tenant: TenantId,
        seen: AgentSeen,
        page: PageRequest,
    ) -> Result<Page<AgentRecord>, RepoError>;
}

/// Which agents a list returns: all, or by whether they are live as the engine judges it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSeen {
    Any,
    /// Seen at or after this time and not deregistered: the live ones, given the liveness
    /// timeout before now.
    Live(Timestamp),
    /// Last seen before this time, or deregistered: the ones no endpoint is assigned to.
    Gone(Timestamp),
}

// --- probe tests ------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeTestStatus {
    /// Waiting for an agent to claim it.
    Pending,
    /// Claimed; the agent is running it.
    Running,
    /// The agent posted its result.
    Completed,
    /// No result before the deadline.
    Expired,
}

impl ProbeTestStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Expired => "expired",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        [Self::Pending, Self::Running, Self::Completed, Self::Expired]
            .into_iter()
            .find(|status| status.as_str() == raw)
    }
}

/// A probe test: the console's Test button. Run by an agent, so the API never fetches a URL.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeTest {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub requested_by: Option<UserId>,
    pub format: StreamFormat,
    pub source: EndpointSource,
    pub auth_profile_id: Option<AuthProfileId>,
    pub status: ProbeTestStatus,
    pub agent_id: Option<AgentId>,
    /// The agent's report, as the agent protocol defines it.
    pub result: Option<Value>,
    pub created_at: Timestamp,
    pub claimed_at: Option<Timestamp>,
    pub completed_at: Option<Timestamp>,
    pub expires_at: Timestamp,
}

/// A claimed probe test with what running it needs, except the opened credential.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedProbeTest {
    pub test: ProbeTest,
    /// Private and set only by [`Self::new`], from the profile the test names: a claim cannot
    /// hand out a test that named a profile as one that named none.
    profile: RequestedProfile,
}

impl ClaimedProbeTest {
    /// `found` is the test's auth profile as the claim read it, `None` when it read none.
    pub fn new(test: ProbeTest, found: Option<AssignedProfile>) -> Self {
        let profile = RequestedProfile::resolve(test.auth_profile_id, found);
        Self { test, profile }
    }

    pub fn profile(&self) -> &RequestedProfile {
        &self.profile
    }
}

/// What posting a probe test's result did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompleteOutcome {
    Completed,
    /// No such test in the tenant, or another agent claimed it.
    NotFound,
    /// The deadline passed (or a result was already posted).
    Closed,
}

#[async_trait]
pub trait ProbeTestRepository: Send + Sync {
    /// `MissingReference(AuthProfile)` for an auth profile that is not live in the tenant;
    /// `HostNotAllowed` when the URL's host is not one of its allowed hosts, checked under a
    /// shared lock on the profile, as endpoint writes are; `LimitReached` when the tenant
    /// already has `max_open` tests pending or running and not expired at the test's
    /// `created_at`, counted so that concurrent requests cannot pass the limit together.
    async fn insert(
        &self,
        test: &ProbeTest,
        audit: &AuditEntry,
        max_open: u32,
    ) -> Result<WriteOutcome, RepoError>;

    async fn get(&self, tenant: TenantId, id: Uuid) -> Result<Option<ProbeTest>, RepoError>;

    /// Claims up to `limit` pending, unexpired tests of the tenant that the agent can run (by
    /// the capabilities it registered), oldest first, each by one agent only: concurrent claims
    /// skip each other's rows.
    async fn claim(
        &self,
        tenant: TenantId,
        agent: AgentId,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<ClaimedProbeTest>, RepoError>;

    /// Stores the result of a test this agent claimed, if it is still running.
    async fn complete(
        &self,
        tenant: TenantId,
        id: Uuid,
        agent: AgentId,
        result: &Value,
        at: Timestamp,
    ) -> Result<CompleteOutcome, RepoError>;

    /// Marks every pending or running test past its deadline as expired; how many.
    async fn expire(&self, now: Timestamp) -> Result<u64, RepoError>;
}

// --- ingestion --------------------------------------------------------------------------------

/// A ladder read as received: the domain's read to judge, and the read as the agent sent it
/// (redacted, validated) to store.
#[derive(Debug, Clone, PartialEq)]
pub struct LadderInput {
    pub read: stonefly_domain::probe::LadderRead,
    pub stored: Value,
    /// Body bytes the request read.
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReadInput {
    pub read: stonefly_domain::probe::RenditionRead,
    pub stored: Value,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SampleInput {
    pub sample: stonefly_domain::probe::SegmentSample,
    /// The redacted request behind it, for the request log.
    pub request: Option<Value>,
    /// Body bytes the request read, a failed download's included (a timeout or a cap can cut
    /// a body short after much of it arrived): the probe's egress counts them all.
    pub bytes: u64,
}

/// One reload round.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PollInput {
    pub ladder: Option<LadderInput>,
    pub renditions: Vec<ReadInput>,
}

/// What one probe session reported for one endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportInput {
    pub endpoint_id: EndpointId,
    pub generation: i64,
    pub clock_offset: Option<SignedDuration>,
    pub polls: Vec<PollInput>,
    pub samples: Vec<SampleInput>,
}

/// A poll as stored: the round's reads with what judging them showed.
#[derive(Debug, Clone, PartialEq)]
pub struct JudgedPoll {
    pub observed_at: Timestamp,
    /// The endpoint's status once the round was judged.
    pub status: Status,
    pub max_lag: Option<SignedDuration>,
    pub failed_reads: u32,
    pub bytes: u64,
    pub ladder: Option<Value>,
    pub renditions: Vec<Value>,
}

/// A segment sample as stored.
#[derive(Debug, Clone, PartialEq)]
pub struct JudgedSample {
    pub observed_at: Timestamp,
    pub rendition: String,
    pub sequence: u64,
    pub segment_duration: SignedDuration,
    /// `None` when downloaded; the failure (`{kind, status, detail}`) otherwise.
    pub failure: Option<Value>,
    pub time_to_first_byte: Option<SignedDuration>,
    pub total: Option<SignedDuration>,
    pub bytes: u64,
    pub speed_ratio: Option<f64>,
    pub request: Option<Value>,
}

/// What judging one report produced, for the store to write.
#[derive(Debug, Clone, PartialEq)]
pub struct Judgement {
    pub polls: Vec<JudgedPoll>,
    pub samples: Vec<JudgedSample>,
    pub changes: Vec<StatusChange>,
}

/// Judges a report against an endpoint's stored state: pure, called by the store under the
/// state row's lock, inside the transaction that writes the result. `profile` is the kind of
/// the endpoint's probe profile (its thresholds), `severities` that profile's check severities
/// as the same locked read found them: a tenant's profile can promote or demote a kind.
pub trait ReportJudge: Send + Sync {
    fn judge(
        &self,
        state: &mut EndpointState,
        profile: ProfileKind,
        severities: &CheckSeverities,
    ) -> Judgement;
}

/// The report to ingest and who sent it.
#[derive(Debug, Clone, Copy)]
pub struct IngestUnit<'a> {
    pub tenant: TenantId,
    pub agent: AgentId,
    pub batch_id: Uuid,
    pub report: &'a ReportInput,
    pub received_at: Timestamp,
    /// The report's newest observation on the server's clock: its time corrected by the
    /// agent's reported clock offset, never later than `received_at`. Staleness counts from
    /// the newest of these an endpoint has had (ADR 0015).
    pub heard_at: Timestamp,
}

/// What ingesting one report did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    /// Judged and stored, with the status changes it caused, a [`MemoryReset`]'s first, and
    /// the reset when the stored memory was set aside.
    Stored {
        changes: Vec<StatusChange>,
        memory_reset: Option<MemoryReset>,
    },
    /// This batch's report for the endpoint was stored before: nothing written again.
    Duplicate,
    /// The session no longer holds the assignment (another agent or a newer generation, or the
    /// endpoint is assigned to nobody): nothing written.
    Fenced { current_generation: Option<i64> },
    /// A newer build is judging the endpoint (its memory is in a format above this build's and
    /// it wrote it lately, a rollout in progress): nothing read or written, so the two builds
    /// never set each other's memory aside in turn. The report is refused for a retry, which a
    /// replica of the newer build can take (ADR 0015).
    NewerFormat { stored_format: i64 },
}

/// An endpoint whose stored memory was set aside instead of decoded, so it measures afresh
/// and reads unknown until it has ([`EndpointState::resume`], ADR 0015). The stores report it;
/// whoever ran the step logs and counts it, because each one is a status history cut short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryReset {
    pub endpoint: EndpointId,
    /// The format the row was stored in.
    pub stored_format: i64,
    pub cause: MemoryResetCause,
}

/// Why a stored memory was not decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryResetCause {
    /// A format before this build's: the stored form changed since the row was written. Every
    /// endpoint meets this once after an upgrade that raised `MEMORY_FORMAT`.
    OlderFormat,
    /// A format this build does not know: a newer build wrote it (a rollout in progress, or a
    /// rollback), or the row is damaged.
    UnknownFormat,
    /// This build's format, yet it does not decode: the stored form changed without a new
    /// format, which the memory format test exists to stop, or the row is damaged.
    Undecodable,
    /// The endpoint's probe configuration changed (another source, format or probe profile):
    /// the memory describes what the old one read, whatever its format (ADR 0015).
    ConfigChanged,
}

impl MemoryResetCause {
    /// The name in logs and in the `cause` label of `stonefly_state_memory_resets_total`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OlderFormat => "older_format",
            Self::UnknownFormat => "unknown_format",
            Self::Undecodable => "undecodable",
            Self::ConfigChanged => "config_changed",
        }
    }

    /// Why a memory stored in `stored` is not decoded as this build's `current` format, or
    /// `None` when it is that format and may be decoded.
    pub fn of_format(stored: i64, current: u32) -> Option<Self> {
        let current = i64::from(current);
        if stored == current {
            None
        } else if (1..current).contains(&stored) {
            Some(Self::OlderFormat)
        } else {
            Some(Self::UnknownFormat)
        }
    }
}

#[async_trait]
pub trait IngestStore: Send + Sync {
    /// One endpoint's report, all or nothing, in one transaction: check the assignment's agent
    /// and generation under a shared lock (so a reassignment waits for it, and it for a
    /// reassignment), lock the endpoint's state row, skip a batch already stored, run `judge`
    /// on the stored state, then write the observations, the new state, the channel's state and
    /// a row per status change, and notify listeners of each change on commit. A stored memory
    /// of another format, or one that does not decode, is set aside first
    /// ([`EndpointState::resume`]) and reported in the outcome.
    async fn ingest(
        &self,
        unit: IngestUnit<'_>,
        judge: &dyn ReportJudge,
        ids: &dyn IdGenerator,
    ) -> Result<IngestOutcome, RepoError>;

    /// Of these endpoints of the tenant, those that use a live auth profile, with the profile
    /// and its sealed secret's generation: what ingestion scrubs their records with, and the key
    /// it caches the opened credential under. One read for a whole batch.
    async fn credential_keys(
        &self,
        tenant: TenantId,
        endpoints: &[EndpointId],
    ) -> Result<Vec<EndpointCredential>, RepoError>;
}

/// The credential an endpoint's records are scrubbed of: its auth profile, and the generation
/// of that profile's sealed secret, which moves whenever the credential is replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointCredential {
    pub endpoint: EndpointId,
    pub profile: AuthProfileId,
    pub generation: i64,
}

// --- the engine -------------------------------------------------------------------------------

/// What the staleness pass found for one endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expiry {
    /// Not stale yet (its profile's window grew since the row was scheduled): look again then.
    NotYet { stale_after: Timestamp },
    /// The reports stopped: the measurements are forgotten, with the status change if the
    /// endpoint was not unknown already. Nothing more to expire until the next report.
    Expired(Option<StatusChange>),
}

/// Turns an endpoint unknown when its reports stopped: pure, called under the state row's lock.
/// `heard_at` is when the server last heard an observation of the endpoint, on its own clock
/// (`None` when it never has); `now` is the engine's clock.
pub trait StaleJudge: Send + Sync {
    fn expire(
        &self,
        state: &mut EndpointState,
        profile: ProfileKind,
        heard_at: Option<Timestamp>,
        now: Timestamp,
    ) -> Expiry;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StalenessSummary {
    /// Rows past their staleness time that this pass claimed.
    pub examined: u32,
    /// Of those, the ones whose status changed.
    pub changed: u32,
    /// Of those, the ones whose stored memory was set aside instead of decoded.
    pub memory_resets: Vec<MemoryReset>,
}

#[async_trait]
pub trait StalenessStore: Send + Sync {
    /// Expires up to `limit` endpoint states whose staleness time has passed, each in its own
    /// transaction with its status change and channel state. A stored memory this build cannot
    /// read is set aside as ingestion does, and listed in the summary. Each row is claimed with
    /// `SKIP LOCKED`, so a row an ingestion or the other engine holds is left to it.
    async fn expire_stale(
        &self,
        now: Timestamp,
        limit: u32,
        judge: &dyn StaleJudge,
        ids: &dyn IdGenerator,
    ) -> Result<StalenessSummary, RepoError>;
}

/// A live agent, as the assignment planner sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveAgent {
    pub id: AgentId,
    pub tenant_id: TenantId,
    pub region: Region,
    pub capabilities: Capabilities,
}

/// An endpoint the planner places, with what probing it needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceableEndpoint {
    pub id: EndpointId,
    pub tenant_id: TenantId,
    pub channel_id: ChannelId,
    /// Disabled or deleted endpoints are placed nowhere.
    pub probed: bool,
    pub requirements: Requirements,
}

/// Where the planner puts an endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    Agent(AgentId),
    /// Nobody, with the reason the console shows.
    Nobody(String),
}

pub trait AssignmentPlanner: Send + Sync {
    fn place(&self, agents: &[LiveAgent], endpoint: &PlaceableEndpoint) -> Placement;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RebalanceSummary {
    pub live_agents: u32,
    /// Assignments whose agent changed (each took a new generation).
    pub moved: u32,
    pub unassigned: u32,
    /// Agents unseen past the retention and holding nothing, deleted.
    pub forgotten: u32,
}

#[async_trait]
pub trait AssignmentStore: Send + Sync {
    /// Reads the agents seen since `live_since` (of unrevoked tokens, not deregistered) and
    /// every endpoint that is or was assigned, asks `planner` where each belongs, and writes
    /// the assignments that change, each with a new generation. One engine at a time: `None`
    /// when another replica holds the turn.
    async fn rebalance(
        &self,
        now: Timestamp,
        live_since: Timestamp,
        planner: &dyn AssignmentPlanner,
    ) -> Result<Option<RebalanceSummary>, RepoError>;

    /// Deletes the agents last seen before `unseen_since` that hold no assignment and run no
    /// probe test; the probe tests they finished keep their results and forget who ran them.
    /// A restarted process is a new agent, so without this the agents table only grows.
    async fn forget_agents(&self, unseen_since: Timestamp) -> Result<u64, RepoError>;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RollupSummary {
    /// Minute buckets recomputed (one per minute of time, across every endpoint).
    pub minutes: u32,
    pub hours: u32,
}

#[async_trait]
pub trait RollupStore: Send + Sync {
    /// Recomputes the minute rollups from the raw observations and the hour rollups from the
    /// minutes, with upserts, for every bucket that closed at least `settle` before `now` and
    /// is not older than `recompute` before the last bucket done (late observations land in
    /// it). One engine per rollup at a time: `None` when the other replica holds both turns.
    async fn roll_up(
        &self,
        now: Timestamp,
        settle: SignedDuration,
        recompute: SignedDuration,
    ) -> Result<Option<RollupSummary>, RepoError>;
}

/// One partition to create: a table's child for the range `[from, to)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionSpec {
    pub table: &'static str,
    pub name: String,
    pub from: Timestamp,
    pub to: Timestamp,
}

/// What partition maintenance should do to one table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PartitionActions {
    pub create: Vec<PartitionSpec>,
    pub drop: Vec<String>,
}

pub trait PartitionPlanner: Send + Sync {
    /// The tables to maintain.
    fn tables(&self) -> Vec<&'static str>;

    /// Given the partitions a table has, which to create and which to drop.
    fn actions(&self, table: &'static str, existing: &[String]) -> PartitionActions;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PartitionSummary {
    pub created: Vec<String>,
    pub dropped: Vec<String>,
    /// Partitions whose creation or drop was left for a later pass: a lock it needed was not
    /// granted within the upkeep's lock timeout (a long reader, or another upkeep step).
    pub deferred: Vec<String>,
}

#[async_trait]
pub trait PartitionStore: Send + Sync {
    /// Lists each table's partitions and applies the planner's actions. One engine at a time:
    /// `None` when another replica holds the turn.
    async fn maintain(
        &self,
        planner: &dyn PartitionPlanner,
    ) -> Result<Option<PartitionSummary>, RepoError>;
}
