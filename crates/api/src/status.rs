//! The status read routes: the overview, a channel's and an endpoint's status with the checks
//! behind it, an endpoint's history (timelines and status changes) and its request log (reload
//! rounds and segment downloads).

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::State;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stonefly_application::ports::{
    ChangeCursor, ChangeRow, ChangeSource, ChannelStatusRow, EndpointDetailRow, LatestMeasures,
    OverviewFilter, PageRequest, PollCursor, PollRow, SampleCursor, SampleRow, StatusCounts,
};
use stonefly_application::status::{
    ChannelDetail, ChannelOverview, EndpointDetail, EndpointOverview, Listed, Overview, Timeline,
    TimelineCell, TimelineResolution,
};
use stonefly_domain::monitoring::{ChannelId, EndpointId, LabelSelector};
use stonefly_domain::probe::{CheckResult, Level, Severity, Status};
use stonefly_domain::{ValidationError, ValidationErrors, Validator};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::{Authorized, ChannelsRead};
use crate::error::ApiError;
use crate::extract::{ApiPath, ApiQuery};
use crate::fields::{DEFAULT_LIMIT, MAX_LIMIT, labels_to, next_cursor, page_request};
use crate::problems::{GetProblems, HistoryProblems, ListProblems};
use crate::records::{self, FailureDto, LadderReadDto, RenditionReadDto, RequestRecordDto};
use crate::state::AppState;

/// A judged status. `down`: viewers cannot watch. `degraded`: viewers can watch, but some are
/// affected now or soon. `up`: no check that affects viewers finds anything (advisories may
/// stand). `unknown`: nothing to judge by (no recent reads, or not yet).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = Status)]
pub(crate) enum StatusDto {
    Up,
    Degraded,
    Down,
    Unknown,
}

impl From<Status> for StatusDto {
    fn from(status: Status) -> Self {
        match status {
            Status::Up => Self::Up,
            Status::Degraded => Self::Degraded,
            Status::Down => Self::Down,
            Status::Unknown => Self::Unknown,
        }
    }
}

/// What recorded a status change: ingestion of an agent's report, the engine finding the
/// reports had stopped (`staleness`), or an update of the endpoint's probe configuration (its
/// stream URL, format or probe profile), which starts its measurements afresh (`config`).
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = ChangeSource)]
pub(crate) enum ChangeSourceDto {
    Ingest,
    Staleness,
    Config,
}

impl From<ChangeSource> for ChangeSourceDto {
    fn from(source: ChangeSource) -> Self {
        match source {
            ChangeSource::Ingest => Self::Ingest,
            ChangeSource::Staleness => Self::Staleness,
            ChangeSource::Config => Self::Config,
        }
    }
}

/// A check's own measurement. What a `warn` or a `fail` does to the endpoint is the check's
/// `severity`.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = CheckLevel)]
pub(crate) enum LevelDto {
    Ok,
    Unknown,
    Warn,
    Fail,
}

impl From<Level> for LevelDto {
    fn from(level: Level) -> Self {
        match level {
            Level::Ok => Self::Ok,
            Level::Unknown => Self::Unknown,
            Level::Warn => Self::Warn,
            Level::Fail => Self::Fail,
        }
    }
}

/// The worst status a check's findings may cause. `down`: a `fail` makes the endpoint down
/// (viewers cannot watch), a `warn` degraded. `degraded`: a `fail` or a `warn` makes it degraded
/// (viewers can watch, but some are affected now or soon). `advisory`: worth knowing, harmless
/// to playback today; a `warn` or a `fail` is an advisory, which never changes the status, its
/// reason or its version, and never notifies.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = CheckSeverity)]
pub(crate) enum SeverityDto {
    Down,
    Degraded,
    Advisory,
}

impl From<Severity> for SeverityDto {
    fn from(severity: Severity) -> Self {
        match severity {
            Severity::Down => Self::Down,
            Severity::Degraded => Self::Degraded,
            Severity::Advisory => Self::Advisory,
        }
    }
}

impl From<SeverityDto> for Severity {
    fn from(severity: SeverityDto) -> Self {
        match severity {
            SeverityDto::Down => Self::Down,
            SeverityDto::Degraded => Self::Degraded,
            SeverityDto::Advisory => Self::Advisory,
        }
    }
}

fn millis(duration: Option<jiff::SignedDuration>) -> Option<i64> {
    duration.and_then(|d| i64::try_from(d.as_millis()).ok())
}

/// Channels at each status.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct StatusCountsDto {
    up: u64,
    degraded: u64,
    down: u64,
    unknown: u64,
}

