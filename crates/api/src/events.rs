//! `GET /api/v1/events`: the tenant's status changes as Server-Sent Events (ADR 0017).
//!
//! One [`EventHub`] per process holds the only listening connection and fans each change out
//! to the followers of its tenant, each through a bounded buffer: a follower that falls a
//! whole buffer behind is dropped with a reason and never holds the others up. A follower that
//! reconnects with `Last-Event-ID` is replayed what it missed (the rules are
//! [`StatusEvents`]'). When the listening connection is lost, the hub listens again and then
//! replays every change committed since it last knew itself up to date, so a lost connection
//! loses no event; when that gap is too large, every follower is told to reload instead.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream::{self, Stream};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stonefly_application::AppError;
use stonefly_application::ports::{
    Announcement, ChannelChangeCause, ChannelEvent, FeedEvent, StatusEvent, StatusListener,
};
use stonefly_application::status::{GapReplay, Resume, ResyncReason, StatusEvents, cursor_floor};
use stonefly_domain::identity::{TenantId, UserId};
use stonefly_domain::monitoring::{ChannelId, EndpointId};
use tokio::sync::{Notify, oneshot};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::{Authorized, ChannelsRead};
use crate::error::ApiError;
use crate::extract::ApiQuery;
use crate::problems::EventProblems;
use crate::state::AppState;
use crate::status::{ChangeSourceDto, StatusDto};

/// Sizes and intervals of the event stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventStreamSettings {
    /// A `heartbeat` event after this long without another, so proxies and clients see the
    /// stream is alive, and how fresh the hub's view is. It carries a fresh resume cursor too.
    pub heartbeat: Duration,
    /// A hub that has not known itself up to date for this long (its listening connection is
    /// down) ends its streams and refuses new ones, so clients move to a replica that hears
    /// the changes. Well over the listener's own heartbeat, which a quiet hub waits for.
    pub stale_after: Duration,
    /// Endpoints and channels a follower that has not read yet may have a change pending
    /// for (only the newest change of each is held); one more and it is dropped. Above a
    /// tenant's endpoints and channels at the planned scale, so an incident that flips them
    /// all drops nobody; a follower that never reads holds at most this many.
    pub buffer: usize,
    /// Followers one process serves at once; more are refused with 503.
    pub max_followers: usize,
    /// Followers one user, or one tenant, may have on one process; more are refused with
    /// 429, so one user (or one tenant's users) cannot take every stream of a replica.
    pub max_followers_per_user: usize,
    pub max_followers_per_tenant: usize,
    /// Resumes (streams opened with a last event id, each a read of the database) one user
    /// may start at once, and how often one more is allowed after that; beyond, 429. A burst
    /// as large as a user's streams, so a deploy that reconnects them all is never refused.
    pub resume_burst: u32,
    pub resume_every: Duration,
    /// The first and the longest wait before listening again after the connection failed.
    pub retry_min: Duration,
    pub retry_max: Duration,
}

impl Default for EventStreamSettings {
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_secs(15),
            stale_after: Duration::from_secs(30),
            buffer: 4_096,
            max_followers: 2_000,
            max_followers_per_user: 64,
            max_followers_per_tenant: 1_000,
            resume_burst: 64,
            resume_every: Duration::from_secs(2),
            retry_min: Duration::from_millis(500),
            retry_max: Duration::from_secs(30),
        }
    }
}

/// Why a stream was ended by the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = StreamClosedReason)]
pub(crate) enum Closed {
    /// The client read too slowly and fell a whole buffer behind. Reconnect with
    /// `Last-Event-ID` to catch up.
    SlowConsumer,
    /// The server is shutting down. Reconnect with `Last-Event-ID`; another replica answers.
    ShuttingDown,
    /// This replica has not heard the status changes for a while (it lost its database
    /// listener). Reconnect with `Last-Event-ID`; another replica may answer, and this one
    /// refuses new streams until it hears them again.
    ServerStale,
}

impl Closed {
    fn as_str(self) -> &'static str {
        match self {
            Self::SlowConsumer => "slow_consumer",
            Self::ShuttingDown => "shutting_down",
            Self::ServerStale => "server_stale",
        }
    }
}

/// What the hub hands a follower.
#[derive(Debug, Clone)]
enum Delivery {
    Event(Arc<FeedEvent>),
    Resync(ResyncReason),
}

/// What a pending delivery takes the place of: the older pending change of the same endpoint
/// or channel, or an earlier pending resync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Slot {
    Endpoint(EndpointId),
    Channel(ChannelId),
    Resync,
}

impl Delivery {
    fn slot(&self) -> Slot {
        match self {
            Self::Event(event) => match event.as_ref() {
                FeedEvent::Status(event) => Slot::Endpoint(event.change.endpoint_id),
                FeedEvent::Channel(event) => Slot::Channel(event.change.channel_id),
            },
            Self::Resync(_) => Slot::Resync,
        }
    }
}

