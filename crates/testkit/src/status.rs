//! The status reads and the live status feed in memory. The store answers from rows a test
//! puts in, filtered and ordered as the PostgreSQL adapter's queries do; the feed keeps the
//! committed changes and announces them to its listeners, and a test can lose an
//! announcement or cut the listening connection to see that nothing is missed.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use jiff::Timestamp;
use stonefly_application::ports::{
    Announcement, Bucket, ChangeCursor, ChangeRow, ChannelRows, ChannelStatusRow,
    EndpointDetailRow, FeedEvent, FeedScope, LatestMeasures, OverviewFilter, OverviewRows, Page,
    PageRequest, PollCursor, PollRow, PollSummary, RepoError, Resolution, SampleCursor, SampleRow,
    StatusCounts, StatusFeed, StatusListener, StatusStore, StripCell, Strips, TimeRange,
};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{ChannelId, EndpointId};
use stonefly_domain::probe::{Level, Status};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{lock, unavailable};

#[derive(Debug, Default)]
struct Data {
    channels: BTreeMap<Uuid, (TenantId, ChannelStatusRow)>,
    endpoints: BTreeMap<Uuid, (TenantId, EndpointDetailRow)>,
    measures: BTreeMap<Uuid, (Timestamp, LatestMeasures)>,
    buckets: Vec<(TenantId, Resolution, Bucket)>,
    polls: Vec<(TenantId, EndpointId, PollRow)>,
    samples: Vec<(TenantId, EndpointId, SampleRow)>,
    changes: Vec<(TenantId, ChangeRow)>,
    /// How far the minute rollup has got: minute buckets before it are rolled up.
    rolled_up_to: Option<Timestamp>,
}

#[derive(Debug)]
pub struct InMemoryStatusStore {
    data: Mutex<Data>,
    available: Mutex<bool>,
    /// Reads of polls with their ladder and rendition records.
    full_poll_reads: AtomicUsize,
}

impl Default for InMemoryStatusStore {
    fn default() -> Self {
        Self {
            data: Mutex::new(Data::default()),
            available: Mutex::new(true),
            full_poll_reads: AtomicUsize::new(0),
        }
    }
}

impl InMemoryStatusStore {
    pub fn set_available(&self, available: bool) {
        *lock(&self.available) = available;
    }

    /// How many reads asked for polls with their records (`polls`), which a reader that needs
    /// only the rounds' status should not.
    pub fn full_poll_reads(&self) -> usize {
        self.full_poll_reads.load(Ordering::SeqCst)
    }

    fn check(&self) -> Result<(), RepoError> {
        if *lock(&self.available) {
            Ok(())
        } else {
            Err(unavailable())
        }
    }

    pub fn add_channel(&self, tenant: TenantId, row: ChannelStatusRow) {
        lock(&self.data)
            .channels
            .insert(row.id.as_uuid(), (tenant, row));
    }

    pub fn add_endpoint(&self, tenant: TenantId, row: EndpointDetailRow) {
        lock(&self.data)
            .endpoints
            .insert(row.status.id.as_uuid(), (tenant, row));
    }

    /// The newest lag and speed ratio of an endpoint, observed at `at`.
    pub fn set_measures(&self, endpoint: EndpointId, at: Timestamp, measures: LatestMeasures) {
        lock(&self.data)
            .measures
            .insert(endpoint.as_uuid(), (at, measures));
    }

    pub fn add_bucket(&self, tenant: TenantId, resolution: Resolution, bucket: Bucket) {
        lock(&self.data).buckets.push((tenant, resolution, bucket));
    }

    pub fn add_poll(&self, tenant: TenantId, endpoint: EndpointId, row: PollRow) {
        lock(&self.data).polls.push((tenant, endpoint, row));
    }

    pub fn add_sample(&self, tenant: TenantId, endpoint: EndpointId, row: SampleRow) {
        lock(&self.data).samples.push((tenant, endpoint, row));
    }

    pub fn add_change(&self, tenant: TenantId, row: ChangeRow) {
        lock(&self.data).changes.push((tenant, row));
    }