impl From<StatusCounts> for StatusCountsDto {
    fn from(counts: StatusCounts) -> Self {
        Self {
            up: counts.up,
            degraded: counts.degraded,
            down: counts.down,
            unknown: counts.unknown,
        }
    }
}

/// An endpoint in the overview.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = EndpointOverview)]
pub(crate) struct EndpointOverviewDto {
    id: Uuid,
    name: String,
    /// A disabled endpoint is not probed; it stays `unknown`.
    enabled: bool,
    status: StatusDto,
    /// RFC 3339, UTC; null before the first judgement.
    #[schema(value_type = Option<String>, format = DateTime)]
    since: Option<Timestamp>,
    /// Why it has its status: the failing (or warning) check and its evidence.
    reason: String,
    /// Moves whenever `status`, `since` or `reason` moves, and only then. Views of an endpoint
    /// arrive from reads and from events in any order: show one only when its version is
    /// higher than the version shown (events carry the same numbers).
    version: i64,
    /// The newest reload round's distance behind the live edge, in milliseconds; null
    /// without a recent round or when the playlist has no timestamps.
    live_edge_lag_ms: Option<i64>,
    /// The newest timed segment download: its time over the segment's duration. Above 1 the
    /// stream downloads slower than it plays.
    speed_ratio: Option<f64>,
    /// The worst status of each minute of the last hour, oldest first; null for a minute
    /// without reload rounds, or one the rollup has not reached that is older than
    /// `strip_provisional_from`. The first cell starts at the overview's `strip_start`.
    strip: Vec<Option<StatusDto>>,
    /// Its active advisories: checks of `advisory` severity that warn or fail. They never
    /// change the status; the stream page lists them.
    advisory_count: u32,
}

impl From<EndpointOverview> for EndpointOverviewDto {
    fn from(endpoint: EndpointOverview) -> Self {
        let status = endpoint.status;
        Self {
            id: status.id.as_uuid(),
            name: status.name,
            enabled: status.enabled,
            status: status.status.into(),
            since: status.since,
            reason: status.reason,
            version: status.version,
            live_edge_lag_ms: millis(endpoint.measures.lag),
            speed_ratio: endpoint.measures.speed_ratio,
            strip: endpoint
                .strip
                .into_iter()
                .map(|cell| cell.map(StatusDto::from))
                .collect(),
            advisory_count: endpoint.advisory_count,
        }
    }
}

/// A channel in the overview: the worst status of its endpoints.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = ChannelOverview)]
pub(crate) struct ChannelOverviewDto {
    id: Uuid,
    name: String,
    labels: BTreeMap<String, String>,
    status: StatusDto,
    /// RFC 3339, UTC; null before the first judgement.
    #[schema(value_type = Option<String>, format = DateTime)]
    since: Option<Timestamp>,
    /// Moves whenever `status` or `since` moves, and only then. Views of a channel arrive
    /// from reads and from events in any order: show one only when its version is higher than
    /// the version shown (events carry the same numbers).
    version: i64,
    /// The worst endpoint's name and reason, `primary: playlist_stalled: ...`.
    reason: String,
    /// The active advisories of all its endpoints. They never change the status.
    advisory_count: u32,
    endpoints: Vec<EndpointOverviewDto>,
}

impl From<ChannelOverview> for ChannelOverviewDto {
    fn from(overview: ChannelOverview) -> Self {
        let channel = overview.channel;
        Self {
            id: channel.id.as_uuid(),
            name: channel.name,
            labels: labels_to(&channel.labels),
            status: channel.status.into(),
            since: channel.since,
            version: channel.version,
            reason: overview.reason,
            advisory_count: overview.advisory_count,
            endpoints: overview
                .endpoints
                .into_iter()
                .map(EndpointOverviewDto::from)
                .collect(),
        }
    }
}

/// One page of the overview: channels in creation order with their endpoints, and the
/// counts over every page.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = StatusOverview)]
pub(crate) struct OverviewResponse {
    /// When it was read, RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    as_of: Timestamp,
    /// Channels at each status over every page, with the label filter applied (the status
    /// filter is not, so the counts can serve as the filter's own buttons).
    counts: StatusCountsDto,
    /// The start of the first minute of every strip, RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    strip_start: Timestamp,
    /// From this minute on, RFC 3339, UTC, strip cells are counted from the raw rounds on this
    /// read and may still change. Before it every cell is final, or null where the minute
    /// rollup has not reached it: only the last five minutes are counted from the raw rounds,
    /// so a rollup that falls behind shows as empty cells, not as a slow overview.
    #[schema(value_type = String, format = DateTime)]
    strip_provisional_from: Timestamp,
    /// How far the minute rollup is behind `as_of`, in milliseconds: normally 2 to 3.5
    /// minutes (a minute is rolled up 2 minutes after it closes, every 30 seconds). Null
    /// before the rollup's first pass, when only the newest minutes of a strip have cells.
    rollup_lag_ms: Option<i64>,
    items: Vec<ChannelOverviewDto>,
    /// Pass as `cursor` for the next page; null on the last page.
    next_cursor: Option<String>,
}

