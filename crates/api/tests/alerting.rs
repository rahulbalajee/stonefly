//! Router tests for the alerting configuration API (PR 2.2): alert rules, schedules, mutes and
//! the schedule a channel follows. Status codes, problem documents, field errors that never
//! quote a value, versions, tenant scoping, authorization before the body is read, and the
//! OpenAPI description. In-memory fakes, fixed clock and sequential ids, so bodies are stable
//! snapshots.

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
use jiff::SignedDuration;
use serde_json::{Value, json};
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
use stonefly_application::status::{EventSettings, StatusEvents, StatusService, StatusSettings};
use stonefly_domain::alerting::ScheduleId;
use stonefly_domain::identity::{Actor, Role, TenantId, UserId};
use stonefly_infra_http::Redaction;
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

struct As(Actor);

#[async_trait]
impl Authenticator for As {
    async fn authenticate(&self, _parts: &Parts) -> Result<Actor, AuthError> {
        Ok(self.0.clone())
    }
}

const HOME: u128 = 0xaaaa;
const OTHER: u128 = 0xcccc;

fn actor_of(tenant: u128, role: Role) -> Actor {
    Actor::new(
        TenantId::from_uuid(Uuid::from_u128(tenant)),
        UserId::from_uuid(Uuid::from_u128(0xbbbb)),
        role,
    )
}

struct Api {
    alerting: Arc<InMemoryAlertingStore>,
    monitoring: Arc<InMemoryMonitoringStore>,
    clock: Arc<FixedClock>,
    ids: Arc<SequentialIds>,
    signing: Arc<FakeSigningSecrets>,
}

impl Api {
    fn new() -> Self {
        Self {
            alerting: Arc::new(InMemoryAlertingStore::default()),
            monitoring: Arc::new(InMemoryMonitoringStore::default()),
            clock: Arc::new(FixedClock::default_start()),
            ids: Arc::new(SequentialIds::default()),
            signing: Arc::new(FakeSigningSecrets::default()),
        }
    }