    /// Sets how far the minute rollup has got; `None` (the default) before its first pass.
    /// The strips read minute buckets before it as rolled up and count newer ones only from
    /// the raw rounds' window on, as the PostgreSQL adapter does.
    pub fn set_rolled_up_to(&self, done: Option<Timestamp>) {
        lock(&self.data).rolled_up_to = done;
    }
}

/// `rows` fetched with one more than the page holds, as the adapters fetch them.
fn page<T>(rows: impl Iterator<Item = (Uuid, T)>, request: PageRequest) -> Page<T> {
    let limit = usize::try_from(request.limit).unwrap_or(usize::MAX);
    let mut items: Vec<(Uuid, T)> = rows
        .filter(|(id, _)| request.after.is_none_or(|after| *id > after))
        .take(limit.saturating_add(1))
        .collect();
    let more = items.len() > limit;
    items.truncate(limit);
    let next_after = if more {
        items.last().map(|(id, _)| *id)
    } else {
        None
    };
    Page {
        items: items.into_iter().map(|(_, item)| item).collect(),
        next_after,
    }
}

/// The tenant's endpoints of these channels, by channel and then id, with their checks when
/// `with_checks`, as the PostgreSQL adapter reads them.
fn endpoints_of(
    data: &Data,
    tenant: TenantId,
    channels: &[ChannelId],
    with_checks: bool,
) -> Vec<EndpointDetailRow> {
    let mut rows: Vec<EndpointDetailRow> = data
        .endpoints
        .values()
        .filter(|(owner, row)| *owner == tenant && channels.contains(&row.status.channel_id))
        .map(|(_, row)| {
            let mut row = row.clone();
            if !with_checks {
                row.checks
                    .retain(|check| matches!(check.verdict.level, Level::Warn | Level::Fail));
            }
            row
        })
        .collect();
    rows.sort_by_key(|row| (row.status.channel_id.as_uuid(), row.status.id.as_uuid()));
    rows
}

fn within(range: TimeRange, at: Timestamp) -> bool {
    range.from <= at && at < range.to
}

fn limited<T>(rows: Vec<T>, limit: u32) -> Vec<T> {
    rows.into_iter()
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .collect()
}

#[async_trait]
impl StatusStore for InMemoryStatusStore {
    /// One lock for every part, so they are one snapshot as PostgreSQL's are.
    async fn overview(
        &self,
        tenant: TenantId,
        filter: &OverviewFilter,
        request: PageRequest,
    ) -> Result<OverviewRows, RepoError> {
        self.check()?;
        let data = lock(&self.data);
        let channels = page(
            data.channels
                .iter()
                .filter(|(_, (owner, row))| {
                    *owner == tenant
                        && row.labels.matches(&filter.labels)
                        && (filter.statuses.is_empty() || filter.statuses.contains(&row.status))
                })
                .map(|(id, (_, row))| (*id, row.clone())),
            request,
        );
        let mut counts = StatusCounts::default();
        for (owner, row) in data.channels.values() {
            if *owner == tenant && row.labels.matches(&filter.labels) {
                counts.add(row.status, 1);
            }
        }
        let ids: Vec<ChannelId> = channels.items.iter().map(|channel| channel.id).collect();
        let endpoints = endpoints_of(&data, tenant, &ids, false);
        Ok(OverviewRows {
            channels,
            counts,
            endpoints,
        })
    }

    async fn channel(
        &self,
        tenant: TenantId,
        id: ChannelId,
    ) -> Result<Option<ChannelRows>, RepoError> {
        self.check()?;
        let data = lock(&self.data);
        Ok(data
            .channels
            .get(&id.as_uuid())
            .filter(|(owner, _)| *owner == tenant)
            .map(|(_, row)| ChannelRows {
                channel: row.clone(),
                endpoints: endpoints_of(&data, tenant, &[id], true),
            }))
    }

    async fn endpoint(
        &self,
        tenant: TenantId,
        id: EndpointId,
    ) -> Result<Option<EndpointDetailRow>, RepoError> {
        self.check()?;
        Ok(lock(&self.data)
            .endpoints
            .get(&id.as_uuid())
            .filter(|(owner, _)| *owner == tenant)
            .map(|(_, row)| row.clone()))
    }