impl From<Overview> for OverviewResponse {
    fn from(overview: Overview) -> Self {
        let next = stonefly_application::ports::Page::<()> {
            items: Vec::new(),
            next_after: overview.next_after,
        };
        Self {
            as_of: overview.as_of,
            counts: overview.counts.into(),
            strip_start: overview.strip_start,
            strip_provisional_from: overview.strip_provisional_from,
            rollup_lag_ms: millis(overview.rollup_lag),
            items: overview
                .channels
                .into_iter()
                .map(ChannelOverviewDto::from)
                .collect(),
            next_cursor: next_cursor(&next),
        }
    }
}

/// One check and its verdict.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = Check)]
pub(crate) struct CheckDto {
    /// `manifest_unreachable`, `playlist_stalled`, `live_edge`, `segment_slow` and so on.
    kind: String,
    level: LevelDto,
    /// What its `warn` or `fail` does to the endpoint, as it was judged.
    severity: SeverityDto,
    /// The evidence, in words.
    summary: String,
    /// The rendition it is about, when it is about one.
    rendition: Option<String>,
    /// Since when it has this level, RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    since: Timestamp,
}

impl From<CheckResult> for CheckDto {
    fn from(check: CheckResult) -> Self {
        Self {
            kind: check.kind.as_str().to_owned(),
            level: check.verdict.level.into(),
            severity: check.severity.into(),
            summary: check.verdict.summary,
            rendition: check.verdict.rendition.map(|key| key.as_str().to_owned()),
            since: check.since,
        }
    }
}

/// Which agent probes an endpoint.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct AssignmentDto {
    /// Null when no live agent can probe it; `unassigned_reason` says why.
    agent_id: Option<Uuid>,
    unassigned_reason: Option<String>,
    /// Moves on every reassignment; reports of an older generation are refused.
    generation: Option<i64>,
    /// RFC 3339, UTC.
    #[schema(value_type = Option<String>, format = DateTime)]
    since: Option<Timestamp>,
}

/// An endpoint's status now, with the checks behind it.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = EndpointCurrentStatus)]
pub(crate) struct EndpointCurrentDto {
    id: Uuid,
    channel_id: Uuid,
    name: String,
    enabled: bool,
    status: StatusDto,
    /// RFC 3339, UTC; null before the first judgement.
    #[schema(value_type = Option<String>, format = DateTime)]
    since: Option<Timestamp>,
    reason: String,
    /// Moves whenever `status`, `since` or `reason` moves, and only then. Views of an endpoint
    /// arrive from reads and from events in any order: show one only when its version is
    /// higher than the version shown (events carry the same numbers).
    version: i64,
    /// The newest observation judged, RFC 3339, UTC.
    #[schema(value_type = Option<String>, format = DateTime)]
    last_observation_at: Option<Timestamp>,
    /// Without a report by then the endpoint turns `unknown`, RFC 3339, UTC.
    #[schema(value_type = Option<String>, format = DateTime)]
    stale_after: Option<Timestamp>,
    /// Every check, in the order a reason is chosen.
    checks: Vec<CheckDto>,
    assignment: AssignmentDto,
    /// As in the overview.
    live_edge_lag_ms: Option<i64>,
    speed_ratio: Option<f64>,
}

impl EndpointCurrentDto {
    fn new(detail: EndpointDetailRow, measures: LatestMeasures) -> Self {
        let status = detail.status;
        Self {
            id: status.id.as_uuid(),
            channel_id: status.channel_id.as_uuid(),
            name: status.name,
            enabled: status.enabled,
            status: status.status.into(),
            since: status.since,
            reason: status.reason,
            version: status.version,
            last_observation_at: status.last_observation_at,
            stale_after: detail.stale_after,
            checks: detail.checks.into_iter().map(CheckDto::from).collect(),
            assignment: AssignmentDto {
                agent_id: status.agent.map(|agent| agent.as_uuid()),
                unassigned_reason: status.unassigned_reason,
                generation: detail.generation,
                since: detail.assigned_at,
            },
            live_edge_lag_ms: millis(measures.lag),
            speed_ratio: measures.speed_ratio,
        }
    }
}

