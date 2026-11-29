//! The status reads: the overview, a channel's and an endpoint's status with the checks behind
//! it, their history at three resolutions, and the request log.

use std::collections::HashMap;
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::identity::{Actor, Permission, TenantId};
use stonefly_domain::monitoring::{ChannelId, EndpointId};
use stonefly_domain::probe::{CheckResult, Status};
use stonefly_domain::{ValidationError, ValidationErrors};
use uuid::Uuid;

use super::timeline::{assign_reasons, worst_endpoint};
use crate::AppError;
use crate::monitoring::{RecordScrubber, Redactor};
use crate::ports::{
    Bucket, ChangeCursor, ChangeRow, ChannelRows, ChannelStatusRow, Clock, EndpointDetailRow,
    EndpointStatusRow, LatestMeasures, OverviewFilter, OverviewRows, Page, PageRequest, PollCursor,
    PollRow, PollSummary, Resolution, SampleCursor, SampleRow, StatusCounts, StatusStore,
    TimeRange,
};

/// Sizes and windows of the status reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusSettings {
    /// Minutes in the overview's status strip, the current one last.
    pub strip_minutes: u32,
    /// The newest minutes of the strip that are counted from the raw rounds when the rollup
    /// has not done them yet. Older minutes it has not done are shown empty: counting them
    /// would read up to an hour of rounds of every endpoint of a page on every read.
    pub strip_provisional_minutes: u32,
    /// The newest lag, speed ratio and reads shown must be at most this old: older ones
    /// describe a stream nobody is probing now.
    pub measures_window: SignedDuration,
    /// The most status changes read to give a timeline its reasons.
    pub max_timeline_changes: u32,
    /// The most polls a timeline at poll resolution holds.
    pub max_timeline_polls: u32,
}

impl Default for StatusSettings {
    fn default() -> Self {
        Self {
            strip_minutes: 60,
            // The rollup settles a minute 2 minutes after it closes and runs every 30 s, so the
            // minutes it has not done are normally the current one and the 2 or 3 before it.
            // Five leaves a missed pass or two of margin; beyond that the rollup is behind,
            // which the overview reports as its lag.
            strip_provisional_minutes: 5,
            measures_window: SignedDuration::from_mins(5),
            max_timeline_changes: 5_000,
            max_timeline_polls: 3_600,
        }
    }
}

/// One page of a list read newest first, and whether more follow.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed<T> {
    pub items: Vec<T>,
    pub more: bool,
}

impl<T> Listed<T> {
    /// `rows` were read with a limit one above `limit`: the extra row only says more follow.
    fn from_rows(mut rows: Vec<T>, limit: u32) -> Self {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let more = rows.len() > limit;
        rows.truncate(limit);
        Self { items: rows, more }
    }
}

/// An endpoint in the overview.
#[derive(Debug, Clone, PartialEq)]
pub struct EndpointOverview {
    pub status: EndpointStatusRow,
    pub measures: LatestMeasures,
    /// The worst status of each minute of the strip, oldest first; `None` for a minute
    /// without observations.
    pub strip: Vec<Option<Status>>,
    /// Its active advisories: results judged as advisories that warn or fail. A count only
    /// (decision D5): the stream page lists them, and nothing sorts or filters by it.
    pub advisory_count: u32,
}

/// A channel in the overview.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelOverview {
    pub channel: ChannelStatusRow,
    /// Why the channel has its status: its worst endpoint's name and reason.
    pub reason: String,
    /// The active advisories of all its endpoints.
    pub advisory_count: u32,
    pub endpoints: Vec<EndpointOverview>,
}

/// One page of the overview.
#[derive(Debug, Clone, PartialEq)]
pub struct Overview {
    pub as_of: Timestamp,
    /// Channels at each status, over every page.
    pub counts: StatusCounts,
    /// The first minute of every endpoint's strip.
    pub strip_start: Timestamp,
    /// From this minute on the strip is counted from the raw rounds on this read and may still
    /// change; before it, each minute is final, or empty where the rollup has not reached it.
    pub strip_provisional_from: Timestamp,
    /// How far the minute rollup is behind `as_of`; `None` before its first pass.
    pub rollup_lag: Option<SignedDuration>,
    pub channels: Vec<ChannelOverview>,
    pub next_after: Option<Uuid>,
}

