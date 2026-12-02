//! Router tests for the status read API: the overview, a channel's and an endpoint's status,
//! timelines, status changes and the request log, the agents and probe tests, with their
//! problems and pages. In-memory fakes, fixed clock and sequential ids, so response bodies are
//! stable snapshots.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use serde_json::{Value, json};
use stonefly_api::{
    AppState, AuthError, Authenticator, EventHub, EventStreamSettings, HttpLimits, router,
};
use stonefly_application::agents::{AgentDirectory, ProbeTestService};
use stonefly_application::alerting::{
    AlertRuleService, MuteService, NotificationChannelService, RouteService, ScheduleService,
};
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::identity::IdentityService;
use stonefly_application::monitoring::{
    AuthProfileService, ChannelService, CreateAuthProfile, EndpointService, EndpointUrlService,
    ProbeProfileService, RecordScrubber,
};
use stonefly_application::ports::{
    AgentCap, AgentRegistration, AgentRepository, AgentToken, AgentTokenRepository, Bucket,
    ChangeRow, ChangeSource, ChannelStatusRow, EndpointDetailRow, EndpointStatusRow,
    LatestMeasures, PollRow, ProbeTestRepository, RegisterOutcome, Resolution, SampleRow, Standing,
    TokenHash, WriteOutcome,
};
use stonefly_application::status::{EventSettings, StatusEvents, StatusService, StatusSettings};
use stonefly_domain::agents::{AgentId, AgentName, AgentTokenId, Capabilities, Region};
use stonefly_domain::identity::{Actor, Role, TenantId, UserId};
use stonefly_domain::monitoring::{
    AllowedHosts, AuthProfileId, AuthProfileName, ChannelId, Credential, EndpointId, Labels,
    StaticCredential,
};
use stonefly_domain::probe::{
    CheckKind, CheckResult, Level, RenditionKey, Severity, Status, Verdict,
};
use stonefly_infra_http::Redaction;
use stonefly_protocol as protocol;
use stonefly_testkit::{
    FakeCipher, FakeSigningSecrets, FakeStatusFeed, FixedClock, InMemoryAgentStore,
    InMemoryAlertingStore, InMemoryIdentityStore, InMemoryMonitoringStore, InMemoryStatusStore,
    SequentialIds,
};
use tower::ServiceExt;
use uuid::Uuid;

const LIMITS: HttpLimits = HttpLimits {
    request_timeout: Duration::from_secs(5),
    body_limit_bytes: 64 * 1024,
};

const HOME: u128 = 0xaaaa;
const OTHER: u128 = 0xcccc;

/// Signs every request in as one actor.
struct As(Actor);

#[async_trait]
impl Authenticator for As {
    async fn authenticate(&self, _parts: &Parts) -> Result<Actor, AuthError> {
        Ok(self.0.clone())
    }
}

fn tenant(n: u128) -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(n))
}

fn actor(tenant_n: u128, role: Role) -> Actor {
    Actor::new(
        tenant(tenant_n),
        UserId::from_uuid(Uuid::from_u128(0xbbbb)),
        role,
    )
}

/// 2027-01-15T08:00:00Z plus `seconds`.
fn at(seconds: i64) -> Timestamp {
    Timestamp::constant(1_800_000_000, 0) + SignedDuration::from_secs(seconds)
}

fn endpoint_id(n: u128) -> EndpointId {
    EndpointId::from_uuid(Uuid::from_u128(n))
}

fn channel_id(n: u128) -> ChannelId {
    ChannelId::from_uuid(Uuid::from_u128(n))
}

struct Api {
    status: Arc<InMemoryStatusStore>,
    agents: Arc<InMemoryAgentStore>,
    /// Holds the auth profiles whose secret values the reads scrub.
    monitoring: Arc<InMemoryMonitoringStore>,
    clock: Arc<FixedClock>,
    ids: Arc<SequentialIds>,
}

impl Api {
    async fn new() -> Self {
        let api = Self {
            status: Arc::new(InMemoryStatusStore::default()),
            agents: Arc::new(InMemoryAgentStore::default()),
            monitoring: Arc::new(InMemoryMonitoringStore::default()),
            clock: Arc::new(FixedClock::at(at(0))),
            ids: Arc::new(SequentialIds::default()),
        };
        api.seed().await;
        api
    }