/// A channel's status with every endpoint's checks.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = ChannelStatus)]
pub(crate) struct ChannelStatusResponse {
    id: Uuid,
    name: String,
    labels: BTreeMap<String, String>,
    status: StatusDto,
    /// RFC 3339, UTC; null before the first judgement.
    #[schema(value_type = Option<String>, format = DateTime)]
    since: Option<Timestamp>,
    /// Moves whenever `status` or `since` moves, and only then. Views of a channel arrive
    /// from reads and from events in any order: show one only when its version is higher than
    /// the version shown (events carry the same numbers).
    version: i64,
    reason: String,
    endpoints: Vec<EndpointCurrentDto>,
}

impl From<ChannelDetail> for ChannelStatusResponse {
    fn from(detail: ChannelDetail) -> Self {
        let ChannelStatusRow {
            id,
            name,
            labels,
            status,
            since,
            version,
        } = detail.channel;
        Self {
            id: id.as_uuid(),
            name,
            labels: labels_to(&labels),
            status: status.into(),
            since,
            version,
            reason: detail.reason,
            endpoints: detail
                .endpoints
                .into_iter()
                .map(|(endpoint, measures)| EndpointCurrentDto::new(endpoint, measures))
                .collect(),
        }
    }
}

/// One reload round: the renditions read in one go, and the status judged after it.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = Poll)]
pub(crate) struct PollDto {
    /// When the round started, RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    observed_at: Timestamp,
    agent_id: Uuid,
    generation: i64,
    /// The endpoint's status judged after this round.
    status: StatusDto,
    /// The furthest any rendition read was behind the live edge, in milliseconds.
    max_lag_ms: Option<i64>,
    failed_reads: i64,
    bytes: i64,
    /// The ladder (multivariant playlist) read of the round, when there was one.
    ladder: Option<LadderReadDto>,
    /// Each rendition read of the round.
    renditions: Vec<RenditionReadDto>,
}

impl From<PollRow> for PollDto {
    fn from(row: PollRow) -> Self {
        Self {
            observed_at: row.observed_at,
            agent_id: row.agent.as_uuid(),
            generation: row.generation,
            status: row.status.into(),
            max_lag_ms: millis(row.max_lag),
            failed_reads: row.failed_reads,
            bytes: row.bytes,
            ladder: row.ladder.and_then(records::ladder),
            renditions: row
                .renditions
                .into_iter()
                .filter_map(records::rendition)
                .collect(),
        }
    }
}

/// An endpoint's status now, its checks, and its newest reads.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = EndpointStatus)]
pub(crate) struct EndpointStatusResponse {
    #[serde(flatten)]
    current: EndpointCurrentDto,
    /// The newest reload round in the last five minutes, for the renditions table.
    newest_poll: Option<PollDto>,
    /// The newest round with a ladder read in the last five minutes.
    newest_ladder: Option<PollDto>,
}

impl From<EndpointDetail> for EndpointStatusResponse {
    fn from(detail: EndpointDetail) -> Self {
        Self {
            current: EndpointCurrentDto::new(detail.detail, detail.measures),
            newest_poll: detail.newest_poll.map(PollDto::from),
            newest_ladder: detail.newest_ladder.map(PollDto::from),
        }
    }
}

/// How finely a timeline is cut.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = TimelineResolution)]
pub(crate) enum ResolutionDto {
    /// One cell per reload round. At most 1 hour; default the last 30 minutes.
    Poll,
    /// One cell per minute. At most 48 hours; default the last 24.
    #[default]
    Minute,
    /// One cell per hour. At most 92 days; default the last 7.
    Hour,
}

impl From<ResolutionDto> for TimelineResolution {
    fn from(resolution: ResolutionDto) -> Self {
        match resolution {
            ResolutionDto::Poll => Self::Poll,
            ResolutionDto::Minute => Self::Minute,
            ResolutionDto::Hour => Self::Hour,
        }
    }
}

impl From<TimelineResolution> for ResolutionDto {
    fn from(resolution: TimelineResolution) -> Self {
        match resolution {
            TimelineResolution::Poll => Self::Poll,
            TimelineResolution::Minute => Self::Minute,
            TimelineResolution::Hour => Self::Hour,
        }
    }
}