/// What a follower has not taken yet: at most one delivery per endpoint, per channel and for
/// a resync, the newest, in the order the newest ones arrived. Every event carries the status
/// now, so an endpoint's older pending change adds nothing a newer one does not say: during an
/// incident a follower holds one change per endpoint however often each flips, instead of
/// falling a buffer behind and being dropped into a reload. A replaced delivery moves to the
/// back, so what the stream sends keeps the order the hub delivered in, and the cursor a
/// client keeps never runs ahead of a change it has not been sent.
#[derive(Default)]
struct Pending {
    next: u64,
    order: BTreeMap<u64, Delivery>,
    slots: HashMap<Slot, u64>,
}

impl Pending {
    /// Holds `delivery` in place of the pending one of its slot. `false`, holding nothing, when
    /// it needs a slot and `room` are taken already.
    fn hold(&mut self, delivery: Delivery, room: usize) -> bool {
        let slot = delivery.slot();
        if let Some(older) = self.slots.remove(&slot) {
            self.order.remove(&older);
        } else if self.order.len() >= room {
            return false;
        }
        self.next += 1;
        self.order.insert(self.next, delivery);
        self.slots.insert(slot, self.next);
        true
    }

    fn take(&mut self) -> Option<Delivery> {
        let (_, delivery) = self.order.pop_first()?;
        self.slots.remove(&delivery.slot());
        Some(delivery)
    }
}

/// A follower's pending deliveries, shared by the hub, which holds them, and the stream,
/// which takes them and is woken for each.
#[derive(Default)]
struct Queue {
    pending: Mutex<Pending>,
    held: Notify,
}

struct Follower {
    tenant: TenantId,
    user: UserId,
    queue: Arc<Queue>,
    closed: Option<oneshot::Sender<Closed>>,
}

/// The followers of one process, found by tenant, with how many each user has: the caps are
/// checked on every subscription, and the fan-out hands every change to its tenant's
/// followers, so neither walks the whole list (a process holds up to 2,000 followers, and an
/// incident hands out thousands of changes, each under this lock).
#[derive(Default)]
struct Followers {
    next: u64,
    by_id: HashMap<u64, Follower>,
    /// Only tenants with a follower: one whose last follower leaves is removed.
    by_tenant: HashMap<TenantId, HashSet<u64>>,
    per_user: HashMap<(TenantId, UserId), usize>,
}

impl Followers {
    fn insert(&mut self, follower: Follower) -> u64 {
        self.next += 1;
        self.by_tenant
            .entry(follower.tenant)
            .or_default()
            .insert(self.next);
        *self
            .per_user
            .entry((follower.tenant, follower.user))
            .or_default() += 1;
        self.by_id.insert(self.next, follower);
        metrics::gauge!("stonefly_event_followers").increment(1.0);
        self.next
    }

    fn remove(&mut self, id: u64) -> Option<Follower> {
        let follower = self.by_id.remove(&id)?;
        if let std::collections::hash_map::Entry::Occupied(mut ids) =
            self.by_tenant.entry(follower.tenant)
        {
            ids.get_mut().remove(&id);
            if ids.get().is_empty() {
                ids.remove();
            }
        }
        if let std::collections::hash_map::Entry::Occupied(mut count) =
            self.per_user.entry((follower.tenant, follower.user))
        {
            *count.get_mut() -= 1;
            if *count.get() == 0 {
                count.remove();
            }
        }
        metrics::gauge!("stonefly_event_followers").decrement(1.0);
        Some(follower)
    }

    fn of_tenant(&self, tenant: TenantId) -> usize {
        self.by_tenant.get(&tenant).map_or(0, HashSet::len)
    }

    /// The tenants with at least one follower.
    fn followed(&self) -> Vec<TenantId> {
        self.by_tenant.keys().copied().collect()
    }

    fn of_user(&self, tenant: TenantId, user: UserId) -> usize {
        self.per_user.get(&(tenant, user)).copied().unwrap_or(0)
    }
}

/// A user's allowance of resumes: up to the burst at once, then one per interval.
#[derive(Debug, Clone, Copy)]
struct Allowance {
    resumes: f64,
    at: Timestamp,
}

struct Hub {
    events: Arc<StatusEvents>,
    settings: EventStreamSettings,
    followers: Mutex<Followers>,
    resumes: Mutex<HashMap<(TenantId, UserId), Allowance>>,
    /// The last moment the hub knew it had heard of every change committed before it.
    up_to_date: Mutex<Timestamp>,
    shut: AtomicBool,
}

/// Tries of one read by the hub before it gives up on it: a read lost to a short blip of
/// the database would otherwise send every follower of every tenant a `resync`, and their
/// reloads all at once are a far heavier load than the read.
const HUB_READ_TRIES: u32 = 3;

/// Users whose allowance is remembered before those back at a full one are forgotten.
const REMEMBERED_ALLOWANCES: usize = 4_096;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The fan-out of status changes to the event streams of one process. Cheap to clone.
#[derive(Clone)]
pub struct EventHub {
    hub: Arc<Hub>,
}

impl std::fmt::Debug for EventHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventHub")
            .field("settings", &self.hub.settings)
            .finish_non_exhaustive()
    }
}

/// Whom a delivery is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Audience {
    /// The followers of one tenant: its changes.
    Tenant(TenantId),
    /// Every follower: a `resync` after the hub lost changes of any tenant.
    Everyone,
}

