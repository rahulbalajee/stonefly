//! Router tests for the agent listener (`/agent/v1`): tokens, registration, the long poll with
//! credentials, observation batches (413 when too large, 415 when not sent as JSON, 400 when
//! not JSON, 409 when fenced, 422 when invalid) and probe-test results. In-memory fakes, fixed
//! clock, sequential ids.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use jiff::{SignedDuration, Timestamp};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use stonefly_api::{AgentState, HttpLimits, LongPoll, agent_router};
use stonefly_application::agents::{
    AgentService, AgentSettings, AgentTokenService, NewProbeTest, ProbeTestService,
};
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::ingest::{IngestService, IngestWindow};
use stonefly_application::monitoring::{
    AuthProfileService, CreateAuthProfile, IngestScrubber, ProbeSecrets, RecordScrubber,
};
use stonefly_application::ports::{
    AgentToken, AgentTokenRepository, AssignedProfile, Clock, MemoryResetCause, TokenMinter,
    WriteOutcome,
};
use stonefly_domain::agents::{AgentId, AgentName, AgentTokenId, Region};
use stonefly_domain::identity::{Actor, Role, TenantId, UserId};
use stonefly_domain::monitoring::{
    AllowedHosts, AuthProfileName, ChannelId, Credential, Endpoint, EndpointId, EndpointName,
    EndpointSource, Labels, NewEndpoint, PlaybackUrl, ProbeProfileId, StaticCredential,
    StreamFormat,
};
use stonefly_testkit::{
    FakeCipher, FakeTokenMinter, FixedClock, InMemoryAgentStore, InMemoryMonitoringStore,
    SequentialIds,
};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

const LIMITS: HttpLimits = HttpLimits {
    request_timeout: Duration::from_secs(5),
    body_limit_bytes: 4 * 1024 * 1024,
};

const TENANT: u128 = 0xaaaa;
const AGENT: u128 = 0xa1;
const SECRET_VALUE: &str = "header-secret-for-the-agent";

struct Listener {
    shutdown: CancellationToken,
    store: Arc<InMemoryAgentStore>,
    monitoring: Arc<InMemoryMonitoringStore>,
    cipher: Arc<FakeCipher>,
    clock: Arc<FixedClock>,
    tokens: Arc<AgentTokenService>,
    tests: ProbeTestService,
    auth: AuthProfileService,
    app: Router,
    token: String,
}

fn tenant() -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(TENANT))
}

async fn listener(long_poll: LongPoll) -> Listener {
    let store = Arc::new(InMemoryAgentStore::default());
    let monitoring = Arc::new(InMemoryMonitoringStore::default());
    let cipher = Arc::new(FakeCipher::default());
    let clock = Arc::new(FixedClock::default_start());
    let ids = Arc::new(SequentialIds::default());
    let tokens = Arc::new(AgentTokenService::new(
        store.clone(),
        Arc::new(FakeTokenMinter::default()),
        clock.clone(),
        ids.clone(),
    ));
    let secrets = Arc::new(ProbeSecrets::new(monitoring.clone(), cipher.clone()));
    let agents = Arc::new(AgentService::new(
        store.clone(),
        store.clone(),
        secrets.clone(),
        clock.clone(),
        // Its own sequence: the first agent registered is AGENT.
        Arc::new(SequentialIds::starting_after(
            u64::try_from(AGENT - 1).unwrap(),
        )),
        AgentSettings::default(),
    ));
    let ingest = Arc::new(IngestService::new(
        store.clone(),
        agents.clone(),
        Arc::new(IngestScrubber::new(secrets, clock.clone())),
        clock.clone(),
        ids.clone(),
        IngestWindow::default(),
    ));
    let created = tokens
        .create(
            tenant(),
            AgentName::parse("home agents").unwrap(),
            Region::parse("home").unwrap(),
        )
        .await
        .unwrap();
    let shutdown = CancellationToken::new();
    let app = agent_router(
        AgentState {
            tokens: tokens.clone(),
            agents,
            ingest,
            long_poll,
            shutdown: shutdown.clone(),
        },
        &LIMITS,
    );
    Listener {
        shutdown,
        tests: ProbeTestService::new(
            store.clone(),
            Arc::new(RecordScrubber::new(monitoring.clone(), cipher.clone())),
            clock.clone(),
            ids.clone(),
            ProbeTestService::DEFAULT_TTL,
        ),
        auth: AuthProfileService::new(monitoring.clone(), cipher.clone(), clock.clone(), ids),
        token: created.secret.expose_secret().to_owned(),
        monitoring,
        cipher,
        store,
        clock,
        tokens,
        app,
    }
}

fn quick() -> LongPoll {
    LongPoll {
        hold: Duration::from_millis(300),
        recheck: Duration::from_millis(50),
    }
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, String, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, content_type, body)
}

fn post(path: &str, token: Option<&str>, body: &Value) -> Request<Body> {
    let mut request = Request::post(path).header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    request.body(Body::from(body.to_string())).unwrap()
}