    async fn latest_measures(
        &self,
        tenant: TenantId,
        endpoints: &[EndpointId],
        since: Timestamp,
    ) -> Result<Vec<(EndpointId, LatestMeasures)>, RepoError> {
        self.check()?;
        let data = lock(&self.data);
        Ok(endpoints
            .iter()
            .filter(|id| {
                data.endpoints
                    .get(&id.as_uuid())
                    .is_some_and(|(owner, _)| *owner == tenant)
            })
            .filter_map(|id| {
                data.measures
                    .get(&id.as_uuid())
                    .filter(|(at, _)| *at >= since)
                    .map(|(_, measures)| (*id, *measures))
            })
            .collect())
    }

    async fn buckets(
        &self,
        tenant: TenantId,
        endpoints: &[EndpointId],
        resolution: Resolution,
        range: TimeRange,
    ) -> Result<Vec<Bucket>, RepoError> {
        self.check()?;
        let mut rows: Vec<Bucket> = lock(&self.data)
            .buckets
            .iter()
            .filter(|(owner, at, bucket)| {
                *owner == tenant
                    && *at == resolution
                    && endpoints.contains(&bucket.endpoint)
                    && within(range, bucket.start)
            })
            .map(|(_, _, bucket)| *bucket)
            .collect();
        rows.sort_by_key(|bucket| (bucket.endpoint.as_uuid(), bucket.start));
        Ok(rows)
    }

    async fn strips(
        &self,
        tenant: TenantId,
        endpoints: &[EndpointId],
        range: TimeRange,
        raw_from: Timestamp,
    ) -> Result<Strips, RepoError> {
        self.check()?;
        let data = lock(&self.data);
        let done = data.rolled_up_to;
        let fresh_from = done.map_or(raw_from, |done| done.max(raw_from));
        let mut cells: Vec<StripCell> = data
            .buckets
            .iter()
            .filter(|(owner, at, bucket)| {
                *owner == tenant
                    && *at == Resolution::Minute
                    && endpoints.contains(&bucket.endpoint)
                    && within(range, bucket.start)
                    && (done.is_some_and(|done| bucket.start < done) || bucket.start >= fresh_from)
            })
            .filter_map(|(_, _, bucket)| {
                bucket.worst.map(|worst| StripCell {
                    endpoint: bucket.endpoint,
                    minute: bucket.start,
                    worst,
                })
            })
            .collect();
        cells.sort_by_key(|cell| (cell.endpoint.as_uuid(), cell.minute));
        Ok(Strips {
            cells,
            rolled_up_to: done,
        })
    }