/// Why a follower could not subscribe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    Full,
    TenantFull,
    UserFull,
    ShuttingDown,
    Stale,
}

/// A follower's end: its deliveries, and the reason if the hub drops it. Dropping it (the
/// client went away) leaves the hub.
struct Subscription {
    hub: Arc<Hub>,
    id: u64,
    queue: Arc<Queue>,
    closed: oneshot::Receiver<Closed>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        lock(&self.hub.followers).remove(self.id);
    }
}

impl EventHub {
    pub fn new(events: Arc<StatusEvents>, settings: EventStreamSettings) -> Self {
        let now = events.now();
        Self {
            hub: Arc::new(Hub {
                events,
                settings,
                followers: Mutex::new(Followers::default()),
                resumes: Mutex::new(HashMap::new()),
                up_to_date: Mutex::new(now),
                shut: AtomicBool::new(false),
            }),
        }
    }

    pub fn settings(&self) -> EventStreamSettings {
        self.hub.settings
    }

    /// How many followers are connected.
    pub fn followers(&self) -> usize {
        lock(&self.hub.followers).by_id.len()
    }

    /// Whether the hub has not known itself up to date for longer than it serves streams
    /// for: its listening connection is down, or was never up.
    pub fn is_stale(&self) -> bool {
        let quiet = self.hub.events.now().duration_since(self.up_to_date());
        quiet
            > jiff::SignedDuration::try_from(self.hub.settings.stale_after)
                .unwrap_or(jiff::SignedDuration::MAX)
    }

    /// Listens for status changes and fans them out until `shutdown` completes, then ends
    /// every stream. Run it once per process.
    pub async fn run(self, shutdown: impl Future<Output = ()>) {
        tokio::select! {
            () = shutdown => {}
            () = self.follow() => {}
        }
        self.close();
    }

    /// Ends every stream with `shutting_down` and refuses new ones.
    pub fn close(&self) {
        let followers = {
            let mut followers = lock(&self.hub.followers);
            // Marked under the lock a subscription checks it under, so a subscription either
            // is in the list ended below or sees the mark and is refused: none slips between.
            self.hub.shut.store(true, Ordering::SeqCst);
            let ids: Vec<u64> = followers.by_id.keys().copied().collect();
            ids.into_iter()
                .filter_map(|id| followers.remove(id))
                .collect::<Vec<_>>()
        };
        for follower in followers {
            Self::drop_follower(follower, Closed::ShuttingDown);
        }
    }

    fn drop_follower(mut follower: Follower, why: Closed) {
        if let Some(closed) = follower.closed.take() {
            // The stream may already be gone; then nobody is left to tell.
            let _ = closed.send(why);
        }
        metrics::counter!("stonefly_event_followers_dropped_total", "reason" => why.as_str())
            .increment(1);
    }

    fn subscribe(&self, tenant: TenantId, user: UserId) -> Result<Subscription, Refused> {
        // A stream from a hub that cannot hear the changes would show a frozen view as live;
        // the client is better served by another replica.
        if self.is_stale() {
            return Err(Refused::Stale);
        }
        let settings = self.hub.settings;
        let mut followers = lock(&self.hub.followers);
        // Checked under the followers' lock, which `close` marks the hub shut under: checked
        // before it, a subscription could pass, wait for the lock while `close` ends every
        // stream, and then join a hub that will never end it.
        if self.hub.shut.load(Ordering::SeqCst) {
            return Err(Refused::ShuttingDown);
        }
        if followers.by_id.len() >= settings.max_followers {
            return Err(Refused::Full);
        }
        if followers.of_tenant(tenant) >= settings.max_followers_per_tenant {
            return Err(Refused::TenantFull);
        }
        if followers.of_user(tenant, user) >= settings.max_followers_per_user {
            return Err(Refused::UserFull);
        }
        let queue = Arc::new(Queue::default());
        let (close, closed) = oneshot::channel();
        let id = followers.insert(Follower {
            tenant,
            user,
            queue: queue.clone(),
            closed: Some(close),
        });
        Ok(Subscription {
            hub: self.hub.clone(),
            id,
            queue,
            closed,
        })
    }

    /// A resume cursor for now: resuming from it replays everything the hub may not have
    /// handed out yet.
    fn cursor(&self) -> Uuid {
        cursor_floor(*lock(&self.hub.up_to_date))
    }

    fn up_to_date(&self) -> Timestamp {
        *lock(&self.hub.up_to_date)
    }

    fn mark_up_to_date(&self, at: Timestamp) {
        let mut up_to_date = lock(&self.hub.up_to_date);
        *up_to_date = (*up_to_date).max(at);
    }

    fn has_followers(&self, tenant: TenantId) -> bool {
        lock(&self.hub.followers).of_tenant(tenant) > 0
    }

