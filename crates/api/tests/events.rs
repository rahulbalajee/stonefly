//! Router tests for `GET /api/v1/events` against a fake status feed: a follower hears its own
//! tenant's changes as they commit, resumes with `Last-Event-ID` or is told to reload, a slow
//! follower is dropped without holding up another, the listener's lost connection loses no
//! change, quiet streams carry heartbeats with a fresh cursor, a hub that cannot listen lets its
//! streams go, and shutdown ends every stream.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use stonefly_api::{
    AppState, AuthError, Authenticator, EventHub, EventStreamSettings, HttpLimits, router,
};
use stonefly_application::agents::{AgentDirectory, ProbeTestService};
use stonefly_application::alerting::{
    AlertRuleService, MuteService, NotificationChannelService, RouteService, ScheduleService,
};
use stonefly_application::identity::IdentityService;
use stonefly_application::monitoring::{
    AuthProfileService, ChannelService, EndpointService, EndpointUrlService, ProbeProfileService,
    RecordScrubber,
};
use stonefly_application::ports::{
    Announcement, ChangeRow, ChangeSource, ChannelChangeCause, ChannelChangeRow, ChannelEvent,
    Clock, StatusEvent, StatusNow,
};
use stonefly_application::status::{EventSettings, StatusEvents, StatusService, StatusSettings};
use stonefly_domain::identity::{Actor, Role, TenantId, UserId};
use stonefly_domain::monitoring::{ChannelId, EndpointId};
use stonefly_domain::probe::Status;
use stonefly_infra_http::Redaction;
use stonefly_testkit::{
    FakeCipher, FakeSigningSecrets, FakeStatusFeed, InMemoryAgentStore, InMemoryAlertingStore,
    InMemoryIdentityStore, InMemoryMonitoringStore, InMemoryStatusStore, SequentialIds,
};
use tokio::sync::oneshot;
use tower::ServiceExt;
use uuid::Uuid;

const LIMITS: HttpLimits = HttpLimits {
    request_timeout: Duration::from_secs(5),
    body_limit_bytes: 64 * 1024,
};

const HOME: u128 = 0xaaaa;
const OTHER: u128 = 0xcccc;

/// How long a test waits for something that should arrive at once.
const PATIENCE: Duration = Duration::from_secs(5);

/// Lets the hub hear what was committed before a follower subscribes, so the follower's
/// replay and the hub's live deliveries do not race in a test that counts them.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(50)).await;
}

struct As(Actor);

#[async_trait]
impl Authenticator for As {
    async fn authenticate(&self, _parts: &Parts) -> Result<Actor, AuthError> {
        Ok(self.0.clone())
    }
}

/// The real clock: the hub's listener runs in real time here.
#[derive(Debug)]
struct Wall;

impl Clock for Wall {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

fn tenant(n: u128) -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(n))
}

fn actor(tenant_n: u128) -> Actor {
    user(tenant_n, 1)
}

fn user(tenant_n: u128, user_n: u128) -> Actor {
    Actor::new(
        tenant(tenant_n),
        UserId::from_uuid(Uuid::from_u128(user_n)),
        Role::Viewer,
    )
}

/// The problem code of a refused request.
async fn problem_code(response: axum::response::Response) -> (StatusCode, String) {
    let status = response.status();
    assert_ne!(status, StatusCode::OK, "a stream was opened");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let problem: Value = serde_json::from_slice(&body).unwrap();
    (status, problem["code"].as_str().unwrap().to_owned())
}

/// A status change taken now, as production ids are, of an endpoint of its own (`on` gives
/// it another).
fn event(tenant_n: u128, to: Status) -> StatusEvent {
    event_ago(tenant_n, to, Duration::ZERO)
}

/// The same change, of endpoint `endpoint_n` instead.
fn on(mut event: StatusEvent, endpoint_n: u128) -> StatusEvent {
    event.change.endpoint_id = EndpointId::from_uuid(Uuid::from_u128(endpoint_n));
    event
}

/// A status change whose id was taken `ago` before now.
fn event_ago(tenant_n: u128, to: Status, ago: Duration) -> StatusEvent {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let now = Timestamp::now();
    let millis =
        u64::try_from(now.as_millisecond()).unwrap() - u64::try_from(ago.as_millis()).unwrap();
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    let mut random = [0_u8; 10];
    random[2..].copy_from_slice(&n.to_be_bytes());
    let id = uuid::Builder::from_unix_timestamp_millis(millis, &random).into_uuid();
    StatusEvent {
        tenant_id: tenant(tenant_n),
        change: ChangeRow {
            id,
            endpoint_id: EndpointId::from_uuid(Uuid::from_u128(1_000 + u128::from(n))),
            channel_id: ChannelId::from_uuid(Uuid::from_u128(10)),
            from: Status::Up,
            to,
            at: now,
            reason: "manifest_unreachable: 503 from the origin".to_owned(),
            source: ChangeSource::Ingest,
            recorded_at: now,
        },
        endpoint: StatusNow {
            status: to,
            since: Some(now),
            version: 6,
        },
        endpoint_reason: "manifest_unreachable: 503 from the origin".to_owned(),
        channel: StatusNow {
            status: to,
            since: Some(now),
            version: 4,
        },
    }
}