    async fn polls(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        range: TimeRange,
        after: Option<PollCursor>,
        limit: u32,
    ) -> Result<Vec<PollRow>, RepoError> {
        self.check()?;
        self.full_poll_reads.fetch_add(1, Ordering::SeqCst);
        let key = |row: &PollRow| (row.observed_at, row.agent.as_uuid(), row.generation);
        let mut rows: Vec<PollRow> = lock(&self.data)
            .polls
            .iter()
            .filter(|(owner, id, row)| {
                *owner == tenant
                    && *id == endpoint
                    && within(range, row.observed_at)
                    && after.is_none_or(|c| key(row) < (c.observed_at, c.agent, c.generation))
            })
            .map(|(_, _, row)| row.clone())
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(key(row)));
        Ok(limited(rows, limit))
    }

    async fn poll_summaries(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        range: TimeRange,
        limit: u32,
    ) -> Result<Vec<PollSummary>, RepoError> {
        self.check()?;
        let key = |row: &PollRow| (row.observed_at, row.agent.as_uuid(), row.generation);
        let mut rows: Vec<PollRow> = lock(&self.data)
            .polls
            .iter()
            .filter(|(owner, id, row)| {
                *owner == tenant && *id == endpoint && within(range, row.observed_at)
            })
            .map(|(_, _, row)| row.clone())
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(key(row)));
        Ok(limited(rows, limit)
            .into_iter()
            .map(|row| PollSummary {
                observed_at: row.observed_at,
                status: row.status,
                max_lag: row.max_lag,
                failed_reads: row.failed_reads,
                bytes: row.bytes,
            })
            .collect())
    }

    async fn newest_polls(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        since: Timestamp,
    ) -> Result<(Option<PollRow>, Option<PollRow>), RepoError> {
        self.check()?;
        let data = lock(&self.data);
        let mut rows: Vec<&PollRow> = data
            .polls
            .iter()
            .filter(|(owner, id, row)| {
                *owner == tenant && *id == endpoint && row.observed_at >= since
            })
            .map(|(_, _, row)| row)
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.observed_at));
        let newest = rows.first().map(|row| (*row).clone());
        let ladder = rows
            .iter()
            .find(|row| row.ladder.is_some())
            .map(|row| (*row).clone());
        Ok((newest, ladder))
    }

    async fn samples(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        range: TimeRange,
        after: Option<SampleCursor>,
        limit: u32,
    ) -> Result<Vec<SampleRow>, RepoError> {
        self.check()?;
        let key = |row: &SampleRow| {
            (
                row.observed_at,
                row.agent.as_uuid(),
                row.rendition.clone(),
                row.sequence,
            )
        };
        let mut rows: Vec<SampleRow> = lock(&self.data)
            .samples
            .iter()
            .filter(|(owner, id, row)| {
                *owner == tenant
                    && *id == endpoint
                    && within(range, row.observed_at)
                    && after.as_ref().is_none_or(|c| {
                        key(row) < (c.observed_at, c.agent, c.rendition.clone(), c.sequence)
                    })
            })
            .map(|(_, _, row)| row.clone())
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(key(row)));
        Ok(limited(rows, limit))
    }

    async fn changes(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        range: TimeRange,
        after: Option<ChangeCursor>,
        limit: u32,
    ) -> Result<Vec<ChangeRow>, RepoError> {
        self.check()?;
        let mut rows: Vec<ChangeRow> = lock(&self.data)
            .changes
            .iter()
            .filter(|(owner, row)| {
                *owner == tenant
                    && row.endpoint_id == endpoint
                    && within(range, row.at)
                    && after.is_none_or(|c| (row.at, row.id) < (c.at, c.id))
            })
            .map(|(_, row)| row.clone())
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse((row.at, row.id)));
        Ok(limited(rows, limit))
    }

    async fn reasons_before(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        before: Timestamp,
    ) -> Result<Vec<(Status, String)>, RepoError> {
        self.check()?;
        let data = lock(&self.data);
        Ok(
            [Status::Up, Status::Degraded, Status::Down, Status::Unknown]
                .into_iter()
                .filter_map(|status| {
                    data.changes
                        .iter()
                        .filter(|(owner, row)| {
                            *owner == tenant
                                && row.endpoint_id == endpoint
                                && row.to == status
                                && row.at < before
                        })
                        .max_by_key(|(_, row)| row.at)
                        .map(|(_, row)| (status, row.reason.clone()))
                })
                .collect(),
        )
    }
}

/// What a listener is told: announcements, or why its connection failed.
type Heard = Result<Vec<Announcement>, &'static str>;

/// The status feed in memory: changes committed by the test, announced to every open
/// listener.
#[derive(Debug, Default)]
pub struct FakeStatusFeed {
    events: Mutex<Vec<FeedEvent>>,
    listeners: Mutex<Vec<mpsc::UnboundedSender<Heard>>>,
    listens: AtomicUsize,
    refuse_listen: Mutex<bool>,
    failing_reads: AtomicUsize,
}

impl FakeStatusFeed {
    /// Records a change and announces it, as a commit with its `NOTIFY` does.
    pub fn commit(&self, event: impl Into<FeedEvent>) {
        let event = event.into();
        let announcement = Announcement::Change {
            id: event.id(),
            tenant: event.tenant(),
        };
        self.commit_unannounced(event);
        self.tell(&Ok(vec![announcement]));
    }

    /// Records a change nobody hears of, as one committed while the listening connection was
    /// down.
    pub fn commit_unannounced(&self, event: impl Into<FeedEvent>) {
        let mut events = lock(&self.events);
        events.push(event.into());
        events.sort_by_key(FeedEvent::id);
    }