/// An endpoint with its checks and newest measurements.
#[derive(Debug, Clone, PartialEq)]
pub struct EndpointDetail {
    pub detail: EndpointDetailRow,
    pub measures: LatestMeasures,
    /// The newest reload round, for the renditions it read; `None` when there was none
    /// within the measures window.
    pub newest_poll: Option<PollRow>,
    /// The newest round with a ladder read.
    pub newest_ladder: Option<PollRow>,
}

/// A channel with every endpoint's checks.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelDetail {
    pub channel: ChannelStatusRow,
    pub reason: String,
    pub endpoints: Vec<(EndpointDetailRow, LatestMeasures)>,
}

/// How finely a timeline is cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineResolution {
    /// One cell per reload round.
    Poll,
    Minute,
    Hour,
}

impl TimelineResolution {
    fn default_span(self) -> SignedDuration {
        match self {
            Self::Poll => SignedDuration::from_mins(30),
            Self::Minute => SignedDuration::from_hours(24),
            Self::Hour => SignedDuration::from_hours(24 * 7),
        }
    }

    fn max_span(self) -> SignedDuration {
        match self {
            Self::Poll => SignedDuration::from_hours(1),
            Self::Minute => SignedDuration::from_hours(48),
            Self::Hour => SignedDuration::from_hours(24 * 92),
        }
    }
}

/// One cell of a timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineCell {
    pub start: Timestamp,
    /// The worst status judged in it; `None` when nothing was observed.
    pub status: Option<Status>,
    /// Why the endpoint entered that status: the reason of the latest change into it before
    /// the cell ends. `None` when that change is older than what was read.
    pub reason: Option<String>,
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
    pub provisional: bool,
}

/// An endpoint's status over a range.
#[derive(Debug, Clone, PartialEq)]
pub struct Timeline {
    pub resolution: TimelineResolution,
    pub range: TimeRange,
    /// Oldest first; only cells with observations.
    pub cells: Vec<TimelineCell>,
    /// More polls fell in the range than a timeline holds: the newest are kept.
    pub truncated: bool,
}

/// How long the request log looks back by default, and at most (raw observations are kept 48
/// hours).
const LOG_DEFAULT_SPAN: SignedDuration = SignedDuration::from_hours(1);
const LOG_MAX_SPAN: SignedDuration = SignedDuration::from_hours(48);
/// How far back the status changes are listed by default.
const CHANGES_DEFAULT_SPAN: SignedDuration = SignedDuration::from_hours(24);

pub struct StatusService {
    store: Arc<dyn StatusStore>,
    /// Scrubs the endpoint's secret values from the agents' records before they are returned.
    scrubber: Arc<RecordScrubber>,
    clock: Arc<dyn Clock>,
    settings: StatusSettings,
}

impl std::fmt::Debug for StatusService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatusService")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

fn floor_minute(at: Timestamp) -> Timestamp {
    let seconds = at.as_second();
    Timestamp::from_second(seconds - seconds.rem_euclid(60)).unwrap_or(at)
}

fn minutes(n: u32) -> SignedDuration {
    SignedDuration::from_mins(i64::from(n))
}