/// One cell of a timeline.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = TimelineCell)]
pub(crate) struct TimelineCellDto {
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    start: Timestamp,
    /// The worst status judged in it; null when it holds only segment downloads.
    status: Option<StatusDto>,
    /// Why the endpoint entered that status: the reason of the latest change into it before
    /// the cell ends. Null when that change is older than the history read.
    reason: Option<String>,
    polls_up: i64,
    polls_degraded: i64,
    polls_down: i64,
    polls_unknown: i64,
    failed_reads: i64,
    samples: i64,
    failed_samples: i64,
    max_lag_ms: Option<i64>,
    max_speed_ratio: Option<f64>,
    bytes: i64,
    /// Still open: counted from what has arrived so far, and may grow.
    provisional: bool,
}

impl From<TimelineCell> for TimelineCellDto {
    fn from(cell: TimelineCell) -> Self {
        Self {
            start: cell.start,
            status: cell.status.map(StatusDto::from),
            reason: cell.reason,
            polls_up: cell.polls_up,
            polls_degraded: cell.polls_degraded,
            polls_down: cell.polls_down,
            polls_unknown: cell.polls_unknown,
            failed_reads: cell.failed_reads,
            samples: cell.samples,
            failed_samples: cell.failed_samples,
            max_lag_ms: millis(cell.max_lag),
            max_speed_ratio: cell.max_speed_ratio,
            bytes: cell.bytes,
            provisional: cell.provisional,
        }
    }
}

/// An endpoint's status over a range.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = Timeline)]
pub(crate) struct TimelineResponse {
    resolution: ResolutionDto,
    /// RFC 3339, UTC: the range is `[from, to)`.
    #[schema(value_type = String, format = DateTime)]
    from: Timestamp,
    #[schema(value_type = String, format = DateTime)]
    to: Timestamp,
    /// Oldest first; only cells with observations.
    cells: Vec<TimelineCellDto>,
    /// More rounds fell in the range than a timeline holds (3,600): the newest are kept.
    truncated: bool,
}

impl From<Timeline> for TimelineResponse {
    fn from(timeline: Timeline) -> Self {
        Self {
            resolution: timeline.resolution.into(),
            from: timeline.range.from,
            to: timeline.range.to,
            cells: timeline
                .cells
                .into_iter()
                .map(TimelineCellDto::from)
                .collect(),
            truncated: timeline.truncated,
        }
    }
}

/// A recorded status change.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = StatusChange)]
pub(crate) struct ChangeDto {
    id: Uuid,
    endpoint_id: Uuid,
    channel_id: Uuid,
    from: StatusDto,
    to: StatusDto,
    /// When it happened, RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    at: Timestamp,
    reason: String,
    source: ChangeSourceDto,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    recorded_at: Timestamp,
}

impl From<ChangeRow> for ChangeDto {
    fn from(row: ChangeRow) -> Self {
        Self {
            id: row.id,
            endpoint_id: row.endpoint_id.as_uuid(),
            channel_id: row.channel_id.as_uuid(),
            from: row.from.into(),
            to: row.to.into(),
            at: row.at,
            reason: row.reason,
            source: row.source.into(),
            recorded_at: row.recorded_at,
        }
    }
}

/// One timed segment download.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = Sample)]
pub(crate) struct SampleDto {
    /// When the download started, RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    observed_at: Timestamp,
    agent_id: Uuid,
    generation: i64,
    rendition: String,
    sequence: i64,
    segment_duration_ms: f64,
    /// Why it failed; null when it downloaded.
    failure: Option<FailureDto>,
    time_to_first_byte_ms: Option<f64>,
    total_ms: Option<f64>,
    bytes: i64,
    /// Download time over segment duration.
    speed_ratio: Option<f64>,
    /// The request behind it.
    request: Option<RequestRecordDto>,
}

impl From<SampleRow> for SampleDto {
    fn from(row: SampleRow) -> Self {
        Self {
            observed_at: row.observed_at,
            agent_id: row.agent.as_uuid(),
            generation: row.generation,
            rendition: row.rendition,
            sequence: row.sequence,
            segment_duration_ms: row.segment_duration_ms,
            failure: row.failure.and_then(records::failure),
            time_to_first_byte_ms: row.time_to_first_byte_ms,
            total_ms: row.total_ms,
            bytes: row.bytes,
            speed_ratio: row.speed_ratio,
            request: row.request.and_then(records::request),
        }
    }
}

/// A page of status changes, newest first.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct StatusChangePage {
    items: Vec<ChangeDto>,
    /// Pass as `cursor` for the next page; null on the last page.
    next_cursor: Option<String>,
}

/// A page of reload rounds, newest first.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct PollPage {
    items: Vec<PollDto>,
    /// Pass as `cursor` for the next page; null on the last page.
    next_cursor: Option<String>,
}