    /// Takes one of the user's resumes, if it has one left: a resume reads up to a few
    /// thousand changes from the database, so one client looping on them is held to the rate
    /// instead of taking the shared pool.
    fn take_resume(&self, tenant: TenantId, user: UserId) -> bool {
        let settings = self.hub.settings;
        let burst = f64::from(settings.resume_burst.max(1));
        let every = settings.resume_every.as_secs_f64();
        let now = self.hub.events.now();
        let refilled = |allowance: Allowance| {
            if every <= 0.0 {
                return burst;
            }
            let waited = now.duration_since(allowance.at).as_secs_f64().max(0.0);
            (allowance.resumes + waited / every).min(burst)
        };
        let mut allowances = lock(&self.hub.resumes);
        if allowances.len() >= REMEMBERED_ALLOWANCES {
            // A user back at a full allowance is the same as one never seen.
            allowances.retain(|_, allowance| refilled(*allowance) < burst);
        }
        let allowance = allowances.entry((tenant, user)).or_insert(Allowance {
            resumes: burst,
            at: now,
        });
        let left = refilled(*allowance);
        let granted = left >= 1.0;
        *allowance = Allowance {
            resumes: if granted { left - 1.0 } else { left },
            at: now,
        };
        granted
    }

    /// Runs one read of the hub's, trying again after a short wait when it fails.
    async fn read_hard<T, F>(&self, what: &str, read: impl Fn() -> F) -> Result<T, AppError>
    where
        F: Future<Output = Result<T, AppError>>,
    {
        let mut wait = self.hub.settings.retry_min;
        let mut tries = 1;
        loop {
            match read().await {
                Ok(value) => return Ok(value),
                Err(err) if tries < HUB_READ_TRIES => {
                    tracing::warn!(error = %err, retry_in = ?wait, "cannot read {what}; trying again");
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(self.hub.settings.retry_max);
                    tries += 1;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Hands `delivery` to the followers `to` names, in place of an older one of the same
    /// endpoint or channel. A follower with changes of more endpoints and channels pending than
    /// it has room for is dropped as a slow consumer.
    fn deliver(&self, delivery: &Delivery, to: Audience) {
        let room = self.hub.settings.buffer.max(1);
        let mut followers = lock(&self.hub.followers);
        let mut slow = Vec::new();
        {
            let Followers {
                by_id, by_tenant, ..
            } = &*followers;
            let mut hand = |id: u64| {
                let Some(follower) = by_id.get(&id) else {
                    return;
                };
                if lock(&follower.queue.pending).hold(delivery.clone(), room) {
                    follower.queue.held.notify_one();
                } else {
                    slow.push(id);
                }
            };
            match to {
                Audience::Tenant(tenant) => {
                    by_tenant
                        .get(&tenant)
                        .into_iter()
                        .flatten()
                        .for_each(|id| hand(*id));
                }
                Audience::Everyone => by_id.keys().for_each(|id| hand(*id)),
            }
        }
        for id in slow {
            if let Some(follower) = followers.remove(id) {
                tracing::info!(follower = id, "event follower dropped: too slow");
                Self::drop_follower(follower, Closed::SlowConsumer);
            }
        }
    }

    fn deliver_events(&self, events: Vec<FeedEvent>) {
        for event in events {
            let tenant = event.tenant();
            self.deliver(&Delivery::Event(Arc::new(event)), Audience::Tenant(tenant));
        }
    }

    /// Listens, and listens again after every failure, backing off while it keeps failing.
    async fn follow(&self) {
        let settings = self.hub.settings;
        let mut wait = settings.retry_min;
        loop {
            let listener = match self.hub.events.listen().await {
                Ok(listener) => listener,
                Err(err) => {
                    tracing::warn!(error = %err, retry_in = ?wait, "cannot listen for status changes");
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(settings.retry_max);
                    continue;
                }
            };
            wait = settings.retry_min;
            // Listening: changes committed from now on are announced. Those committed since
            // the hub was last up to date are read back, the first time too: streams open as
            // soon as the server serves, before the first listener is in place (it may be
            // refused and back off for a while), and a change committed in between reaches
            // them only this way. Before the first listener, "last up to date" is when the
            // hub was made, which is before any stream could open.
            self.catch_up().await;
            self.hear(listener).await;
            metrics::counter!("stonefly_event_listener_reconnects_total").increment(1);
        }
    }

    /// Fans out what the listener hears until its connection fails.
    async fn hear(&self, mut listener: Box<dyn StatusListener>) {
        loop {
            let heard = match listener.next().await {
                Ok(heard) => heard,
                Err(err) => {
                    tracing::warn!(error = %err, "lost the status change listener; listening again");
                    return;
                }
            };
            let received = self.hub.events.now();
            let mut missed = false;
            let mut ids = Vec::new();
            for announcement in heard {
                match announcement {
                    Announcement::Change { id, tenant } => {
                        if self.has_followers(tenant) {
                            ids.push(id);
                        }
                    }
                    Announcement::Alive => {}
                    Announcement::Missed => missed = true,
                }
            }
            if !ids.is_empty() {
                let fetched = self
                    .read_hard("announced status changes", || self.hub.events.fetch(&ids))
                    .await;
                match fetched {
                    Ok(events) => self.deliver_events(events),
                    Err(err) => {
                        tracing::warn!(error = %err, "cannot read announced status changes");
                        missed = true;
                    }
                }
            }
            if missed {
                self.catch_up().await;
            } else {
                self.mark_up_to_date(received);
            }
        }
    }

    /// Replays the followed tenants' changes since the hub was last up to date, or, when that
    /// is too many or cannot be read, tells every follower to reload. A follower that arrives
    /// after the tenants are taken loses nothing: a fresh one loads what it shows after its
    /// `ready`, a resuming one reads its own replay.
    async fn catch_up(&self) {
        let now = self.hub.events.now();
        let since = self.up_to_date();
        let followed = lock(&self.hub.followers).followed();
        let missed = self
            .read_hard("missed status changes", || {
                self.hub.events.missed_since(since, &followed)
            })
            .await;
        match missed {
            Ok(GapReplay::Replay(events)) => self.deliver_events(events),
            Ok(GapReplay::Resync) => {
                tracing::warn!(%since, "too many status changes missed; every follower reloads");
                self.resync_all();
            }
            Err(err) => {
                tracing::warn!(error = %err, %since, "cannot read missed status changes; every follower reloads");
                self.resync_all();
            }
        }
        self.mark_up_to_date(now);
    }

    fn resync_all(&self) {
        metrics::counter!("stonefly_event_resyncs_total", "reason" => ResyncReason::ServerGap.as_str())
            .increment(1);
        self.deliver(
            &Delivery::Resync(ResyncReason::ServerGap),
            Audience::Everyone,
        );
    }
}

// --- the HTTP side ------------------------------------------------------------------------------

/// The channel's status when the event was read, which may already be past the change.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct StatusNowDto {
    status: StatusDto,
    /// RFC 3339, UTC; null before the first judgement.
    #[schema(value_type = Option<String>, format = DateTime)]
    since: Option<Timestamp>,
    /// The channel's version, as the status reads give it. Events and reads arrive in any
    /// order: show these fields only when the version is higher than the version shown.
    version: i64,
}

/// The endpoint's status when the event was read, with its reason.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct EndpointNowDto {
    status: StatusDto,
    /// RFC 3339, UTC; null before the first judgement.
    #[schema(value_type = Option<String>, format = DateTime)]
    since: Option<Timestamp>,
    reason: String,
    /// The endpoint's version, as the status reads give it. Events and reads arrive in any
    /// order: show these fields only when the version is higher than the version shown.
    version: i64,
}

/// The data of a `status` event: one recorded status change, and the status of its endpoint
/// and channel when the event was read. Its event id is the change's id. Apply `endpoint` and
/// `channel` each only when its `version` is higher than the one shown: an event read
/// earlier can arrive after one read later, or after a newer overview.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct StatusChangeEvent {
    id: Uuid,
    endpoint_id: Uuid,
    channel_id: Uuid,
    from: StatusDto,
    to: StatusDto,
    /// When the change happened, RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    at: Timestamp,
    reason: String,
    source: ChangeSourceDto,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    recorded_at: Timestamp,
    endpoint: EndpointNowDto,
    channel: StatusNowDto,
}

impl From<&StatusEvent> for StatusChangeEvent {
    fn from(event: &StatusEvent) -> Self {
        let change = &event.change;
        Self {
            id: change.id,
            endpoint_id: change.endpoint_id.as_uuid(),
            channel_id: change.channel_id.as_uuid(),
            from: change.from.into(),
            to: change.to.into(),
            at: change.at,
            reason: change.reason.clone(),
            source: change.source.into(),
            recorded_at: change.recorded_at,
            endpoint: EndpointNowDto {
                status: event.endpoint.status.into(),
                since: event.endpoint.since,
                reason: event.endpoint_reason.clone(),
                version: event.endpoint.version,
            },
            channel: StatusNowDto {
                status: event.channel.status.into(),
                since: event.channel.since,
                version: event.channel.version,
            },
        }
    }
}

/// What moved a channel's status on its own.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = ChannelChangeCause)]
pub(crate) enum ChannelChangeCauseDto {
    /// An endpoint of the channel was deleted (`endpoint_id`), and the others add up to
    /// another status. Drop the endpoint from what you show.
    EndpointDeleted,
}

impl From<ChannelChangeCause> for ChannelChangeCauseDto {
    fn from(cause: ChannelChangeCause) -> Self {
        match cause {
            ChannelChangeCause::EndpointDeleted => Self::EndpointDeleted,
        }
    }
}

/// The data of a `channel` event: a channel's status changed when none of its endpoints'
/// did (its endpoints changed instead), and the channel's status when the event was read.
/// Its event id is the change's id, from the same sequence as `status` events'.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ChannelChangeEvent {
    id: Uuid,
    channel_id: Uuid,
    from: StatusDto,
    to: StatusDto,
    /// When the change happened, RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    at: Timestamp,
    cause: ChannelChangeCauseDto,
    /// The endpoint concerned: the one deleted.
    endpoint_id: Option<Uuid>,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    recorded_at: Timestamp,
    /// Apply only when its `version` is higher than the one shown, as for `status` events.
    channel: StatusNowDto,
}