/// A channel's own change: an endpoint of it was deleted and it went from `from` to `to`.
fn channel_event(tenant_n: u128, from: Status, to: Status) -> ChannelEvent {
    let now = Timestamp::now();
    ChannelEvent {
        tenant_id: tenant(tenant_n),
        change: ChannelChangeRow {
            id: event(tenant_n, to).change.id,
            channel_id: ChannelId::from_uuid(Uuid::from_u128(10)),
            from,
            to,
            at: now,
            cause: ChannelChangeCause::EndpointDeleted,
            endpoint_id: Some(EndpointId::from_uuid(Uuid::from_u128(22))),
            recorded_at: now,
        },
        channel: StatusNow {
            status: to,
            since: Some(now),
            version: 7,
        },
    }
}

struct Events {
    feed: Arc<FakeStatusFeed>,
    hub: EventHub,
    stop: Option<oneshot::Sender<()>>,
    running: Option<tokio::task::JoinHandle<()>>,
}

/// Quick retries, so a test that refuses or cuts the listener does not wait long.
fn quick() -> EventStreamSettings {
    EventStreamSettings {
        retry_min: Duration::from_millis(10),
        retry_max: Duration::from_millis(50),
        ..EventStreamSettings::default()
    }
}

impl Events {
    /// A hub that does not listen yet: streams can open before it does, as they can on a
    /// replica whose first listening connection is slow or refused.
    fn idle(settings: EventStreamSettings, events: EventSettings) -> Self {
        let feed = Arc::new(FakeStatusFeed::default());
        let hub = EventHub::new(
            Arc::new(StatusEvents::new(feed.clone(), Arc::new(Wall), events)),
            settings,
        );
        Self {
            feed,
            hub,
            stop: None,
            running: None,
        }
    }

    /// Runs the hub and waits until it listens.
    async fn run(&mut self) {
        let (stop, stopped) = oneshot::channel::<()>();
        self.running = Some(tokio::spawn(self.hub.clone().run(async move {
            let _ = stopped.await;
        })));
        self.stop = Some(stop);
        self.wait_until(|events| events.feed.listening() == 1).await;
    }

    async fn start(settings: EventStreamSettings, events: EventSettings) -> Self {
        let mut started = Self::idle(settings, events);
        started.run().await;
        started
    }

    async fn default() -> Self {
        Self::start(quick(), EventSettings::default()).await
    }

