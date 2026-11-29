//! Ports for reading what the monitor judged (PR 1.4.8) and for the live status events
//! (PR 1.4.7, ADR 0017).
//!
//! Re-exported from [`crate::ports`]. Every read takes the tenant and filters on it, even
//! where an endpoint id alone would find the rows: a bug elsewhere must not show one tenant's
//! streams to another.

use async_trait::async_trait;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use stonefly_domain::agents::AgentId;
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{AuthProfileId, ChannelId, EndpointId, LabelSelector, Labels};
use stonefly_domain::probe::{CheckResult, Status};
use uuid::Uuid;

use super::{Page, PageRequest, RepoError};

/// A time range, `[from, to)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeRange {
    pub from: Timestamp,
    pub to: Timestamp,
}

// --- current status ---------------------------------------------------------------------------

/// A channel with the status its endpoints add up to, as ingestion and the engine keep it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelStatusRow {
    pub id: ChannelId,
    pub name: String,
    pub labels: Labels,
    /// `unknown` while no endpoint of the channel has changed status yet.
    pub status: Status,
    /// When the channel entered `status`; `None` while nothing was recorded.
    pub since: Option<Timestamp>,
    /// Moves whenever `status` or `since` moves, and only then: of two views of the channel,
    /// the one with the higher version is the newer. 0 before anything was recorded.
    pub version: i64,
}

/// An endpoint's judged status with who probes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointStatusRow {
    pub id: EndpointId,
    pub channel_id: ChannelId,
    pub name: String,
    pub enabled: bool,
    /// `unknown` until the first report.
    pub status: Status,
    pub since: Option<Timestamp>,
    pub reason: String,
    /// Moves whenever `status`, `since` or `reason` moves, and only then: of two views of
    /// the endpoint, the one with the higher version is the newer. 0 before the first report.
    pub version: i64,
    pub last_observation_at: Option<Timestamp>,
    /// The agent probing it now; `None` while nobody does.
    pub agent: Option<AgentId>,
    /// Why nobody probes it (no live agent, none supporting its kinds, disabled); `None` when
    /// an agent does, and before the engine first placed it.
    pub unassigned_reason: Option<String>,
}

/// An endpoint's status with the verdict of every check behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointDetailRow {
    pub status: EndpointStatusRow,
    /// In reason order (the order a status reason is chosen in).
    pub checks: Vec<CheckResult>,
    /// When the endpoint turns unknown unless a report arrives first.
    pub stale_after: Option<Timestamp>,
    /// The assignment's generation: it moves every time the endpoint changes agent.
    pub generation: Option<i64>,
    /// When the endpoint last changed agent (or became nobody's).
    pub assigned_at: Option<Timestamp>,
    /// The auth profile whose secret values are scrubbed from the endpoint's records.
    pub auth_profile_id: Option<AuthProfileId>,
}

/// How many channels are at each status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatusCounts {
    pub up: u64,
    pub degraded: u64,
    pub down: u64,
    pub unknown: u64,
}

impl StatusCounts {
    pub fn add(&mut self, status: Status, n: u64) {
        let slot = match status {
            Status::Up => &mut self.up,
            Status::Degraded => &mut self.degraded,
            Status::Down => &mut self.down,
            Status::Unknown => &mut self.unknown,
        };
        *slot = slot.saturating_add(n);
    }
}

/// Which channels the overview lists. Every part given must match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverviewFilter {
    pub labels: LabelSelector,
    /// Only channels at one of these statuses; empty for all.
    pub statuses: Vec<Status>,
}

/// An endpoint's newest measurements.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LatestMeasures {
    /// The live-edge lag of the newest poll, when it could be measured.
    pub lag: Option<SignedDuration>,
    /// Download time over segment duration of the newest timed segment.
    pub speed_ratio: Option<f64>,
}

/// The resolution of rolled-up buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Minute,
    Hour,
}

/// One endpoint's observations over a minute or an hour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bucket {
    pub endpoint: EndpointId,
    pub start: Timestamp,
    /// The worst status judged; `None` when no poll was made in it.
    pub worst: Option<Status>,
    pub polls_up: i64,
    pub polls_degraded: i64,
    pub polls_down: i64,
    pub polls_unknown: i64,
    pub failed_reads: i64,
    pub samples: i64,
    pub failed_samples: i64,
    pub max_lag: Option<SignedDuration>,
    pub max_speed_ratio: Option<f64>,
    pub bytes: i64,
    /// Computed from the rows below it on this read, because the engine has not rolled it up
    /// yet (the newest minutes and the current hour): it can still change.
    pub provisional: bool,
}