impl From<&ChannelEvent> for ChannelChangeEvent {
    fn from(event: &ChannelEvent) -> Self {
        let change = &event.change;
        Self {
            id: change.id,
            channel_id: change.channel_id.as_uuid(),
            from: change.from.into(),
            to: change.to.into(),
            at: change.at,
            cause: change.cause.into(),
            endpoint_id: change.endpoint_id.map(|endpoint| endpoint.as_uuid()),
            recorded_at: change.recorded_at,
            channel: StatusNowDto {
                status: event.channel.status.into(),
                since: event.channel.since,
                version: event.channel.version,
            },
        }
    }
}

/// The data of the `ready` event, the first of every stream.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct StreamReadyEvent {
    /// Up to when the server had heard every committed change as the stream opened (RFC 3339,
    /// UTC). Changes it hears of after it are sent on the stream: the newest of each endpoint
    /// and channel when the client falls behind, and none once a `closed` ends the stream; a
    /// `resync` says when some were lost. It is not a promise that every change after this
    /// moment follows. Load what you show after this event, not before it: that load sees
    /// what came before, and a change both loaded and sent is applied by its `version`.
    #[schema(value_type = String, format = DateTime)]
    live_from: Timestamp,
    /// Changes replayed after this event because the request named a last event.
    replayed: usize,
}

