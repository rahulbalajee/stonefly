//! The live event stream end to end on PostgreSQL: the public router, the process's event
//! hub on a real listening connection, and ingestion committing status changes with their
//! `NOTIFY`. A follower hears a failing batch's changes; a reconnecting follower is replayed
//! the newest of what it missed; and when the listening connection is killed, the changes committed before
//! the hub listens again still reach the follower. Start the database first: `just deps-up`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use sqlx::PgPool;
use stonefly_api::{
    AppState, AuthError, Authenticator, EventHub, EventStreamSettings, HttpLimits, router,
};
use stonefly_application::agents::{AgentDirectory, ProbeTestService};
use stonefly_application::alerting::{
    AlertRuleService, MuteService, NotificationChannelService, RouteService, ScheduleService,
};
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::engine::{RendezvousPlanner, RetentionPlan};
use stonefly_application::identity::IdentityService;
use stonefly_application::ingest::{heard_at, judge_report};
use stonefly_application::monitoring::{
    AuthProfileService, ChannelService, EndpointService, EndpointUrlService, ProbeProfileService,
    RecordScrubber,
};
use stonefly_application::ports::{
    AgentCap, AgentRegistration, AgentRepository, AgentToken, AgentTokenRepository,
    AssignmentStore, ChannelRepository, Clock, IdGenerator, IngestOutcome, IngestStore, IngestUnit,
    Judgement, PartitionStore, PollInput, ReadInput, ReportInput, ReportJudge, TenantRepository,
    TokenHash,
};
use stonefly_application::status::{EventSettings, StatusEvents, StatusService, StatusSettings};
use stonefly_application::system::{SystemClock, UuidV7Generator};
use stonefly_domain::agents::{AgentId, AgentName, AgentTokenId, Capabilities, Region};
use stonefly_domain::identity::{Actor, Role, Tenant, TenantId, TenantName, TenantSlug, UserId};
use stonefly_domain::monitoring::{
    Channel, ChannelId, ChannelName, Endpoint, EndpointId, EndpointName, EndpointSource, Labels,
    NewChannel, NewEndpoint, PlaybackUrl, ProbeProfileId, StreamFormat,
};
use stonefly_domain::probe::{
    EndpointState, FailureKind, FetchFailure, ProfileKind, ReadOutcome, RenditionKey,
    RenditionRead, RenditionSnapshot,
};
use stonefly_infra_http::Redaction;
use stonefly_infra_postgres::{
    PgAgentRepository, PgAgentTokenRepository, PgAlertRuleRepository, PgAuthProfileRepository,
    PgChannelRepository, PgEndpointRepository, PgEngineStore, PgIngestStore, PgMuteRepository,
    PgNotificationChannelRepository, PgProbeProfileRepository, PgProbeTestRepository,
    PgRouteRepository, PgScheduleRepository, PgStatusFeed, PgStatusStore, PgTenantRepository,
    PgUserRepository,
};
use stonefly_testkit::{FakeCipher, FakeSigningSecrets};
use tower::ServiceExt;
use uuid::Uuid;

const LIMITS: HttpLimits = HttpLimits {
    request_timeout: Duration::from_secs(5),
    body_limit_bytes: 64 * 1024,
};
/// Generous: the whole workspace's database tests may be running beside this one.
const PATIENCE: Duration = Duration::from_secs(30);

const TENANT: u128 = 1;
const CHANNEL: u128 = 10;
const ENDPOINT: u128 = 20;
const TOKEN: u128 = 30;
const AGENT: u128 = 40;

struct As(Actor);

#[async_trait]
impl Authenticator for As {
    async fn authenticate(&self, _parts: &Parts) -> Result<Actor, AuthError> {
        Ok(self.0.clone())
    }
}

fn tenant() -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(TENANT))
}

fn audit(n: u128) -> AuditEntry {
    AuditEntry {
        id: Uuid::from_u128(n),
        tenant_id: tenant(),
        occurred_at: Timestamp::now(),
        actor: AuditActor::System("test"),
        action: "test",
        target_kind: "test",
        target_id: None,
        details: json!({}),
    }
}