    fn app_for(&self, actor: Actor) -> Router {
        let identity_store = Arc::new(InMemoryIdentityStore::default());
        let monitoring = self.monitoring.clone();
        let scrubber = Arc::new(RecordScrubber::new(
            monitoring.clone(),
            Arc::new(FakeCipher::default()),
        ));
        let state = AppState {
            identity: Arc::new(IdentityService::new(
                identity_store.clone(),
                identity_store,
                self.clock.clone(),
                self.ids.clone(),
            )),
            auth: Arc::new(As(actor)),
            channels: Arc::new(ChannelService::new(
                monitoring.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
            endpoints: Arc::new(EndpointService::new(
                monitoring.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
            endpoint_urls: Arc::new(EndpointUrlService::new(
                monitoring.clone(),
                monitoring.clone(),
                Arc::new(Redaction::new()),
            )),
            auth_profiles: Arc::new(AuthProfileService::new(
                monitoring.clone(),
                Arc::new(FakeCipher::default()),
                self.clock.clone(),
                self.ids.clone(),
            )),
            probe_profiles: Arc::new(ProbeProfileService::new(monitoring)),
            status: Arc::new(StatusService::new(
                self.status.clone(),
                scrubber.clone(),
                self.clock.clone(),
                StatusSettings::default(),
            )),
            events: EventHub::new(
                Arc::new(StatusEvents::new(
                    Arc::new(FakeStatusFeed::default()),
                    self.clock.clone(),
                    EventSettings::default(),
                )),
                EventStreamSettings::default(),
            ),
            agents: Arc::new(AgentDirectory::new(
                self.agents.clone(),
                self.clock.clone(),
                SignedDuration::from_secs(15),
            )),
            alert_rules: Arc::new(AlertRuleService::new(
                Arc::new(InMemoryAlertingStore::default()),
                self.clock.clone(),
                self.ids.clone(),
            )),
            mutes: Arc::new(MuteService::new(
                Arc::new(InMemoryAlertingStore::default()),
                self.clock.clone(),
                self.ids.clone(),
            )),
            schedules: Arc::new(ScheduleService::new(
                Arc::new(InMemoryAlertingStore::default()),
                self.clock.clone(),
                self.ids.clone(),
            )),
            notification_channels: Arc::new(NotificationChannelService::new(
                Arc::new(InMemoryAlertingStore::default()),
                Arc::new(FakeCipher::default()),
                Arc::new(FakeSigningSecrets::default()),
                self.clock.clone(),
                self.ids.clone(),
            )),
            notification_routes: Arc::new(RouteService::new(
                Arc::new(InMemoryAlertingStore::default()),
                self.clock.clone(),
                self.ids.clone(),
            )),
            probe_tests: Arc::new(ProbeTestService::new(
                self.agents.clone(),
                scrubber,
                self.clock.clone(),
                self.ids.clone(),
                ProbeTestService::DEFAULT_TTL,
            )),
        };
        router(state, &LIMITS)
    }

    async fn call_as(&self, actor: Actor, request: Request<Body>) -> (Response, Value) {
        let response = self.app_for(actor).oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (Response::from_parts(parts, Body::empty()), json)
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        let (response, body) = self
            .call_as(actor(HOME, Role::Viewer), request("GET", path, None))
            .await;
        (response.status(), body)
    }

    /// Two channels at home: "Sports 1" down because of its backup endpoint, "Sports 2"
    /// (premium) never judged; one elsewhere. Minute buckets, rounds, downloads and changes
    /// for the backup; two agents, one of them gone quiet.
    async fn seed(&self) {
        let home = tenant(HOME);
        let status = &self.status;
        status.add_channel(
            home,
            channel(
                10,
                "Sports 1",
                Status::Down,
                &[("customer", "Example Sports")],
            ),
        );
        status.add_channel(
            home,
            channel(11, "Sports 2", Status::Unknown, &[("tier", "premium")]),
        );
        status.add_channel(tenant(OTHER), channel(12, "Elsewhere", Status::Up, &[]));
        status.add_endpoint(
            home,
            endpoint(20, 10, "primary", Status::Up, "all checks pass"),
        );
        // Down, with an advisory beside the failure: listed and counted, never the reason.
        let mut backup = endpoint(
            21,
            10,
            "backup",
            Status::Down,
            "playlist_stalled: no new segment for 31 s",
        );
        backup.checks.push(CheckResult {
            kind: CheckKind::TimestampsAhead,
            verdict: Verdict::warn(
                "playlist timestamps run 8 s ahead of the clock: playback is unaffected",
            ),
            since: at(-1_800),
            severity: Severity::Advisory,
        });
        status.add_endpoint(home, backup);
        let mut fresh = endpoint(22, 11, "primary", Status::Unknown, "no successful read yet");
        fresh.status.since = None;
        fresh.status.last_observation_at = None;
        fresh.status.agent = None;
        fresh.status.unassigned_reason = Some("no live agent can probe it".to_owned());
        fresh.checks.clear();
        fresh.generation = None;
        fresh.assigned_at = None;
        fresh.stale_after = None;
        status.add_endpoint(home, fresh);
        status.add_endpoint(
            tenant(OTHER),
            endpoint(23, 12, "primary", Status::Up, "all checks pass"),
        );
        status.set_measures(
            endpoint_id(20),
            at(-4),
            LatestMeasures {
                lag: Some(SignedDuration::from_millis(9_400)),
                speed_ratio: Some(0.18),
            },
        );
        for minute in [-3_i64, -2, -1, 0] {
            let worst = if minute < -1 {
                Status::Up
            } else {
                Status::Down
            };
            status.add_bucket(
                home,
                Resolution::Minute,
                bucket(21, at(minute * 60), worst, minute == 0),
            );
            status.add_bucket(
                home,
                Resolution::Minute,
                bucket(20, at(minute * 60), Status::Up, minute == 0),
            );
        }
        status.add_change(
            home,
            change(
                1,
                21,
                Status::Unknown,
                Status::Up,
                at(-3_600),
                "all checks pass",
            ),
        );
        status.add_change(
            home,
            change(
                2,
                21,
                Status::Up,
                Status::Down,
                at(-90),
                "playlist_stalled: no new segment for 31 s",
            ),
        );
        for second in [-6_i64, -4, -2] {
            status.add_poll(home, endpoint_id(21), poll(at(second), second == -6));
            status.add_sample(home, endpoint_id(21), sample(at(second), second));
        }
        // The minute rollup two minutes behind, as it normally is.
        status.set_rolled_up_to(Some(at(-120)));
        // The agents' token: the store, as PostgreSQL does, registers none under a token it
        // does not hold.
        let token = AgentToken {
            id: AgentTokenId::from_uuid(Uuid::from_u128(0x70)),
            tenant_id: home,
            name: AgentName::parse("eu-west agents").unwrap(),
            region: Region::parse("eu-west").unwrap(),
            created_at: at(-7_200),
            revoked_at: None,
        };
        let created = AuditEntry {
            id: Uuid::from_u128(0x71),
            tenant_id: home,
            occurred_at: at(-7_200),
            actor: AuditActor::System("test"),
            action: "agent_token.created",
            target_kind: "agent_token",
            target_id: Some(token.id.as_uuid()),
            details: json!({}),
        };
        let inserted =
            AgentTokenRepository::insert(&*self.agents, &token, &TokenHash([7; 32]), &created)
                .await
                .unwrap();
        assert_eq!(inserted, WriteOutcome::Written);
        for (agent, seen) in [(0xa1, at(-5)), (0xa2, at(-600)), (0xa3, at(-3))] {
            let registered = self
                .agents
                .register(
                    &AgentRegistration {
                        id: AgentId::from_uuid(Uuid::from_u128(agent)),
                        tenant_id: home,
                        token_id: AgentTokenId::from_uuid(Uuid::from_u128(0x70)),
                        region: Region::parse("eu-west").unwrap(),
                        name: AgentName::parse(&format!("agent-{agent:x}")).unwrap(),
                        agent_version: "0.1.0".to_owned(),
                        protocol_version: 1,
                        capabilities: Capabilities::all(),
                        at: seen,
                    },
                    AgentCap {
                        live_since: at(-3_600),
                        max: 16,
                    },
                )
                .await
                .unwrap();
            assert_eq!(registered, RegisterOutcome::Registered);
        }
        // Seen a moment ago, but it said it was stopping: not live.
        let standing = self
            .agents
            .deregister(
                AgentTokenId::from_uuid(Uuid::from_u128(0x70)),
                AgentId::from_uuid(Uuid::from_u128(0xa3)),
                at(-2),
            )
            .await
            .unwrap();
        assert_eq!(standing, Standing::Current);
    }
}

fn request(method: &str, path: &str, body: Option<Value>) -> Request<Body> {
    let builder = Request::builder().method(method).uri(path);
    match body {
        Some(body) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    }
}

fn channel(n: u128, name: &str, status: Status, labels: &[(&str, &str)]) -> ChannelStatusRow {
    ChannelStatusRow {
        id: channel_id(n),
        name: name.to_owned(),
        labels: Labels::parse(
            labels
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<Vec<_>>(),
        )
        .unwrap(),
        status,
        since: (status != Status::Unknown).then(|| at(-90)),
        version: 3,
    }
}

fn endpoint(n: u128, channel: u128, name: &str, status: Status, reason: &str) -> EndpointDetailRow {
    let level = match status {
        Status::Down => Level::Fail,
        Status::Degraded => Level::Warn,
        Status::Up => Level::Ok,
        Status::Unknown => Level::Unknown,
    };
    let evidence = if level == Level::Fail {
        "newest segment 31 s old, target duration 6 s"
    } else {
        "newest segment 4 s old, target duration 6 s"
    };
    let mut stalled = Verdict::new(level, evidence);
    stalled.rendition = Some(RenditionKey::parse("video/720p.m3u8").unwrap());
    EndpointDetailRow {
        status: EndpointStatusRow {
            id: endpoint_id(n),
            channel_id: channel_id(channel),
            name: name.to_owned(),
            enabled: true,
            status,
            since: Some(at(-90)),
            reason: reason.to_owned(),
            version: 5,
            last_observation_at: Some(at(-2)),
            agent: Some(AgentId::from_uuid(Uuid::from_u128(0xa1))),
            unassigned_reason: None,
        },
        checks: vec![
            CheckResult {
                kind: CheckKind::ManifestUnreachable,
                verdict: Verdict::ok("every playlist answered"),
                since: at(-3_600),
                severity: Severity::Down,
            },
            CheckResult {
                kind: CheckKind::PlaylistStalled,
                verdict: stalled,
                since: at(-90),
                severity: Severity::Down,
            },
        ],
        stale_after: Some(at(13)),
        generation: Some(3),
        assigned_at: Some(at(-7_200)),
        auth_profile_id: None,
    }
}

fn bucket(endpoint: u128, start: Timestamp, worst: Status, provisional: bool) -> Bucket {
    Bucket {
        endpoint: endpoint_id(endpoint),
        start,
        worst: Some(worst),
        polls_up: if worst == Status::Up { 30 } else { 12 },
        polls_degraded: 0,
        polls_down: if worst == Status::Down { 18 } else { 0 },
        polls_unknown: 0,
        failed_reads: 0,
        samples: 15,
        failed_samples: 0,
        max_lag: Some(SignedDuration::from_millis(9_800)),
        max_speed_ratio: Some(0.21),
        bytes: 3_750_000,
        provisional,
    }
}

fn change(
    n: u128,
    endpoint: u128,
    from: Status,
    to: Status,
    when: Timestamp,
    reason: &str,
) -> ChangeRow {
    ChangeRow {
        id: Uuid::from_u128(n),
        endpoint_id: endpoint_id(endpoint),
        channel_id: channel_id(10),
        from,
        to,
        at: when,
        reason: reason.to_owned(),
        source: ChangeSource::Ingest,
        recorded_at: when + SignedDuration::from_millis(400),
    }
}

/// A request as an agent records it, answered from the test edge with this cache status.
fn request_record(url: &str, cache: &str) -> protocol::RequestRecord {
    protocol::RequestRecord {
        url: url.to_owned(),
        status: Some(200),
        server_ip: Some("192.0.2.10".parse().unwrap()),
        time_to_first_byte: Some(SignedDuration::from_millis(42)),
        elapsed: SignedDuration::from_millis(120),
        bytes: 1_100,
        headers: vec![protocol::Header {
            name: "x-cache".to_owned(),
            value: cache.to_owned(),
        }],
        redirects: Vec::new(),
    }
}

/// A protocol record as ingestion stores it.
fn stored(record: &impl serde::Serialize) -> Value {
    serde_json::to_value(record).unwrap()
}

fn rendition_read(when: Timestamp, outcome: protocol::ReadOutcome, url: &str) -> Value {
    stored(&protocol::RenditionRead {
        rendition: "video/720p.m3u8".to_owned(),
        started_at: when,
        elapsed: SignedDuration::from_millis(120),
        outcome,
        request: Some(request_record(url, "HIT")),
    })
}

fn playlist(when: Timestamp) -> protocol::Snapshot {
    protocol::Snapshot {
        target_duration: SignedDuration::from_secs(6),
        newest_sequence: 1_000,
        segment_count: 5,
        newest_segment_duration: SignedDuration::from_secs(6),
        newest_segment_start: Some(when - SignedDuration::from_secs(37)),
        mean_segment_duration: SignedDuration::from_secs(6),
        cadence_spread: Some(SignedDuration::ZERO),
        ended: false,
        gaps: None,
        timeline_breaks: Vec::new(),
        timeline_breaks_known_from: 996,
        spec_warnings: Vec::new(),
        longest_segment_duration: None,
        skipped_segments: None,
    }
}

fn poll(when: Timestamp, ladder: bool) -> PollRow {
    PollRow {
        observed_at: when,
        agent: AgentId::from_uuid(Uuid::from_u128(0xa1)),
        generation: 3,
        status: Status::Down,
        max_lag: Some(SignedDuration::from_millis(31_200)),
        failed_reads: 0,
        bytes: 1_100,
        ladder: ladder.then(|| {
            stored(&protocol::LadderRead {
                started_at: when,
                outcome: protocol::LadderOutcome::Ok {
                    renditions: vec!["video/720p.m3u8".to_owned()],
                    spec_warnings: Vec::new(),
                },
                request: Some(request_record(
                    "https://cdn.example.com/live/master.m3u8",
                    "HIT",
                )),
            })
        }),
        renditions: vec![rendition_read(
            when,
            protocol::ReadOutcome::Ok(playlist(when)),
            "https://cdn.example.com/live/video/720p.m3u8",
        )],
    }
}

fn sample(when: Timestamp, sequence: i64) -> SampleRow {
    SampleRow {
        observed_at: when,
        agent: AgentId::from_uuid(Uuid::from_u128(0xa1)),
        generation: 3,
        rendition: "video/720p.m3u8".to_owned(),
        sequence: 1_000 + sequence,
        segment_duration_ms: 6_000.0,
        failure: None,
        time_to_first_byte_ms: Some(42.0),
        total_ms: Some(1_080.0),
        bytes: 250_000,
        speed_ratio: Some(0.18),
        request: Some(stored(&request_record(
            &format!("https://cdn.example.com/live/video/{}.ts", 1_000 + sequence),
            "MISS",
        ))),
    }
}

fn problem_code(body: &Value) -> &str {
    body["code"].as_str().unwrap_or("<none>")
}

fn fields(body: &Value) -> Vec<String> {
    body["errors"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .map(|error| error["field"].as_str().unwrap().to_owned())
        .collect()
}

// --- the overview and details ------------------------------------------------------------------

#[tokio::test]
async fn the_overview_shows_every_channel_with_its_reason_measures_and_strips() {
    let api = Api::new().await;
    let (status, body) = api.get("/api/v1/status").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let strip = body["items"][0]["endpoints"][1]["strip"]
        .as_array()
        .unwrap();
    assert_eq!(strip.len(), 60);
    // Up for two minutes, then down for the last two; nothing observed before.
    assert_eq!(strip[55], Value::Null);
    assert_eq!(strip[56], "up");
    assert_eq!(strip[58], "down");
    assert_eq!(strip[59], "down");
    // The strips are checked above; the snapshot keeps the rest readable.
    let mut shown = body.clone();
    for channel in shown["items"].as_array_mut().unwrap() {
        for endpoint in channel["endpoints"].as_array_mut().unwrap() {
            let cells = endpoint["strip"].as_array().unwrap();
            endpoint["strip"] = json!(cells[55..]);
        }
    }
    insta::assert_json_snapshot!("status_overview", shown);
}

#[tokio::test]
async fn the_overview_filters_by_label_and_status_and_pages() {
    let api = Api::new().await;
    let (_, premium) = api.get("/api/v1/status?labels=tier%3Dpremium").await;
    let names: Vec<_> = premium["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Sports 2"]);
    let (_, down) = api.get("/api/v1/status?status=down,degraded").await;
    assert_eq!(down["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        down["counts"]["unknown"], 1,
        "counts ignore the status filter"
    );

    let (_, first) = api.get("/api/v1/status?limit=1").await;
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let (_, second) = api
        .get(&format!("/api/v1/status?limit=1&cursor={cursor}"))
        .await;
    assert_eq!(second["items"][0]["name"], "Sports 2");
    assert_eq!(second["next_cursor"], Value::Null);

    let (status, problem) = api
        .get("/api/v1/status?labels=Tier%3Dx&status=red&limit=0&cursor=nope")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    assert_eq!(fields(&problem), ["labels", "status", "limit", "cursor"]);
}

#[tokio::test]
async fn a_channel_and_an_endpoint_show_the_checks_behind_their_status() {
    let api = Api::new().await;
    let (status, channel) = api
        .get(&format!("/api/v1/channels/{}/status", Uuid::from_u128(10)))
        .await;
    assert_eq!(status, StatusCode::OK, "{channel}");
    insta::assert_json_snapshot!("channel_status", channel);
    let (status, endpoint) = api
        .get(&format!("/api/v1/endpoints/{}/status", Uuid::from_u128(21)))
        .await;
    assert_eq!(status, StatusCode::OK, "{endpoint}");
    insta::assert_json_snapshot!("endpoint_status", endpoint);
    let (_, unassigned) = api
        .get(&format!("/api/v1/endpoints/{}/status", Uuid::from_u128(22)))
        .await;
    assert_eq!(
        unassigned["assignment"]["unassigned_reason"],
        "no live agent can probe it"
    );
    assert_eq!(unassigned["newest_poll"], Value::Null);
}

#[tokio::test]
async fn a_check_shows_the_severity_it_was_judged_at_not_its_kinds_default() {
    let api = Api::new().await;
    // Judged under overrides: a promoted cadence warning degrades, a demoted slow segment is an
    // advisory. The response carries what was stored, so the page shows what the status used.
    let mut judged = endpoint(
        23,
        11,
        "backup",
        Status::Degraded,
        "cadence_irregular: spread",
    );
    judged.checks = vec![
        CheckResult {
            kind: CheckKind::CadenceIrregular,
            verdict: Verdict::warn("segment durations spread 2.1 s around 6 s"),
            since: at(-120),
            severity: Severity::Degraded,
        },
        CheckResult {
            kind: CheckKind::SegmentSlow,
            verdict: Verdict::fail("a 6 s segment took 9.2 s"),
            since: at(-60),
            severity: Severity::Advisory,
        },
    ];
    api.status.add_endpoint(tenant(HOME), judged);
    let (status, body) = api
        .get(&format!("/api/v1/endpoints/{}/status", Uuid::from_u128(23)))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let shown: Vec<(&str, &str, &str)> = body["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|check| {
            (
                check["kind"].as_str().unwrap(),
                check["level"].as_str().unwrap(),
                check["severity"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("cadence_irregular", "warn", "degraded"),
            ("segment_slow", "fail", "advisory"),
        ]
    );
    let (_, overview) = api.get("/api/v1/status").await;
    let sports_2 = &overview["items"][1];
    assert_eq!(sports_2["name"], "Sports 2");
    assert_eq!(sports_2["advisory_count"], 1, "{sports_2}");
    assert_eq!(sports_2["endpoints"][1]["advisory_count"], 1);
}

#[tokio::test]
async fn another_tenants_status_is_not_found() {
    let api = Api::new().await;
    for path in [
        format!("/api/v1/channels/{}/status", Uuid::from_u128(12)),
        format!("/api/v1/endpoints/{}/status", Uuid::from_u128(23)),
        format!("/api/v1/endpoints/{}/timeline", Uuid::from_u128(23)),
        format!("/api/v1/endpoints/{}/status-changes", Uuid::from_u128(23)),
        format!("/api/v1/endpoints/{}/polls", Uuid::from_u128(23)),
        format!("/api/v1/endpoints/{}/samples", Uuid::from_u128(23)),
    ] {
        let (status, body) = api.get(&path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_eq!(problem_code(&body), "not_found");
    }
    let (_, overview) = api
        .call_as(
            actor(OTHER, Role::Viewer),
            request("GET", "/api/v1/status", None),
        )
        .await;
    let names: Vec<_> = overview["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Elsewhere"]);
}

#[tokio::test]
async fn a_store_outage_is_a_503_problem() {
    let api = Api::new().await;
    api.status.set_available(false);
    let (status, body) = api.get("/api/v1/status").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(problem_code(&body), "unavailable");
}

// --- history and the request log ---------------------------------------------------------------

#[tokio::test]
async fn a_timeline_gives_every_cell_the_reason_for_its_status() {
    let api = Api::new().await;
    let path = format!(
        "/api/v1/endpoints/{}/timeline?resolution=minute&from=2027-01-15T07:55:00Z&to=2027-01-15T08:01:00Z",
        Uuid::from_u128(21)
    );
    let (status, body) = api.get(&path).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    insta::assert_json_snapshot!("endpoint_timeline", body);

    let (status, body) = api
        .get(&format!(
            "/api/v1/endpoints/{}/timeline?resolution=poll&from=2027-01-15T06:00:00Z",
            Uuid::from_u128(21)
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["errors"][0]["reason"],
        "the range from from to to can be at most 1 hour"
    );
    let (status, body) = api
        .get(&format!(
            "/api/v1/endpoints/{}/timeline?resolution=second",
            Uuid::from_u128(21)
        ))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn the_request_log_pages_newest_first_and_round_trips_its_cursors() {
    let api = Api::new().await;
    for (kind, total) in [("polls", 3), ("samples", 3), ("status-changes", 2)] {
        let base = format!("/api/v1/endpoints/{}/{kind}", Uuid::from_u128(21));
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let path = match &cursor {
                Some(cursor) => format!("{base}?limit=1&cursor={cursor}"),
                None => format!("{base}?limit=1"),
            };
            let (status, body) = api.get(&path).await;
            assert_eq!(status, StatusCode::OK, "{kind}: {body}");
            seen.extend(body["items"].as_array().unwrap().iter().cloned());
            match body["next_cursor"].as_str() {
                Some(next) => cursor = Some(next.to_owned()),
                None => break,
            }
        }
        assert_eq!(seen.len(), total, "{kind}");
        let first_key = if kind == "status-changes" {
            "at"
        } else {
            "observed_at"
        };
        let times: Vec<_> = seen
            .iter()
            .map(|row| row[first_key].as_str().unwrap().to_owned())
            .collect();
        let mut sorted = times.clone();
        sorted.sort();
        sorted.reverse();
        assert_eq!(times, sorted, "{kind} newest first");
        if kind == "polls" {
            insta::assert_json_snapshot!("request_log_poll", seen[0]);
        }
        if kind == "samples" {
            insta::assert_json_snapshot!("request_log_sample", seen[0]);
        }
        let (status, problem) = api.get(&format!("{base}?cursor=nope&limit=500")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{kind}");
        assert_eq!(fields(&problem), ["limit", "cursor"]);
    }
    // Older than the request log reaches.
    let (status, body) = api
        .get(&format!(
            "/api/v1/endpoints/{}/polls?from=2027-01-10T00:00:00Z",
            Uuid::from_u128(21)
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

/// A value of the auth profile `secured` creates, long enough to be scrubbed.
const SECRET: &str = "s3cr3t-T0ken+value";

impl Api {
    /// An auth profile with [`SECRET`] as its `token` query parameter.
    async fn secured(&self) -> AuthProfileId {
        AuthProfileService::new(
            self.monitoring.clone(),
            Arc::new(FakeCipher::default()),
            self.clock.clone(),
            self.ids.clone(),
        )
        .create(
            &actor(HOME, Role::Admin),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: AllowedHosts::parse(&["cdn.example.com"]).unwrap(),
                credential: Credential::Static(
                    StaticCredential::new(
                        Vec::new(),
                        vec![("token".to_owned(), SecretString::from(SECRET))],
                        Vec::new(),
                        None,
                    )
                    .unwrap(),
                ),
            },
        )
        .await
        .unwrap()
        .id()
    }

    /// The body of a GET as text, to search for a secret wherever it hides.
    async fn text(&self, role: Role, path: &str) -> (StatusCode, String) {
        let response = self
            .app_for(actor(HOME, role))
            .oneshot(request("GET", path, None))
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }
}

#[tokio::test]
async fn agent_records_are_typed_and_scrubbed_of_the_endpoints_secret_values() {
    let api = Api::new().await;
    let profile = api.secured().await;
    let mut protected = endpoint(24, 10, "tokenised", Status::Down, "manifest_unreachable");
    protected.auth_profile_id = Some(profile);
    api.status.add_endpoint(tenant(HOME), protected);
    // The value as a URL carries it, where an agent's redaction can miss it: a redirect the
    // origin echoed it in, a failure's words.
    let leaked = "https://cdn.example.com/live/video/720p.m3u8?token=s3cr3t-T0ken%2Bvalue";
    let mut round = poll(at(-3), true);
    round.renditions = vec![rendition_read(
        at(-3),
        protocol::ReadOutcome::Failed(protocol::Failure {
            kind: protocol::FailureKind::HttpStatus,
            status: Some(403),
            detail: format!("403 for token {SECRET}"),
        }),
        leaked,
    )];
    api.status.add_poll(tenant(HOME), endpoint_id(24), round);
    let mut download = sample(at(-3), 7);
    let mut record = request_record("https://cdn.example.com/live/video/1007.ts", "MISS");
    record.redirects = vec![protocol::Redirect {
        status: 302,
        to: leaked.to_owned(),
    }];
    download.request = Some(stored(&record));
    download.failure = Some(json!({ "kind": "timeout", "status": null, "detail": SECRET }));
    api.status
        .add_sample(tenant(HOME), endpoint_id(24), download);

    let id = Uuid::from_u128(24);
    for path in [
        format!("/api/v1/endpoints/{id}/polls"),
        format!("/api/v1/endpoints/{id}/samples"),
        format!("/api/v1/endpoints/{id}/status"),
    ] {
        let (status, text) = api.text(Role::Viewer, &path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {text}");
        assert!(!text.contains("s3cr3t"), "{path} shows the secret: {text}");
        assert!(text.contains("REDACTED"), "{path}: {text}");
    }
    let (_, polls) = api.get(&format!("/api/v1/endpoints/{id}/polls")).await;
    let read = &polls["items"][0]["renditions"][0];
    assert_eq!(read["failure"]["kind"], "http_status");
    assert_eq!(read["failure"]["status"], 403);
    assert_eq!(read["failure"]["detail"], "403 for token REDACTED");
    assert_eq!(read["playlist"], Value::Null);
    assert_eq!(
        read["request"]["url"],
        "https://cdn.example.com/live/video/720p.m3u8?token=REDACTED"
    );
    assert_eq!(read["elapsed_ms"], 120.0);
    let (_, samples) = api.get(&format!("/api/v1/endpoints/{id}/samples")).await;
    assert_eq!(samples["items"][0]["failure"]["kind"], "timeout");
    assert_eq!(
        samples["items"][0]["request"]["redirects"][0]["to"],
        "https://cdn.example.com/live/video/720p.m3u8?token=REDACTED"
    );
}

// --- agents and probe tests --------------------------------------------------------------------

#[tokio::test]
async fn agents_are_listed_with_whether_they_are_live_and_no_token_material() {
    let api = Api::new().await;
    let response = api
        .app_for(actor(HOME, Role::Viewer))
        .oneshot(request("GET", "/api/v1/agents", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = String::from_utf8(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(!text.contains("token"), "{text}");
    let body: Value = serde_json::from_str(&text).unwrap();
    insta::assert_json_snapshot!("agents", body);
    let (_, live) = api.get("/api/v1/agents?live=true").await;
    assert_eq!(live["items"].as_array().unwrap().len(), 1);
    assert_eq!(live["items"][0]["live"], true);
    let (_, gone) = api.get("/api/v1/agents?live=false").await;
    let gone: Vec<_> = gone["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| (agent["name"].clone(), agent["deregistered_at"].is_string()))
        .collect();
    assert_eq!(
        gone,
        [(json!("agent-a2"), false), (json!("agent-a3"), true)]
    );
    let (_, elsewhere) = api
        .call_as(
            actor(OTHER, Role::Admin),
            request("GET", "/api/v1/agents", None),
        )
        .await;
    assert!(elsewhere["items"].as_array().unwrap().is_empty());
}

fn test_body(url: &str) -> Value {
    json!({ "source": { "kind": "static", "url": url } })
}

#[tokio::test]
async fn a_probe_test_is_queued_for_an_agent_and_read_back() {
    let api = Api::new().await;
    let (response, created) = api
        .call_as(
            actor(HOME, Role::Operator),
            request(
                "POST",
                "/api/v1/probe-tests",
                Some(test_body("https://cdn.example.com/live/token/master.m3u8")),
            ),
        )
        .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED, "{created}");
    let id = created["id"].as_str().unwrap();
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/api/v1/probe-tests/{id}").as_str()
    );
    insta::assert_json_snapshot!("probe_test_created", created);
    let (response, read) = api
        .call_as(
            actor(HOME, Role::Operator),
            request("GET", &format!("/api/v1/probe-tests/{id}"), None),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read["status"], "pending");
    let (response, _) = api
        .call_as(
            actor(OTHER, Role::Operator),
            request("GET", &format!("/api/v1/probe-tests/{id}"), None),
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_probe_test_result_is_typed_and_scrubbed_of_its_profiles_secret_values() {
    let api = Api::new().await;
    let profile = api.secured().await;
    let (response, created) = api
        .call_as(
            actor(HOME, Role::Operator),
            request(
                "POST",
                "/api/v1/probe-tests",
                Some(json!({
                    "source": { "kind": "static", "url": "https://cdn.example.com/live/master.m3u8" },
                    "auth_profile_id": profile.as_uuid(),
                })),
            ),
        )
        .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED, "{created}");
    let id = Uuid::parse_str(created["id"].as_str().unwrap()).unwrap();
    let agent = AgentId::from_uuid(Uuid::from_u128(0xa1));
    let claimed = ProbeTestRepository::claim(&*api.agents, tenant(HOME), agent, at(1), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    let result = protocol::ProbeTestResult {
        started_at: at(1),
        requests: vec![request_record(
            &format!("https://cdn.example.com/live/master.m3u8?token={SECRET}"),
            "MISS",
        )],
        outcome: protocol::ProbeTestOutcome::Ok(protocol::ProbeTestFindings {
            manifest: "ladder".to_owned(),
            renditions: vec![protocol::RenditionSummary {
                key: "video/720p.m3u8".to_owned(),
                bandwidth: Some(3_000_000),
                resolution: Some("1280x720".to_owned()),
                codecs: None,
            }],
            target_duration: Some(SignedDuration::from_secs(6)),
            live: Some(true),
            program_date_time: Some(true),
            encryption: Some("none".to_owned()),
            diagnostics: vec![protocol::SpecWarning {
                line: Some(4),
                message: format!("the URI carries {SECRET}"),
                code: None,
            }],
            notes: Vec::new(),
        }),
    };
    ProbeTestRepository::complete(
        &*api.agents,
        tenant(HOME),
        id,
        agent,
        &stored(&result),
        at(2),
    )
    .await
    .unwrap();
    let (status, text) = api
        .text(Role::Operator, &format!("/api/v1/probe-tests/{id}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        !text.contains("s3cr3t"),
        "the result shows the secret: {text}"
    );
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["status"], "completed");
    let result = &body["result"];
    assert_eq!(
        result["requests"][0]["url"],
        "https://cdn.example.com/live/master.m3u8?token=REDACTED"
    );
    assert_eq!(result["requests"][0]["time_to_first_byte_ms"], 42.0);
    assert_eq!(result["findings"]["target_duration_ms"], 6_000.0);
    assert_eq!(
        result["findings"]["renditions"][0]["resolution"],
        "1280x720"
    );
    assert_eq!(
        result["findings"]["diagnostics"][0]["message"],
        "the URI carries REDACTED"
    );
    assert_eq!(result["failure"], Value::Null);
}

#[tokio::test]
async fn a_tenant_has_ten_probe_tests_open_and_each_is_read_by_its_requester_or_an_admin() {
    let api = Api::new().await;
    let post = || {
        request(
            "POST",
            "/api/v1/probe-tests",
            Some(test_body("https://cdn.example.com/live/master.m3u8")),
        )
    };
    let mut ids = Vec::new();
    for _ in 0..ProbeTestService::MAX_OPEN_PER_TENANT {
        let (response, created) = api.call_as(actor(HOME, Role::Operator), post()).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED, "{created}");
        ids.push(created["id"].as_str().unwrap().to_owned());
    }
    let (response, problem) = api.call_as(actor(HOME, Role::Operator), post()).await;
    assert_eq!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "{problem}"
    );
    assert_eq!(problem_code(&problem), "too_many_probe_tests");
    // Another tenant is not held up by this one.
    let (response, _) = api.call_as(actor(OTHER, Role::Operator), post()).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    // The requester and an administrator read a test; another operator of the tenant does not
    // learn that it exists.
    let path = format!("/api/v1/probe-tests/{}", ids[0]);
    let colleague = Actor::new(
        tenant(HOME),
        UserId::from_uuid(Uuid::from_u128(0xcafe)),
        Role::Operator,
    );
    let admin = Actor::new(
        tenant(HOME),
        UserId::from_uuid(Uuid::from_u128(0xad)),
        Role::Admin,
    );
    for (who, expected) in [
        (actor(HOME, Role::Operator), StatusCode::OK),
        (admin, StatusCode::OK),
        (colleague, StatusCode::NOT_FOUND),
    ] {
        let (response, body) = api.call_as(who, request("GET", &path, None)).await;
        assert_eq!(response.status(), expected, "{body}");
    }

    // Past their deadline the tests stop counting, expired or not yet marked.
    api.clock.advance(SignedDuration::from_secs(31));
    let (response, _) = api.call_as(actor(HOME, Role::Operator), post()).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    // The document states the limit the service applies.
    let (_, spec) = api.get("/api/openapi.json").await;
    let described = spec["paths"]["/api/v1/probe-tests"]["post"]["responses"]["429"]["description"]
        .as_str()
        .unwrap();
    assert!(
        described.contains(&format!(
            "has {} probe tests",
            ProbeTestService::MAX_OPEN_PER_TENANT
        )),
        "{described}"
    );
}

#[tokio::test]
async fn a_probe_test_needs_its_permission_before_anything_sent_is_read() {
    let api = Api::new().await;
    // A viewer gets 403, not the 422 the body would earn.
    let (response, body) = api
        .call_as(
            actor(HOME, Role::Viewer),
            request("POST", "/api/v1/probe-tests", Some(test_body("ftp://nope"))),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{body}");
    assert_eq!(problem_code(&body), "forbidden");
    let (response, body) = api
        .call_as(
            actor(HOME, Role::Operator),
            request("POST", "/api/v1/probe-tests", Some(test_body("ftp://nope"))),
        )
        .await;
    assert_eq!(
        response.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "{body}"
    );
    assert_eq!(fields(&body), ["source.url"]);
    let (response, _) = api
        .call_as(
            actor(HOME, Role::Viewer),
            request(
                "GET",
                &format!("/api/v1/probe-tests/{}", Uuid::from_u128(1)),
                None,
            ),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_openapi_document_describes_the_status_routes() {
    let api = Api::new().await;
    let (_, spec) = api.get("/api/openapi.json").await;
    for (path, method) in [
        ("/api/v1/status", "get"),
        ("/api/v1/channels/{id}/status", "get"),
        ("/api/v1/endpoints/{id}/status", "get"),
        ("/api/v1/endpoints/{id}/timeline", "get"),
        ("/api/v1/endpoints/{id}/status-changes", "get"),
        ("/api/v1/endpoints/{id}/polls", "get"),
        ("/api/v1/endpoints/{id}/samples", "get"),
        ("/api/v1/agents", "get"),
        ("/api/v1/probe-tests", "post"),
        ("/api/v1/probe-tests/{id}", "get"),
        ("/api/v1/events", "get"),
    ] {
        assert!(spec["paths"][path][method].is_object(), "{method} {path}");
    }
    for schema in [
        "StatusChangeEvent",
        "StreamReadyEvent",
        "StreamResyncEvent",
        "StreamClosedEvent",
        "RequestRecord",
        "LadderRead",
        "RenditionRead",
        "PlaylistSnapshot",
        "FetchFailure",
        "ProbeTestResult",
    ] {
        assert!(
            spec["components"]["schemas"][schema].is_object(),
            "{schema}"
        );
    }
    // The agents' records have schemas of their own, so a client gets typed fields.
    let schemas = &spec["components"]["schemas"];
    let typed = |value: &Value| value.to_string().contains("#/components/schemas/");
    assert!(
        typed(&schemas["Poll"]["properties"]["ladder"]),
        "{}",
        schemas["Poll"]
    );
    assert!(typed(&schemas["Poll"]["properties"]["renditions"]["items"]));
    assert!(typed(&schemas["Sample"]["properties"]["request"]));
    assert!(typed(&schemas["Sample"]["properties"]["failure"]));
    assert!(typed(&schemas["ProbeTest"]["properties"]["result"]));
}