    /// Tells every listener what it heard: an `Alive` heartbeat, or `Missed` after a
    /// reconnection the connection made by itself.
    pub fn announce(&self, announcement: Announcement) {
        self.tell(&Ok(vec![announcement]));
    }

    /// Cuts every listening connection: their next read fails, and they hear nothing more.
    pub fn cut(&self) {
        let listeners = std::mem::take(&mut *lock(&self.listeners));
        for listener in listeners {
            // A listener already dropped has nothing to be told.
            let _ = listener.send(Err("connection cut"));
        }
    }

    /// While set, opening a listener fails, as when the database is unreachable.
    pub fn refuse_listening(&self, refuse: bool) {
        *lock(&self.refuse_listen) = refuse;
    }

    /// The next `n` reads of changes fail, as reads do under a burst of load or a failover.
    pub fn fail_reads(&self, n: usize) {
        self.failing_reads.store(n, Ordering::SeqCst);
    }

    fn read(&self) -> Result<(), RepoError> {
        let failing = self
            .failing_reads
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        match failing {
            Ok(_) => Err(unavailable()),
            Err(_) => Ok(()),
        }
    }

    /// How many listeners were opened so far.
    pub fn listens(&self) -> usize {
        self.listens.load(Ordering::SeqCst)
    }

    /// How many listeners are open now.
    pub fn listening(&self) -> usize {
        let mut listeners = lock(&self.listeners);
        listeners.retain(|listener| !listener.is_closed());
        listeners.len()
    }

    fn tell(&self, heard: &Heard) {
        lock(&self.listeners).retain(|listener| listener.send(heard.clone()).is_ok());
    }
}

struct FakeListener {
    heard: mpsc::UnboundedReceiver<Heard>,
}

#[async_trait]
impl StatusListener for FakeListener {
    async fn next(&mut self) -> Result<Vec<Announcement>, RepoError> {
        match self.heard.recv().await {
            Some(Ok(heard)) => Ok(heard),
            Some(Err(why)) => Err(RepoError::Unavailable(why.into())),
            None => Err(RepoError::Unavailable("listener closed".into())),
        }
    }
}

#[async_trait]
impl StatusFeed for FakeStatusFeed {
    async fn listen(&self) -> Result<Box<dyn StatusListener>, RepoError> {
        if *lock(&self.refuse_listen) {
            return Err(unavailable());
        }
        let (tell, heard) = mpsc::unbounded_channel();
        lock(&self.listeners).push(tell);
        self.listens.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeListener { heard }))
    }

    async fn events(&self, ids: &[Uuid]) -> Result<Vec<FeedEvent>, RepoError> {
        self.read()?;
        Ok(lock(&self.events)
            .iter()
            .filter(|event| ids.contains(&event.id()))
            .cloned()
            .collect())
    }

    async fn events_since(
        &self,
        scope: FeedScope<'_>,
        from: Uuid,
        limit: u32,
    ) -> Result<Vec<FeedEvent>, RepoError> {
        self.read()?;
        let in_scope = |tenant: TenantId| match scope {
            FeedScope::Tenant(only) => tenant == only,
            FeedScope::Tenants(these) => these.contains(&tenant),
        };
        // The newest of each endpoint's and each channel's, as the adapter reads them.
        let mut newest: BTreeMap<(bool, Uuid), FeedEvent> = BTreeMap::new();
        for event in lock(&self.events)
            .iter()
            .filter(|event| event.id() >= from && in_scope(event.tenant()))
        {
            let key = match event {
                FeedEvent::Status(event) => (false, event.change.endpoint_id.as_uuid()),
                FeedEvent::Channel(event) => (true, event.change.channel_id.as_uuid()),
            };
            if newest.get(&key).is_none_or(|seen| seen.id() < event.id()) {
                newest.insert(key, event.clone());
            }
        }
        let mut events: Vec<FeedEvent> = newest.into_values().collect();
        events.sort_by_key(FeedEvent::id);
        events.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        Ok(events)
    }
}