/// A tenant with one channel of one endpoint, assigned to one registered agent.
async fn seed(pool: &PgPool) {
    let now = Timestamp::now();
    PgTenantRepository::new(pool.clone())
        .insert(
            &Tenant::new(
                tenant(),
                TenantSlug::parse("home").unwrap(),
                TenantName::parse("Home").unwrap(),
                now,
            ),
            &audit(900),
        )
        .await
        .unwrap();
    let channel = Channel::new(NewChannel {
        id: ChannelId::from_uuid(Uuid::from_u128(CHANNEL)),
        tenant_id: tenant(),
        name: ChannelName::parse("Sports 1").unwrap(),
        labels: Labels::default(),
        schedule_id: None,
        now,
    });
    let endpoint = Endpoint::new(NewEndpoint {
        id: EndpointId::from_uuid(Uuid::from_u128(ENDPOINT)),
        tenant_id: tenant(),
        channel_id: channel.id(),
        name: EndpointName::parse("primary").unwrap(),
        labels: Labels::default(),
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn.example.com/live/master.m3u8").unwrap(),
        },
        auth_profile_id: None,
        probe_profile_id: ProbeProfileId::STANDARD,
        enabled: true,
        now,
    });
    PgChannelRepository::new(pool.clone())
        .insert(&channel, &[endpoint], &[audit(901)])
        .await
        .unwrap();
    PgAgentTokenRepository::new(pool.clone())
        .insert(
            &AgentToken {
                id: AgentTokenId::from_uuid(Uuid::from_u128(TOKEN)),
                tenant_id: tenant(),
                name: AgentName::parse("home agents").unwrap(),
                region: Region::parse("home").unwrap(),
                created_at: now,
                revoked_at: None,
            },
            &TokenHash([7; 32]),
            &audit(902),
        )
        .await
        .unwrap();
    PgAgentRepository::new(pool.clone())
        .register(
            &AgentRegistration {
                id: AgentId::from_uuid(Uuid::from_u128(AGENT)),
                tenant_id: tenant(),
                token_id: AgentTokenId::from_uuid(Uuid::from_u128(TOKEN)),
                region: Region::parse("home").unwrap(),
                name: AgentName::parse("agent").unwrap(),
                agent_version: "0.1.0".to_owned(),
                protocol_version: 1,
                capabilities: Capabilities::all(),
                at: now,
            },
            AgentCap {
                live_since: now - SignedDuration::from_secs(15),
                max: 16,
            },
        )
        .await
        .unwrap();
    let engine = PgEngineStore::new(pool.clone());
    engine
        .maintain(&RetentionPlan::default().at(now))
        .await
        .unwrap()
        .unwrap();
    engine
        .rebalance(now, now - SignedDuration::from_secs(15), &RendezvousPlanner)
        .await
        .unwrap()
        .unwrap();
}

fn read(at: Timestamp, outcome: ReadOutcome) -> ReadInput {
    ReadInput {
        read: RenditionRead {
            rendition: RenditionKey::parse("video/720p.m3u8").unwrap(),
            started_at: at,
            elapsed: SignedDuration::from_millis(80),
            outcome,
        },
        stored: json!({ "rendition": "video/720p.m3u8" }),
        bytes: 900,
    }
}

fn ok(at: Timestamp, sequence: u64) -> ReadInput {
    read(
        at,
        ReadOutcome::Ok(RenditionSnapshot {
            target_duration: SignedDuration::from_secs(6),
            newest_sequence: sequence,
            segment_count: 5,
            newest_segment_duration: SignedDuration::from_secs(6),
            newest_segment_start: None,
            mean_segment_duration: SignedDuration::from_secs(6),
            cadence_spread: Some(SignedDuration::ZERO),
            ended: false,
            gaps: None,
            timeline_breaks: Vec::new(),
            timeline_breaks_known_from: sequence.saturating_sub(4),
            spec_warnings: Vec::new(),
            longest_segment_duration: None,
            skipped_segments: None,
        }),
    )
}