fn get(path: &str, token: &str) -> Request<Body> {
    Request::get(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

fn register_body(protocol_version: u32) -> Value {
    json!({
        "name": "agent-0",
        "agent_version": "0.1.0",
        "protocol_version": protocol_version,
        "capabilities": {
            "source_kinds": ["static"],
            "credential_kinds": ["static", "signed_url_v9"],
            "formats": ["hls"]
        }
    })
}

async fn registered(long_poll: LongPoll) -> Listener {
    let l = listener(long_poll).await;
    let (status, _, _) = send(
        &l.app,
        post("/agent/v1/register", Some(&l.token), &register_body(1)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    l
}

fn endpoint(n: u128, auth: Option<stonefly_domain::monitoring::AuthProfileId>) -> Endpoint {
    Endpoint::new(NewEndpoint {
        id: EndpointId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(),
        channel_id: ChannelId::from_uuid(Uuid::from_u128(10)),
        name: EndpointName::parse(&format!("cdn {n}")).unwrap(),
        labels: Labels::default(),
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn.example.com/live/master.m3u8").unwrap(),
        },
        auth_profile_id: auth,
        probe_profile_id: ProbeProfileId::STANDARD,
        enabled: true,
        now: Timestamp::constant(1_800_000_000, 0),
    })
}

fn agent() -> AgentId {
    AgentId::from_uuid(Uuid::from_u128(AGENT))
}

fn assignments_path(version: Option<&str>) -> String {
    let mut path = format!("/agent/v1/assignments?agent_id={}", Uuid::from_u128(AGENT));
    if let Some(version) = version {
        path.push_str(&format!("&version={version}"));
    }
    path
}

fn read(at: Timestamp, sequence: u64) -> Value {
    json!({
        "rendition": "v.m3u8",
        "started_at": at.to_string(),
        "elapsed": "PT0.05S",
        "outcome": { "ok": {
            "target_duration": "PT6S",
            "newest_sequence": sequence,
            "segment_count": 5,
            "newest_segment_duration": "PT6S",
            "mean_segment_duration": "PT6S",
            "ended": false,
            "timeline_breaks_known_from": sequence.saturating_sub(4)
        }},
        "request": { "url": "https://cdn.example.com/live/v.m3u8", "status": 200,
                     "elapsed": "PT0.05S", "bytes": 512 }
    })
}

fn batch(batch_id: u128, reports: Vec<Value>) -> Value {
    json!({
        "agent_id": Uuid::from_u128(AGENT),
        "batch_id": Uuid::from_u128(batch_id),
        "reports": Value::Array(reports)
    })
}

fn report(endpoint: u128, generation: i64, reads: Vec<Value>) -> Value {
    json!({
        "endpoint_id": Uuid::from_u128(endpoint),
        "generation": generation,
        "polls": reads.into_iter().map(|r| json!({ "renditions": [r] })).collect::<Vec<_>>()
    })
}

fn now(l: &Listener) -> Timestamp {
    l.clock.now()
}

// --- authentication ---------------------------------------------------------------------------

#[tokio::test]
async fn a_missing_wrong_or_revoked_token_is_401() {
    let l = listener(quick()).await;
    let unknown = format!("sfa_{}", "9".repeat(64));
    for token in [None, Some(unknown.as_str())] {
        let (status, content_type, body) =
            send(&l.app, post("/agent/v1/register", token, &register_body(1))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(content_type, "application/problem+json");
        assert_eq!(body["code"], "unauthenticated");
    }
    let (status, _, _) = send(
        &l.app,
        post("/agent/v1/register", Some(&l.token), &register_body(1)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let id = l.tokens.list(tenant()).await.unwrap()[0].id;
    l.tokens.revoke(tenant(), id).await.unwrap();
    let (status, _, body) = send(&l.app, get(&assignments_path(None), &l.token)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "unauthenticated");
    // The problem never echoes the token.
    assert!(!body.to_string().contains(&l.token));
}

/// A token is looked up only when it has the agent token's form, `sfa_` and 64 lowercase hex
/// characters. Anything else gets the same 401 as an unknown token, even a string the store
/// would resolve, and the answer never echoes what was presented.
#[tokio::test]
async fn a_token_not_of_the_agent_token_form_is_401_without_a_lookup() {
    let l = listener(quick()).await;
    let old_form = "agent-token-of-another-form";
    let stored = l
        .store
        .insert(
            &AgentToken {
                id: AgentTokenId::from_uuid(Uuid::from_u128(0x70)),
                tenant_id: tenant(),
                name: AgentName::parse("another form").unwrap(),
                region: Region::parse("home").unwrap(),
                created_at: l.clock.now(),
                revoked_at: None,
            },
            &FakeTokenMinter::default().hash(old_form),
            &AuditEntry {
                id: Uuid::from_u128(0x71),
                tenant_id: tenant(),
                occurred_at: l.clock.now(),
                actor: AuditActor::System("test"),
                action: "agent_token.created",
                target_kind: "agent_token",
                target_id: None,
                details: json!({}),
            },
        )
        .await
        .unwrap();
    assert_eq!(stored, WriteOutcome::Written);
    assert!(l.tokens.authenticate(old_form).await.unwrap().is_some());

    let presented = [
        old_form.to_owned(),
        l.token[4..].to_owned(),
        format!("SFA_{}", &l.token[4..]),
        l.token.to_uppercase(),
        l.token[..67].to_owned(),
        format!("{}0", l.token),
    ];
    for token in &presented {
        let (status, content_type, body) = send(
            &l.app,
            post("/agent/v1/register", Some(token), &register_body(1)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{token}");
        assert_eq!(content_type, "application/problem+json");
        assert_eq!(body["code"], "unauthenticated");
        assert!(!body.to_string().contains(token.as_str()), "{body}");
    }
    let (status, _, _) = send(
        &l.app,
        post("/agent/v1/register", Some(&l.token), &register_body(1)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

// --- registration -----------------------------------------------------------------------------

fn deregister_body(agent: u128) -> Value {
    json!({ "agent_id": Uuid::from_u128(agent) })
}

fn other_tenant() -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(0xbbbb_0000))
}

/// A stopping agent deregisters: 204, and 204 again when it repeats the call (a lost answer
/// may be retried). From then on it is an unknown agent, told to register, whatever it sends;
/// its endpoints stay assigned to it until the engine's next pass moves them (ADR 0013).
#[tokio::test]
async fn a_stopping_agent_deregisters_once_and_is_then_an_unknown_agent() {
    let l = registered(quick()).await;
    l.store.assign(endpoint(20, None), Some(agent()), 1, None);
    let deregistered_at = now(&l);
    for _ in 0..2 {
        let (status, _, body) = send(
            &l.app,
            post(
                "/agent/v1/deregister",
                Some(&l.token),
                &deregister_body(AGENT),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        l.clock.advance(SignedDuration::from_secs(1));
    }
    let record = l
        .store
        .agents()
        .into_iter()
        .find(|record| record.id == agent())
        .unwrap();
    assert_eq!(
        record.deregistered_at,
        Some(deregistered_at),
        "the first one"
    );

    let (status, _, body) = send(&l.app, get(&assignments_path(None), &l.token)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "unknown_agent");
    let late = batch(1, vec![report(20, 1, vec![read(now(&l), 1)])]);
    let (status, _, body) = send(
        &l.app,
        post("/agent/v1/observations", Some(&l.token), &late),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "unknown_agent");
    assert!(
        l.store
            .stored(EndpointId::from_uuid(Uuid::from_u128(20)))
            .is_none()
    );
    // A refused request is no heartbeat.
    let after = l
        .store
        .agents()
        .into_iter()
        .find(|record| record.id == agent())
        .unwrap();
    assert_eq!(after.last_seen_at, record.last_seen_at);
}

/// Deregistering answers as every other call: an agent of another tenant's token is 404
/// `unknown_agent` exactly as an id nobody has, and stays registered; a revoked token is 401.
#[tokio::test]
async fn deregistering_answers_another_tenants_agent_and_a_revoked_token_as_any_call() {
    let l = registered(quick()).await;
    let foreign = l
        .tokens
        .create(
            other_tenant(),
            AgentName::parse("their agents").unwrap(),
            Region::parse("home").unwrap(),
        )
        .await
        .unwrap();
    let foreign = foreign.secret.expose_secret().to_owned();
    let (status, _, theirs) = send(
        &l.app,
        post("/agent/v1/register", Some(&foreign), &register_body(1)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let theirs: u128 = theirs["agent_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap()
        .as_u128();

    let deregister = |agent: u128| {
        post(
            "/agent/v1/deregister",
            Some(&l.token),
            &deregister_body(agent),
        )
    };
    let nobody = send(&l.app, deregister(0xdead)).await;
    assert_eq!(nobody.0, StatusCode::NOT_FOUND, "{}", nobody.2);
    assert_eq!(nobody.2["code"], "unknown_agent");
    assert_eq!(send(&l.app, deregister(theirs)).await, nobody);
    let theirs_path = format!("/agent/v1/assignments?agent_id={}", Uuid::from_u128(theirs));
    let (status, _, body) = send(&l.app, get(&theirs_path, &foreign)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        l.store
            .agents()
            .iter()
            .all(|record| record.deregistered_at.is_none())
    );

    let id = l.tokens.list(tenant()).await.unwrap()[0].id;
    l.tokens.revoke(tenant(), id).await.unwrap();
    let (status, _, body) = send(&l.app, deregister(AGENT)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(
        body,
        send(&l.app, get(&assignments_path(None), &l.token)).await.2
    );
}

#[tokio::test]
async fn registration_returns_the_tokens_region_and_refuses_other_protocols() {
    let l = listener(quick()).await;
    let (status, _, body) = send(
        &l.app,
        post("/agent/v1/register", Some(&l.token), &register_body(2)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "unsupported_protocol");

    let (status, _, body) = send(
        &l.app,
        post("/agent/v1/register", Some(&l.token), &register_body(1)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["region"], "home");
    assert_eq!(body["protocol_version"], 1);
    assert_eq!(body["liveness_timeout"], "PT15S");
    assert_eq!(body["server_time"], now(&l).to_string());
    assert_eq!(body["agent_id"], Uuid::from_u128(AGENT).to_string());
    // The kind it does not know is left out; the ones it knows are kept.
    let agents = l.store.agents();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].capabilities.credential_kinds.len(), 1);
}

/// The server mints the agent id: one an agent sends is ignored, so it cannot pick an id that
/// wins the endpoints it wants (rendezvous weights are public), and each registration is a new
/// agent.
#[tokio::test]
async fn the_server_mints_the_agent_id_and_ignores_one_the_agent_sends() {
    let l = listener(quick()).await;
    let mut chosen = register_body(1);
    chosen["agent_id"] = json!(Uuid::from_u128(0xc0ffee));
    let mut minted = Vec::new();
    for _ in 0..2 {
        let (status, _, body) =
            send(&l.app, post("/agent/v1/register", Some(&l.token), &chosen)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        minted.push(body["agent_id"].as_str().unwrap().to_owned());
    }
    assert_eq!(
        minted,
        [
            Uuid::from_u128(AGENT).to_string(),
            Uuid::from_u128(AGENT + 1).to_string()
        ]
    );
    let ids: Vec<_> = l.store.agents().iter().map(|a| a.id.as_uuid()).collect();
    assert!(!ids.contains(&Uuid::from_u128(0xc0ffee)));
}

/// A token's live agents are capped (16 by default): the next registration is refused with
/// 429 `too_many_agents`, which the agent retries with backoff.
#[tokio::test]
async fn registrations_beyond_the_tokens_cap_are_429_too_many_agents() {
    let l = listener(quick()).await;
    for _ in 0..AgentSettings::default().max_agents_per_token {
        let (status, _, _) = send(
            &l.app,
            post("/agent/v1/register", Some(&l.token), &register_body(1)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, content_type, body) = send(
        &l.app,
        post("/agent/v1/register", Some(&l.token), &register_body(1)),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(content_type, "application/problem+json");
    assert_eq!(body["code"], "too_many_agents");
    assert_eq!(body["title"], "Too Many Requests");
    assert!(body["detail"].as_str().unwrap().contains("16 live agents"));
}

// --- the long poll ----------------------------------------------------------------------------

#[tokio::test]
async fn an_unregistered_agent_is_told_to_register() {
    let l = listener(quick()).await;
    let (status, _, body) = send(&l.app, get(&assignments_path(None), &l.token)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "unknown_agent");
}

#[tokio::test]
async fn the_first_poll_answers_at_once_with_credentials_and_an_unchanged_set_is_held() {
    let l = registered(quick()).await;
    let profile = l
        .auth
        .create(
            &Actor::new(
                tenant(),
                UserId::from_uuid(Uuid::from_u128(0xbbbb)),
                Role::Admin,
            ),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: AllowedHosts::parse(&["cdn.example.com"]).unwrap(),
                credential: Credential::Static(
                    StaticCredential::new(
                        vec![("X-Token".to_owned(), SecretString::from(SECRET_VALUE))],
                        Vec::new(),
                        Vec::new(),
                        None,
                    )
                    .unwrap(),
                ),
            },
        )
        .await
        .unwrap();
    l.store.assign(
        endpoint(20, Some(profile.id())),
        Some(agent()),
        1,
        Some(AssignedProfile {
            id: profile.id(),
            allowed_hosts: profile.allowed_hosts().clone(),
            version: profile.version(),
        }),
    );

    let started = Instant::now();
    let (status, _, body) = send(&l.app, get(&assignments_path(None), &l.token)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(started.elapsed() < Duration::from_millis(250));
    let assignment = &body["assignments"][0];
    assert_eq!(assignment["endpoint_id"], Uuid::from_u128(20).to_string());
    assert_eq!(assignment["generation"], 1);
    assert_eq!(assignment["format"], "hls");
    assert_eq!(
        assignment["source"],
        json!({ "kind": "static", "url": "https://cdn.example.com/live/master.m3u8" })
    );
    // The one place a secret leaves the server: to the agent, over this listener.
    assert_eq!(
        assignment["credential"]["headers"],
        // Header names are stored lowercase, as HTTP/2 sends them.
        json!([["x-token", SECRET_VALUE]])
    );
    assert_eq!(assignment["allowed_hosts"], json!(["cdn.example.com"]));
    assert_eq!(assignment["probe"]["profile"], "standard");

    // Nothing changed: held for the whole hold, then answered without a set.
    let version = body["version"].as_str().unwrap().to_owned();
    let started = Instant::now();
    let (status, _, body) = send(&l.app, get(&assignments_path(Some(&version)), &l.token)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(body["assignments"], Value::Null);
    assert_eq!(body["version"], version);
}

fn last_seen(l: &Listener) -> Timestamp {
    l.store
        .agents()
        .into_iter()
        .find(|record| record.id == agent())
        .unwrap()
        .last_seen_at
}

/// Only a request's arrival is a heartbeat: a held poll's rechecks are not, so an agent that
/// froze or lost the network during a hold is dead one liveness timeout after its last request,
/// not a whole hold later.
#[tokio::test]
async fn a_held_poll_is_a_heartbeat_on_arrival_only() {
    let l = registered(LongPoll {
        hold: Duration::from_millis(600),
        recheck: Duration::from_millis(50),
    })
    .await;
    let (_, _, first) = send(&l.app, get(&assignments_path(None), &l.token)).await;
    let version = first["version"].as_str().unwrap().to_owned();
    let arrived = l.clock.now();
    assert_eq!(last_seen(&l), arrived);
    let held = tokio::spawn({
        let app = l.app.clone();
        let request = get(&assignments_path(Some(&version)), &l.token);
        async move { send(&app, request).await }
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    l.clock.advance(SignedDuration::from_secs(10));
    let (status, _, body) = held.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["version"], version);
    assert_eq!(last_seen(&l), arrived);
}

/// A poll held when the process begins to shut down answers at once, with the version it was
/// given, so the graceful shutdown does not wait out the hold; one arriving after answers at
/// once too.
#[tokio::test]
async fn a_held_poll_answers_at_once_when_the_server_shuts_down() {
    let l = registered(LongPoll {
        hold: Duration::from_secs(20),
        recheck: Duration::from_millis(50),
    })
    .await;
    let (_, _, first) = send(&l.app, get(&assignments_path(None), &l.token)).await;
    let version = first["version"].as_str().unwrap().to_owned();
    let held = tokio::spawn({
        let app = l.app.clone();
        let request = get(&assignments_path(Some(&version)), &l.token);
        async move { send(&app, request).await }
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    let started = Instant::now();
    l.shutdown.cancel();
    let (status, _, body) = held.await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["version"], version);
    assert_eq!(body["assignments"], Value::Null);

    let started = Instant::now();
    let (status, _, body) = send(&l.app, get(&assignments_path(Some(&version)), &l.token)).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["version"], version);
}

/// A token revoked while its agent holds a poll ends the poll with 401, as it refuses every
/// later request: the agent is not left waiting out the hold, nor handed a credential.
#[tokio::test]
async fn a_held_poll_of_a_revoked_token_ends_with_401() {
    let l = registered(LongPoll {
        hold: Duration::from_secs(20),
        recheck: Duration::from_millis(50),
    })
    .await;
    let (_, _, first) = send(&l.app, get(&assignments_path(None), &l.token)).await;
    let version = first["version"].as_str().unwrap().to_owned();
    let held = tokio::spawn({
        let app = l.app.clone();
        let request = get(&assignments_path(Some(&version)), &l.token);
        async move { send(&app, request).await }
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    let started = Instant::now();
    let token = l.tokens.list(tenant()).await.unwrap()[0].id;
    l.tokens.revoke(tenant(), token).await.unwrap();
    let (status, _, body) = held.await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["code"], "unauthenticated");
}

#[tokio::test]
async fn a_probe_test_ends_the_hold_and_its_result_is_taken_once() {
    let l = registered(LongPoll {
        hold: Duration::from_secs(4),
        recheck: Duration::from_millis(50),
    })
    .await;
    let (_, _, first) = send(&l.app, get(&assignments_path(None), &l.token)).await;
    let version = first["version"].as_str().unwrap().to_owned();
    let test = l
        .tests
        .create(
            &Actor::new(
                tenant(),
                UserId::from_uuid(Uuid::from_u128(0xbbbb)),
                Role::Operator,
            ),
            NewProbeTest {
                format: StreamFormat::Hls,
                source: EndpointSource::Static {
                    url: PlaybackUrl::parse("https://cdn.example.com/live/master.m3u8").unwrap(),
                },
                auth_profile_id: None,
            },
        )
        .await
        .unwrap();
    let started = Instant::now();
    let (status, _, body) = send(&l.app, get(&assignments_path(Some(&version)), &l.token)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(body["probe_tests"][0]["id"], test.id.to_string());
    assert_eq!(
        body["probe_tests"][0]["deadline"],
        test.expires_at.to_string()
    );

    let result = json!({
        "started_at": now(&l).to_string(),
        "outcome": { "ok": { "manifest": "ladder", "live": true } }
    });
    let path = format!(
        "/agent/v1/probe-tests/{}/result?agent_id={}",
        test.id,
        Uuid::from_u128(AGENT)
    );
    let (status, _, _) = send(&l.app, post(&path, Some(&l.token), &result)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, body) = send(&l.app, post(&path, Some(&l.token), &result)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "conflict");
}

async fn profile_with_secret(l: &Listener) -> AssignedProfile {
    let profile = l
        .auth
        .create(
            &Actor::new(
                tenant(),
                UserId::from_uuid(Uuid::from_u128(0xbbbb)),
                Role::Admin,
            ),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: AllowedHosts::parse(&["cdn.example.com"]).unwrap(),
                credential: Credential::Static(
                    StaticCredential::new(
                        vec![("X-Token".to_owned(), SecretString::from(SECRET_VALUE))],
                        Vec::new(),
                        Vec::new(),
                        None,
                    )
                    .unwrap(),
                ),
            },
        )
        .await
        .unwrap();
    AssignedProfile {
        id: profile.id(),
        allowed_hosts: profile.allowed_hosts().clone(),
        version: profile.version(),
    }
}

fn counted(rendered: &str, name: &str, label: &str) -> Vec<String> {
    rendered
        .lines()
        .filter(|line| line.starts_with(&format!("{name}{{")) && line.contains(label))
        .map(str::to_owned)
        .collect()
}

/// `stonefly_assignment_credentials_withheld_total` for one `kind`, 0 before its first count.
fn withheld_count(metrics: &PrometheusHandle, kind: &str) -> u64 {
    let rendered = metrics.render();
    let lines = counted(
        &rendered,
        "stonefly_assignment_credentials_withheld_total",
        &format!(r#"kind="{kind}""#),
    );
    assert!(lines.len() <= 1, "{rendered}");
    lines
        .first()
        .map_or(0, |line| line.rsplit(' ').next().unwrap().parse().unwrap())
}

/// A query value as the agent's client sends it: a version may hold `+`, which a query would
/// otherwise read as a space.
fn encoded(version: &str) -> String {
    version.replace('+', "%2B")
}

/// An assignment whose credential cannot be opened is withheld, logged and counted; one whose
/// credential cannot be read just now answers 503, which the agent retries.
#[tokio::test]
async fn a_credential_that_cannot_be_opened_is_withheld_and_one_unreadable_now_is_503() {
    let metrics = metrics();
    let l = registered(quick()).await;
    let profile = profile_with_secret(&l).await;
    l.store.assign(
        endpoint(20, Some(profile.id)),
        Some(agent()),
        1,
        Some(profile),
    );
    l.store.assign(endpoint(21, None), Some(agent()), 1, None);
    l.cipher.set_configured(false);
    let (status, _, body) = send(&l.app, get(&assignments_path(None), &l.token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["assignments"].as_array().unwrap().len(), 1);
    assert_eq!(withheld_count(metrics, "assignment"), 1);

    // The agent's next poll opens the credential again (ADR 0013) and fails again: that attempt
    // is no news, so the poll is held, and its rechecks must not replace the view before its
    // withholding is logged and counted. The rechecks do not reopen it, so it counts once.
    let version = body["version"].as_str().unwrap();
    assert!(version.contains('+'), "{version}");
    let (status, _, body) = send(
        &l.app,
        get(&assignments_path(Some(&encoded(version))), &l.token),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["assignments"], Value::Null, "{body}");
    assert_eq!(withheld_count(metrics, "assignment"), 2);

    l.cipher.set_configured(true);
    l.monitoring.set_available(false);
    let (status, content_type, body) = send(&l.app, get(&assignments_path(None), &l.token)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(content_type, "application/problem+json");
    assert_eq!(body["code"], "unavailable");
}

/// A probe test of the stream with this auth profile, queued by an operator.
async fn queue_test(
    l: &Listener,
    profile: stonefly_domain::monitoring::AuthProfileId,
) -> stonefly_application::ports::ProbeTest {
    l.tests
        .create(
            &Actor::new(
                tenant(),
                UserId::from_uuid(Uuid::from_u128(0xbbbb)),
                Role::Operator,
            ),
            NewProbeTest {
                format: StreamFormat::Hls,
                source: EndpointSource::Static {
                    url: PlaybackUrl::parse("https://cdn.example.com/live/master.m3u8").unwrap(),
                },
                auth_profile_id: Some(profile),
            },
        )
        .await
        .unwrap()
}

/// A probe test whose credential cannot be opened is failed by the server with a result in the
/// protocol's own form, which the console reads like an agent's, and counted.
#[tokio::test]
async fn a_probe_test_whose_credential_cannot_be_opened_is_failed_in_the_protocols_form() {
    let metrics = metrics();
    let l = registered(quick()).await;
    let profile = profile_with_secret(&l).await;
    let test = l
        .tests
        .create(
            &Actor::new(
                tenant(),
                UserId::from_uuid(Uuid::from_u128(0xbbbb)),
                Role::Operator,
            ),
            NewProbeTest {
                format: StreamFormat::Hls,
                source: EndpointSource::Static {
                    url: PlaybackUrl::parse("https://cdn.example.com/live/master.m3u8").unwrap(),
                },
                auth_profile_id: Some(profile.id),
            },
        )
        .await
        .unwrap();
    l.cipher.set_configured(false);
    let (status, _, body) = send(&l.app, get(&assignments_path(None), &l.token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["probe_tests"], json!([]));
    let stored =
        stonefly_application::ports::ProbeTestRepository::get(l.store.as_ref(), tenant(), test.id)
            .await
            .unwrap()
            .unwrap()
            .result
            .unwrap();
    let result: stonefly_protocol::ProbeTestResult = serde_json::from_value(stored).unwrap();
    let stonefly_protocol::ProbeTestOutcome::Failed(failure) = result.outcome else {
        panic!("not failed");
    };
    assert_eq!(failure.kind, stonefly_protocol::FailureKind::Blocked);
    assert!(failure.detail.starts_with("not run:"), "{}", failure.detail);
    assert_eq!(withheld_count(metrics, "probe_test"), 1);

    // An agent already in step with its set: a poll that fails a test is no news, so it is
    // held, and its rechecks must not replace the view before the failure is logged and
    // counted. The rechecks claim nothing more, so it counts once.
    let second = queue_test(&l, profile.id).await;
    let version = body["version"].as_str().unwrap();
    let (status, _, body) = send(
        &l.app,
        get(&assignments_path(Some(&encoded(version))), &l.token),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (&body["assignments"], &body["probe_tests"]),
        (&Value::Null, &json!([])),
        "{body}"
    );
    let failed = stonefly_application::ports::ProbeTestRepository::get(
        l.store.as_ref(),
        tenant(),
        second.id,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(failed.result.is_some(), "{failed:?}");
    assert_eq!(withheld_count(metrics, "probe_test"), 2);

    // A test queued while a poll is held is claimed by one of its rechecks and failed there:
    // that look has no news either, and is recorded before the next recheck replaces it.
    let path = assignments_path(Some(&encoded(body["version"].as_str().unwrap())));
    let (app, token) = (l.app.clone(), l.token.clone());
    let held = tokio::spawn(async move { send(&app, get(&path, &token)).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let third = queue_test(&l, profile.id).await;
    let (status, _, body) = held.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["probe_tests"], json!([]), "{body}");
    let failed =
        stonefly_application::ports::ProbeTestRepository::get(l.store.as_ref(), tenant(), third.id)
            .await
            .unwrap()
            .unwrap();
    assert!(failed.result.is_some(), "{failed:?}");
    assert_eq!(withheld_count(metrics, "probe_test"), 3);
}

/// A probe test's result is taken only from the agent that claimed it, under the token it
/// registered with: another token naming that agent is told it does not know the agent.
#[tokio::test]
async fn a_probe_test_result_from_another_token_is_404_unknown_agent() {
    let l = registered(quick()).await;
    let test = l
        .tests
        .create(
            &Actor::new(
                tenant(),
                UserId::from_uuid(Uuid::from_u128(0xbbbb)),
                Role::Operator,
            ),
            NewProbeTest {
                format: StreamFormat::Hls,
                source: EndpointSource::Static {
                    url: PlaybackUrl::parse("https://cdn.example.com/live/master.m3u8").unwrap(),
                },
                auth_profile_id: None,
            },
        )
        .await
        .unwrap();
    let (_, _, polled) = send(&l.app, get(&assignments_path(None), &l.token)).await;
    assert_eq!(polled["probe_tests"][0]["id"], test.id.to_string());
    let other = l
        .tokens
        .create(
            tenant(),
            AgentName::parse("second").unwrap(),
            Region::parse("home").unwrap(),
        )
        .await
        .unwrap();
    let path = format!(
        "/agent/v1/probe-tests/{}/result?agent_id={}",
        test.id,
        Uuid::from_u128(AGENT)
    );
    let result = json!({
        "started_at": now(&l).to_string(),
        "outcome": { "ok": { "manifest": "ladder" } }
    });
    let (status, _, body) = send(
        &l.app,
        post(&path, Some(other.secret.expose_secret()), &result),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "unknown_agent");
}

// --- observations -----------------------------------------------------------------------------

#[tokio::test]
async fn a_batch_is_judged_and_a_retry_is_recognised() {
    let l = registered(quick()).await;
    l.store.assign(endpoint(20, None), Some(agent()), 1, None);
    let body = batch(1, vec![report(20, 1, vec![read(now(&l), 1)])]);
    let (status, _, receipt) = send(
        &l.app,
        post("/agent/v1/observations", Some(&l.token), &body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["stored"], json!([Uuid::from_u128(20)]));
    let stored = l
        .store
        .stored(EndpointId::from_uuid(Uuid::from_u128(20)))
        .unwrap();
    assert_eq!(stored.changes.len(), 1);

    let (status, _, receipt) = send(
        &l.app,
        post("/agent/v1/observations", Some(&l.token), &body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(receipt["duplicates"], json!([Uuid::from_u128(20)]));
    assert_eq!(receipt["stored"], json!([]));
}

#[tokio::test]
async fn a_report_from_a_stale_generation_is_409_and_the_rest_is_stored() {
    let l = registered(quick()).await;
    l.store.assign(endpoint(20, None), Some(agent()), 1, None);
    l.store.assign(endpoint(21, None), Some(agent()), 4, None);
    let body = batch(
        1,
        vec![
            report(20, 1, vec![read(now(&l), 1)]),
            report(21, 3, vec![read(now(&l), 1)]),
        ],
    );
    let (status, content_type, body) = send(
        &l.app,
        post("/agent/v1/observations", Some(&l.token), &body),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(content_type, "application/problem+json");
    assert_eq!(body["code"], "stale_generation");
    assert_eq!(
        body["fenced"],
        json!([{ "endpoint_id": Uuid::from_u128(21), "current_generation": 4 }])
    );
    assert_eq!(body["receipt"]["stored"], json!([Uuid::from_u128(20)]));
    // The agent's own client decodes it.
    let decoded: stonefly_protocol::StaleGeneration = serde_json::from_value(body).unwrap();
    assert_eq!(decoded.fenced.len(), 1);
    assert!(
        l.store
            .stored(EndpointId::from_uuid(Uuid::from_u128(21)))
            .is_none()
    );
}

/// The process's metrics recorder, installed once for the whole test binary: the counters are
/// global, and only the test below moves the one it reads.
fn metrics() -> &'static PrometheusHandle {
    static HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();
    HANDLE.get_or_init(|| PrometheusBuilder::new().install_recorder().unwrap())
}

/// A stored memory the store could not read is logged and counted, by cause, and the report is
/// still stored: the endpoint leaves its status for unknown and is judged afresh.
#[tokio::test]
async fn a_memory_set_aside_is_counted_and_the_report_still_stored() {
    let metrics = metrics();
    let l = registered(quick()).await;
    l.store.assign(endpoint(20, None), Some(agent()), 1, None);
    let endpoint_20 = EndpointId::from_uuid(Uuid::from_u128(20));
    let first = batch(1, vec![report(20, 1, vec![read(now(&l), 1)])]);
    let (status, _, _) = send(
        &l.app,
        post("/agent/v1/observations", Some(&l.token), &first),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    l.store
        .make_memory_unreadable(endpoint_20, 0, MemoryResetCause::OlderFormat);
    let later = now(&l).checked_add(SignedDuration::from_secs(6)).unwrap();
    let second = batch(2, vec![report(20, 1, vec![read(later, 2)])]);
    let (status, _, receipt) = send(
        &l.app,
        post("/agent/v1/observations", Some(&l.token), &second),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["stored"], json!([Uuid::from_u128(20)]));
    let changes: Vec<_> = l
        .store
        .stored(endpoint_20)
        .unwrap()
        .changes
        .iter()
        .map(|change| (change.from.as_str(), change.to.as_str()))
        .collect();
    assert_eq!(
        changes,
        [("unknown", "up"), ("up", "unknown"), ("unknown", "up")]
    );
    let rendered = metrics.render();
    let counted: Vec<&str> = rendered
        .lines()
        .filter(|line| line.starts_with("stonefly_state_memory_resets_total{"))
        .collect();
    assert_eq!(counted.len(), 1, "{rendered}");
    assert!(counted[0].contains(r#"cause="older_format""#), "{rendered}");
    assert!(counted[0].contains(r#"source="ingest""#), "{rendered}");
    assert!(counted[0].ends_with(" 1"), "{rendered}");
}

#[tokio::test]
async fn a_batch_over_the_limit_is_413() {
    let l = registered(quick()).await;
    let at = now(&l);
    let reads = (0..501).map(|i| read(at, i)).collect();
    let (status, _, body) = send(
        &l.app,
        post(
            "/agent/v1/observations",
            Some(&l.token),
            &batch(1, vec![report(20, 1, reads)]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["code"], "payload_too_large");
}

/// A request with the agent's token and these bytes as its body, of `content_type`, with no
/// declared length unless `declared`.
fn raw(l: &Listener, content_type: &str, body: Vec<u8>, declared: bool) -> Request<Body> {
    let mut request = Request::post("/agent/v1/observations")
        .header(header::CONTENT_TYPE, content_type)
        .header(header::AUTHORIZATION, format!("Bearer {}", l.token));
    if declared {
        request = request.header(header::CONTENT_LENGTH, body.len());
    }
    request.body(Body::from(body)).unwrap()
}

/// The body is read only as `application/json`: a batch sent as text is 415 and nothing of it
/// is stored; the same bytes sent as JSON are taken.
#[tokio::test]
async fn a_batch_not_sent_as_json_is_415() {
    let l = registered(quick()).await;
    l.store.assign(endpoint(20, None), Some(agent()), 1, None);
    let body = batch(1, vec![report(20, 1, vec![read(now(&l), 1)])]).to_string();
    let (status, _, problem) = send(
        &l.app,
        raw(&l, "text/plain", body.clone().into_bytes(), true),
    )
    .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{problem}");
    assert_eq!(problem["code"], "unsupported_media_type");
    let endpoint_20 = EndpointId::from_uuid(Uuid::from_u128(20));
    assert!(l.store.stored(endpoint_20).is_none());
    let (status, _, receipt) =
        send(&l.app, raw(&l, "application/json", body.into_bytes(), true)).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert!(l.store.stored(endpoint_20).is_some());
}

/// A body that is not JSON at all is a malformed request (400), not a batch of the wrong shape
/// (422), and nothing of it is echoed.
#[tokio::test]
async fn a_batch_that_is_not_json_is_400() {
    let l = registered(quick()).await;
    let body = br#"{"agent_id": "echo-me"#.to_vec();
    let (status, _, problem) = send(&l.app, raw(&l, "application/json", body, true)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(problem["code"], "bad_request");
    assert!(!problem.to_string().contains("echo-me"), "{problem}");
}

/// A body past the listener's limit is 413 whether its length is declared (refused by the
/// declared length) or not (refused as it is read, never buffered whole), and a body of exactly
/// the limit is taken either way: the agent's client always declares the length, so that is
/// the boundary production meets. The padding is a field the protocol ignores, so only the
/// size is refused.
#[tokio::test]
async fn a_body_over_the_limit_is_413_before_it_is_parsed() {
    let l = registered(quick()).await;
    l.store.assign(endpoint(20, None), Some(agent()), 1, None);
    let padded = |id: u64, total: usize| {
        let mut body = batch(id.into(), vec![report(20, 1, vec![read(now(&l), id)])]);
        let room = total - body.to_string().len() - r#","padding":"""#.len();
        body["padding"] = Value::String("x".repeat(room));
        let bytes = body.to_string().into_bytes();
        assert_eq!(bytes.len(), total);
        bytes
    };
    for declared in [true, false] {
        let over = padded(1, LIMITS.body_limit_bytes + 1);
        let (status, _, problem) = send(&l.app, raw(&l, "application/json", over, declared)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "declared {declared}");
        assert_eq!(problem["code"], "payload_too_large", "declared {declared}");
        let detail = problem["detail"].as_str().unwrap();
        assert!(!detail.contains("observations"), "{detail}");
    }
    for (id, declared) in [(2, true), (3, false)] {
        let at_the_limit = padded(id, LIMITS.body_limit_bytes);
        let (status, _, receipt) =
            send(&l.app, raw(&l, "application/json", at_the_limit, declared)).await;
        assert_eq!(status, StatusCode::OK, "declared {declared}: {receipt}");
    }
}

/// A declared length past the limit is refused before any of the body is read, so a client
/// that declares too much is turned away without the listener taking its bytes; the extractor's
/// own limit would answer 413 too, but only after reading up to the limit.
#[tokio::test]
async fn a_declared_length_over_the_limit_is_refused_unread() {
    let l = registered(quick()).await;
    let over = vec![b' '; LIMITS.body_limit_bytes + 1];
    let length = over.len();
    let read = Arc::new(AtomicBool::new(false));
    let reading = read.clone();
    let body = Body::from_stream(futures_util::stream::once(async move {
        reading.store(true, Ordering::SeqCst);
        Ok::<_, std::io::Error>(over)
    }));
    let request = Request::post("/agent/v1/observations")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {}", l.token))
        .header(header::CONTENT_LENGTH, length)
        .body(body)
        .unwrap();
    let (status, _, problem) = send(&l.app, request).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{problem}");
    assert_eq!(problem["code"], "payload_too_large");
    assert!(!read.load(Ordering::SeqCst), "the body was read");
}

#[tokio::test]
async fn a_report_that_breaks_a_domain_rule_is_422_naming_its_place() {
    let l = registered(quick()).await;
    l.store.assign(endpoint(20, None), Some(agent()), 1, None);
    let mut bad = read(now(&l), 1);
    bad["outcome"] = json!({ "failed": { "kind": "http_status", "detail": "no status" } });
    let (status, _, body) = send(
        &l.app,
        post(
            "/agent/v1/observations",
            Some(&l.token),
            &batch(1, vec![report(20, 1, vec![read(now(&l), 1), bad])]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "invalid_report");
    let detail = body["detail"].as_str().unwrap();
    assert!(detail.contains("poll 2, rendition read 1"), "{detail}");
    // Nothing of the batch was stored.
    assert!(
        l.store
            .stored(EndpointId::from_uuid(Uuid::from_u128(20)))
            .is_none()
    );
}

/// Two reports of one endpoint in a batch: the second would be taken for a retry of the
/// first and dropped without a word, so the batch is refused with both places named.
#[tokio::test]
async fn a_batch_reporting_one_endpoint_twice_is_422_naming_both_places() {
    let l = registered(quick()).await;
    l.store.assign(endpoint(20, None), Some(agent()), 1, None);
    let (status, _, body) = send(
        &l.app,
        post(
            "/agent/v1/observations",
            Some(&l.token),
            &batch(
                1,
                vec![
                    report(20, 1, vec![read(now(&l), 1)]),
                    report(20, 1, vec![read(now(&l), 2)]),
                ],
            ),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "invalid_report");
    let detail = body["detail"].as_str().unwrap();
    assert!(
        detail.contains("report 2") && detail.contains("already reported in report 1"),
        "{detail}"
    );
    assert!(
        l.store
            .stored(EndpointId::from_uuid(Uuid::from_u128(20)))
            .is_none()
    );
}

/// A report whose endpoint's credential cannot be opened is still stored, its status judged,
/// with the records that could carry a secret withheld; the transport counts it in
/// `stonefly_ingest_records_withheld_total`, once per endpoint report, and answers 200.
#[tokio::test]
async fn a_report_stored_without_its_records_is_counted() {
    let metrics = metrics();
    let l = registered(quick()).await;
    let profile = profile_with_secret(&l).await;
    l.store.assign(
        endpoint(20, Some(profile.id)),
        Some(agent()),
        1,
        Some(profile),
    );
    l.store.assign(endpoint(21, None), Some(agent()), 1, None);
    l.cipher.set_configured(false);
    let both = batch(
        1,
        vec![
            report(20, 1, vec![read(now(&l), 1)]),
            report(21, 1, vec![read(now(&l), 1)]),
        ],
    );
    let (status, _, body) = send(
        &l.app,
        post("/agent/v1/observations", Some(&l.token), &both),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["stored"],
        json!([Uuid::from_u128(20), Uuid::from_u128(21)])
    );
    let rendered = metrics.render();
    assert!(
        rendered
            .lines()
            .any(|line| line == "stonefly_ingest_records_withheld_total 1"),
        "{rendered}"
    );
}

/// During a rollout a newer build judges an endpoint whose memory it wrote: this build
/// leaves the memory alone and answers 503, counted, so the agent sends the batch again (to a
/// replica of the newer build, or here once it is ours again); the rest of the batch was
/// stored and is recognised as a duplicate then.
#[tokio::test]
async fn a_report_of_an_endpoint_a_newer_build_judges_is_503_for_a_retry() {
    let metrics = metrics();
    let l = registered(quick()).await;
    l.store.assign(endpoint(20, None), Some(agent()), 1, None);
    l.store.assign(endpoint(21, None), Some(agent()), 1, None);
    let newer = i64::from(stonefly_domain::probe::EndpointState::MEMORY_FORMAT) + 1;
    l.store
        .make_memory_newer(EndpointId::from_uuid(Uuid::from_u128(21)), Some(newer));
    let both = batch(
        1,
        vec![
            report(20, 1, vec![read(now(&l), 1)]),
            report(21, 1, vec![read(now(&l), 1)]),
        ],
    );
    let (status, content_type, body) = send(
        &l.app,
        post("/agent/v1/observations", Some(&l.token), &both),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(content_type, "application/problem+json");
    assert_eq!(body["code"], "unavailable");
    let untouched = l
        .store
        .stored(EndpointId::from_uuid(Uuid::from_u128(21)))
        .unwrap();
    assert_eq!((untouched.polls, untouched.batches.len()), (0, 0));
    let rendered = metrics.render();
    assert!(
        rendered
            .lines()
            .any(|line| line == "stonefly_state_newer_format_refusals_total 1"),
        "{rendered}"
    );

    l.store
        .make_memory_newer(EndpointId::from_uuid(Uuid::from_u128(21)), None);
    let (status, _, body) = send(
        &l.app,
        post("/agent/v1/observations", Some(&l.token), &both),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["duplicates"], json!([Uuid::from_u128(20)]));
    assert_eq!(body["stored"], json!([Uuid::from_u128(21)]));
}

/// The numbers the server does arithmetic with are bounded at the protocol boundary: an
/// absurd clock offset, byte count or duration is a 422 naming its place, never a panic or a
/// wrapped sum; a poll's offset is bounded the same way.
#[tokio::test]
async fn numbers_out_of_their_bounds_are_422() {
    let l = registered(quick()).await;
    l.store.assign(endpoint(20, None), Some(agent()), 1, None);
    let mut skewed = report(20, 1, vec![read(now(&l), 1)]);
    skewed["clock_offset"] = json!("-PT172800S");
    let mut heavy = read(now(&l), 1);
    heavy["request"]["bytes"] = json!(u64::MAX);
    let mut endless = read(now(&l), 1);
    endless["elapsed"] = json!("-PT1S");
    for (report, place) in [
        (skewed, "clock_offset"),
        (report(20, 1, vec![heavy]), "request bytes"),
        (report(20, 1, vec![endless]), "elapsed"),
    ] {
        let (status, _, body) = send(
            &l.app,
            post(
                "/agent/v1/observations",
                Some(&l.token),
                &batch(1, vec![report]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["code"], "invalid_report");
        assert!(body["detail"].as_str().unwrap().contains(place), "{body}");
    }
    let path = format!("{}&clock_offset_ms={}", assignments_path(None), i64::MIN);
    let (status, _, body) = send(&l.app, get(&path, &l.token)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("clock_offset_ms"), "{body}");
}

/// The address an agent says answered a request is stored for the request log and grouped by
/// in the console, so it must be an address: anything else (a host name, a URL, an address
/// with a port or a zone, text of any length) refuses the batch with its place named, and
/// nothing of the batch is stored. The value itself is never echoed.
#[tokio::test]
async fn a_server_ip_that_is_not_an_address_is_422_naming_its_place() {
    let l = registered(quick()).await;
    l.store.assign(endpoint(20, None), Some(agent()), 1, None);
    let long = "1".repeat(10_000);
    for value in [
        "edge.cdn.example.com",
        "https://192.0.2.10/",
        "192.0.2.10:443",
        "fe80::1%eth0",
        "192.0.2.256",
        "",
        long.as_str(),
    ] {
        let mut bad = read(now(&l), 2);
        bad["request"]["server_ip"] = json!(value);
        let mut sample = json!({
            "rendition": "v.m3u8",
            "sequence": 7,
            "started_at": now(&l).to_string(),
            "segment_duration": "PT6S",
            "outcome": { "downloaded": {
                "time_to_first_byte": "PT0.01S", "total": "PT0.1S", "bytes": 1000 } },
            "request": { "url": "https://cdn.example.com/live/7.ts", "status": 200,
                         "elapsed": "PT0.1S", "bytes": 1000, "server_ip": value }
        });
        for (report, place) in [
            (
                report(20, 1, vec![read(now(&l), 1), bad]),
                "poll 2, rendition read 1",
            ),
            (
                json!({
                    "endpoint_id": Uuid::from_u128(20),
                    "generation": 1,
                    "samples": [sample.take()]
                }),
                "sample 1",
            ),
        ] {
            let (status, _, body) = send(
                &l.app,
                post(
                    "/agent/v1/observations",
                    Some(&l.token),
                    &batch(1, vec![report]),
                ),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{value:.40}: {body}"
            );
            assert_eq!(body["code"], "invalid_report", "{body}");
            let detail = body["detail"].as_str().unwrap();
            assert!(
                detail.contains(place) && detail.contains("server_ip"),
                "{value:.40}: {detail}"
            );
            if !value.is_empty() {
                assert!(!body.to_string().contains(value), "echoed: {body}");
            }
        }
        assert!(
            l.store
                .stored(EndpointId::from_uuid(Uuid::from_u128(20)))
                .is_none()
        );
    }
    // An address of either family is taken.
    for value in ["192.0.2.10", "2001:db8::10"] {
        let mut good = read(now(&l), 3);
        good["request"]["server_ip"] = json!(value);
        let (status, _, body) = send(
            &l.app,
            post(
                "/agent/v1/observations",
                Some(&l.token),
                &batch(2, vec![report(20, 1, vec![good])]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}: {body}");
    }
}

#[tokio::test]
async fn observations_outside_the_window_are_counted_in_the_receipt() {
    let l = registered(quick()).await;
    l.store.assign(endpoint(20, None), Some(agent()), 1, None);
    let old = now(&l).checked_sub(SignedDuration::from_mins(6)).unwrap();
    let future = now(&l).checked_add(SignedDuration::from_mins(1)).unwrap();
    let (status, _, receipt) = send(
        &l.app,
        post(
            "/agent/v1/observations",
            Some(&l.token),
            &batch(
                1,
                vec![report(
                    20,
                    1,
                    vec![read(old, 1), read(future, 2), read(now(&l), 3)],
                )],
            ),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(receipt["refused_too_old"], 1);
    assert_eq!(receipt["refused_too_new"], 1);
    assert_eq!(receipt["stored"], json!([Uuid::from_u128(20)]));
}

#[tokio::test]
async fn unknown_routes_are_problem_documents() {
    let l = listener(quick()).await;
    let (status, content_type, body) = send(&l.app, get("/agent/v1/nothing", &l.token)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(content_type, "application/problem+json");
    assert_eq!(body["code"], "not_found");
    // The public API is not served here.
    let (status, _, _) = send(&l.app, get("/api/v1/channels", &l.token)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// --- another tenant's ids ---------------------------------------------------------------------

/// The other tenant's side of a listener: its token, its agent, an endpoint assigned to that
/// agent at generation 3, a probe test the agent runs and one waiting.
struct TheirSide {
    token: String,
    agent: Uuid,
    endpoint: Uuid,
    running: Uuid,
    pending: Uuid,
}

fn their_operator() -> Actor {
    Actor::new(
        other_tenant(),
        UserId::from_uuid(Uuid::from_u128(0xcccc)),
        Role::Operator,
    )
}

fn new_probe_test(url: &str) -> NewProbeTest {
    NewProbeTest {
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse(url).unwrap(),
        },
        auth_profile_id: None,
    }
}

async fn their_side(l: &Listener) -> TheirSide {
    let created = l
        .tokens
        .create(
            other_tenant(),
            AgentName::parse("their agents").unwrap(),
            Region::parse("home").unwrap(),
        )
        .await
        .unwrap();
    let token = created.secret.expose_secret().to_owned();
    let (status, _, registered) = send(
        &l.app,
        post("/agent/v1/register", Some(&token), &register_body(1)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let agent: Uuid = registered["agent_id"].as_str().unwrap().parse().unwrap();
    let endpoint = Endpoint::new(NewEndpoint {
        id: EndpointId::from_uuid(Uuid::from_u128(0x5e)),
        tenant_id: other_tenant(),
        channel_id: ChannelId::from_uuid(Uuid::from_u128(0x5c)),
        name: EndpointName::parse("theirs").unwrap(),
        labels: Labels::default(),
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn.example.com/theirs/master.m3u8").unwrap(),
        },
        auth_profile_id: None,
        probe_profile_id: ProbeProfileId::STANDARD,
        enabled: true,
        now: Timestamp::constant(1_800_000_000, 0),
    });
    let endpoint_id = endpoint.id().as_uuid();
    l.store
        .assign(endpoint, Some(AgentId::from_uuid(agent)), 3, None);
    let url = "https://cdn.example.com/theirs/master.m3u8";
    let running = l
        .tests
        .create(&their_operator(), new_probe_test(url))
        .await
        .unwrap()
        .id;
    let path = format!("/agent/v1/assignments?agent_id={agent}");
    let (status, _, polled) = send(&l.app, get(&path, &token)).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    assert_eq!(polled["probe_tests"][0]["id"], running.to_string());
    let pending = l
        .tests
        .create(&their_operator(), new_probe_test(url))
        .await
        .unwrap()
        .id;
    TheirSide {
        token,
        agent,
        endpoint: endpoint_id,
        running,
        pending,
    }
}

/// Everything of theirs a route could move: their agent's record, their tests, their
/// endpoint's stored judgement.
async fn their_rows(l: &Listener, theirs: &TheirSide) -> String {
    let agent = l
        .store
        .agents()
        .into_iter()
        .find(|record| record.id.as_uuid() == theirs.agent);
    let mut tests = Vec::new();
    for id in [theirs.running, theirs.pending] {
        let test = l.tests.get(&their_operator(), id).await.unwrap();
        tests.push((test.status, test.agent_id, test.result));
    }
    let stored = l
        .store
        .stored(EndpointId::from_uuid(theirs.endpoint))
        .map(|stored| (stored.polls, stored.changes.len()));
    format!("{agent:?} {tests:?} {stored:?}")
}

/// Every agent route, called with our own valid token and the other tenant's ids, answers
/// exactly as it does for ids nobody has (so a caller cannot even learn which exist), and
/// nothing of theirs moves: polls and deregistration under their agent's id, batches under
/// their agent's id or reporting their endpoint at its real generation, results for their
/// probe tests; and our own polls never carry their endpoint or their waiting test.
#[tokio::test]
async fn another_tenants_ids_get_the_answers_of_ids_nobody_has_on_every_route() {
    let l = registered(quick()).await;
    l.store.assign(endpoint(20, None), Some(agent()), 1, None);
    let theirs = their_side(&l).await;
    let before = their_rows(&l, &theirs).await;
    let nobody = Uuid::from_u128(0xdead);
    let ours = Uuid::from_u128(AGENT);
    let at = now(&l);

    let poll = |agent: Uuid| get(&format!("/agent/v1/assignments?agent_id={agent}"), &l.token);
    let deregister = |agent: Uuid| {
        post(
            "/agent/v1/deregister",
            Some(&l.token),
            &json!({ "agent_id": agent }),
        )
    };
    let batch_of = |agent: Uuid, endpoint: Uuid| {
        json!({
            "agent_id": agent,
            "batch_id": Uuid::from_u128(0xb1),
            "reports": [{
                "endpoint_id": endpoint,
                "generation": 3,
                "polls": [{ "renditions": [read(at, 7)] }]
            }]
        })
    };
    let observe = |agent: Uuid, endpoint: Uuid| {
        post(
            "/agent/v1/observations",
            Some(&l.token),
            &batch_of(agent, endpoint),
        )
    };
    let result = json!({
        "started_at": at.to_string(),
        "outcome": { "ok": { "manifest": "ladder" } }
    });
    let complete = |test: Uuid, agent: Uuid| {
        post(
            &format!("/agent/v1/probe-tests/{test}/result?agent_id={agent}"),
            Some(&l.token),
            &result,
        )
    };

    // Their agent's id is nobody's to us, whatever the route.
    let pairs = [
        (poll(theirs.agent), poll(nobody)),
        (deregister(theirs.agent), deregister(nobody)),
        (
            observe(theirs.agent, theirs.endpoint),
            observe(nobody, theirs.endpoint),
        ),
        (
            complete(theirs.running, theirs.agent),
            complete(theirs.running, nobody),
        ),
    ];
    for (n, (theirs_request, nobody_request)) in pairs.into_iter().enumerate() {
        let answer = send(&l.app, theirs_request).await;
        assert_eq!(answer.0, StatusCode::NOT_FOUND, "{n}: {}", answer.2);
        assert_eq!(answer.2["code"], "unknown_agent", "{n}");
        assert_eq!(answer, send(&l.app, nobody_request).await, "{n}");
    }

    // Our agent reporting their endpoint at its real generation: fenced as an endpoint nobody
    // has, without its generation.
    let (status, _, mut fenced) = send(&l.app, observe(ours, theirs.endpoint)).await;
    let (_, _, unknown) = send(&l.app, observe(ours, nobody)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{fenced}");
    assert_eq!(fenced["fenced"][0]["current_generation"], Value::Null);
    fenced["fenced"][0]["endpoint_id"] = json!(nobody);
    assert_eq!(fenced, unknown);

    // Their tests, running or waiting, are tests nobody has to our agent.
    for test in [theirs.running, theirs.pending] {
        let answer = send(&l.app, complete(test, ours)).await;
        assert_eq!(answer.0, StatusCode::NOT_FOUND, "{}", answer.2);
        assert_eq!(answer.2["code"], "not_found");
        assert_eq!(answer, send(&l.app, complete(nobody, ours)).await);
    }

    // Our own poll carries our endpoint only, and never their waiting test.
    let (status, _, polled) = send(&l.app, poll(ours)).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    let assigned: Vec<&Value> = polled["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|assignment| &assignment["endpoint_id"])
        .collect();
    assert_eq!(assigned, [&json!(Uuid::from_u128(20))]);
    assert_eq!(polled["probe_tests"], json!([]));

    assert_eq!(their_rows(&l, &theirs).await, before);
    // And they are none the worse: their agent polls its endpoint as before.
    let (status, _, polled) = send(
        &l.app,
        get(
            &format!("/agent/v1/assignments?agent_id={}", theirs.agent),
            &theirs.token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    assert_eq!(
        polled["assignments"][0]["endpoint_id"],
        json!(theirs.endpoint)
    );
}