/// A span in words, for a range error.
fn span_words(span: SignedDuration) -> String {
    let minutes = span.as_secs() / 60;
    let (n, unit) = if minutes % (24 * 60) == 0 {
        (minutes / (24 * 60), "day")
    } else if minutes % 60 == 0 {
        (minutes / 60, "hour")
    } else {
        (minutes, "minute")
    };
    if n == 1 {
        format!("1 {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

/// `[from, to)` from what the caller sent: `to` defaults to now, `from` to `default` before
/// `to`, and the range must be positive and at most `max`.
fn time_range(
    from: Option<Timestamp>,
    to: Option<Timestamp>,
    now: Timestamp,
    default: SignedDuration,
    max: Option<SignedDuration>,
) -> Result<TimeRange, ValidationErrors> {
    let to = to.unwrap_or(now);
    let from = from.unwrap_or_else(|| to.checked_sub(default).unwrap_or(to));
    if from >= to {
        return Err(ValidationError::new("from", "must be before to").into());
    }
    if let Some(max) = max
        && to.duration_since(from) > max
    {
        return Err(ValidationError::new(
            "from",
            format!(
                "the range from from to to can be at most {}",
                span_words(max)
            ),
        )
        .into());
    }
    Ok(TimeRange { from, to })
}

/// How many of `checks` are active advisories.
fn advisories(checks: &[CheckResult]) -> u32 {
    let count = checks.iter().filter(|check| check.is_advisory()).count();
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Why a channel has its status: its worst endpoint's name and reason.
fn reason_of(endpoints: &[EndpointStatusRow]) -> String {
    worst_endpoint(endpoints).map_or_else(
        || "no endpoints".to_owned(),
        |endpoint| format!("{}: {}", endpoint.name, endpoint.reason),
    )
}

impl StatusService {
    pub fn new(
        store: Arc<dyn StatusStore>,
        scrubber: Arc<RecordScrubber>,
        clock: Arc<dyn Clock>,
        settings: StatusSettings,
    ) -> Self {
        Self {
            store,
            scrubber,
            clock,
            settings,
        }
    }

    /// The redactor of the endpoint's auth profile, for its records.
    async fn redactor(
        &self,
        tenant: TenantId,
        endpoint: &EndpointDetailRow,
    ) -> Result<Redactor, AppError> {
        self.scrubber
            .redactor(tenant, endpoint.auth_profile_id)
            .await
    }

    fn tenant(actor: &Actor) -> Result<TenantId, AppError> {
        actor.require(Permission::ChannelsRead)?;
        Ok(actor.tenant())
    }

    fn since(&self, now: Timestamp) -> Timestamp {
        now.checked_sub(self.settings.measures_window)
            .unwrap_or(now)
    }

    async fn measures(
        &self,
        tenant: TenantId,
        endpoints: &[EndpointId],
        now: Timestamp,
    ) -> Result<HashMap<EndpointId, LatestMeasures>, AppError> {
        if endpoints.is_empty() {
            return Ok(HashMap::new());
        }
        Ok(self
            .store
            .latest_measures(tenant, endpoints, self.since(now))
            .await?
            .into_iter()
            .collect())
    }

    /// One page of channels with their status, why, and each endpoint's status, newest lag,
    /// speed ratio and status strip; and how many channels are at each status over all pages.
    pub async fn overview(
        &self,
        actor: &Actor,
        filter: &OverviewFilter,
        page: PageRequest,
    ) -> Result<Overview, AppError> {
        let tenant = Self::tenant(actor)?;
        let now = self.clock.now();
        // One snapshot: read apart, a change committed between the reads would be in the
        // counts and not in the rows ("Down 2" beside one down channel), and the console's
        // events would then move the counts once more.
        let OverviewRows {
            channels: Page { items, next_after },
            counts,
            endpoints,
        } = self.store.overview(tenant, filter, page).await?;
        let endpoint_ids: Vec<EndpointId> = endpoints.iter().map(|e| e.status.id).collect();
        let measures = self.measures(tenant, &endpoint_ids, now).await?;

        let strip_len = self.settings.strip_minutes.max(1);
        let strip_end = floor_minute(now).checked_add(minutes(1)).unwrap_or(now);
        let strip_start = strip_end.checked_sub(minutes(strip_len)).unwrap_or(now);
        let raw_from = strip_end
            .checked_sub(minutes(self.settings.strip_provisional_minutes))
            .unwrap_or(strip_start)
            .max(strip_start);
        // Read even for a page without endpoints, for the rollup's progress.
        let read = self
            .store
            .strips(
                tenant,
                &endpoint_ids,
                TimeRange {
                    from: strip_start,
                    to: strip_end,
                },
                raw_from,
            )
            .await?;
        let rolled_up_to = read.rolled_up_to;
        let mut strips: HashMap<EndpointId, Vec<Option<Status>>> = HashMap::new();
        let cells = usize::try_from(strip_len).unwrap_or(usize::MAX);
        for cell in read.cells {
            let index = cell.minute.duration_since(strip_start).as_secs() / 60;
            let Ok(index) = usize::try_from(index) else {
                continue;
            };
            if let Some(slot) = strips
                .entry(cell.endpoint)
                .or_insert_with(|| vec![None; cells])
                .get_mut(index)
            {
                *slot = Some(cell.worst);
            }
        }
        let strip_provisional_from = rolled_up_to
            .map_or(raw_from, |done| done.max(raw_from))
            .clamp(strip_start, strip_end);

        let mut by_channel: HashMap<ChannelId, Vec<EndpointOverview>> = HashMap::new();
        for endpoint in endpoints {
            let id = endpoint.status.id;
            by_channel
                .entry(endpoint.status.channel_id)
                .or_default()
                .push(EndpointOverview {
                    measures: measures.get(&id).copied().unwrap_or_default(),
                    strip: strips.remove(&id).unwrap_or_else(|| {
                        vec![None; usize::try_from(strip_len).unwrap_or(usize::MAX)]
                    }),
                    advisory_count: advisories(&endpoint.checks),
                    status: endpoint.status,
                });
        }
        let channels = items
            .into_iter()
            .map(|channel| {
                let endpoints = by_channel.remove(&channel.id).unwrap_or_default();
                let rows: Vec<EndpointStatusRow> =
                    endpoints.iter().map(|e| e.status.clone()).collect();
                ChannelOverview {
                    reason: reason_of(&rows),
                    advisory_count: endpoints
                        .iter()
                        .fold(0, |count, e| count.saturating_add(e.advisory_count)),
                    channel,
                    endpoints,
                }
            })
            .collect();
        Ok(Overview {
            as_of: now,
            counts,
            strip_start,
            strip_provisional_from,
            rollup_lag: rolled_up_to.map(|done| now.duration_since(done)),
            channels,
            next_after,
        })
    }

    /// A channel's status with every endpoint's checks.
    pub async fn channel(&self, actor: &Actor, id: ChannelId) -> Result<ChannelDetail, AppError> {
        let tenant = Self::tenant(actor)?;
        let now = self.clock.now();
        // One snapshot, so the channel's status and its endpoints' agree.
        let ChannelRows { channel, endpoints } = self
            .store
            .channel(tenant, id)
            .await?
            .ok_or(AppError::NotFound { entity: "channel" })?;
        let ids: Vec<EndpointId> = endpoints.iter().map(|e| e.status.id).collect();
        let mut measures = self.measures(tenant, &ids, now).await?;
        let rows: Vec<EndpointStatusRow> = endpoints.iter().map(|e| e.status.clone()).collect();
        Ok(ChannelDetail {
            reason: reason_of(&rows),
            channel,
            endpoints: endpoints
                .into_iter()
                .map(|detail| {
                    let measured = measures.remove(&detail.status.id).unwrap_or_default();
                    (detail, measured)
                })
                .collect(),
        })
    }

    async fn find(&self, tenant: TenantId, id: EndpointId) -> Result<EndpointDetailRow, AppError> {
        self.store
            .endpoint(tenant, id)
            .await?
            .ok_or(AppError::NotFound { entity: "endpoint" })
    }

    /// An endpoint's status, checks, newest measurements and newest reads.
    pub async fn endpoint(
        &self,
        actor: &Actor,
        id: EndpointId,
    ) -> Result<EndpointDetail, AppError> {
        let tenant = Self::tenant(actor)?;
        let now = self.clock.now();
        let detail = self.find(tenant, id).await?;
        let measures = self
            .measures(tenant, &[id], now)
            .await?
            .remove(&id)
            .unwrap_or_default();
        let (mut newest_poll, mut newest_ladder) =
            self.store.newest_polls(tenant, id, self.since(now)).await?;
        let redactor = self.redactor(tenant, &detail).await?;
        for poll in newest_poll.iter_mut().chain(newest_ladder.iter_mut()) {
            scrub_poll(&redactor, poll);
        }
        Ok(EndpointDetail {
            detail,
            measures,
            newest_poll,
            newest_ladder,
        })
    }

    /// An endpoint's status changes in a range (by default the last 24 hours), newest first.
    pub async fn changes(
        &self,
        actor: &Actor,
        id: EndpointId,
        from: Option<Timestamp>,
        to: Option<Timestamp>,
        after: Option<ChangeCursor>,
        limit: u32,
    ) -> Result<Listed<ChangeRow>, AppError> {
        let tenant = Self::tenant(actor)?;
        let range = time_range(from, to, self.clock.now(), CHANGES_DEFAULT_SPAN, None)?;
        self.find(tenant, id).await?;
        let rows = self
            .store
            .changes(tenant, id, range, after, limit.saturating_add(1))
            .await?;
        Ok(Listed::from_rows(rows, limit))
    }

    /// An endpoint's reload rounds in a range (by default the last hour), newest first.
    pub async fn polls(
        &self,
        actor: &Actor,
        id: EndpointId,
        from: Option<Timestamp>,
        to: Option<Timestamp>,
        after: Option<PollCursor>,
        limit: u32,
    ) -> Result<Listed<PollRow>, AppError> {
        let tenant = Self::tenant(actor)?;
        let range = time_range(
            from,
            to,
            self.clock.now(),
            LOG_DEFAULT_SPAN,
            Some(LOG_MAX_SPAN),
        )?;
        let endpoint = self.find(tenant, id).await?;
        let mut rows = self
            .store
            .polls(tenant, id, range, after, limit.saturating_add(1))
            .await?;
        let redactor = self.redactor(tenant, &endpoint).await?;
        for row in &mut rows {
            scrub_poll(&redactor, row);
        }
        Ok(Listed::from_rows(rows, limit))
    }

    /// An endpoint's timed segment downloads in a range (by default the last hour), newest
    /// first.
    pub async fn samples(
        &self,
        actor: &Actor,
        id: EndpointId,
        from: Option<Timestamp>,
        to: Option<Timestamp>,
        after: Option<SampleCursor>,
        limit: u32,
    ) -> Result<Listed<SampleRow>, AppError> {
        let tenant = Self::tenant(actor)?;
        let range = time_range(
            from,
            to,
            self.clock.now(),
            LOG_DEFAULT_SPAN,
            Some(LOG_MAX_SPAN),
        )?;
        let endpoint = self.find(tenant, id).await?;
        let mut rows = self
            .store
            .samples(tenant, id, range, after, limit.saturating_add(1))
            .await?;
        let redactor = self.redactor(tenant, &endpoint).await?;
        for row in &mut rows {
            for record in row.failure.iter_mut().chain(row.request.iter_mut()) {
                redactor.scrub(record);
            }
        }
        Ok(Listed::from_rows(rows, limit))
    }

    /// An endpoint's status over a range at a resolution, each cell with the reason behind its
    /// status. Defaults: the last 30 minutes of polls, 24 hours of minutes, 7 days of hours;
    /// at most 1 hour, 48 hours and 92 days.
    pub async fn timeline(
        &self,
        actor: &Actor,
        id: EndpointId,
        resolution: TimelineResolution,
        from: Option<Timestamp>,
        to: Option<Timestamp>,
    ) -> Result<Timeline, AppError> {
        let tenant = Self::tenant(actor)?;
        let range = time_range(
            from,
            to,
            self.clock.now(),
            resolution.default_span(),
            Some(resolution.max_span()),
        )?;
        self.find(tenant, id).await?;
        let (mut cells, truncated) = match resolution {
            TimelineResolution::Poll => {
                let cap = self.settings.max_timeline_polls;
                // The rounds' status and counts only: up to 3,601 rounds, whose reads are not
                // shown here.
                let mut polls = self
                    .store
                    .poll_summaries(tenant, id, range, cap.saturating_add(1))
                    .await?;
                let truncated = polls.len() > usize::try_from(cap).unwrap_or(usize::MAX);
                polls.truncate(usize::try_from(cap).unwrap_or(usize::MAX));
                polls.reverse();
                (polls.iter().map(poll_cell).collect::<Vec<_>>(), truncated)
            }
            TimelineResolution::Minute | TimelineResolution::Hour => {
                let rollup = if resolution == TimelineResolution::Minute {
                    Resolution::Minute
                } else {
                    Resolution::Hour
                };
                let buckets = self.store.buckets(tenant, &[id], rollup, range).await?;
                (buckets.into_iter().map(bucket_cell).collect(), false)
            }
        };
        let step = match resolution {
            TimelineResolution::Poll => None,
            TimelineResolution::Minute => Some(SignedDuration::from_mins(1)),
            TimelineResolution::Hour => Some(SignedDuration::from_hours(1)),
        };
        // A cell ends where its bucket does; a poll where the next round starts.
        let ends: Vec<(Timestamp, Option<Status>)> = cells
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                let end = match step {
                    Some(step) => cell.start.checked_add(step).unwrap_or(cell.start),
                    None => cells
                        .get(index + 1)
                        .map_or(range.to.max(cell.start), |next| next.start),
                };
                (end, cell.status)
            })
            .collect();
        let cap = self.settings.max_timeline_changes;
        let mut changes = self
            .store
            .changes(tenant, id, range, None, cap.saturating_add(1))
            .await?;
        let complete = changes.len() <= usize::try_from(cap).unwrap_or(usize::MAX);
        changes.truncate(usize::try_from(cap).unwrap_or(usize::MAX));
        changes.reverse();
        let seed = if complete {
            Some(self.store.reasons_before(tenant, id, range.from).await?)
        } else {
            None
        };
        let reasons = assign_reasons(&ends, &changes, seed.as_deref());
        for (cell, reason) in cells.iter_mut().zip(reasons) {
            cell.reason = reason;
        }
        Ok(Timeline {
            resolution,
            range,
            cells,
            truncated,
        })
    }
}

/// Every record of a round: its ladder read and each rendition read.
fn scrub_poll(redactor: &Redactor, poll: &mut PollRow) {
    for record in poll.ladder.iter_mut().chain(poll.renditions.iter_mut()) {
        redactor.scrub(record);
    }
}

fn poll_cell(poll: &PollSummary) -> TimelineCell {
    let one = |status: Status| i64::from(poll.status == status);
    TimelineCell {
        start: poll.observed_at,
        status: Some(poll.status),
        reason: None,
        polls_up: one(Status::Up),
        polls_degraded: one(Status::Degraded),
        polls_down: one(Status::Down),
        polls_unknown: one(Status::Unknown),
        failed_reads: poll.failed_reads,
        samples: 0,
        failed_samples: 0,
        max_lag: poll.max_lag,
        max_speed_ratio: None,
        bytes: poll.bytes,
        provisional: false,
    }
}

fn bucket_cell(bucket: Bucket) -> TimelineCell {
    TimelineCell {
        start: bucket.start,
        status: bucket.worst,
        reason: None,
        polls_up: bucket.polls_up,
        polls_degraded: bucket.polls_degraded,
        polls_down: bucket.polls_down,
        polls_unknown: bucket.polls_unknown,
        failed_reads: bucket.failed_reads,
        samples: bucket.samples,
        failed_samples: bucket.failed_samples,
        max_lag: bucket.max_lag,
        max_speed_ratio: bucket.max_speed_ratio,
        bytes: bucket.bytes,
        provisional: bucket.provisional,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::constant(1_800_000_000, 0) + SignedDuration::from_secs(seconds)
    }

    #[test]
    fn a_range_defaults_to_the_span_before_now_and_is_bounded() {
        let now = at(10_000);
        let span = SignedDuration::from_hours(1);
        assert_eq!(
            time_range(None, None, now, span, None).unwrap(),
            TimeRange {
                from: at(10_000 - 3_600),
                to: now
            }
        );
        assert_eq!(
            time_range(Some(at(0)), Some(at(60)), now, span, Some(span)).unwrap(),
            TimeRange {
                from: at(0),
                to: at(60)
            }
        );
        let backwards = time_range(Some(at(60)), Some(at(60)), now, span, None).unwrap_err();
        assert_eq!(backwards.as_slice()[0].field, "from");
        let too_long = time_range(Some(at(0)), Some(at(7_201)), now, span, Some(span)).unwrap_err();
        assert_eq!(
            too_long.as_slice()[0].reason,
            "the range from from to to can be at most 1 hour"
        );
        assert_eq!(span_words(SignedDuration::from_hours(48)), "2 days");
        assert_eq!(span_words(SignedDuration::from_hours(5)), "5 hours");
        assert_eq!(span_words(SignedDuration::from_mins(90)), "90 minutes");
    }
}