    fn app_for(&self, actor: Actor) -> Router {
        let identity = Arc::new(InMemoryIdentityStore::default());
        let agents = Arc::new(InMemoryAgentStore::default());
        let cipher = Arc::new(FakeCipher::default());
        let scrubber = Arc::new(RecordScrubber::new(self.monitoring.clone(), cipher.clone()));
        let state = AppState {
            identity: Arc::new(IdentityService::new(
                identity.clone(),
                identity,
                self.clock.clone(),
                self.ids.clone(),
            )),
            auth: Arc::new(As(actor)),
            channels: Arc::new(ChannelService::new(
                self.monitoring.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
            endpoints: Arc::new(EndpointService::new(
                self.monitoring.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
            endpoint_urls: Arc::new(EndpointUrlService::new(
                self.monitoring.clone(),
                self.monitoring.clone(),
                Arc::new(Redaction::new()),
            )),
            auth_profiles: Arc::new(AuthProfileService::new(
                self.monitoring.clone(),
                cipher,
                self.clock.clone(),
                self.ids.clone(),
            )),
            probe_profiles: Arc::new(ProbeProfileService::new(self.monitoring.clone())),
            status: Arc::new(StatusService::new(
                Arc::new(InMemoryStatusStore::default()),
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
                agents.clone(),
                self.clock.clone(),
                SignedDuration::from_secs(15),
            )),
            probe_tests: Arc::new(ProbeTestService::new(
                agents,
                scrubber,
                self.clock.clone(),
                self.ids.clone(),
                ProbeTestService::DEFAULT_TTL,
            )),
            alert_rules: Arc::new(AlertRuleService::new(
                self.alerting.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
            mutes: Arc::new(MuteService::new(
                self.alerting.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
            schedules: Arc::new(ScheduleService::new(
                self.alerting.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
            notification_channels: Arc::new(NotificationChannelService::new(
                self.alerting.clone(),
                Arc::new(FakeCipher::default()),
                self.signing.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
            notification_routes: Arc::new(RouteService::new(
                self.alerting.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
        };
        router(state, &LIMITS)
    }

    async fn call_as(&self, actor: Actor, request: Request<Body>) -> (Response, Value, String) {
        let response = self.app_for(actor).oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (Response::from_parts(parts, Body::empty()), json, text)
    }

    async fn send(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (response, json, _) = self
            .call_as(actor_of(HOME, Role::Operator), request(method, path, body))
            .await;
        (response.status(), json)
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

fn rule_body(name: &str) -> Value {
    json!({
        "name": name,
        "selector": { "tier": "premium" },
        "condition": { "kind": "status", "statuses": ["down", "degraded"] },
        "severity": "critical",
        "open_after_seconds": 30,
        "resolve_after_seconds": 90
    })
}

fn schedule_body(name: &str) -> Value {
    json!({
        "name": name,
        "time_zone": "Europe/London",
        "windows": [
            { "kind": "once", "start": "2026-12-24T18:00:00Z", "end": "2026-12-24T21:30:00Z" },
            { "kind": "weekly", "days": ["saturday", "sunday"], "start": "20:00", "duration": "PT2H30M" }
        ]
    })
}

fn mute_body() -> Value {
    // The fixed clock starts in 2026-01; the mute holds for two hours from 2030.
    json!({
        "selector": { "customer": "Example Sports" },
        "starts_at": "2030-01-01T00:00:00Z",
        "ends_at": "2030-01-01T02:00:00Z",
        "reason": "Encoder maintenance"
    })
}

fn field_errors(body: &Value) -> Vec<(String, String)> {
    body["errors"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .map(|e| {
            (
                e["field"].as_str().unwrap_or_default().to_owned(),
                e["reason"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

// --- alert rules ---------------------------------------------------------------------------

#[tokio::test]
async fn an_alert_rule_is_created_read_changed_and_deleted() {
    let api = Api::new();
    let (status, created) = api
        .send(
            "POST",
            "/api/v1/alert-rules",
            Some(rule_body("Premium down")),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    insta::assert_json_snapshot!("alert_rule_created", created);
    let id = created["id"].as_str().unwrap().to_owned();
    let path = format!("/api/v1/alert-rules/{id}");

    let (status, read) = api.send("GET", &path, None).await;
    assert_eq!((status, &read), (StatusCode::OK, &created));
    let (status, list) = api.send("GET", "/api/v1/alert-rules", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["items"], json!([created]));

    // Either hold alone is checked with the stored other one.
    let (status, changed) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "enabled": false, "resolve_after_seconds": 600 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(
        (
            &changed["enabled"],
            &changed["open_after_seconds"],
            &changed["resolve_after_seconds"],
            &changed["version"]
        ),
        (&json!(false), &json!(30), &json!(600), &json!(2))
    );
    let (status, stale) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "name": "Late" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(stale["code"], "version_conflict");
    let (status, _) = api.send("DELETE", &format!("{path}?version=1"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = api.send("DELETE", &format!("{path}?version=2"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = api.send("GET", &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let actions: Vec<_> = api
        .alerting
        .audit_entries()
        .iter()
        .map(|entry| entry.action)
        .collect();
    assert_eq!(
        actions,
        [
            "alert_rule.created",
            "alert_rule.updated",
            "alert_rule.deleted"
        ]
    );
}

#[tokio::test]
async fn a_name_taken_ignoring_case_is_a_conflict() {
    let api = Api::new();
    api.send(
        "POST",
        "/api/v1/alert-rules",
        Some(rule_body("Premium down")),
    )
    .await;
    let (status, body) = api
        .send(
            "POST",
            "/api/v1/alert-rules",
            Some(rule_body("PREMIUM DOWN")),
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::CONFLICT, Some("conflict"))
    );
}

#[tokio::test]
async fn alert_rule_field_errors_name_the_field_and_never_quote_a_value() {
    let api = Api::new();
    let mut body = rule_body("");
    body["condition"]["statuses"] = json!([]);
    body["open_after_seconds"] = json!(-5);
    body["resolve_after_seconds"] = json!(90_000);
    body["selector"] = json!({ "tier": "a,b" });
    let (status, problem) = api.send("POST", "/api/v1/alert-rules", Some(body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    let fields: Vec<String> = field_errors(&problem).into_iter().map(|(f, _)| f).collect();
    assert_eq!(
        fields,
        [
            "name",
            "selector",
            "condition.statuses",
            "open_after_seconds",
            "resolve_after_seconds"
        ]
    );
    assert!(!problem.to_string().contains("a,b"), "{problem}");

    // A value outside an enumeration is refused by its path, never echoed.
    for (field, value) in [
        ("severity", json!("SEVERITY-SENTINEL")),
        (
            "condition",
            json!({ "kind": "KIND-SENTINEL", "statuses": ["down"] }),
        ),
        (
            "condition",
            json!({ "kind": "status", "statuses": ["STATUS-SENTINEL"] }),
        ),
    ] {
        let mut body = rule_body("Premium down");
        body[field] = value;
        let (status, problem) = api.send("POST", "/api/v1/alert-rules", Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
        assert!(!problem.to_string().contains("SENTINEL"), "{problem}");
        assert!(field_errors(&problem)[0].0.starts_with(field), "{problem}");
    }
}

#[tokio::test]
async fn a_viewer_reads_alerting_but_is_refused_before_the_body_is_read() {
    let api = Api::new();
    let (_, created) = api
        .send(
            "POST",
            "/api/v1/alert-rules",
            Some(rule_body("Premium down")),
        )
        .await;
    let rule = format!("/api/v1/alert-rules/{}", created["id"].as_str().unwrap());
    let viewer = || actor_of(HOME, Role::Viewer);
    for path in [
        "/api/v1/alert-rules",
        "/api/v1/mutes",
        "/api/v1/schedules",
        rule.as_str(),
    ] {
        let (response, _, _) = api.call_as(viewer(), request("GET", path, None)).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
    // A body that breaks every rule still answers 403: a viewer learns nothing of the schema.
    let broken = json!({ "unknown": true });
    for (method, path) in [
        ("POST", "/api/v1/alert-rules"),
        ("PATCH", rule.as_str()),
        ("POST", "/api/v1/mutes"),
        ("POST", "/api/v1/schedules"),
    ] {
        let (response, body, _) = api
            .call_as(viewer(), request(method, path, Some(broken.clone())))
            .await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{method} {path}: {body}"
        );
    }
    let (response, _, _) = api
        .call_as(
            viewer(),
            request("DELETE", &format!("{rule}?version=1"), None),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn another_tenants_rule_schedule_or_mute_is_not_found() {
    let api = Api::new();
    let (_, rule) = api
        .send(
            "POST",
            "/api/v1/alert-rules",
            Some(rule_body("Premium down")),
        )
        .await;
    let (_, schedule) = api
        .send("POST", "/api/v1/schedules", Some(schedule_body("Weekends")))
        .await;
    let (_, mute) = api.send("POST", "/api/v1/mutes", Some(mute_body())).await;
    let stranger = || actor_of(OTHER, Role::Admin);
    for (kind, created) in [
        ("alert-rules", &rule),
        ("schedules", &schedule),
        ("mutes", &mute),
    ] {
        let path = format!("/api/v1/{kind}/{}", created["id"].as_str().unwrap());
        for (method, path, body) in [
            ("GET", path.clone(), None),
            ("PATCH", path.clone(), Some(json!({ "version": 1 }))),
            ("DELETE", format!("{path}?version=1"), None),
        ] {
            let (response, _, _) = api.call_as(stranger(), request(method, &path, body)).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
        }
        let (status, still) = api.send("GET", &path, None).await;
        assert_eq!((status, &still), (StatusCode::OK, created));
    }
}

// --- schedules -----------------------------------------------------------------------------

#[tokio::test]
async fn a_schedule_is_created_changed_and_refused_deletion_while_followed() {
    let api = Api::new();
    let (status, created) = api
        .send("POST", "/api/v1/schedules", Some(schedule_body("Weekends")))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    insta::assert_json_snapshot!("schedule_created", created);
    let id = created["id"].as_str().unwrap().to_owned();
    let path = format!("/api/v1/schedules/{id}");

    // A grace alone is checked with the stored windows: two hours do not fit in them.
    let (status, problem) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "start_grace_seconds": 7200 })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    assert_eq!(field_errors(&problem)[0].0, "start_grace_seconds");
    let (status, moved) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "time_zone": "america/new_york" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(
        (&moved["time_zone"], &moved["version"]),
        (&json!("America/New_York"), &json!(2))
    );
    assert_eq!(moved["windows"], created["windows"]);

    api.alerting
        .set_followers(ScheduleId::from_uuid(Uuid::parse_str(&id).unwrap()), 2);
    let (status, refused) = api.send("DELETE", &format!("{path}?version=2"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        refused["detail"]
            .as_str()
            .unwrap()
            .contains("2 stream channels"),
        "{refused}"
    );
    api.alerting
        .set_followers(ScheduleId::from_uuid(Uuid::parse_str(&id).unwrap()), 0);
    let (status, _) = api.send("DELETE", &format!("{path}?version=2"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn schedule_field_errors_name_the_window_and_never_quote_the_zone() {
    let api = Api::new();
    let mut body = schedule_body("Weekends");
    body["time_zone"] = json!("Mars/ZONE-SENTINEL");
    body["windows"] = json!([
        { "kind": "once", "start": "2026-12-24T18:00:00Z", "end": "2026-12-24T17:00:00Z" },
        { "kind": "weekly", "days": [], "start": "20:00", "duration": "PT1H" }
    ]);
    let (status, problem) = api.send("POST", "/api/v1/schedules", Some(body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    let fields: Vec<String> = field_errors(&problem).into_iter().map(|(f, _)| f).collect();
    assert_eq!(fields, ["time_zone", "windows[0].end", "windows[1].days"]);
    assert!(!problem.to_string().contains("SENTINEL"), "{problem}");
    // Nor a name out of shape.
    let mut body = schedule_body("Weekends");
    body["time_zone"] = json!("../ZONE SENTINEL");
    let (_, problem) = api.send("POST", "/api/v1/schedules", Some(body)).await;
    assert_eq!(field_errors(&problem)[0].0, "time_zone");
    assert!(!problem.to_string().contains("SENTINEL"), "{problem}");

    let mut body = schedule_body("Weekends");
    body["windows"] = json!([]);
    body["end_grace_seconds"] = json!(-1);
    let (_, problem) = api.send("POST", "/api/v1/schedules", Some(body)).await;
    let fields: Vec<String> = field_errors(&problem).into_iter().map(|(f, _)| f).collect();
    assert_eq!(fields, ["windows", "end_grace_seconds"]);

    let mut body = schedule_body("Weekends");
    body["windows"][1]["days"] = json!(["DAY-SENTINEL"]);
    let (status, problem) = api.send("POST", "/api/v1/schedules", Some(body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!problem.to_string().contains("SENTINEL"), "{problem}");
}

#[tokio::test]
async fn a_weekly_start_is_a_time_of_day_to_the_minute_both_ways() {
    let api = Api::new();
    let (status, created) = api
        .send("POST", "/api/v1/schedules", Some(schedule_body("Weekends")))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["windows"][1]["start"], "20:00");

    for start in [
        "20:00:00", "20:00:30", "7:00", "24:00", "20:60", "20:00Z", " 20:00", "2000", "20.00",
        "0/:00",
    ] {
        let mut body = schedule_body("Weekends");
        body["windows"][1]["start"] = json!(start);
        let (status, problem) = api.send("POST", "/api/v1/schedules", Some(body)).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{start}: {problem}"
        );
        let fields: Vec<String> = field_errors(&problem).into_iter().map(|(f, _)| f).collect();
        assert!(
            fields.iter().any(|field| field.starts_with("windows")),
            "{start}: {problem}"
        );
        assert!(
            !problem.to_string().contains(start.trim()),
            "{start}: {problem}"
        );
    }
}

// --- mutes ---------------------------------------------------------------------------------

#[tokio::test]
async fn a_mute_is_created_changed_and_deleted() {
    let api = Api::new();
    let (status, created) = api.send("POST", "/api/v1/mutes", Some(mute_body())).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    insta::assert_json_snapshot!("mute_created", created);
    let path = format!("/api/v1/mutes/{}", created["id"].as_str().unwrap());
    // An end alone is checked with the stored start.
    let (status, problem) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "ends_at": "2029-12-31T00:00:00Z" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    assert_eq!(field_errors(&problem)[0].0, "ends_at");
    let (status, changed) = api
        .send("PATCH", &path, Some(json!({ "version": 1, "reason": "Longer maintenance", "ends_at": "2030-01-01T04:00:00Z" })))
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["ends_at"], "2030-01-01T04:00:00Z");
    let (status, _) = api.send("DELETE", &format!("{path}?version=2"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_mute_must_end_in_the_future_and_name_its_selector() {
    let api = Api::new();
    let mut ended = mute_body();
    ended["starts_at"] = json!("2020-01-01T00:00:00Z");
    ended["ends_at"] = json!("2020-01-01T01:00:00Z");
    let (status, problem) = api.send("POST", "/api/v1/mutes", Some(ended)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_errors(&problem)[0].0, "ends_at");
    let mut unselected = mute_body();
    unselected.as_object_mut().unwrap().remove("selector");
    let (status, problem) = api.send("POST", "/api/v1/mutes", Some(unselected)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        field_errors(&problem),
        [("selector".to_owned(), "is missing".to_owned())]
    );
}

// --- the schedule a channel follows --------------------------------------------------------

#[tokio::test]
async fn a_channel_follows_a_schedule_of_its_tenant_until_it_is_taken_away() {
    let api = Api::new();
    let schedule = Uuid::from_u128(0x5c4e);
    let channel = |schedule_id: Value| json!({ "name": "Sports 1", "schedule_id": schedule_id });
    let (status, problem) = api
        .send("POST", "/api/v1/channels", Some(channel(json!(schedule))))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        field_errors(&problem),
        [("schedule_id".to_owned(), "no such schedule".to_owned())]
    );
    api.monitoring.add_schedule(
        TenantId::from_uuid(Uuid::from_u128(HOME)),
        ScheduleId::from_uuid(schedule),
    );
    let (status, created) = api
        .send("POST", "/api/v1/channels", Some(channel(json!(schedule))))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["schedule_id"], json!(schedule));
    let path = format!("/api/v1/channels/{}", created["id"].as_str().unwrap());
    let (_, renamed) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "name": "Sports One" })),
        )
        .await;
    assert_eq!(
        renamed["schedule_id"],
        json!(schedule),
        "left out: unchanged"
    );
    let (_, cleared) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 2, "schedule_id": null })),
        )
        .await;
    assert_eq!(
        (&cleared["schedule_id"], &cleared["version"]),
        (&Value::Null, &json!(3))
    );
    // Another tenant's schedule is no schedule at all.
    let (response, problem, _) = api
        .call_as(
            actor_of(OTHER, Role::Operator),
            request("POST", "/api/v1/channels", Some(channel(json!(schedule)))),
        )
        .await;
    assert_eq!(
        response.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "{problem}"
    );
}

// --- OpenAPI -------------------------------------------------------------------------------

#[test]
fn the_openapi_document_describes_the_alerting_routes() {
    let doc = serde_json::to_value(stonefly_api::openapi()).unwrap();
    let operations = [
        ("/api/v1/alert-rules", "get", "listAlertRules"),
        ("/api/v1/alert-rules", "post", "createAlertRule"),
        ("/api/v1/alert-rules/{id}", "get", "getAlertRule"),
        ("/api/v1/alert-rules/{id}", "patch", "updateAlertRule"),
        ("/api/v1/alert-rules/{id}", "delete", "deleteAlertRule"),
        ("/api/v1/schedules", "get", "listSchedules"),
        ("/api/v1/schedules", "post", "createSchedule"),
        ("/api/v1/schedules/{id}", "get", "getSchedule"),
        ("/api/v1/schedules/{id}", "patch", "updateSchedule"),
        ("/api/v1/schedules/{id}", "delete", "deleteSchedule"),
        ("/api/v1/mutes", "get", "listMutes"),
        ("/api/v1/mutes", "post", "createMute"),
        ("/api/v1/mutes/{id}", "get", "getMute"),
        ("/api/v1/mutes/{id}", "patch", "updateMute"),
        ("/api/v1/mutes/{id}", "delete", "deleteMute"),
    ];
    for (path, method, id) in operations {
        assert_eq!(
            doc["paths"][path][method]["operationId"], id,
            "{method} {path}"
        );
    }
    let schemas = &doc["components"]["schemas"];
    for name in [
        "AlertRule",
        "CreateAlertRule",
        "UpdateAlertRule",
        "AlertCondition",
        "Schedule",
        "CreateSchedule",
        "UpdateSchedule",
        "ScheduleWindow",
        "Mute",
        "CreateMute",
        "UpdateMute",
    ] {
        assert!(schemas[name].is_object(), "{name}");
    }
    assert!(schemas["Channel"]["properties"]["schedule_id"].is_object());
    assert!(schemas["UpdateChannel"]["properties"]["schedule_id"].is_object());
    // Create bodies carry no version; update bodies require one.
    for name in ["CreateAlertRule", "CreateSchedule", "CreateMute"] {
        assert!(schemas[name]["properties"]["version"].is_null(), "{name}");
    }
    for name in ["UpdateAlertRule", "UpdateSchedule", "UpdateMute"] {
        assert_eq!(schemas[name]["required"], json!(["version"]), "{name}");
    }
}

// --- notification channels and routes ---------------------------------------------------------

const ROUTING_KEY: &str = "pd-routing-key-example-0000000001";
// Split so no scanner sees a Slack token shape whole.
const BOT_TOKEN: &str = concat!("xox", "b-", "1234-5678-example-token-0001");
const WEBHOOK_URL: &str = "https://hooks.example.com/services/T000/B000/secret-path-0001";
const OTHER_WEBHOOK_URL: &str = "https://hooks.example.com/services/T000/B000/secret-path-0002";

/// Every secret a request in these tests sends. None may appear in any response body.
const SENT_SECRETS: [&str; 6] = [
    ROUTING_KEY,
    BOT_TOKEN,
    WEBHOOK_URL,
    OTHER_WEBHOOK_URL,
    "secret-path",
    "example-token",
];

fn assert_no_secret(text: &str) {
    for secret in SENT_SECRETS {
        assert!(
            !text.contains(secret),
            "a response holds a secret it was sent"
        );
    }
}

impl Api {
    /// As [`Api::send`], with the raw body checked for every secret sent.
    async fn send_checked(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value, String) {
        let (response, json, text) = self
            .call_as(actor_of(HOME, Role::Operator), request(method, path, body))
            .await;
        assert_no_secret(&text);
        (response.status(), json, text)
    }
}

#[tokio::test]
async fn notification_channels_of_each_kind_keep_their_secrets_out_of_every_response() {
    let api = Api::new();
    let mut texts = Vec::new();
    let (status, pager, text) = api
        .send_checked(
            "POST",
            "/api/v1/notification-channels",
            Some(json!({ "name": "Pager", "kind": "pagerduty", "routing_key": ROUTING_KEY })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{pager}");
    texts.push(text);
    assert_eq!(pager["kind"], "pagerduty");
    assert_eq!(pager["secret_summary"], "routing key ending in 0001");
    assert_eq!(pager["slack_channel"], Value::Null);
    assert!(pager.get("signing_secret").is_none());
    assert!(pager.get("routing_key").is_none());

    let (status, chat, text) = api
        .send_checked(
            "POST",
            "/api/v1/notification-channels",
            Some(json!({
                "name": "Chat", "kind": "slack", "bot_token": BOT_TOKEN,
                "slack_channel": "#noc-alerts"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{chat}");
    texts.push(text);
    assert_eq!(chat["slack_channel"], "#noc-alerts");

    let (status, hook, _) = api
        .send_checked(
            "POST",
            "/api/v1/notification-channels",
            Some(json!({ "name": "Hook", "kind": "webhook", "url": WEBHOOK_URL })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{hook}");
    assert_eq!(hook["secret_summary"], "https://hooks.example.com");
    assert_eq!(hook["signing_secret"], FakeSigningSecrets::nth(1).as_str());
    let hook_path = format!(
        "/api/v1/notification-channels/{}",
        hook["id"].as_str().unwrap()
    );

    // Reads, a rename and a Slack conversation change show no signing secret.
    let (status, read, text) = api.send_checked("GET", &hook_path, None).await;
    assert_eq!(status, StatusCode::OK);
    texts.push(text);
    assert!(read.get("signing_secret").is_none(), "{read}");
    let (_, list, text) = api
        .send_checked("GET", "/api/v1/notification-channels", None)
        .await;
    texts.push(text);
    assert_eq!(list["items"].as_array().unwrap().len(), 3);
    let (status, renamed, text) = api
        .send_checked(
            "PATCH",
            &hook_path,
            Some(json!({ "version": 1, "name": "Hook 2" })),
        )
        .await;
    assert_eq!((status, &renamed["version"]), (StatusCode::OK, &json!(2)));
    texts.push(text);
    let chat_path = format!(
        "/api/v1/notification-channels/{}",
        chat["id"].as_str().unwrap()
    );
    let (status, moved, text) = api
        .send_checked(
            "PATCH",
            &chat_path,
            Some(json!({ "version": 1, "slack_channel": "C0123ABCD", "bot_token": BOT_TOKEN })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    texts.push(text);
    assert_eq!(moved["slack_channel"], "C0123ABCD");

    // A new URL rotates the signing secret, shown in that response only.
    let (status, rotated, _) = api
        .send_checked(
            "PATCH",
            &hook_path,
            Some(json!({ "version": 2, "url": OTHER_WEBHOOK_URL })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert_eq!(
        rotated["signing_secret"],
        FakeSigningSecrets::nth(2).as_str()
    );
    let (_, after, text) = api.send_checked("GET", &hook_path, None).await;
    texts.push(text);
    assert!(after.get("signing_secret").is_none());
    for text in &texts {
        for n in [1, 2] {
            assert!(
                !text.contains(&FakeSigningSecrets::nth(n)),
                "a signing secret outside the response that made it"
            );
        }
    }
    let (status, _, _) = api
        .send_checked("DELETE", &format!("{hook_path}?version=3"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = api.send_checked("GET", &hook_path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Nothing secret reached the audit log either.
    let audit = serde_json::to_string(
        &api.alerting
            .audit_entries()
            .iter()
            .map(|e| &e.details)
            .collect::<Vec<_>>(),
    )
    .unwrap();
    assert_no_secret(&audit);
    assert!(!audit.contains(&FakeSigningSecrets::nth(1)));
}

#[tokio::test]
async fn a_webhook_signing_secret_rotates_on_request_and_is_shown_once() {
    let api = Api::new();
    let (_, hook, _) = api
        .send_checked(
            "POST",
            "/api/v1/notification-channels",
            Some(json!({ "name": "Hook", "kind": "webhook", "url": WEBHOOK_URL })),
        )
        .await;
    let first = hook["signing_secret"].as_str().unwrap().to_owned();
    let path = format!(
        "/api/v1/notification-channels/{}",
        hook["id"].as_str().unwrap()
    );
    let (status, rotated, _) = api
        .send_checked(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "rotate_signing_secret": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    let second = rotated["signing_secret"].as_str().unwrap().to_owned();
    assert_ne!(second, first);
    assert_eq!(second, FakeSigningSecrets::nth(2));
    assert_eq!(rotated["version"], 2);
    assert_eq!(rotated["secret_summary"], "https://hooks.example.com");

    // Never again: not in a read, a list, nor a change that replaces nothing.
    let mut texts = Vec::new();
    let (_, read, text) = api.send_checked("GET", &path, None).await;
    assert!(read.get("signing_secret").is_none(), "{read}");
    texts.push(text);
    let (_, _, text) = api
        .send_checked("GET", "/api/v1/notification-channels", None)
        .await;
    texts.push(text);
    let (status, renamed, text) = api
        .send_checked(
            "PATCH",
            &path,
            Some(json!({ "version": 2, "name": "Hook 2", "rotate_signing_secret": false })),
        )
        .await;
    assert_eq!((status, &renamed["version"]), (StatusCode::OK, &json!(3)));
    texts.push(text);
    for text in &texts {
        assert!(!text.contains(&first) && !text.contains(&second), "{text}");
    }
    let entries = api.alerting.audit_entries();
    let audit =
        serde_json::to_string(&entries.iter().map(|e| &e.details).collect::<Vec<_>>()).unwrap();
    assert_no_secret(&audit);
    assert!(!audit.contains(&first) && !audit.contains(&second));
    let rotation = entries
        .iter()
        .find(|e| e.action == "notification_channel.updated")
        .unwrap();
    assert_eq!(
        rotation.details["secret_replaced"],
        json!({ "url": false, "signing_secret": true })
    );

    // The other kinds have no signing secret to rotate.
    for (body, kind) in [
        (
            json!({ "name": "Pager", "kind": "pagerduty", "routing_key": ROUTING_KEY }),
            "pagerduty",
        ),
        (
            json!({ "name": "Chat", "kind": "slack", "bot_token": BOT_TOKEN,
                    "slack_channel": "#noc-alerts" }),
            "slack",
        ),
    ] {
        let (_, channel, _) = api
            .send_checked("POST", "/api/v1/notification-channels", Some(body))
            .await;
        let path = format!(
            "/api/v1/notification-channels/{}",
            channel["id"].as_str().unwrap()
        );
        let (status, problem, _) = api
            .send_checked(
                "PATCH",
                &path,
                Some(json!({ "version": 1, "rotate_signing_secret": true })),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
        assert_eq!(
            field_errors(&problem),
            [(
                "rotate_signing_secret".to_owned(),
                format!("is not a setting of a {kind} channel")
            )]
        );
        let (_, still, _) = api.send_checked("GET", &path, None).await;
        assert_eq!(still["version"], 1, "{kind}");
    }
}

#[tokio::test]
async fn each_kind_requires_its_own_fields_and_refuses_the_others_without_quoting_them() {
    let api = Api::new();
    let cases = [
        (
            json!({ "name": "A", "kind": "pagerduty" }),
            vec!["routing_key"],
        ),
        (
            json!({ "name": "B", "kind": "pagerduty", "routing_key": ROUTING_KEY,
                    "bot_token": BOT_TOKEN, "url": WEBHOOK_URL }),
            vec!["bot_token", "url"],
        ),
        (
            json!({ "name": "C", "kind": "slack", "routing_key": ROUTING_KEY }),
            vec!["routing_key", "bot_token", "slack_channel"],
        ),
        (
            json!({ "name": "D", "kind": "webhook", "url": "ftp://hooks.example.com/secret-path" }),
            vec!["url"],
        ),
        (
            json!({ "name": "E", "kind": "webhook", "url": "https://hooks.example.com/secret-path#x",
                    "slack_channel": "#noc" }),
            vec!["slack_channel", "url"],
        ),
        (
            json!({ "name": "F", "kind": "pagerduty", "routing_key": "secret-path with space" }),
            vec!["routing_key"],
        ),
        (
            json!({ "name": "G", "kind": "slack", "bot_token": BOT_TOKEN, "slack_channel": "two words" }),
            vec!["slack_channel"],
        ),
    ];
    for (body, fields) in cases {
        let (status, problem, text) = api
            .send_checked("POST", "/api/v1/notification-channels", Some(body.clone()))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let got: Vec<_> = field_errors(&problem).into_iter().map(|(f, _)| f).collect();
        assert_eq!(got, fields, "{body}");
        assert!(!text.contains("hooks.example.com"), "{text}");
    }
    // A secret of the wrong JSON type is not quoted either.
    let (status, problem, _) = api
        .send_checked(
            "POST",
            "/api/v1/notification-channels",
            Some(json!({ "name": "H", "kind": "pagerduty", "routing_key": 987_654_321 })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!problem.to_string().contains("987654321"), "{problem}");

    // A webhook URL with a user name or password is refused in a webhook's words.
    let (status, problem, _) = api
        .send_checked(
            "POST",
            "/api/v1/notification-channels",
            Some(json!({ "name": "I", "kind": "webhook",
                         "url": "https://user:hunter2@hooks.example.com/secret-path" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        field_errors(&problem),
        [(
            "url".to_owned(),
            "a webhook URL cannot hold a user name or password".to_owned()
        )]
    );
    assert!(!problem.to_string().contains("hunter2"), "{problem}");

    // On update the kind is fixed and another kind's field is refused by name.
    let (_, pager, _) = api
        .send_checked(
            "POST",
            "/api/v1/notification-channels",
            Some(json!({ "name": "Pager", "kind": "pagerduty", "routing_key": ROUTING_KEY })),
        )
        .await;
    let path = format!(
        "/api/v1/notification-channels/{}",
        pager["id"].as_str().unwrap()
    );
    let (status, problem, _) = api
        .send_checked(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "url": WEBHOOK_URL })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        field_errors(&problem),
        [(
            "url".to_owned(),
            "is not a setting of a pagerduty channel".to_owned()
        )]
    );
    let (status, problem, _) = api
        .send_checked(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "kind": "slack" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    // The kind is fixed: the update schema has no such field.
    assert_eq!(
        field_errors(&problem),
        [(
            "body".to_owned(),
            "has a field this request does not accept".to_owned()
        )]
    );
}

#[tokio::test]
async fn a_viewer_reads_notification_config_and_is_refused_writes_before_the_body_is_read() {
    let api = Api::new();
    let viewer = actor_of(HOME, Role::Viewer);
    for (method, path) in [
        ("POST", "/api/v1/notification-channels"),
        ("POST", "/api/v1/notification-routes"),
    ] {
        // An invalid body: a 422 here would mean the body was read before the permission.
        let (response, _, text) = api
            .call_as(
                viewer.clone(),
                request(method, path, Some(json!({ "routing_key": ROUTING_KEY }))),
            )
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
        assert_no_secret(&text);
    }
    // An update too, rotation included, is refused before its body is read.
    let (_, hook, _) = api
        .send_checked(
            "POST",
            "/api/v1/notification-channels",
            Some(json!({ "name": "Hook", "kind": "webhook", "url": WEBHOOK_URL })),
        )
        .await;
    let path = format!(
        "/api/v1/notification-channels/{}",
        hook["id"].as_str().unwrap()
    );
    let (response, _, _) = api
        .call_as(
            viewer.clone(),
            request(
                "PATCH",
                &path,
                Some(json!({ "rotate_signing_secret": "yes" })),
            ),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let (response, _, _) = api
        .call_as(
            viewer.clone(),
            request(
                "PATCH",
                &path,
                Some(json!({ "version": 1, "rotate_signing_secret": true })),
            ),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let (_, still, _) = api.send_checked("GET", &path, None).await;
    assert_eq!(still["version"], 1);
    for path in [
        "/api/v1/notification-channels",
        "/api/v1/notification-routes",
    ] {
        let (response, _, _) = api
            .call_as(viewer.clone(), request("GET", path, None))
            .await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn routes_send_to_live_channels_of_the_tenant_and_hold_them() {
    let api = Api::new();
    let (_, pager, _) = api
        .send_checked(
            "POST",
            "/api/v1/notification-channels",
            Some(json!({ "name": "Pager", "kind": "pagerduty", "routing_key": ROUTING_KEY })),
        )
        .await;
    let pager_id = pager["id"].as_str().unwrap().to_owned();
    let (status, route, _) = api
        .send_checked(
            "POST",
            "/api/v1/notification-routes",
            Some(json!({ "name": "Night", "severities": ["critical"], "channel_ids": [pager_id] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{route}");
    assert_eq!(route["severities"], json!(["critical"]));
    assert_eq!(route["selector"], json!({}));
    assert_eq!(route["channel_ids"], json!([pager_id]));
    let route_path = format!(
        "/api/v1/notification-routes/{}",
        route["id"].as_str().unwrap()
    );

    // The channel is held while the route sends to it.
    let pager_path = format!("/api/v1/notification-channels/{pager_id}");
    let (status, problem, _) = api
        .send_checked("DELETE", &format!("{pager_path}?version=1"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(problem["code"], "conflict");

    // A channel that does not exist, or is another tenant's, is no channel.
    let (_, theirs, _) = api
        .call_as(
            actor_of(OTHER, Role::Operator),
            request(
                "POST",
                "/api/v1/notification-channels",
                Some(json!({ "name": "Theirs", "kind": "pagerduty", "routing_key": ROUTING_KEY })),
            ),
        )
        .await;
    for missing in [json!(Uuid::from_u128(0xdead)), theirs["id"].clone()] {
        let (status, problem, _) = api
            .send_checked(
                "POST",
                "/api/v1/notification-routes",
                Some(
                    json!({ "name": "Late", "severities": ["warning"], "channel_ids": [missing] }),
                ),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
        assert_eq!(
            field_errors(&problem),
            [(
                "channel_ids".to_owned(),
                "no such notification channel".to_owned()
            )]
        );
    }
    let (status, problem, _) = api
        .send_checked(
            "POST",
            "/api/v1/notification-routes",
            Some(json!({ "name": "None", "severities": [] })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_errors(&problem)[0].0, "severities");

    // A stale version, then the channel taken out and deleted.
    let (status, stale, _) = api
        .send_checked(
            "PATCH",
            &route_path,
            Some(json!({ "version": 9, "name": "X" })),
        )
        .await;
    assert_eq!(
        (status, &stale["code"]),
        (StatusCode::CONFLICT, &json!("version_conflict"))
    );
    let (status, emptied, _) = api
        .send_checked(
            "PATCH",
            &route_path,
            Some(json!({ "version": 1, "channel_ids": [], "selector": { "tier": "premium" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{emptied}");
    assert_eq!(
        (
            &emptied["channel_ids"],
            &emptied["severities"],
            &emptied["selector"]
        ),
        (
            &json!([]),
            &json!(["critical"]),
            &json!({ "tier": "premium" })
        )
    );
    let (status, _, _) = api
        .send_checked("DELETE", &format!("{pager_path}?version=1"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = api
        .send_checked("DELETE", &format!("{route_path}?version=2"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let actions: Vec<_> = api
        .alerting
        .audit_entries()
        .iter()
        .map(|e| e.action)
        .filter(|a| a.starts_with("notification_route"))
        .collect();
    assert_eq!(
        actions,
        [
            "notification_route.created",
            "notification_route.updated",
            "notification_route.deleted"
        ]
    );
}

#[tokio::test]
async fn another_tenants_channels_and_routes_are_not_found() {
    let api = Api::new();
    let (_, pager, _) = api
        .send_checked(
            "POST",
            "/api/v1/notification-channels",
            Some(json!({ "name": "Pager", "kind": "pagerduty", "routing_key": ROUTING_KEY })),
        )
        .await;
    let (_, route, _) = api
        .send_checked(
            "POST",
            "/api/v1/notification-routes",
            Some(json!({ "name": "Night", "severities": ["critical"] })),
        )
        .await;
    let stranger = actor_of(OTHER, Role::Operator);
    for base in [
        format!(
            "/api/v1/notification-channels/{}",
            pager["id"].as_str().unwrap()
        ),
        format!(
            "/api/v1/notification-routes/{}",
            route["id"].as_str().unwrap()
        ),
    ] {
        for (method, path, body) in [
            ("GET", base.clone(), None),
            (
                "PATCH",
                base.clone(),
                Some(json!({ "version": 1, "name": "Mine" })),
            ),
            ("DELETE", format!("{base}?version=1"), None),
        ] {
            let (response, problem, _) = api
                .call_as(stranger.clone(), request(method, &path, body))
                .await;
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "{method} {path} {problem}"
            );
        }
        let (status, still, _) = api.send_checked("GET", &base, None).await;
        assert_eq!((status, &still["version"]), (StatusCode::OK, &json!(1)));
    }
}

#[test]
fn the_openapi_document_describes_the_notification_routes() {
    let doc = serde_json::to_value(stonefly_api::openapi()).unwrap();
    for (path, method, id) in [
        (
            "/api/v1/notification-channels",
            "get",
            "listNotificationChannels",
        ),
        (
            "/api/v1/notification-channels",
            "post",
            "createNotificationChannel",
        ),
        (
            "/api/v1/notification-channels/{id}",
            "get",
            "getNotificationChannel",
        ),
        (
            "/api/v1/notification-channels/{id}",
            "patch",
            "updateNotificationChannel",
        ),
        (
            "/api/v1/notification-channels/{id}",
            "delete",
            "deleteNotificationChannel",
        ),
        (
            "/api/v1/notification-routes",
            "get",
            "listNotificationRoutes",
        ),
        (
            "/api/v1/notification-routes",
            "post",
            "createNotificationRoute",
        ),
        (
            "/api/v1/notification-routes/{id}",
            "get",
            "getNotificationRoute",
        ),
        (
            "/api/v1/notification-routes/{id}",
            "patch",
            "updateNotificationRoute",
        ),
        (
            "/api/v1/notification-routes/{id}",
            "delete",
            "deleteNotificationRoute",
        ),
    ] {
        assert_eq!(
            doc["paths"][path][method]["operationId"], id,
            "{method} {path}"
        );
    }
    let schemas = &doc["components"]["schemas"];
    for name in [
        "NotificationChannel",
        "CreateNotificationChannel",
        "UpdateNotificationChannel",
        "NotificationChannelPage",
        "NotificationRoute",
        "CreateNotificationRoute",
        "UpdateNotificationRoute",
        "NotificationRoutePage",
    ] {
        assert!(schemas.get(name).is_some(), "{name}");
    }
    for schema in ["CreateNotificationChannel", "UpdateNotificationChannel"] {
        for field in ["routing_key", "bot_token", "url"] {
            assert_eq!(
                schemas[schema]["properties"][field]["writeOnly"],
                json!(true),
                "{schema}.{field}"
            );
        }
    }
    // Rotation is an update's choice, a boolean that defaults to false.
    let update = &schemas["UpdateNotificationChannel"];
    assert_eq!(
        update["properties"]["rotate_signing_secret"]["type"],
        json!("boolean")
    );
    assert_eq!(update["required"], json!(["version"]));
    assert!(schemas["CreateNotificationChannel"]["properties"]["rotate_signing_secret"].is_null());
}