fn failed(at: Timestamp) -> ReadInput {
    read(
        at,
        ReadOutcome::Failed(FetchFailure {
            kind: FailureKind::HttpStatus(503),
            detail: "503 from the origin".to_owned(),
        }),
    )
}

/// Reads every 2 s from `start` seconds ago: healthy for `healthy` of them, then failing.
fn report(start: i64, healthy: usize, total: usize, sequence: u64) -> ReportInput {
    let begin = Timestamp::now() - SignedDuration::from_secs(start);
    let polls = (0..total)
        .map(|i| {
            let at = begin + SignedDuration::from_secs(2 * i64::try_from(i).unwrap());
            let read = if i < healthy {
                ok(at, sequence + u64::try_from(i).unwrap())
            } else {
                failed(at)
            };
            PollInput {
                ladder: None,
                renditions: vec![read],
            }
        })
        .collect();
    ReportInput {
        endpoint_id: EndpointId::from_uuid(Uuid::from_u128(ENDPOINT)),
        generation: 1,
        clock_offset: Some(SignedDuration::ZERO),
        polls,
        samples: Vec::new(),
    }
}

struct Judge<'a>(&'a ReportInput);

impl ReportJudge for Judge<'_> {
    fn judge(&self, state: &mut EndpointState, profile: ProfileKind) -> Judgement {
        judge_report(state, self.0, profile)
    }
}

async fn ingest(pool: &PgPool, report: &ReportInput) {
    let received_at = Timestamp::now();
    let outcome = PgIngestStore::new(pool.clone())
        .ingest(
            IngestUnit {
                tenant: tenant(),
                agent: AgentId::from_uuid(Uuid::from_u128(AGENT)),
                batch_id: Uuid::now_v7(),
                report,
                received_at,
                heard_at: heard_at(report, received_at).unwrap(),
            },
            &Judge(report),
            &UuidV7Generator,
        )
        .await
        .unwrap();
    assert!(
        matches!(outcome, IngestOutcome::Stored { .. }),
        "{outcome:?}"
    );
}

/// The public router over PostgreSQL with a running event hub.
struct Server {
    app: Router,
    hub: EventHub,
}