/// A page of segment downloads, newest first.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct SamplePage {
    items: Vec<SampleDto>,
    /// Pass as `cursor` for the next page; null on the last page.
    next_cursor: Option<String>,
}

// --- cursors ------------------------------------------------------------------------------------
//
// The history and the request log are read newest first on a time and the columns that break
// its ties, so their cursors carry all of them: `<microseconds>.<id>...`. Opaque to clients.

fn bad_cursor() -> ValidationError {
    ValidationError::new(
        "cursor",
        "is not a cursor this API issued; pass the next_cursor of the previous page",
    )
}

fn micros(at: Timestamp) -> i64 {
    at.as_microsecond()
}

fn from_micros(raw: &str) -> Option<Timestamp> {
    Timestamp::from_microsecond(raw.parse().ok()?).ok()
}

fn hex(raw: &str) -> String {
    raw.bytes().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(raw: &str) -> Option<String> {
    if !raw.len().is_multiple_of(2) {
        return None;
    }
    let bytes = (0..raw.len())
        .step_by(2)
        .map(|i| {
            raw.get(i..i + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        })
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

fn change_cursor(row: &ChangeRow) -> String {
    format!("{}.{}", micros(row.at), row.id.simple())
}

fn parse_change_cursor(raw: &str) -> Option<ChangeCursor> {
    let (at, id) = raw.split_once('.')?;
    Some(ChangeCursor {
        at: from_micros(at)?,
        id: Uuid::try_parse(id).ok()?,
    })
}

fn poll_cursor(row: &PollRow) -> String {
    format!(
        "{}.{}.{}",
        micros(row.observed_at),
        row.agent.as_uuid().simple(),
        row.generation
    )
}

fn parse_poll_cursor(raw: &str) -> Option<PollCursor> {
    let mut parts = raw.splitn(3, '.');
    Some(PollCursor {
        observed_at: from_micros(parts.next()?)?,
        agent: Uuid::try_parse(parts.next()?).ok()?,
        generation: parts.next()?.parse().ok()?,
    })
}

fn sample_cursor(row: &SampleRow) -> String {
    format!(
        "{}.{}.{}.{}",
        micros(row.observed_at),
        row.agent.as_uuid().simple(),
        row.sequence,
        hex(&row.rendition)
    )
}

fn parse_sample_cursor(raw: &str) -> Option<SampleCursor> {
    let mut parts = raw.splitn(4, '.');
    Some(SampleCursor {
        observed_at: from_micros(parts.next()?)?,
        agent: Uuid::try_parse(parts.next()?).ok()?,
        sequence: parts.next()?.parse().ok()?,
        rendition: unhex(parts.next()?)?,
    })
}

/// `limit` and `cursor` of a history list, checked together.
fn history_page<C>(
    limit: Option<u32>,
    cursor: Option<&str>,
    parse: impl Fn(&str) -> Option<C>,
) -> Result<(u32, Option<C>), ValidationErrors> {
    let mut v = Validator::default();
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    let limit = v.check(if (1..=MAX_LIMIT).contains(&limit) {
        Ok(limit)
    } else {
        Err(ValidationError::new(
            "limit",
            format!("must be 1 to {MAX_LIMIT}"),
        ))
    });
    let cursor = v.check(match cursor {
        None => Ok(None),
        Some(raw) => parse(raw).map(Some).ok_or_else(bad_cursor),
    });
    v.finish(|| Some((limit?, cursor?)))
}

fn listed_page<T, D>(
    listed: Listed<T>,
    cursor: impl Fn(&T) -> String,
    dto: impl Fn(T) -> D,
) -> (Vec<D>, Option<String>) {
    let next = if listed.more {
        listed.items.last().map(&cursor)
    } else {
        None
    };
    (listed.items.into_iter().map(dto).collect(), next)
}

// --- routes -------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct OverviewParams {
    /// Label selector: comma-separated `key=value` terms that must all match.
    labels: Option<String>,
    /// Only channels at these statuses, comma-separated: `down,degraded`.
    status: Option<String>,
    /// Page size, 1 to 200. Default 50.
    limit: Option<u32>,
    /// The `next_cursor` of the previous page.
    cursor: Option<String>,
}

fn parse_statuses(raw: &str) -> Result<Vec<Status>, ValidationError> {
    let mut statuses = Vec::new();
    for term in raw
        .split(',')
        .map(str::trim)
        .filter(|term| !term.is_empty())
    {
        let status = Status::ALL
            .into_iter()
            .find(|status| status.as_str() == term)
            .ok_or_else(|| {
                ValidationError::new("status", "each must be up, degraded, down or unknown")
            })?;
        if !statuses.contains(&status) {
            statuses.push(status);
        }
    }
    Ok(statuses)
}

impl OverviewParams {
    fn into_request(self) -> Result<(OverviewFilter, PageRequest), ValidationErrors> {
        let mut v = Validator::default();
        let labels = v.check(LabelSelector::parse(
            self.labels.as_deref().unwrap_or_default(),
        ));
        let statuses = v.check(parse_statuses(self.status.as_deref().unwrap_or_default()));
        let page = page_request(&mut v, self.limit, self.cursor.as_deref());
        v.finish(|| {
            Some((
                OverviewFilter {
                    labels: labels?,
                    statuses: statuses?,
                },
                page?,
            ))
        })
    }
}

/// Every channel with its status, why, and each endpoint's status, reason, live-edge lag,
/// speed ratio and the last hour minute by minute; and how many channels are at each status.
#[utoipa::path(
    get,
    path = "/status",
    tag = "status",
    operation_id = "getStatusOverview",
    params(OverviewParams),
    responses((status = 200, description = "One page of the overview", body = OverviewResponse), ListProblems)
)]
pub(crate) async fn overview(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsRead>,
    ApiQuery(params): ApiQuery<OverviewParams>,
) -> Result<Json<OverviewResponse>, ApiError> {
    let (filter, page) = params.into_request()?;
    let overview = state.status.overview(&actor, &filter, page).await?;
    Ok(Json(overview.into()))
}