/// The data of a `heartbeat` event, sent after every 15 seconds without another event. Its
/// id is a resume cursor: keep it as the last event id.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct StreamHeartbeatEvent {
    /// The server has sent every change committed before this moment, or will replay it on a
    /// resume (RFC 3339, UTC). When it falls far behind the clock, what is shown may be stale;
    /// the server ends the stream (`closed`, `server_stale`) after 30 seconds of it.
    #[schema(value_type = String, format = DateTime)]
    live_as_of: Timestamp,
}

/// Why the client must reload what it shows.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = ResyncReason)]
pub(crate) enum ResyncReasonDto {
    /// `Last-Event-ID` is not an id this API issued.
    UnknownEventId,
    /// The last event is older than a resume reaches (15 minutes).
    TooOld,
    /// More endpoints and channels changed since than a resume replays (2,500).
    TooMany,
    /// The server lost its own view of the changes and cannot replay them all.
    ServerGap,
}

impl From<ResyncReason> for ResyncReasonDto {
    fn from(reason: ResyncReason) -> Self {
        match reason {
            ResyncReason::UnknownEventId => Self::UnknownEventId,
            ResyncReason::TooOld => Self::TooOld,
            ResyncReason::TooMany => Self::TooMany,
            ResyncReason::ServerGap => Self::ServerGap,
        }
    }
}

/// The data of a `resync` event: changes were missed that cannot be replayed. Reload the
/// overview and anything else shown; the stream goes on.
///
/// Its id is a resume cursor, so a stream resumed from it is not told again: keep the resync
/// pending until the reload has succeeded. When the reload fails, or the stream drops before
/// it completes, reload again; a later event id is no sign that the reload happened.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct StreamResyncEvent {
    reason: ResyncReasonDto,
}

/// The data of a `closed` event, the last of a stream the server ends.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct StreamClosedEvent {
    reason: Closed,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct EventParams {
    /// The id of the last event received, for clients that cannot send the `Last-Event-ID`
    /// header. The header wins when both are sent.
    last_event_id: Option<String>,
}

fn sse(name: &'static str, id: Option<Uuid>, data: &impl Serialize) -> Event {
    let event = Event::default().event(name);
    let event = match id {
        Some(id) => event.id(id.to_string()),
        None => event,
    };
    // Serializing these types cannot fail: plain fields, string keys.
    event
        .json_data(data)
        .unwrap_or_else(|_| Event::default().event(name))
}

/// A change as its event: `status` for an endpoint's, `channel` for a channel's own.
fn feed_event(event: &FeedEvent) -> Event {
    match event {
        FeedEvent::Status(event) => sse(
            "status",
            Some(event.change.id),
            &StatusChangeEvent::from(event),
        ),
        FeedEvent::Channel(event) => sse(
            "channel",
            Some(event.change.id),
            &ChannelChangeEvent::from(event),
        ),
    }
}

/// One follower's stream: what is queued first (`ready`, then a replay or `resync`), then
/// what the hub delivers, a `heartbeat` after every quiet interval, and `closed` when the
/// hub drops it or stops hearing the changes.
struct Following {
    hub: EventHub,
    subscription: Subscription,
    queued: VecDeque<Event>,
    /// Changes the client has or was replayed at the start, so the same change delivered
    /// live (its announcement was on its way as the client subscribed) is not sent twice.
    replayed: HashSet<Uuid>,
    done: bool,
}

impl Following {
    /// The stream's last event.
    fn close(&mut self, reason: Closed) -> Event {
        self.done = true;
        sse("closed", None, &StreamClosedEvent { reason })
    }