fn server(pool: &PgPool) -> Server {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ids: Arc<dyn IdGenerator> = Arc::new(UuidV7Generator);
    let hub = EventHub::new(
        Arc::new(StatusEvents::new(
            Arc::new(PgStatusFeed::new(pool.clone(), Duration::from_millis(300))),
            clock.clone(),
            EventSettings::default(),
        )),
        EventStreamSettings {
            retry_min: Duration::from_millis(100),
            retry_max: Duration::from_millis(500),
            ..EventStreamSettings::default()
        },
    );
    let scrubber = Arc::new(RecordScrubber::new(
        Arc::new(PgAuthProfileRepository::new(pool.clone())),
        Arc::new(FakeCipher::default()),
    ));
    let state = AppState {
        identity: Arc::new(IdentityService::new(
            Arc::new(PgTenantRepository::new(pool.clone())),
            Arc::new(PgUserRepository::new(pool.clone())),
            clock.clone(),
            ids.clone(),
        )),
        auth: Arc::new(As(Actor::new(
            tenant(),
            UserId::from_uuid(Uuid::from_u128(2)),
            Role::Viewer,
        ))),
        channels: Arc::new(ChannelService::new(
            Arc::new(PgChannelRepository::new(pool.clone())),
            clock.clone(),
            ids.clone(),
        )),
        endpoints: Arc::new(EndpointService::new(
            Arc::new(PgEndpointRepository::new(pool.clone())),
            clock.clone(),
            ids.clone(),
        )),
        endpoint_urls: Arc::new(EndpointUrlService::new(
            Arc::new(PgEndpointRepository::new(pool.clone())),
            Arc::new(PgAuthProfileRepository::new(pool.clone())),
            Arc::new(Redaction::new()),
        )),
        auth_profiles: Arc::new(AuthProfileService::new(
            Arc::new(PgAuthProfileRepository::new(pool.clone())),
            Arc::new(FakeCipher::default()),
            clock.clone(),
            ids.clone(),
        )),
        probe_profiles: Arc::new(ProbeProfileService::new(Arc::new(
            PgProbeProfileRepository::new(pool.clone()),
        ))),
        status: Arc::new(StatusService::new(
            Arc::new(PgStatusStore::new(pool.clone())),
            scrubber.clone(),
            clock.clone(),
            StatusSettings::default(),
        )),
        events: hub.clone(),
        agents: Arc::new(AgentDirectory::new(
            Arc::new(PgAgentRepository::new(pool.clone())),
            clock.clone(),
            SignedDuration::from_secs(15),
        )),
        alert_rules: Arc::new(AlertRuleService::new(
            Arc::new(PgAlertRuleRepository::new(pool.clone())),
            clock.clone(),
            ids.clone(),
        )),
        mutes: Arc::new(MuteService::new(
            Arc::new(PgMuteRepository::new(pool.clone())),
            clock.clone(),
            ids.clone(),
        )),
        schedules: Arc::new(ScheduleService::new(
            Arc::new(PgScheduleRepository::new(pool.clone())),
            clock.clone(),
            ids.clone(),
        )),
        notification_channels: Arc::new(NotificationChannelService::new(
            Arc::new(PgNotificationChannelRepository::new(pool.clone())),
            Arc::new(FakeCipher::default()),
            Arc::new(FakeSigningSecrets::default()),
            clock.clone(),
            ids.clone(),
        )),
        notification_routes: Arc::new(RouteService::new(
            Arc::new(PgRouteRepository::new(pool.clone())),
            clock.clone(),
            ids.clone(),
        )),
        probe_tests: Arc::new(ProbeTestService::new(
            Arc::new(PgProbeTestRepository::new(pool.clone())),
            scrubber,
            clock,
            ids,
            ProbeTestService::DEFAULT_TTL,
        )),
    };
    Server {
        app: router(state, &LIMITS),
        hub,
    }
}

/// A client's end of the event stream: the named events with their ids and data.
struct Follower {
    body: Body,
    buffer: String,
}