/// The worst status judged in one minute of an endpoint, a cell of the overview's strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StripCell {
    pub endpoint: EndpointId,
    pub minute: Timestamp,
    pub worst: Status,
}

/// The strips' cells of a range, and how far the minute rollup had got when they were read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Strips {
    /// Only minutes with a reload round in them.
    pub cells: Vec<StripCell>,
    /// Every minute before this is rolled up; `None` before the rollup's first pass.
    pub rolled_up_to: Option<Timestamp>,
}

/// One reload round as stored: the reads as the agent sent them, redacted by the agent. The
/// status reads scrub the endpoint's secret values from them again before returning them.
#[derive(Debug, Clone, PartialEq)]
pub struct PollRow {
    pub observed_at: Timestamp,
    pub agent: AgentId,
    pub generation: i64,
    pub status: Status,
    pub max_lag: Option<SignedDuration>,
    pub failed_reads: i64,
    pub bytes: i64,
    pub ladder: Option<Value>,
    pub renditions: Vec<Value>,
}

/// A reload round without its reads: what a poll timeline's cell shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollSummary {
    pub observed_at: Timestamp,
    pub status: Status,
    pub max_lag: Option<SignedDuration>,
    pub failed_reads: i64,
    pub bytes: i64,
}

/// One timed segment download as stored.
#[derive(Debug, Clone, PartialEq)]
pub struct SampleRow {
    pub observed_at: Timestamp,
    pub agent: AgentId,
    pub generation: i64,
    pub rendition: String,
    pub sequence: i64,
    pub segment_duration_ms: f64,
    /// `{kind, status, detail}` when the download failed.
    pub failure: Option<Value>,
    pub time_to_first_byte_ms: Option<f64>,
    pub total_ms: Option<f64>,
    pub bytes: i64,
    pub speed_ratio: Option<f64>,
    /// The redacted request behind it.
    pub request: Option<Value>,
}

/// What judged a status change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeSource {
    /// Ingestion of an agent's report.
    Ingest,
    /// The engine, finding the reports had stopped.
    Staleness,
    /// An update of the endpoint's probe configuration (its stream URL, format or probe
    /// profile), which starts its measurements afresh (ADR 0015).
    Config,
}

impl ChangeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ingest => "ingest",
            Self::Staleness => "staleness",
            Self::Config => "config",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        [Self::Ingest, Self::Staleness, Self::Config]
            .into_iter()
            .find(|source| source.as_str() == raw)
    }
}

/// A recorded transition of an endpoint's status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRow {
    /// A UUIDv7, taken when the change was recorded; also its event id.
    pub id: Uuid,
    pub endpoint_id: EndpointId,
    pub channel_id: ChannelId,
    pub from: Status,
    pub to: Status,
    /// When the observation that caused it was made (for staleness, when the window ended).
    pub at: Timestamp,
    pub reason: String,
    pub source: ChangeSource,
    pub recorded_at: Timestamp,
}

/// Where a page of changes continues: changes are listed newest first by `(at, id)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeCursor {
    pub at: Timestamp,
    pub id: Uuid,
}

/// Where a page of polls continues: newest first by `(observed_at, agent, generation)`, which
/// tells any two rounds apart (one session's rounds never start at the same instant).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollCursor {
    pub observed_at: Timestamp,
    pub agent: Uuid,
    pub generation: i64,
}

/// Where a page of samples continues: newest first by `(observed_at, agent, rendition,
/// sequence)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleCursor {
    pub observed_at: Timestamp,
    pub agent: Uuid,
    pub rendition: String,
    pub sequence: i64,
}

/// What the overview shows of the judged status, read as one snapshot so its parts agree: a
/// change committed while they are read is in all of them or in none, never in the counts
/// beside rows that predate it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewRows {
    /// A page of the live channels the filter selects, in id order, with their status.
    pub channels: Page<ChannelStatusRow>,
    /// How many live channels matching the filter's labels are at each status, over all pages
    /// (the status filter does not narrow them).
    pub counts: StatusCounts,
    /// The live endpoints of the page's channels, by channel and then id, with only their
    /// results that warn or fail, which keeps the read small and is all the overview counts
    /// advisories from.
    pub endpoints: Vec<EndpointDetailRow>,
}