/// A channel's status with every endpoint's checks.
#[utoipa::path(
    get,
    path = "/channels/{id}/status",
    tag = "status",
    operation_id = "getChannelStatus",
    params(("id" = Uuid, Path, description = "Channel id")),
    responses((status = 200, description = "The channel's status", body = ChannelStatusResponse), GetProblems)
)]
pub(crate) async fn channel_status(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsRead>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<ChannelStatusResponse>, ApiError> {
    let detail = state
        .status
        .channel(&actor, ChannelId::from_uuid(id))
        .await?;
    Ok(Json(detail.into()))
}

/// An endpoint's status, its checks with their evidence, and its newest reads.
#[utoipa::path(
    get,
    path = "/endpoints/{id}/status",
    tag = "status",
    operation_id = "getEndpointStatus",
    params(("id" = Uuid, Path, description = "Endpoint id")),
    responses((status = 200, description = "The endpoint's status", body = EndpointStatusResponse), GetProblems)
)]
pub(crate) async fn endpoint_status(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsRead>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<EndpointStatusResponse>, ApiError> {
    let detail = state
        .status
        .endpoint(&actor, EndpointId::from_uuid(id))
        .await?;
    Ok(Json(detail.into()))
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct TimelineParams {
    /// Default `minute`.
    resolution: Option<ResolutionDto>,
    /// RFC 3339. Default: the resolution's default span before `to`.
    #[param(value_type = Option<String>, format = DateTime)]
    from: Option<Timestamp>,
    /// RFC 3339. Default: now.
    #[param(value_type = Option<String>, format = DateTime)]
    to: Option<Timestamp>,
}

/// An endpoint's status over a range at poll, minute or hour resolution, each cell with the
/// reason behind its status.
#[utoipa::path(
    get,
    path = "/endpoints/{id}/timeline",
    tag = "status",
    operation_id = "getEndpointTimeline",
    params(("id" = Uuid, Path, description = "Endpoint id"), TimelineParams),
    responses((status = 200, description = "The timeline", body = TimelineResponse), HistoryProblems)
)]
pub(crate) async fn timeline(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsRead>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(params): ApiQuery<TimelineParams>,
) -> Result<Json<TimelineResponse>, ApiError> {
    let timeline = state
        .status
        .timeline(
            &actor,
            EndpointId::from_uuid(id),
            params.resolution.unwrap_or_default().into(),
            params.from,
            params.to,
        )
        .await?;
    Ok(Json(timeline.into()))
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct HistoryParams {
    /// RFC 3339. Default: a span before `to` (24 hours for status changes, 1 hour for the
    /// request log, which reaches back at most 48 hours).
    #[param(value_type = Option<String>, format = DateTime)]
    from: Option<Timestamp>,
    /// RFC 3339. Default: now.
    #[param(value_type = Option<String>, format = DateTime)]
    to: Option<Timestamp>,
    /// Page size, 1 to 200. Default 50.
    limit: Option<u32>,
    /// The `next_cursor` of the previous page.
    cursor: Option<String>,
}

/// An endpoint's status changes in a range, newest first.
#[utoipa::path(
    get,
    path = "/endpoints/{id}/status-changes",
    tag = "status",
    operation_id = "listEndpointStatusChanges",
    params(("id" = Uuid, Path, description = "Endpoint id"), HistoryParams),
    responses((status = 200, description = "One page of status changes", body = StatusChangePage), HistoryProblems)
)]
pub(crate) async fn status_changes(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsRead>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(params): ApiQuery<HistoryParams>,
) -> Result<Json<StatusChangePage>, ApiError> {
    let (limit, after) = history_page(params.limit, params.cursor.as_deref(), parse_change_cursor)?;
    let listed = state
        .status
        .changes(
            &actor,
            EndpointId::from_uuid(id),
            params.from,
            params.to,
            after,
            limit,
        )
        .await?;
    let (items, next_cursor) = listed_page(listed, change_cursor, ChangeDto::from);
    Ok(Json(StatusChangePage { items, next_cursor }))
}