impl Follower {
    async fn open(app: &Router, last_event_id: Option<&str>) -> Self {
        let mut request = Request::get("/api/v1/events");
        if let Some(id) = last_event_id {
            request = request.header("Last-Event-ID", id);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        Self {
            body: response.into_body(),
            buffer: String::new(),
        }
    }

    /// The next named event: (name, id, data).
    async fn next(&mut self) -> (String, Option<String>, Value) {
        tokio::time::timeout(PATIENCE, async {
            loop {
                while let Some(end) = self.buffer.find("\n\n") {
                    let raw: String = self.buffer.drain(..end + 2).collect();
                    let mut name = None;
                    let mut id = None;
                    let mut data = Value::Null;
                    for line in raw.lines() {
                        if let Some(value) = line.strip_prefix("event: ") {
                            name = Some(value.to_owned());
                        } else if let Some(value) = line.strip_prefix("id: ") {
                            id = Some(value.to_owned());
                        } else if let Some(value) = line.strip_prefix("data: ") {
                            data = serde_json::from_str(value).unwrap();
                        }
                    }
                    if let Some(name) = name {
                        return (name, id, data);
                    }
                }
                let frame = self.body.frame().await.unwrap().unwrap();
                if let Ok(data) = frame.into_data() {
                    self.buffer.push_str(std::str::from_utf8(&data).unwrap());
                }
            }
        })
        .await
        .expect("no event in time")
    }

    /// Status events until one moves the endpoint to `to`: their (id, from, to).
    async fn until(&mut self, to: &str) -> Vec<(String, String, String)> {
        let mut seen = Vec::new();
        loop {
            let (name, id, data) = self.next().await;
            if name != "status" {
                continue;
            }
            let change = (
                id.unwrap(),
                data["from"].as_str().unwrap().to_owned(),
                data["to"].as_str().unwrap().to_owned(),
            );
            let done = change.2 == to;
            seen.push(change);
            if done {
                return seen;
            }
        }
    }
}

async fn wait_for_listener(pool: &PgPool) {
    tokio::time::timeout(PATIENCE, async {
        loop {
            let listening: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                  where datname = current_database() and query ilike 'listen%'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if listening > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_follower_hears_a_failing_batch_resumes_and_loses_nothing_to_a_dead_listener(
    pool: PgPool,
) {
    seed(&pool).await;
    let server = server(&pool);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let running = tokio::spawn(server.hub.clone().run(async move {
        let _ = stopped.await;
    }));
    wait_for_listener(&pool).await;

    // Subscribe, ingest a failing batch, receive its changes as they commit.
    let mut follower = Follower::open(&server.app, None).await;
    assert_eq!(follower.next().await.0, "ready");
    ingest(&pool, &report(60, 1, 11, 100)).await;
    let recorded: Vec<(Uuid, String, String)> = sqlx::query_as(
        "select id, from_status, to_status from status_changes
          where endpoint_id = $1 order by id",
    )
    .bind(Uuid::from_u128(ENDPOINT))
    .fetch_all(&pool)
    .await
    .unwrap();
    let full: Vec<_> = recorded
        .iter()
        .map(|(_, from, to)| (from.as_str(), to.as_str()))
        .collect();
    assert_eq!(
        full,
        [("unknown", "up"), ("up", "degraded"), ("degraded", "down")]
    );
    // A follower that falls behind holds only each endpoint's newest change (ADR 0017), so
    // under load it may hear fewer of them; what it hears is in order and ends with the
    // newest, and each event carries the status now.
    let changes = follower.until("down").await;
    let mut rest = recorded.iter();
    for (id, from, to) in &changes {
        assert!(
            rest.any(|(r, f, t)| r.to_string() == *id && f == from && t == to),
            "{changes:?} is not an ordered subset of {recorded:?}"
        );
    }
    assert_eq!(changes.last().unwrap().0, recorded[2].0.to_string());

    // A follower that saw only the first resumes with its id and is replayed the endpoint's
    // newest change: it carries the status now, which is all the follower shows.
    let mut resumed = Follower::open(&server.app, Some(&recorded[0].0.to_string())).await;
    let (_, _, ready) = resumed.next().await;
    assert_eq!(ready["replayed"], 1);
    let replayed = resumed.until("down").await;
    assert_eq!(
        replayed.iter().map(|c| c.0.clone()).collect::<Vec<_>>(),
        [recorded[2].0.to_string()]
    );

    // The listening connection dies; the stream recovers before the hub listens again and
    // that change was announced to nobody. The follower gets it all the same.
    let killed: Vec<bool> = sqlx::query_scalar(
        "select pg_terminate_backend(pid) from pg_stat_activity
          where datname = current_database() and pid <> pg_backend_pid()
            and (query ilike 'listen%' or query = 'select 1')",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(killed.len(), 1);
    ingest(&pool, &report(30, 10, 10, 200)).await;
    // The catch-up may repeat changes the follower has (harmless: each carries the status
    // now); then comes the recovery it missed.
    // The known ids are every recorded change, so a catch-up that repeats one is skipped.
    let known: Vec<_> = recorded.iter().map(|c| c.0.to_string()).collect();
    let recovery = tokio::time::timeout(PATIENCE, async {
        loop {
            let (name, id, data) = follower.next().await;
            if name == "status" && !known.contains(id.as_ref().unwrap()) {
                return data;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(recovery["from"], "down");

    let _ = stop.send(());
    tokio::time::timeout(PATIENCE, running)
        .await
        .unwrap()
        .unwrap();
    let (name, _, data) = follower.next().await;
    assert_eq!(
        (name.as_str(), &data["reason"]),
        ("closed", &json!("shutting_down"))
    );
}