    async fn next(&mut self) -> Option<Event> {
        if let Some(event) = self.queued.pop_front() {
            return Some(event);
        }
        if self.done {
            return None;
        }
        let heartbeat = tokio::time::sleep(self.hub.hub.settings.heartbeat);
        tokio::pin!(heartbeat);
        loop {
            // A drop is told ahead of what was still pending for the stream: it ends, and the
            // client resumes from its last id.
            match self.subscription.closed.try_recv() {
                Ok(reason) => return Some(self.close(reason)),
                // A sender gone without a word: the hub itself is gone.
                Err(oneshot::error::TryRecvError::Closed) => {
                    return Some(self.close(Closed::ShuttingDown));
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
            let taken = lock(&self.subscription.queue.pending).take();
            match taken {
                Some(Delivery::Event(event)) => {
                    if self.replayed.remove(&event.id()) {
                        continue;
                    }
                    return Some(feed_event(&event));
                }
                Some(Delivery::Resync(reason)) => {
                    return Some(sse(
                        "resync",
                        Some(self.hub.cursor()),
                        &StreamResyncEvent {
                            reason: reason.into(),
                        },
                    ));
                }
                None => {}
            }
            tokio::select! {
                biased;
                why = &mut self.subscription.closed => {
                    return Some(self.close(why.unwrap_or(Closed::ShuttingDown)));
                }
                () = self.subscription.queue.held.notified() => {}
                () = &mut heartbeat => {
                    if self.hub.is_stale() {
                        // The hub has heard nothing for a while: what this stream shows may be
                        // frozen. Ending it moves the client to a replica that hears changes
                        // (this one refuses new streams meanwhile); it resumes from its last id.
                        self.done = true;
                        metrics::counter!(
                            "stonefly_event_followers_dropped_total",
                            "reason" => Closed::ServerStale.as_str()
                        )
                        .increment(1);
                        return Some(sse(
                            "closed",
                            None,
                            &StreamClosedEvent { reason: Closed::ServerStale },
                        ));
                    }
                    // Dispatched, unlike a comment: the client sees how fresh the hub's view is
                    // (and can tell a quiet feed from a dead one), and keeps the cursor to
                    // resume from, after a quiet hour too, or when it must open a new stream
                    // itself after an error status.
                    return Some(sse(
                        "heartbeat",
                        Some(self.hub.cursor()),
                        &StreamHeartbeatEvent { live_as_of: self.hub.up_to_date() },
                    ));
                }
            }
        }
    }
}

fn last_event_id<'a>(headers: &'a HeaderMap, params: &'a EventParams) -> Option<&'a str> {
    headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .or(params.last_event_id.as_deref())
}

/// Follow the tenant's status changes as Server-Sent Events.
///
/// The first event is `ready`; load what you show after it. Then `status` events, one per
/// recorded status change, each with the change's id as its event id, and `channel` events
/// when a channel's status changes with no endpoint's (an endpoint was deleted). To resume
/// after a disconnection send the last id received as `Last-Event-ID` (browsers do this by
/// themselves; a client opening a new stream itself passes `last_event_id`): the changes
/// since are replayed, possibly with a few you already have (they carry the current status,
/// so applying one twice is harmless). When they cannot all be replayed you get `resync`
/// instead: reload, and keep the resync pending until the reload succeeds, since its id moves
/// the resume cursor past what was lost. A `heartbeat` comes every 15 seconds when nothing
/// else does, with a fresh
/// resume cursor as its id and how fresh the server's view is. The server ends a stream with
/// `closed`: when the client reads too slowly, at shutdown, and when this replica has not
/// heard the changes for about 30 seconds; reconnect with `Last-Event-ID`.
///
/// A resume, and a client that falls behind, get the newest change of each endpoint and
/// channel rather than every one: each event carries the status now, so the older ones add
/// nothing to what is shown (the history endpoints have them all). Apply an event's
/// `endpoint` and `channel` views only when their `version` is higher than the one shown.
#[utoipa::path(
    get,
    path = "/events",
    tag = "events",
    operation_id = "streamEvents",
    params(
        EventParams,
        ("Last-Event-ID" = Option<String>, Header, description = "The id of the last event received")
    ),
    responses(
        (status = 200, description = "An endless `text/event-stream`. Events: `ready` \
            (`StreamReadyEvent`), `status` (`StatusChangeEvent`), `channel` \
            (`ChannelChangeEvent`), `resync` (`StreamResyncEvent`), `heartbeat` \
            (`StreamHeartbeatEvent`), `closed` (`StreamClosedEvent`)",
            content_type = "text/event-stream", body = String),
        EventProblems
    )
)]
pub(crate) async fn stream_events(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsRead>,
    headers: HeaderMap,
    ApiQuery(params): ApiQuery<EventParams>,
) -> Result<Response, ApiError> {
    let hub = state.events.clone();
    let tenant = hub.hub.events.follower(&actor)?;
    let user = actor.user();
    let last = last_event_id(&headers, &params).filter(|raw| !raw.trim().is_empty());
    if last.is_some() && !hub.take_resume(tenant, user) {
        return Err(ApiError::TooManyResumes);
    }
    // Subscribed before the replay is read, so no change falls between the two.
    let subscription = hub
        .subscribe(tenant, user)
        .map_err(|refused| match refused {
            Refused::Full => {
                tracing::warn!("event followers at the limit; refusing another");
                ApiError::Unavailable
            }
            Refused::TenantFull => ApiError::TooManyStreams {
                per: "tenant",
                limit: hub.hub.settings.max_followers_per_tenant,
            },
            Refused::UserFull => ApiError::TooManyStreams {
                per: "user",
                limit: hub.hub.settings.max_followers_per_user,
            },
            Refused::ShuttingDown | Refused::Stale => ApiError::Unavailable,
        })?;
    let live_from = hub.up_to_date();
    let cursor = hub.cursor();
    let resume = hub.hub.events.resume(tenant, last).await?;
    let mut queued = VecDeque::new();
    let mut replayed = HashSet::new();
    // The client has its last event; an announcement of it still on its way is not resent.
    if let Some(id) = last.and_then(|raw| Uuid::try_parse(raw.trim()).ok()) {
        replayed.insert(id);
    }
    let fresh = matches!(resume, Resume::Fresh);
    let (replay, resync) = match resume {
        Resume::Fresh => (Vec::new(), None),
        Resume::Replay(events) => (events, None),
        Resume::Resync(reason) => {
            metrics::counter!("stonefly_event_resyncs_total", "reason" => reason.as_str())
                .increment(1);
            (Vec::new(), Some(reason))
        }
    };
    // Only a fresh stream's `ready` carries a cursor. After a `Last-Event-ID` the client must
    // keep its own id until the replay (or the `resync`) has reached it: a cursor for now on
    // `ready` would let a client that drops before the next event resume from now, skipping
    // everything since its last event with no `resync` to tell it.
    let ready_id = fresh.then_some(cursor);
    queued.push_back(sse(
        "ready",
        ready_id,
        &StreamReadyEvent {
            live_from,
            replayed: replay.len(),
        },
    ));
    if let Some(reason) = resync {
        queued.push_back(sse(
            "resync",
            Some(cursor),
            &StreamResyncEvent {
                reason: reason.into(),
            },
        ));
    }
    for event in &replay {
        replayed.insert(event.id());
        queued.push_back(feed_event(event));
    }
    let following = Following {
        hub,
        subscription,
        queued,
        replayed,
        done: false,
    };
    Ok(Sse::new(events_of(following)).into_response())
}