/// The request log: an endpoint's reload rounds in a range, newest first, each with every
/// request it made.
#[utoipa::path(
    get,
    path = "/endpoints/{id}/polls",
    tag = "status",
    operation_id = "listEndpointPolls",
    params(("id" = Uuid, Path, description = "Endpoint id"), HistoryParams),
    responses((status = 200, description = "One page of reload rounds", body = PollPage), HistoryProblems)
)]
pub(crate) async fn polls(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsRead>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(params): ApiQuery<HistoryParams>,
) -> Result<Json<PollPage>, ApiError> {
    let (limit, after) = history_page(params.limit, params.cursor.as_deref(), parse_poll_cursor)?;
    let listed = state
        .status
        .polls(
            &actor,
            EndpointId::from_uuid(id),
            params.from,
            params.to,
            after,
            limit,
        )
        .await?;
    let (items, next_cursor) = listed_page(listed, poll_cursor, PollDto::from);
    Ok(Json(PollPage { items, next_cursor }))
}

/// The request log: an endpoint's timed segment downloads in a range, newest first.
#[utoipa::path(
    get,
    path = "/endpoints/{id}/samples",
    tag = "status",
    operation_id = "listEndpointSamples",
    params(("id" = Uuid, Path, description = "Endpoint id"), HistoryParams),
    responses((status = 200, description = "One page of segment downloads", body = SamplePage), HistoryProblems)
)]
pub(crate) async fn samples(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsRead>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(params): ApiQuery<HistoryParams>,
) -> Result<Json<SamplePage>, ApiError> {
    let (limit, after) = history_page(params.limit, params.cursor.as_deref(), parse_sample_cursor)?;
    let listed = state
        .status
        .samples(
            &actor,
            EndpointId::from_uuid(id),
            params.from,
            params.to,
            after,
            limit,
        )
        .await?;
    let (items, next_cursor) = listed_page(listed, sample_cursor, SampleDto::from);
    Ok(Json(SamplePage { items, next_cursor }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;

    #[test]
    fn cursors_round_trip_and_refuse_what_this_api_did_not_issue() {
        let at = Timestamp::constant(1_800_000_000, 123_456_000);
        let sample = parse_sample_cursor(&format!(
            "{}.{}.7.{}",
            micros(at),
            Uuid::from_u128(5).simple(),
            hex("video/720p.m3u8")
        ))
        .unwrap();
        assert_eq!(sample.observed_at, at);
        assert_eq!(sample.rendition, "video/720p.m3u8");
        assert_eq!(sample.sequence, 7);
        let poll = parse_poll_cursor(&format!("{}.{}.3", micros(at), Uuid::from_u128(5))).unwrap();
        assert_eq!((poll.observed_at, poll.generation), (at, 3));
        let change =
            parse_change_cursor(&format!("{}.{}", micros(at), Uuid::from_u128(9))).unwrap();
        assert_eq!(change.id, Uuid::from_u128(9));
        for bad in [
            "",
            "x",
            "1.2",
            "1.nope.3",
            "1.00000000000000000000000000000005.7.zz",
        ] {
            assert!(parse_sample_cursor(bad).is_none(), "{bad}");
            assert!(parse_poll_cursor(bad).is_none() || bad.is_empty(), "{bad}");
        }
        assert_eq!(unhex("e"), None);
    }

    #[test]
    fn statuses_parse_from_a_comma_separated_list() {
        assert_eq!(
            parse_statuses("down, degraded,down").unwrap(),
            [Status::Down, Status::Degraded]
        );
        assert!(parse_statuses("").unwrap().is_empty());
        assert_eq!(parse_statuses("red").unwrap_err().field, "status");
    }
}