/// A channel and its live endpoints, by id, with their checks, read as one snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelRows {
    pub channel: ChannelStatusRow,
    pub endpoints: Vec<EndpointDetailRow>,
}

/// Reads of the judged status and the observations behind it. Read only: the writes are
/// ingestion's and the engine's.
#[async_trait]
pub trait StatusStore: Send + Sync {
    /// The overview's channels, counts and endpoints, as one snapshot.
    async fn overview(
        &self,
        tenant: TenantId,
        filter: &OverviewFilter,
        page: PageRequest,
    ) -> Result<OverviewRows, RepoError>;

    /// A live channel and its endpoints, as one snapshot.
    async fn channel(
        &self,
        tenant: TenantId,
        id: ChannelId,
    ) -> Result<Option<ChannelRows>, RepoError>;

    /// A live endpoint with its checks.
    async fn endpoint(
        &self,
        tenant: TenantId,
        id: EndpointId,
    ) -> Result<Option<EndpointDetailRow>, RepoError>;

    /// The newest lag and speed ratio of each endpoint, measured since `since`. Endpoints
    /// with neither are left out.
    async fn latest_measures(
        &self,
        tenant: TenantId,
        endpoints: &[EndpointId],
        since: Timestamp,
    ) -> Result<Vec<(EndpointId, LatestMeasures)>, RepoError>;

    /// The buckets of these endpoints that start in `range`, by endpoint and then time, only
    /// those with observations. Buckets the engine has not rolled up yet are computed from
    /// the rows below them and marked provisional.
    async fn buckets(
        &self,
        tenant: TenantId,
        endpoints: &[EndpointId],
        resolution: Resolution,
        range: TimeRange,
    ) -> Result<Vec<Bucket>, RepoError>;

    /// The worst status of each minute in `range` with a reload round in it, of these
    /// endpoints, for the overview's strips. Minutes the rollup has done are read from it; of
    /// the others only those from `raw_from` on are counted from the raw rounds, and older ones
    /// are left out, so a rollup that lags or never ran costs a read of a few minutes of rounds,
    /// never of the whole range.
    async fn strips(
        &self,
        tenant: TenantId,
        endpoints: &[EndpointId],
        range: TimeRange,
        raw_from: Timestamp,
    ) -> Result<Strips, RepoError>;

    /// Polls of an endpoint in `range`, newest first, after the cursor, at most `limit`.
    async fn polls(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        range: TimeRange,
        after: Option<PollCursor>,
        limit: u32,
    ) -> Result<Vec<PollRow>, RepoError>;

    /// Polls of an endpoint in `range` without their reads, newest first, at most `limit`: a
    /// timeline needs a round's status and counts, not its ladder and rendition records.
    async fn poll_summaries(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        range: TimeRange,
        limit: u32,
    ) -> Result<Vec<PollSummary>, RepoError>;

    /// The newest poll since `since`, and the newest one with a ladder read.
    async fn newest_polls(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        since: Timestamp,
    ) -> Result<(Option<PollRow>, Option<PollRow>), RepoError>;

    /// Samples of an endpoint in `range`, newest first, after the cursor, at most `limit`.
    async fn samples(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        range: TimeRange,
        after: Option<SampleCursor>,
        limit: u32,
    ) -> Result<Vec<SampleRow>, RepoError>;

    /// Status changes of an endpoint whose `at` is in `range`, newest first, after the
    /// cursor, at most `limit`.
    async fn changes(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        range: TimeRange,
        after: Option<ChangeCursor>,
        limit: u32,
    ) -> Result<Vec<ChangeRow>, RepoError>;

    /// For each status, the reason of the endpoint's latest change into it before `before`.
    async fn reasons_before(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        before: Timestamp,
    ) -> Result<Vec<(Status, String)>, RepoError>;
}

// --- live events ------------------------------------------------------------------------------

/// What an event says about an endpoint or a channel now: its status when the event was read,
/// which can already be past the change the event carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusNow {
    pub status: Status,
    pub since: Option<Timestamp>,
    /// As in [`ChannelStatusRow::version`] and [`EndpointStatusRow::version`]: the same
    /// numbers, so an event's view and a read's compare.
    pub version: i64,
}