fn events_of(following: Following) -> impl Stream<Item = Result<Event, std::convert::Infallible>> {
    stream::unfold(following, |mut following| async move {
        let event = following.next().await?;
        Some((Ok(event), following))
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use stonefly_application::status::EventSettings;
    use stonefly_testkit::{FakeStatusFeed, FixedClock};

    use super::*;

    fn hub() -> EventHub {
        EventHub::new(
            Arc::new(StatusEvents::new(
                Arc::new(FakeStatusFeed::default()),
                Arc::new(FixedClock::default_start()),
                EventSettings::default(),
            )),
            EventStreamSettings::default(),
        )
    }

    fn tenant() -> TenantId {
        TenantId::from_uuid(Uuid::from_u128(0xaaaa))
    }

    fn user() -> UserId {
        UserId::from_uuid(Uuid::from_u128(1))
    }

    /// A subscription that passed its checks and waits for the followers' lock while
    /// shutdown begins (`close` marks the hub shut, then takes the lock to end every stream):
    /// it must be refused, or `close` would miss it and the stream would hold the graceful
    /// shutdown for its whole grace period.
    #[test]
    fn a_subscription_racing_shutdown_is_refused() {
        let hub = hub();
        let held = lock(&hub.hub.followers);
        let racing = std::thread::spawn({
            let hub = hub.clone();
            move || hub.subscribe(tenant(), user()).err()
        });
        // Long enough for the subscription to be past any check made before the lock.
        std::thread::sleep(Duration::from_millis(200));
        hub.hub.shut.store(true, Ordering::SeqCst);
        drop(held);
        assert_eq!(racing.join().unwrap(), Some(Refused::ShuttingDown));
        assert_eq!(hub.followers(), 0);
    }

    fn pending(subscription: &Subscription) -> usize {
        lock(&subscription.queue.pending).order.len()
    }

    /// The fan-out finds a tenant's followers through an index kept as they come and go,
    /// instead of walking every follower of the process for every change.
    #[test]
    fn followers_are_found_by_tenant_as_they_come_and_go() {
        let hub = hub();
        let other = TenantId::from_uuid(Uuid::from_u128(0xcccc));
        let first = hub.subscribe(tenant(), user()).unwrap();
        let second = hub
            .subscribe(tenant(), UserId::from_uuid(Uuid::from_u128(2)))
            .unwrap();
        let elsewhere = hub.subscribe(other, user()).unwrap();
        let ids = |of: TenantId| -> Vec<u64> {
            let followers = lock(&hub.hub.followers);
            let mut ids: Vec<u64> = followers
                .by_tenant
                .get(&of)
                .into_iter()
                .flatten()
                .copied()
                .collect();
            ids.sort_unstable();
            ids
        };
        assert_eq!(ids(tenant()), [first.id, second.id]);
        assert_eq!(ids(other), [elsewhere.id]);

        hub.deliver(
            &Delivery::Resync(ResyncReason::TooMany),
            Audience::Tenant(other),
        );
        assert_eq!(
            [pending(&first), pending(&second), pending(&elsewhere)],
            [0, 0, 1]
        );

        drop(first);
        assert_eq!(ids(tenant()), [second.id]);
        drop(second);
        assert!(ids(tenant()).is_empty());
        let followers = lock(&hub.hub.followers);
        assert_eq!(followers.of_tenant(tenant()), 0);
        // A tenant nobody follows any more is forgotten, not kept with an empty list.
        assert_eq!(followers.followed(), [other]);
    }
}