    async fn wait_until(&self, done: impl Fn(&Self) -> bool) {
        tokio::time::timeout(PATIENCE, async {
            while !done(self) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    fn app_for(&self, actor: Actor) -> Router {
        let identity_store = Arc::new(InMemoryIdentityStore::default());
        let monitoring = Arc::new(InMemoryMonitoringStore::default());
        let agents = Arc::new(InMemoryAgentStore::default());
        let clock: Arc<dyn Clock> = Arc::new(Wall);
        let ids = Arc::new(SequentialIds::default());
        let scrubber = Arc::new(RecordScrubber::new(
            monitoring.clone(),
            Arc::new(FakeCipher::default()),
        ));
        let state = AppState {
            identity: Arc::new(IdentityService::new(
                identity_store.clone(),
                identity_store,
                clock.clone(),
                ids.clone(),
            )),
            auth: Arc::new(As(actor)),
            channels: Arc::new(ChannelService::new(
                monitoring.clone(),
                clock.clone(),
                ids.clone(),
            )),
            endpoints: Arc::new(EndpointService::new(
                monitoring.clone(),
                clock.clone(),
                ids.clone(),
            )),
            endpoint_urls: Arc::new(EndpointUrlService::new(
                monitoring.clone(),
                monitoring.clone(),
                Arc::new(Redaction::new()),
            )),
            auth_profiles: Arc::new(AuthProfileService::new(
                monitoring.clone(),
                Arc::new(FakeCipher::default()),
                clock.clone(),
                ids.clone(),
            )),
            probe_profiles: Arc::new(ProbeProfileService::new(monitoring)),
            status: Arc::new(StatusService::new(
                Arc::new(InMemoryStatusStore::default()),
                scrubber.clone(),
                clock.clone(),
                StatusSettings::default(),
            )),
            events: self.hub.clone(),
            agents: Arc::new(AgentDirectory::new(
                agents.clone(),
                clock.clone(),
                SignedDuration::from_secs(15),
            )),
            alert_rules: Arc::new(AlertRuleService::new(
                Arc::new(InMemoryAlertingStore::default()),
                clock.clone(),
                ids.clone(),
            )),
            mutes: Arc::new(MuteService::new(
                Arc::new(InMemoryAlertingStore::default()),
                clock.clone(),
                ids.clone(),
            )),
            schedules: Arc::new(ScheduleService::new(
                Arc::new(InMemoryAlertingStore::default()),
                clock.clone(),
                ids.clone(),
            )),
            notification_channels: Arc::new(NotificationChannelService::new(
                Arc::new(InMemoryAlertingStore::default()),
                Arc::new(FakeCipher::default()),
                Arc::new(FakeSigningSecrets::default()),
                clock.clone(),
                ids.clone(),
            )),
            notification_routes: Arc::new(RouteService::new(
                Arc::new(InMemoryAlertingStore::default()),
                clock.clone(),
                ids.clone(),
            )),
            probe_tests: Arc::new(ProbeTestService::new(
                agents,
                scrubber,
                clock,
                ids,
                ProbeTestService::DEFAULT_TTL,
            )),
        };
        router(state, &LIMITS)
    }

    async fn follow(&self, tenant_n: u128, last_event_id: Option<&str>) -> Sse {
        self.follow_at(tenant_n, "/api/v1/events", last_event_id)
            .await
    }

    async fn follow_at(&self, tenant_n: u128, path: &str, last_event_id: Option<&str>) -> Sse {
        let response = self.open(actor(tenant_n), path, last_event_id).await;
        Sse::of(response)
    }

    /// Opens a stream as `actor` and hands back the response, whatever its status.
    async fn open(
        &self,
        actor: Actor,
        path: &str,
        last_event_id: Option<&str>,
    ) -> axum::response::Response {
        let mut request = Request::get(path);
        if let Some(id) = last_event_id {
            request = request.header("Last-Event-ID", id);
        }
        self.app_for(actor)
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }
    async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(running) = self.running.take() {
            tokio::time::timeout(PATIENCE, running)
                .await
                .unwrap()
                .unwrap();
        }
    }
}

/// One block of an event stream.
#[derive(Debug, Default, Clone, PartialEq)]
struct Block {
    event: Option<String>,
    id: Option<String>,
    data: Option<Value>,
    comment: Option<String>,
}

/// A client's end of an event stream.
struct Sse {
    body: Body,
    buffer: String,
}

impl Sse {
    fn of(response: axum::response::Response) -> Self {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        Self {
            body: response.into_body(),
            buffer: String::new(),
        }
    }

    /// The next block, or `None` when the stream ended.
    async fn next(&mut self) -> Option<Block> {
        tokio::time::timeout(PATIENCE, async {
            loop {
                if let Some(end) = self.buffer.find("\n\n") {
                    let raw: String = self.buffer.drain(..end + 2).collect();
                    return Some(parse(&raw));
                }
                match self.body.frame().await {
                    Some(Ok(frame)) => {
                        if let Ok(data) = frame.into_data() {
                            self.buffer.push_str(std::str::from_utf8(&data).unwrap());
                        }
                    }
                    Some(Err(err)) => panic!("{err}"),
                    None => return None,
                }
            }
        })
        .await
        .expect("no event in time")
    }

    /// The next event that is not a heartbeat.
    async fn next_event(&mut self) -> Block {
        loop {
            let block = self.next().await.expect("the stream ended");
            if block.event.is_some() && named(&block) != "heartbeat" {
                return block;
            }
        }
    }
}

fn parse(raw: &str) -> Block {
    let mut block = Block::default();
    for line in raw.lines() {
        if let Some(comment) = line.strip_prefix(':') {
            block.comment = Some(comment.trim().to_owned());
        } else if let Some((field, value)) = line.split_once(':') {
            let value = value.strip_prefix(' ').unwrap_or(value).to_owned();
            match field {
                "event" => block.event = Some(value),
                "id" => block.id = Some(value),
                "data" => block.data = Some(serde_json::from_str(&value).unwrap()),
                other => panic!("unexpected field {other}"),
            }
        }
    }
    block
}

fn named(block: &Block) -> &str {
    block.event.as_deref().unwrap_or("<comment>")
}

// --- live --------------------------------------------------------------------------------------

#[tokio::test]
async fn a_follower_hears_its_own_tenants_changes_as_they_commit() {
    let events = Events::default().await;
    let mut home = events.follow(HOME, None).await;
    let ready = home.next_event().await;
    assert_eq!(named(&ready), "ready");
    assert_eq!(ready.data.as_ref().unwrap()["replayed"], 0);
    assert!(ready.id.is_some(), "ready carries a resume cursor");

    events.feed.commit(event(OTHER, Status::Down));
    let change = event(HOME, Status::Down);
    events.feed.commit(change.clone());

    let heard = home.next_event().await;
    assert_eq!(named(&heard), "status");
    assert_eq!(
        heard.id.as_deref(),
        Some(change.change.id.to_string().as_str())
    );
    let data = heard.data.unwrap();
    assert_eq!(data["id"], change.change.id.to_string());
    assert_eq!(data["to"], "down");
    assert_eq!(data["endpoint"]["status"], "down");
    assert_eq!(
        data["endpoint"]["reason"],
        "manifest_unreachable: 503 from the origin"
    );
    assert_eq!(data["channel"]["status"], "down");
    // The views of the endpoint and the channel carry the versions a console compares.
    assert_eq!(data["endpoint"]["version"], 6);
    assert_eq!(data["channel"]["version"], 4);
    let mut shape: Vec<_> = data.as_object().unwrap().keys().cloned().collect();
    shape.sort();
    insta::assert_json_snapshot!("status_event_fields", shape);
    events.stop().await;
}

#[tokio::test]
async fn a_channels_own_change_reaches_its_followers_and_a_resume() {
    let events = Events::default().await;
    let mut follower = events.follow(HOME, None).await;
    assert_eq!(named(&follower.next_event().await), "ready");
    let before = event(HOME, Status::Down);
    events.feed.commit(before.clone());
    assert_eq!(named(&follower.next_event().await), "status");

    // The endpoint that held the channel down was deleted: no endpoint changed status, the
    // channel did.
    let moved = channel_event(HOME, Status::Down, Status::Up);
    events.feed.commit(moved.clone());
    let heard = follower.next_event().await;
    assert_eq!(named(&heard), "channel");
    assert_eq!(
        heard.id.as_deref(),
        Some(moved.change.id.to_string().as_str())
    );
    let data = heard.data.unwrap();
    assert_eq!(data["channel_id"], Uuid::from_u128(10).to_string());
    assert_eq!((&data["from"], &data["to"]), (&"down".into(), &"up".into()));
    assert_eq!(data["cause"], "endpoint_deleted");
    assert_eq!(data["endpoint_id"], Uuid::from_u128(22).to_string());
    assert_eq!(data["channel"]["status"], "up");
    assert_eq!(data["channel"]["version"], 7);
    let mut shape: Vec<_> = data.as_object().unwrap().keys().cloned().collect();
    shape.sort();
    insta::assert_json_snapshot!("channel_event_fields", shape);

    // A follower that missed it gets it on resume, in id order with the status changes.
    let last = before.change.id.to_string();
    let mut resumed = events.follow(HOME, Some(&last)).await;
    assert_eq!(resumed.next_event().await.data.unwrap()["replayed"], 1);
    let replayed = resumed.next_event().await;
    assert_eq!(named(&replayed), "channel");
    assert_eq!(replayed.id.unwrap(), moved.change.id.to_string());
    events.stop().await;
}

// --- resume ------------------------------------------------------------------------------------

#[tokio::test]
async fn a_follower_resumes_with_last_event_id_and_gets_only_what_it_missed() {
    let events = Events::default().await;
    let seen = event(HOME, Status::Down);
    events.feed.commit(seen.clone());
    let missed: Vec<_> = (0..3).map(|_| event(HOME, Status::Up)).collect();
    for change in &missed {
        events.feed.commit(change.clone());
    }
    events.feed.commit(event(OTHER, Status::Down));

    settle().await;

    let last = seen.change.id.to_string();
    let expected: Vec<_> = missed.iter().map(|e| e.change.id.to_string()).collect();
    let mut followers = Vec::new();
    for path in [
        "/api/v1/events".to_owned(),
        format!("/api/v1/events?last_event_id={last}"),
    ] {
        let header = path.ends_with("events").then_some(last.as_str());
        let mut follower = events.follow_at(HOME, &path, header).await;
        let ready = follower.next_event().await;
        assert_eq!(ready.data.unwrap()["replayed"], 3, "{path}");
        let mut replayed = Vec::new();
        for _ in 0..3 {
            replayed.push(follower.next_event().await.id.unwrap());
        }
        assert_eq!(replayed, expected, "{path}");
        followers.push(follower);
    }
    // Live from here: the next change, once.
    let next = event(HOME, Status::Down);
    events.feed.commit(next.clone());
    for follower in &mut followers {
        assert_eq!(
            follower.next_event().await.id.unwrap(),
            next.change.id.to_string()
        );
    }
    events.stop().await;
}

#[tokio::test]
async fn a_follower_that_drops_right_after_ready_resumes_from_its_own_last_event() {
    let events = Events::default().await;
    // Older than the lookback, so a resume from a fresh cursor would not reach them.
    let seen = event_ago(HOME, Status::Down, Duration::from_secs(300));
    events.feed.commit(seen.clone());
    let missed: Vec<_> = [240, 180, 120]
        .into_iter()
        .map(|ago| event_ago(HOME, Status::Up, Duration::from_secs(ago)))
        .collect();
    for change in &missed {
        events.feed.commit(change.clone());
    }
    settle().await;

    // The client reads `ready` and loses the connection before the first replayed event,
    // as reconnects do in bursts at every deploy. A browser keeps the id of the last event
    // that carried one.
    let last = seen.change.id.to_string();
    let mut dropped = events.follow(HOME, Some(&last)).await;
    let ready = dropped.next_event().await;
    assert_eq!(named(&ready), "ready");
    assert_eq!(ready.data.unwrap()["replayed"], 3);
    let kept = ready.id.unwrap_or(last);
    drop(dropped);

    let mut again = events.follow(HOME, Some(&kept)).await;
    assert_eq!(named(&again.next_event().await), "ready");
    let mut replayed = Vec::new();
    for _ in 0..3 {
        replayed.push(again.next_event().await.id.unwrap());
    }
    let expected: Vec<_> = missed.iter().map(|e| e.change.id.to_string()).collect();
    assert_eq!(replayed, expected);
    events.stop().await;
}

#[tokio::test]
async fn a_follower_that_cannot_be_caught_up_is_told_to_reload() {
    let events = Events::start(
        EventStreamSettings::default(),
        EventSettings {
            max_replay: 1,
            ..EventSettings::default()
        },
    )
    .await;
    let seen = event(HOME, Status::Down);
    events.feed.commit(seen.clone());
    events.feed.commit(event(HOME, Status::Up));
    events.feed.commit(event(HOME, Status::Down));
    settle().await;
    for (last, reason) in [
        (seen.change.id.to_string(), "too_many"),
        ("not-an-event-id".to_owned(), "unknown_event_id"),
    ] {
        let mut follower = events.follow(HOME, Some(&last)).await;
        let ready = follower.next_event().await;
        assert_eq!(named(&ready), "ready");
        // No cursor before the resync: a client that drops right after `ready` must still
        // learn, on its next connection, that it has to reload.
        assert_eq!(ready.id, None, "{reason}");
        let resync = follower.next_event().await;
        assert_eq!(named(&resync), "resync");
        assert_eq!(resync.data.unwrap()["reason"], reason);
        assert!(resync.id.is_some());
        // The stream goes on.
        let next = event(HOME, Status::Up);
        events.feed.commit(next.clone());
        assert_eq!(
            follower.next_event().await.id.unwrap(),
            next.change.id.to_string()
        );
        settle().await;
    }
    events.stop().await;
}

// --- a slow follower ---------------------------------------------------------------------------

#[tokio::test]
async fn a_slow_follower_is_dropped_with_a_reason_without_holding_up_another() {
    let events = Events::start(
        EventStreamSettings {
            buffer: 2,
            ..EventStreamSettings::default()
        },
        EventSettings::default(),
    )
    .await;
    // The slow one is never read until the end; the quick one reads every change.
    let mut slow = events.follow(HOME, None).await;
    let mut quick = events.follow(HOME, None).await;
    assert_eq!(named(&quick.next_event().await), "ready");
    assert_eq!(events.hub.followers(), 2);

    // Five endpoints change: more than the slow one has room for.
    let changes: Vec<_> = (0..5)
        .map(|n| on(event(HOME, Status::Down), 30 + n))
        .collect();
    for change in &changes {
        events.feed.commit(change.clone());
        let heard = quick.next_event().await;
        assert_eq!(heard.id.unwrap(), change.change.id.to_string());
    }
    assert_eq!(events.hub.followers(), 1, "the slow follower was let go");

    // The slow one learns why as soon as it reads, ahead of what was still buffered for it,
    // and its stream ends: it reconnects with the last id it has.
    assert_eq!(named(&slow.next_event().await), "ready");
    let closed = slow.next_event().await;
    assert_eq!(named(&closed), "closed");
    assert_eq!(closed.data.unwrap()["reason"], "slow_consumer");
    assert_eq!(slow.next().await, None);
    events.stop().await;
}

#[tokio::test]
async fn a_follower_behind_holds_the_newest_change_of_each_endpoint_and_is_not_dropped_for_more() {
    let events = Events::start(
        EventStreamSettings {
            buffer: 2,
            ..EventStreamSettings::default()
        },
        EventSettings::default(),
    )
    .await;
    let mut behind = events.follow(HOME, None).await;
    let mut quick = events.follow(HOME, None).await;
    assert_eq!(named(&quick.next_event().await), "ready");

    // An incident while one follower reads nothing: an endpoint flaps ten times, another
    // changes once. Each event carries the status now, so the newest of each is all the
    // follower needs, and it has room for two endpoints.
    let flaps: Vec<_> = (0..10_u8)
        .map(|n| {
            let to = if n % 2 == 0 { Status::Down } else { Status::Up };
            on(event(HOME, to), 21)
        })
        .collect();
    let other = on(event(HOME, Status::Down), 22);
    let delivered = [&flaps[0], &other].into_iter().chain(&flaps[1..]);
    for change in delivered {
        events.feed.commit(change.clone());
        let heard = quick.next_event().await;
        assert_eq!(heard.id.unwrap(), change.change.id.to_string());
    }
    assert_eq!(events.hub.followers(), 2, "nobody was let go");

    // In the order the newest ones arrived: the flapping endpoint's newest change came last,
    // so a client that drops after the other one keeps a cursor from before it.
    assert_eq!(named(&behind.next_event().await), "ready");
    let caught_up = [
        behind.next_event().await.id.unwrap(),
        behind.next_event().await.id.unwrap(),
    ];
    assert_eq!(
        caught_up,
        [other.change.id.to_string(), flaps[9].change.id.to_string()]
    );
    events.stop().await;
}

// --- the listener ------------------------------------------------------------------------------

#[tokio::test]
async fn a_change_committed_before_the_first_listener_reaches_a_stream_opened_before_it() {
    // A rolling deploy during a database blip: consoles reconnect to the new replica before
    // its first listening connection is in place, and a change commits in between.
    let mut events = Events::idle(quick(), EventSettings::default());
    let mut early_follower = events.follow(HOME, None).await;
    assert_eq!(named(&early_follower.next_event().await), "ready");
    events.feed.refuse_listening(true);
    let early = event(HOME, Status::Down);
    events.feed.commit(early.clone());

    // The first attempt is refused, so the hub backs off before it listens at all.
    let (stop, stopped) = oneshot::channel::<()>();
    events.running = Some(tokio::spawn(events.hub.clone().run(async move {
        let _ = stopped.await;
    })));
    events.stop = Some(stop);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let refused = event(HOME, Status::Up);
    events.feed.commit(refused.clone());
    events.feed.refuse_listening(false);
    events
        .wait_until(|events| events.feed.listening() == 1)
        .await;

    let heard = [
        early_follower.next_event().await.id.unwrap(),
        early_follower.next_event().await.id.unwrap(),
    ];
    assert_eq!(
        heard,
        [early.change.id.to_string(), refused.change.id.to_string()]
    );
    events.stop().await;
}

#[tokio::test]
async fn a_lost_listening_connection_loses_no_change() {
    let events = Events::default().await;
    let mut follower = events.follow(HOME, None).await;
    assert_eq!(named(&follower.next_event().await), "ready");

    // Committed as the connection died, so nobody was told; then the database refuses new
    // connections for a while.
    let during = event(HOME, Status::Down);
    events.feed.commit_unannounced(during.clone());
    events.feed.refuse_listening(true);
    events.feed.cut();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let refused = event(HOME, Status::Up);
    events.feed.commit_unannounced(refused.clone());
    events.feed.refuse_listening(false);

    let first = follower.next_event().await;
    let second = follower.next_event().await;
    assert_eq!(
        [first.id.unwrap(), second.id.unwrap()],
        [during.change.id.to_string(), refused.change.id.to_string()]
    );
    assert!(events.feed.listens() >= 2);

    // An announcement that cannot be read: changes may have gone unheard.
    let unheard = event(HOME, Status::Down);
    events.feed.commit_unannounced(unheard.clone());
    events.feed.announce(Announcement::Missed);
    // Replayed from a minute before the last good moment: what the follower has comes again
    // (harmless: each event carries the status now), then the change it missed.
    let mut ids = Vec::new();
    while ids.last() != Some(&unheard.change.id.to_string()) {
        ids.push(follower.next_event().await.id.unwrap());
    }
    assert!(ids.contains(&unheard.change.id.to_string()));
    events.stop().await;
}

#[tokio::test]
async fn a_gap_too_large_to_replay_tells_every_follower_to_reload() {
    let events = Events::start(
        EventStreamSettings::default(),
        EventSettings {
            max_gap_replay: 1,
            ..EventSettings::default()
        },
    )
    .await;
    let mut home = events.follow(HOME, None).await;
    let mut other = events.follow(OTHER, None).await;
    assert_eq!(named(&home.next_event().await), "ready");
    assert_eq!(named(&other.next_event().await), "ready");
    events.feed.commit_unannounced(event(HOME, Status::Down));
    events.feed.commit_unannounced(event(HOME, Status::Up));
    events.feed.announce(Announcement::Missed);
    for follower in [&mut home, &mut other] {
        let resync = follower.next_event().await;
        assert_eq!(named(&resync), "resync");
        assert_eq!(resync.data.unwrap()["reason"], "server_gap");
    }
    events.stop().await;
}

/// The catch-up after a gap reads only the tenants this process has followers of: changes of
/// a tenant nobody here follows are neither read nor counted toward the limit, so a busy
/// tenant elsewhere does not send this process's followers into a reload.
#[tokio::test]
async fn a_gap_counts_only_the_changes_of_tenants_followed_here() {
    let events = Events::start(
        EventStreamSettings::default(),
        EventSettings {
            max_gap_replay: 2,
            ..EventSettings::default()
        },
    )
    .await;
    let mut home = events.follow(HOME, None).await;
    assert_eq!(named(&home.next_event().await), "ready");
    // While the listener hears nothing: three endpoints of a tenant nobody here follows, one
    // of the followed tenant's.
    for _ in 0..3 {
        events.feed.commit_unannounced(event(OTHER, Status::Down));
    }
    let missed = event(HOME, Status::Down);
    events.feed.commit_unannounced(missed.clone());
    events.feed.announce(Announcement::Missed);
    let replayed = home.next_event().await;
    assert_eq!(named(&replayed), "status", "{replayed:?}");
    assert_eq!(replayed.id.unwrap(), missed.change.id.to_string());
    events.stop().await;
}

// --- heartbeats, a stale hub and shutdown -------------------------------------------------------

#[tokio::test]
async fn a_quiet_stream_carries_heartbeats_with_a_fresh_cursor_and_the_live_moment() {
    let events = Events::start(
        EventStreamSettings {
            heartbeat: Duration::from_millis(50),
            ..EventStreamSettings::default()
        },
        EventSettings::default(),
    )
    .await;
    let mut follower = events.follow(HOME, None).await;
    let ready = follower.next().await.unwrap();
    let live_from: Timestamp = ready.data.as_ref().unwrap()["live_from"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    // Heard that the connection is alive: the hub is up to date later than at `ready`.
    tokio::time::sleep(Duration::from_millis(20)).await;
    events.feed.announce(Announcement::Alive);
    // A dispatched event, so the console sees it: it can tell a quiet feed from a dead one,
    // and keep the cursor to reconnect with when it has to open a new stream itself.
    let heartbeat = follower.next().await.unwrap();
    assert_eq!(named(&heartbeat), "heartbeat");
    let (Some(ready_id), Some(fresh)) = (ready.id, heartbeat.id) else {
        panic!("no cursor");
    };
    assert!(Uuid::parse_str(&fresh).unwrap() > Uuid::parse_str(&ready_id).unwrap());
    let live_as_of: Timestamp = heartbeat.data.unwrap()["live_as_of"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(live_as_of > live_from, "{live_as_of} after {live_from}");
    events.stop().await;
}

#[tokio::test]
async fn streams_of_a_hub_that_cannot_listen_end_and_new_ones_are_refused_until_it_can() {
    let events = Events::start(
        EventStreamSettings {
            heartbeat: Duration::from_millis(20),
            stale_after: Duration::from_millis(500),
            ..quick()
        },
        EventSettings::default(),
    )
    .await;
    let mut follower = events.follow(HOME, None).await;
    assert_eq!(named(&follower.next().await.unwrap()), "ready");

    // The database refuses the listener: the hub's view freezes, and the heartbeats say so.
    events.feed.refuse_listening(true);
    events.feed.cut();
    let mut frozen = Vec::new();
    let closed = tokio::time::timeout(PATIENCE, async {
        loop {
            let block = follower
                .next()
                .await
                .expect("the stream ended without a word");
            match named(&block) {
                "heartbeat" => frozen.push(block.data.unwrap()["live_as_of"].clone()),
                _ => return block,
            }
        }
    })
    .await
    .expect("the stream of a stale hub was not ended");
    assert_eq!(named(&closed), "closed");
    assert_eq!(closed.data.unwrap()["reason"], "server_stale");
    assert_eq!(follower.next().await, None);
    assert!(!frozen.is_empty(), "heartbeats before the end");
    assert!(
        frozen.windows(2).all(|pair| pair[0] == pair[1]),
        "{frozen:?}"
    );
    assert_eq!(events.hub.followers(), 0);

    // A stale replica does not take new streams: the client goes elsewhere.
    let refused = events
        .app_for(actor(HOME))
        .oneshot(Request::get("/api/v1/events").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Listening again catches the hub up, and streams are taken again.
    events.feed.refuse_listening(false);
    events.wait_until(|events| !events.hub.is_stale()).await;
    let mut back = events.follow(HOME, None).await;
    assert_eq!(named(&back.next_event().await), "ready");
    events.stop().await;
}

#[tokio::test]
async fn shutdown_ends_every_stream_and_refuses_new_ones() {
    let events = Events::default().await;
    let mut follower = events.follow(HOME, None).await;
    assert_eq!(named(&follower.next_event().await), "ready");
    let hub = events.hub.clone();
    let app = events.app_for(actor(HOME));
    events.stop().await;
    let closed = follower.next_event().await;
    assert_eq!(named(&closed), "closed");
    assert_eq!(closed.data.unwrap()["reason"], "shutting_down");
    assert_eq!(follower.next().await, None);
    assert_eq!(hub.followers(), 0);

    let response = app
        .oneshot(Request::get("/api/v1/events").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn followers_beyond_the_limit_are_refused_and_a_gone_client_frees_its_place() {
    let events = Events::start(
        EventStreamSettings {
            max_followers: 1,
            ..EventStreamSettings::default()
        },
        EventSettings::default(),
    )
    .await;
    let first = events.follow(HOME, None).await;
    let response = events
        .app_for(actor(HOME))
        .oneshot(Request::get("/api/v1/events").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(first);
    assert_eq!(events.hub.followers(), 0);
    let _second = events.follow(HOME, None).await;
    events.stop().await;
}

// --- one user, one tenant, and the database ---------------------------------------------------

#[tokio::test]
async fn a_users_or_a_tenants_streams_beyond_their_share_are_refused_with_429() {
    let events = Events::start(
        EventStreamSettings {
            max_followers_per_user: 2,
            max_followers_per_tenant: 3,
            ..quick()
        },
        EventSettings::default(),
    )
    .await;
    let open = |actor: Actor| events.open(actor, "/api/v1/events", None);
    let first = Sse::of(open(user(HOME, 1)).await);
    let _second = Sse::of(open(user(HOME, 1)).await);
    // One user cannot take every stream of a replica.
    assert_eq!(
        problem_code(open(user(HOME, 1)).await).await,
        (StatusCode::TOO_MANY_REQUESTS, "too_many_streams".to_owned())
    );
    // Nor can one tenant: its other users share what is left of its part.
    let _third = Sse::of(open(user(HOME, 2)).await);
    assert_eq!(
        problem_code(open(user(HOME, 3)).await).await,
        (StatusCode::TOO_MANY_REQUESTS, "too_many_streams".to_owned())
    );
    // Another tenant is not held up by it.
    let _other = Sse::of(open(user(OTHER, 1)).await);
    // A stream that ends gives its place back, to its user and to its tenant.
    drop(first);
    let _again = Sse::of(open(user(HOME, 1)).await);
    events.stop().await;
}

#[tokio::test]
async fn resumes_faster_than_the_rate_are_refused_with_429() {
    let events = Events::start(
        EventStreamSettings {
            resume_burst: 2,
            resume_every: Duration::from_secs(3_600),
            ..quick()
        },
        EventSettings::default(),
    )
    .await;
    let seen = event(HOME, Status::Down);
    events.feed.commit(seen.clone());
    settle().await;
    let last = seen.change.id.to_string();
    // Each resume reads the database: a client looping on them is held to the rate.
    let mut held = Vec::new();
    for _ in 0..2 {
        held.push(Sse::of(
            events
                .open(user(HOME, 1), "/api/v1/events", Some(&last))
                .await,
        ));
    }
    assert_eq!(
        problem_code(
            events
                .open(user(HOME, 1), "/api/v1/events", Some(&last))
                .await
        )
        .await,
        (StatusCode::TOO_MANY_REQUESTS, "too_many_resumes".to_owned())
    );
    // A fresh stream reads nothing, and another user has a rate of its own.
    let _fresh = Sse::of(events.open(user(HOME, 1), "/api/v1/events", None).await);
    let _other = Sse::of(
        events
            .open(user(HOME, 2), "/api/v1/events", Some(&last))
            .await,
    );
    events.stop().await;
}

#[tokio::test]
async fn a_query_that_does_not_parse_is_a_400_the_document_lists() {
    let events = Events::start(quick(), EventSettings::default()).await;
    assert_eq!(
        problem_code(
            events
                .open(
                    user(HOME, 1),
                    "/api/v1/events?last_event_id=a&last_event_id=b",
                    None
                )
                .await
        )
        .await,
        (StatusCode::BAD_REQUEST, "bad_request".to_owned())
    );
    let spec = serde_json::to_value(stonefly_api::openapi()).unwrap();
    assert!(
        spec["paths"]["/api/v1/events"]["get"]["responses"]["400"].is_object(),
        "{}",
        spec["paths"]["/api/v1/events"]
    );
    events.stop().await;
}

#[tokio::test]
async fn a_failed_read_of_an_announced_change_is_retried_before_anyone_reloads() {
    let events = Events::default().await;
    let mut follower = events.follow(HOME, None).await;
    assert_eq!(named(&follower.next_event().await), "ready");
    // The database fails the next two reads, as under a burst of load or a failover.
    events.feed.fail_reads(2);
    let change = event(HOME, Status::Down);
    events.feed.commit(change.clone());
    let heard = follower.next_event().await;
    assert_eq!(named(&heard), "status", "{heard:?}");
    assert_eq!(heard.id.unwrap(), change.change.id.to_string());
    events.stop().await;
}