/// A recorded status change with the state of its endpoint and channel when it was read: the
/// payload of a live event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEvent {
    pub tenant_id: TenantId,
    pub change: ChangeRow,
    pub endpoint: StatusNow,
    /// The endpoint's reason now.
    pub endpoint_reason: String,
    pub channel: StatusNow,
}

/// What moved a channel's status when no endpoint's status moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelChangeCause {
    /// One of its endpoints was deleted, and the others add up to another status.
    EndpointDeleted,
}

impl ChannelChangeCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EndpointDeleted => "endpoint_deleted",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        [Self::EndpointDeleted]
            .into_iter()
            .find(|cause| cause.as_str() == raw)
    }
}

/// A recorded change of a channel's status that no change of an endpoint's status caused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelChangeRow {
    /// A UUIDv7, taken when the change was recorded; also its event id.
    pub id: Uuid,
    pub channel_id: ChannelId,
    pub from: Status,
    pub to: Status,
    pub at: Timestamp,
    pub cause: ChannelChangeCause,
    /// The endpoint concerned: the one deleted.
    pub endpoint_id: Option<EndpointId>,
    pub recorded_at: Timestamp,
}

/// A recorded channel change with the channel's state when it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelEvent {
    pub tenant_id: TenantId,
    pub change: ChannelChangeRow,
    pub channel: StatusNow,
}

/// One live event: what the feed reads back and the fan-out hands to followers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedEvent {
    /// An endpoint's status changed (and its channel's may have with it).
    Status(StatusEvent),
    /// A channel's status changed on its own.
    Channel(ChannelEvent),
}

impl FeedEvent {
    /// Its change's id, which is also its event id.
    pub fn id(&self) -> Uuid {
        match self {
            Self::Status(event) => event.change.id,
            Self::Channel(event) => event.change.id,
        }
    }

    pub fn tenant(&self) -> TenantId {
        match self {
            Self::Status(event) => event.tenant_id,
            Self::Channel(event) => event.tenant_id,
        }
    }
}

impl From<StatusEvent> for FeedEvent {
    fn from(event: StatusEvent) -> Self {
        Self::Status(event)
    }
}

impl From<ChannelEvent> for FeedEvent {
    fn from(event: ChannelEvent) -> Self {
        Self::Channel(event)
    }
}

/// What a status listener heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Announcement {
    /// A status change was committed.
    Change { id: Uuid, tenant: TenantId },
    /// The connection was checked and is alive: every change committed before the check
    /// was announced already, in this batch or an earlier one.
    Alive,
    /// Changes may have been missed: an announcement could not be read. (A lost connection
    /// is an error instead: the listener is done, and the caller listens anew.)
    Missed,
}

/// A connection that hears status changes as they commit.
#[async_trait]
pub trait StatusListener: Send {
    /// What it heard next: at least one announcement, with any others already waiting.
    /// `Err` when the connection is gone for good; the caller opens a new listener.
    async fn next(&mut self) -> Result<Vec<Announcement>, RepoError>;
}

/// Whose changes a read of the feed returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedScope<'a> {
    /// One tenant's: a follower resuming. A request, so it reads on the shared pool.
    Tenant(TenantId),
    /// These tenants': a process's hub catching up for the tenants it has followers of, on
    /// connections of its own. Changes of a tenant nobody there follows are neither read nor
    /// counted toward a limit.
    Tenants(&'a [TenantId]),
}

/// The status changes as they happen, and as they were recorded: endpoint status changes and
/// channel changes alike, which share one sequence of ids.
#[async_trait]
pub trait StatusFeed: Send + Sync {
    /// Starts listening. Every change committed after this returns is announced on it.
    async fn listen(&self) -> Result<Box<dyn StatusListener>, RepoError>;

    /// The changes with these ids, as events, in id order. Ids that name no change are left
    /// out.
    async fn events(&self, ids: &[Uuid]) -> Result<Vec<FeedEvent>, RepoError>;

    /// The newest change of each endpoint and of each channel among those with an id of at
    /// least `from`, of the tenants `scope` names, in id order, at most `limit`.
    async fn events_since(
        &self,
        scope: FeedScope<'_>,
        from: Uuid,
        limit: u32,
    ) -> Result<Vec<FeedEvent>, RepoError>;
}
