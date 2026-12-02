//! Router tests for the monitoring configuration API: status codes, problem documents, field
//! errors, versions, pages, write-only secrets and the OpenAPI description. In-memory fakes,
//! fixed clock and sequential ids, so response bodies are stable snapshots.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use jiff::SignedDuration;
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use serde_json::{Value, json};
use stonefly_api::{
    AppState, AuthError, Authenticator, EventHub, EventStreamSettings, HttpLimits, router,
};
use stonefly_application::agents::{AgentDirectory, ProbeTestService};
use stonefly_application::identity::IdentityService;
use stonefly_application::monitoring::{
    AuthProfileService, ChannelService, EndpointService, EndpointUrlService, ProbeProfileService,
    RecordScrubber,
};
use stonefly_application::status::{EventSettings, StatusEvents, StatusService, StatusSettings};
use stonefly_domain::identity::{Actor, Role, TenantId, UserId};
use stonefly_domain::monitoring::EndpointId;
use stonefly_infra_http::Redaction;
use stonefly_testkit::{
    FakeCipher, FakeStatusFeed, FixedClock, InMemoryAgentStore, InMemoryIdentityStore,
    InMemoryMonitoringStore, InMemoryStatusStore, SequentialIds,
};
use tower::ServiceExt;
use uuid::Uuid;

const LIMITS: HttpLimits = HttpLimits {
    request_timeout: Duration::from_secs(5),
    body_limit_bytes: 64 * 1024,
};

const SECRET: &str = "header-secret-never-returned";

/// Signs every request in as one actor, so a test can be a viewer.
struct As(Actor);

#[async_trait]
impl Authenticator for As {
    async fn authenticate(&self, _parts: &Parts) -> Result<Actor, AuthError> {
        Ok(self.0.clone())
    }
}

struct Api {
    store: Arc<InMemoryMonitoringStore>,
    cipher: Arc<FakeCipher>,
    clock: Arc<FixedClock>,
    ids: Arc<SequentialIds>,
}

fn actor(role: Role) -> Actor {
    Actor::new(
        TenantId::from_uuid(Uuid::from_u128(0xaaaa)),
        UserId::from_uuid(Uuid::from_u128(0xbbbb)),
        role,
    )
}

impl Api {
    fn new() -> Self {
        Self {
            store: Arc::new(InMemoryMonitoringStore::default()),
            cipher: Arc::new(FakeCipher::default()),
            clock: Arc::new(FixedClock::default_start()),
            ids: Arc::new(SequentialIds::default()),
        }
    }

    fn app_for(&self, actor: Actor) -> Router {
        let identity_store = Arc::new(InMemoryIdentityStore::default());
        let agents = Arc::new(InMemoryAgentStore::default());
        let scrubber = Arc::new(RecordScrubber::new(self.store.clone(), self.cipher.clone()));
        let state = AppState {
            identity: Arc::new(IdentityService::new(
                identity_store.clone(),
                identity_store,
                self.clock.clone(),
                self.ids.clone(),
            )),
            auth: Arc::new(As(actor)),
            channels: Arc::new(ChannelService::new(
                self.store.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
            endpoints: Arc::new(EndpointService::new(
                self.store.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
            endpoint_urls: Arc::new(EndpointUrlService::new(
                self.store.clone(),
                self.store.clone(),
                Arc::new(Redaction::new()),
            )),
            auth_profiles: Arc::new(AuthProfileService::new(
                self.store.clone(),
                self.cipher.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
            probe_profiles: Arc::new(ProbeProfileService::new(
                self.store.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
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
        };
        router(state, &LIMITS)
    }

    async fn call(&self, role: Role, request: Request<Body>) -> (Response, Value, String) {
        self.call_as(actor(role), request).await
    }

    async fn call_as(&self, actor: Actor, request: Request<Body>) -> (Response, Value, String) {
        let response = self.app_for(actor).oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (Response::from_parts(parts, Body::empty()), json, text)
    }

    async fn send(&self, method: &str, path: &str, body: Option<Value>) -> (Response, Value) {
        let (response, json, _) = self.call(Role::Operator, request(method, path, body)).await;
        (response, json)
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

fn channel_body(name: &str) -> Value {
    json!({
        "name": name,
        "labels": { "customer": "Example Sports", "tier": "premium" },
        "endpoints": [{
            "name": "primary",
            "source": { "kind": "static", "url": "https://cdn.example.com/job/token/live.m3u8" },
            "labels": { "cdn": "a" }
        }]
    })
}

fn profile_body(name: &str) -> Value {
    json!({
        "name": name,
        "allowed_hosts": ["cdn.example.com"],
        "credential": {
            "kind": "static",
            "headers": { "X-Token": SECRET },
            "query_parameters": { "t": SECRET },
            "bearer_token": "bearer.token.value"
        }
    })
}

fn problem_code(body: &Value) -> &str {
    body["code"].as_str().unwrap_or("<none>")
}

// --- channels ---------------------------------------------------------------------------------

#[tokio::test]
async fn creating_a_channel_answers_201_with_its_location_and_body() {
    let api = Api::new();

    let (response, body) = api
        .send("POST", "/api/v1/channels", Some(channel_body("Sports 1")))
        .await;

    assert_eq!(response.status(), StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap();
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/api/v1/channels/{id}").as_str()
    );
    insta::assert_json_snapshot!("channel_created", body);
    let (_, endpoints) = api
        .send("GET", &format!("/api/v1/endpoints?channel_id={id}"), None)
        .await;
    insta::assert_json_snapshot!("endpoints_of_new_channel", endpoints);
}

#[tokio::test]
async fn every_invalid_field_is_listed_in_one_422_problem() {
    let api = Api::new();

    let (response, body) = api
        .send(
            "POST",
            "/api/v1/channels",
            Some(json!({
                "name": "  ",
                "labels": { "Tier": "premium" },
                "endpoints": [{
                    "name": "primary",
                    "source": { "kind": "static", "url": "https://user:pw@cdn.example.com/a.m3u8" }
                }]
            })),
        )
        .await;

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/problem+json"
    );
    assert!(!body.to_string().contains("pw@"), "{body}");
    insta::assert_json_snapshot!("channel_field_errors", body);
}

#[tokio::test]
async fn a_viewer_reads_but_cannot_write() {
    let api = Api::new();
    api.send("POST", "/api/v1/channels", Some(channel_body("Sports 1")))
        .await;

    let (read, _, _) = api
        .call(Role::Viewer, request("GET", "/api/v1/channels", None))
        .await;
    let (write, body, _) = api
        .call(
            Role::Viewer,
            request("POST", "/api/v1/channels", Some(channel_body("Sports 2"))),
        )
        .await;
    let (profile, profile_body_json, _) = api
        .call(
            Role::Viewer,
            request("POST", "/api/v1/auth-profiles", Some(profile_body("Token"))),
        )
        .await;
    let (probe, probe_body, _) = api
        .call(
            Role::Viewer,
            request(
                "POST",
                "/api/v1/probe-profiles",
                Some(json!({ "name": "Mine", "kind": "light", "check_severities": {} })),
            ),
        )
        .await;

    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(write.status(), StatusCode::FORBIDDEN);
    assert_eq!(body["detail"], "missing permission channels:write");
    assert_eq!(profile.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        profile_body_json["detail"],
        "missing permission auth_profiles:write"
    );
    assert_eq!(probe.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        probe_body["detail"],
        "missing permission probe_profiles:write"
    );
}

#[tokio::test]
async fn a_caller_without_the_write_permission_learns_nothing_from_the_body() {
    // The permission is checked before the body or the query is read: a viewer gets 403 for
    // every write, never the 422 field list or a 400 that would describe what it sent.
    let api = Api::new();
    let id = Uuid::from_u128(77);
    let invalid = json!({ "name": " ", "labels": { "Tier": 5 }, "version": "x" });
    let cases = [
        ("POST", "/api/v1/channels".to_owned(), Some(invalid.clone())),
        (
            "PATCH",
            format!("/api/v1/channels/{id}"),
            Some(invalid.clone()),
        ),
        ("DELETE", format!("/api/v1/channels/{id}"), None),
        (
            "POST",
            "/api/v1/endpoints".to_owned(),
            Some(invalid.clone()),
        ),
        (
            "PATCH",
            format!("/api/v1/endpoints/{id}"),
            Some(invalid.clone()),
        ),
        ("DELETE", format!("/api/v1/endpoints/{id}?version=x"), None),
        (
            "POST",
            "/api/v1/auth-profiles".to_owned(),
            Some(invalid.clone()),
        ),
        (
            "PATCH",
            format!("/api/v1/auth-profiles/{id}"),
            Some(invalid.clone()),
        ),
        ("DELETE", format!("/api/v1/auth-profiles/{id}"), None),
        (
            "POST",
            "/api/v1/probe-profiles".to_owned(),
            Some(invalid.clone()),
        ),
        (
            "PATCH",
            format!("/api/v1/probe-profiles/{id}"),
            Some(invalid),
        ),
        (
            "DELETE",
            format!("/api/v1/probe-profiles/{id}?version=x"),
            None,
        ),
    ];
    for (method, path, body) in cases {
        let (response, json, text) = api.call(Role::Viewer, request(method, &path, body)).await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{method} {path}: {text}"
        );
        assert_eq!(json["errors"], Value::Null, "{method} {path}: {text}");
    }
    let (response, _, text) = api
        .call(
            Role::Viewer,
            Request::post("/api/v1/channels")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{ not json"))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{text}");
}

#[tokio::test]
async fn a_stale_version_is_409_version_conflict() {
    let api = Api::new();
    let (_, created) = api
        .send("POST", "/api/v1/channels", Some(channel_body("Sports 1")))
        .await;
    let path = format!("/api/v1/channels/{}", created["id"].as_str().unwrap());

    let (first, updated) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "name": "Sports One" })),
        )
        .await;
    let (second, conflict) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "name": "Sports Uno" })),
        )
        .await;

    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(updated["version"], 2);
    assert_eq!(updated["labels"]["tier"], "premium", "labels untouched");
    assert_eq!(second.status(), StatusCode::CONFLICT);
    insta::assert_json_snapshot!("version_conflict", conflict);
}

#[tokio::test]
async fn a_duplicate_name_is_409_conflict() {
    let api = Api::new();
    api.send("POST", "/api/v1/channels", Some(channel_body("Sports 1")))
        .await;

    let (response, body) = api
        .send("POST", "/api/v1/channels", Some(channel_body("sports 1")))
        .await;

    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(problem_code(&body), "conflict");
}

#[tokio::test]
async fn unknown_and_malformed_ids_are_404() {
    let api = Api::new();
    for path in [
        format!("/api/v1/channels/{}", Uuid::from_u128(77)),
        "/api/v1/channels/not-a-uuid".to_owned(),
        format!("/api/v1/endpoints/{}", Uuid::from_u128(77)),
        format!("/api/v1/auth-profiles/{}", Uuid::from_u128(77)),
        format!("/api/v1/probe-profiles/{}", Uuid::from_u128(77)),
    ] {
        let (response, body) = api.send("GET", &path, None).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}: {body}");
        assert_eq!(problem_code(&body), "not_found");
    }
}

#[tokio::test]
async fn another_tenant_cannot_change_or_delete_anything_and_gets_404() {
    let api = Api::new();
    let (_, profile) = api
        .send("POST", "/api/v1/auth-profiles", Some(profile_body("Token")))
        .await;
    let (_, probe) = probe_profile(&api, "Wall clock").await;
    let (_, channel) = api
        .send("POST", "/api/v1/channels", Some(channel_body("Sports 1")))
        .await;
    let (_, endpoints) = api
        .send(
            "GET",
            &format!(
                "/api/v1/endpoints?channel_id={}",
                channel["id"].as_str().unwrap()
            ),
            None,
        )
        .await;
    let stranger = Actor::new(
        TenantId::from_uuid(Uuid::from_u128(0xcccc)),
        UserId::from_uuid(Uuid::from_u128(0xdddd)),
        Role::Admin,
    );
    let targets = [
        format!("/api/v1/channels/{}", channel["id"].as_str().unwrap()),
        format!(
            "/api/v1/endpoints/{}",
            endpoints["items"][0]["id"].as_str().unwrap()
        ),
        format!("/api/v1/auth-profiles/{}", profile["id"].as_str().unwrap()),
        probe,
    ];
    let audit_before = api.store.audit_entries().len();

    for path in &targets {
        let (patched, _, text) = api
            .call_as(
                stranger.clone(),
                request(
                    "PATCH",
                    path,
                    Some(json!({ "version": 1, "name": "Taken over" })),
                ),
            )
            .await;
        assert_eq!(
            patched.status(),
            StatusCode::NOT_FOUND,
            "PATCH {path}: {text}"
        );
        let (deleted, _, text) = api
            .call_as(
                stranger.clone(),
                request("DELETE", &format!("{path}?version=1"), None),
            )
            .await;
        assert_eq!(
            deleted.status(),
            StatusCode::NOT_FOUND,
            "DELETE {path}: {text}"
        );
    }

    assert_eq!(api.store.audit_entries().len(), audit_before);
    for path in &targets {
        let (still, body) = api.send("GET", path, None).await;
        assert_eq!(still.status(), StatusCode::OK, "{path}");
        assert_eq!(body["version"], 1, "{path}");
    }
}

#[tokio::test]
async fn delete_needs_the_version_and_answers_204() {
    let api = Api::new();
    let (_, created) = api
        .send("POST", "/api/v1/channels", Some(channel_body("Sports 1")))
        .await;
    let path = format!("/api/v1/channels/{}", created["id"].as_str().unwrap());

    let (missing, missing_body) = api.send("DELETE", &path, None).await;
    let (stale, _) = api.send("DELETE", &format!("{path}?version=9"), None).await;
    let (done, _) = api.send("DELETE", &format!("{path}?version=1"), None).await;
    let (again, _) = api.send("DELETE", &format!("{path}?version=1"), None).await;

    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    assert_eq!(problem_code(&missing_body), "bad_request");
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(done.status(), StatusCode::NO_CONTENT);
    assert_eq!(again.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn lists_filter_by_label_selector_and_page_by_cursor() {
    let api = Api::new();
    for (name, tier) in [
        ("A", "premium"),
        ("B", "basic"),
        ("C", "premium"),
        ("D", "premium"),
    ] {
        api.send(
            "POST",
            "/api/v1/channels",
            Some(json!({ "name": name, "labels": { "tier": tier } })),
        )
        .await;
    }

    let (_, first) = api
        .send(
            "GET",
            "/api/v1/channels?labels=tier%3Dpremium&limit=2",
            None,
        )
        .await;
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let (_, second) = api
        .send(
            "GET",
            &format!("/api/v1/channels?labels=tier=premium&limit=2&cursor={cursor}"),
            None,
        )
        .await;

    let names = |page: &Value| -> Vec<String> {
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(names(&first), ["A", "C"]);
    assert_eq!(names(&second), ["D"]);
    assert_eq!(second["next_cursor"], Value::Null);

    for (query, field) in [
        ("limit=0", "limit"),
        ("limit=201", "limit"),
        ("cursor=not-ours", "cursor"),
        ("labels=Tier%3Dx", "labels"),
    ] {
        let (response, body) = api
            .send("GET", &format!("/api/v1/channels?{query}"), None)
            .await;
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{query}: {body}"
        );
        assert_eq!(body["errors"][0]["field"], field, "{query}");
    }
}

// --- endpoints --------------------------------------------------------------------------------

#[tokio::test]
async fn an_endpoint_is_created_patched_and_detached_from_its_profile() {
    let api = Api::new();
    let (_, channel) = api
        .send(
            "POST",
            "/api/v1/channels",
            Some(json!({ "name": "Sports 1" })),
        )
        .await;
    let (_, profile) = api
        .send("POST", "/api/v1/auth-profiles", Some(profile_body("Token")))
        .await;

    let (created, endpoint) = api
        .send(
            "POST",
            "/api/v1/endpoints",
            Some(json!({
                "channel_id": channel["id"],
                "name": "primary",
                "source": { "kind": "static", "url": "https://cdn.example.com/live.m3u8" },
                "auth_profile_id": profile["id"],
                "probe_profile_id": "00000000-0000-0000-0000-000000000b01"
            })),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED, "{endpoint}");
    assert_eq!(endpoint["format"], "hls");
    assert_eq!(endpoint["enabled"], true);
    assert_eq!(endpoint["auth_profile_id"], profile["id"]);
    let path = format!("/api/v1/endpoints/{}", endpoint["id"].as_str().unwrap());

    let (patched, body) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "auth_profile_id": null, "enabled": false })),
        )
        .await;
    assert_eq!(patched.status(), StatusCode::OK, "{body}");
    assert_eq!(body["auth_profile_id"], Value::Null);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["version"], 2);

    let (kept, body) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 2, "name": "main" })),
        )
        .await;
    assert_eq!(kept.status(), StatusCode::OK, "{body}");
    assert_eq!(
        body["auth_profile_id"],
        Value::Null,
        "absent means unchanged"
    );
    assert_eq!(
        body["probe_profile_id"],
        "00000000-0000-0000-0000-000000000b01"
    );
}

/// The process's metrics recorder, installed once for the whole test binary.
fn metrics() -> &'static PrometheusHandle {
    static HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();
    HANDLE.get_or_init(|| PrometheusBuilder::new().install_recorder().unwrap())
}

/// A new URL sets the endpoint's stored memory aside, and the operator-visible counter of
/// memories set aside says why (cause `config_changed`, source `config`); a new name does not
/// (ADR 0015).
#[tokio::test]
async fn a_new_url_counts_the_memory_it_sets_aside_and_a_new_name_does_not() {
    let metrics = metrics();
    let api = Api::new();
    let (_, channel) = api
        .send("POST", "/api/v1/channels", Some(channel_body("Sports 1")))
        .await;
    let (_, endpoints) = api
        .send(
            "GET",
            &format!(
                "/api/v1/endpoints?channel_id={}",
                channel["id"].as_str().unwrap()
            ),
            None,
        )
        .await;
    let id = EndpointId::from_uuid(
        endpoints["items"][0]["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
    );
    api.store.mark_measured(id);
    let path = format!("/api/v1/endpoints/{id}");
    let counted = || {
        metrics
            .render()
            .lines()
            .filter(|line| line.starts_with("stonefly_state_memory_resets_total{"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };

    let (renamed, body) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "name": "main", "labels": { "cdn": "b" } })),
        )
        .await;
    assert_eq!(renamed.status(), StatusCode::OK, "{body}");
    assert!(counted().is_empty(), "{:?}", counted());

    let (moved, body) = api
        .send(
            "PATCH",
            &path,
            Some(json!({
                "version": 2,
                "source": { "kind": "static", "url": "https://backup.example.com/live.m3u8" }
            })),
        )
        .await;
    assert_eq!(moved.status(), StatusCode::OK, "{body}");
    let counted = counted();
    assert_eq!(counted.len(), 1, "{counted:?}");
    assert!(
        counted[0].contains(r#"cause="config_changed""#),
        "{counted:?}"
    );
    assert!(counted[0].contains(r#"source="config""#), "{counted:?}");
    assert!(counted[0].ends_with(" 1"), "{counted:?}");
}

#[tokio::test]
async fn an_endpoint_naming_a_missing_channel_is_422_on_channel_id() {
    let api = Api::new();

    let (response, body) = api
        .send(
            "POST",
            "/api/v1/endpoints",
            Some(json!({
                "channel_id": Uuid::from_u128(77),
                "name": "primary",
                "source": { "kind": "static", "url": "https://cdn.example.com/live.m3u8" }
            })),
        )
        .await;

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["errors"][0]["field"], "channel_id");
}

#[tokio::test]
async fn malformed_bodies_are_problems_too() {
    let api = Api::new();
    let cases = [
        (
            Request::post("/api/v1/channels")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{ not json"))
                .unwrap(),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            Request::post("/api/v1/channels")
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from("{}"))
                .unwrap(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
        ),
        (
            request(
                "POST",
                "/api/v1/channels",
                Some(json!({ "name": "A", "lables": {} })),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
        ),
        (
            request(
                "POST",
                "/api/v1/endpoints",
                Some(json!({
                    "channel_id": Uuid::from_u128(1),
                    "name": "x",
                    "source": { "kind": "brightcove_playback", "job": "j" }
                })),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
        ),
    ];
    for (request, status, code) in cases {
        let (response, body, text) = api.call(Role::Operator, request).await;
        assert_eq!(response.status(), status, "{text}");
        assert_eq!(problem_code(&body), code, "{text}");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
    }
}

// --- auth profiles ----------------------------------------------------------------------------

#[tokio::test]
async fn secrets_are_accepted_but_never_returned() {
    let api = Api::new();

    let (created, body, text) = api
        .call(
            Role::Operator,
            request(
                "POST",
                "/api/v1/auth-profiles",
                Some(profile_body("CDN token")),
            ),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED, "{text}");
    insta::assert_json_snapshot!("auth_profile_created", body);
    let path = format!("/api/v1/auth-profiles/{}", body["id"].as_str().unwrap());

    let (_, _, read) = api.call(Role::Viewer, request("GET", &path, None)).await;
    let (_, _, listed) = api
        .call(Role::Viewer, request("GET", "/api/v1/auth-profiles", None))
        .await;
    let (renamed, body, renamed_text) = api
        .call(
            Role::Operator,
            request(
                "PATCH",
                &path,
                Some(json!({ "version": 1, "name": "CDN token v2" })),
            ),
        )
        .await;

    for text in [&text, &read, &listed, &renamed_text] {
        assert!(
            !text.contains(SECRET) && !text.contains("bearer.token"),
            "{text}"
        );
    }
    assert_eq!(renamed.status(), StatusCode::OK);
    assert_eq!(body["credential"]["header_names"], json!(["x-token"]));
}

#[tokio::test]
async fn a_bad_credential_is_422_without_echoing_the_value() {
    let api = Api::new();

    let (response, body, text) = api
        .call(
            Role::Operator,
            request(
                "POST",
                "/api/v1/auth-profiles",
                Some(json!({
                    "name": "Bad",
                    "allowed_hosts": ["cdn.example.com"],
                    "credential": {
                        "kind": "static",
                        "headers": { "Host": "other.example.com", "X-A": "SECRET\r\nX-B: 1" }
                    }
                })),
            ),
        )
        .await;

    assert_eq!(
        response.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "{text}"
    );
    assert!(
        !text.contains("SECRET") && !text.contains("other.example.com"),
        "{text}"
    );
    let fields: Vec<_> = body["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["field"].as_str().unwrap())
        .collect();
    assert_eq!(fields, ["credential.headers", "credential.headers"]);
}

/// Request bodies whose secret sits where the API expects another type or a name. serde's own
/// message quotes the offending value (`invalid type: string "X-Token: ...", expected a map`),
/// and a name that fails a rule must not come back either.
#[tokio::test]
async fn no_422_ever_echoes_a_secret_from_the_body() {
    let api = Api::new();
    let (_, channel) = api
        .send("POST", "/api/v1/channels", Some(channel_body("Sports 1")))
        .await;
    let channel_path = format!("/api/v1/channels/{}", channel["id"].as_str().unwrap());
    let cases: Vec<(&str, String, Value, &str, &str)> = vec![
        (
            "POST",
            "/api/v1/auth-profiles".to_owned(),
            json!({
                "name": "A",
                "allowed_hosts": ["cdn.example.com"],
                "credential": { "kind": "static", "headers": "X-Token: SUPERSECRET-A" }
            }),
            "SUPERSECRET-A",
            "credential",
        ),
        (
            "POST",
            "/api/v1/auth-profiles".to_owned(),
            json!({
                "name": "A",
                "allowed_hosts": ["cdn.example.com"],
                "credential": { "kind": "static", "bearer_token": 8_675_309_123_u64 }
            }),
            "8675309123",
            "credential",
        ),
        (
            "POST",
            "/api/v1/auth-profiles".to_owned(),
            json!({
                "name": "A",
                "allowed_hosts": ["cdn.example.com"],
                "credential": { "kind": "static", "query_parameters": { "token=SUPERSECRET-C": "v" } }
            }),
            "SUPERSECRET-C",
            "credential.query_parameters",
        ),
        (
            "POST",
            "/api/v1/auth-profiles".to_owned(),
            json!({
                "name": "A",
                "allowed_hosts": ["cdn.example.com"],
                "credential": { "kind": "static", "headers": { "X-Token: SUPERSECRET-D": "v" } }
            }),
            "SUPERSECRET-D",
            "credential.headers",
        ),
        (
            "POST",
            "/api/v1/auth-profiles".to_owned(),
            json!({
                "name": "A",
                "allowed_hosts": ["cdn.example.com"],
                "credential": { "kind": "static", "cookies": { "session=SUPERSECRET-E": "v" } }
            }),
            "SUPERSECRET-E",
            "credential.cookies",
        ),
        (
            "POST",
            "/api/v1/auth-profiles".to_owned(),
            json!({ "name": "A", "SUPERSECRET-F": 1, "credential": { "kind": "static" } }),
            "SUPERSECRET-F",
            "body",
        ),
        (
            "POST",
            "/api/v1/channels".to_owned(),
            json!({ "name": "B", "labels": { "tier": 31_337_271_828_u64 } }),
            "31337271828",
            "labels",
        ),
        (
            "POST",
            "/api/v1/endpoints".to_owned(),
            json!({
                "channel_id": channel["id"],
                "name": "x",
                "source": { "kind": "static", "url": 4_242_424_242_u64 }
            }),
            "4242424242",
            "source",
        ),
        (
            "PATCH",
            channel_path,
            json!({ "version": "SUPERSECRET-G" }),
            "SUPERSECRET-G",
            "version",
        ),
    ];
    let mut answers = Vec::new();
    for (method, path, body, secret, field) in cases {
        let (response, json, text) = api
            .call(Role::Operator, request(method, &path, Some(body)))
            .await;
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{secret}: {text}"
        );
        assert!(!text.contains(secret), "{secret} came back: {text}");
        assert_eq!(json["errors"][0]["field"], field, "{secret}: {text}");
        answers.push(json["errors"].clone());
    }
    insta::assert_json_snapshot!("secret_free_field_errors", answers);
}

#[tokio::test]
async fn a_body_of_the_wrong_shape_names_the_field_and_the_entry() {
    let api = Api::new();
    let mut answers = Vec::new();
    for body in [
        json!({ "labels": {} }),
        json!({ "name": "A", "endpoints": [
            { "name": "a", "source": { "kind": "static", "url": "https://cdn.example.com/a.m3u8" } },
            { "name": "b" }
        ] }),
        json!({ "name": "A", "endpoints": [
            { "name": "a", "source": { "kind": "brightcove_playback" } }
        ] }),
        json!({ "name": "A", "bearer_token": "x" }),
    ] {
        let (response, json, text) = api
            .call(
                Role::Operator,
                request("POST", "/api/v1/channels", Some(body)),
            )
            .await;
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{text}"
        );
        answers.push(json["errors"].clone());
    }
    insta::assert_json_snapshot!("body_shape_errors", answers);

    let (response, json, _) = api
        .call(
            Role::Operator,
            Request::post("/api/v1/channels")
                .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                .body(Body::from(r#"{"name":"A"} {"SUPERSECRET":1}"#))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{json}");
    assert!(!json.to_string().contains("SUPERSECRET"), "{json}");
}

#[tokio::test]
async fn a_query_string_that_does_not_parse_is_not_echoed() {
    let api = Api::new();
    for path in [
        format!(
            "/api/v1/channels/{}?version=SUPERSECRET-Q",
            Uuid::from_u128(1)
        ),
        "/api/v1/endpoints?channel_id=SUPERSECRET-R".to_owned(),
        "/api/v1/channels?limit=SUPERSECRET-S".to_owned(),
    ] {
        let method = if path.contains("version") {
            "DELETE"
        } else {
            "GET"
        };
        let (response, _, text) = api.call(Role::Operator, request(method, &path, None)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{text}");
        assert!(!text.contains("SUPERSECRET"), "{text}");
    }
}

#[tokio::test]
async fn without_a_secrets_key_auth_profiles_answer_503() {
    let api = Api::new();
    api.cipher.set_configured(false);

    let (response, body) = api
        .send(
            "POST",
            "/api/v1/auth-profiles",
            Some(profile_body("CDN token")),
        )
        .await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(problem_code(&body), "secrets_unavailable");
}

#[tokio::test]
async fn a_profile_s_credential_goes_only_to_its_allowed_hosts() {
    let api = Api::new();
    let (missing, body) = api
        .send(
            "POST",
            "/api/v1/auth-profiles",
            Some(
                json!({ "name": "Token", "credential": { "kind": "static", "bearer_token": "t" } }),
            ),
        )
        .await;
    assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["errors"][0]["field"], "allowed_hosts");
    let mut profile_request = profile_body("Token");
    profile_request["allowed_hosts"] = json!(["cdn.example.com", "*.example.net"]);
    let (_, profile) = api
        .send("POST", "/api/v1/auth-profiles", Some(profile_request))
        .await;
    assert_eq!(
        profile["allowed_hosts"],
        json!(["cdn.example.com", "*.example.net"])
    );
    let (_, channel) = api
        .send(
            "POST",
            "/api/v1/channels",
            Some(json!({ "name": "Sports 1" })),
        )
        .await;
    let endpoint_on = |host: &str| {
        json!({
            "channel_id": channel["id"],
            "name": host,
            "source": { "kind": "static", "url": format!("https://{host}/live.m3u8") },
            "auth_profile_id": profile["id"]
        })
    };

    let (refused, body) = api
        .send(
            "POST",
            "/api/v1/endpoints",
            Some(endpoint_on("collector.example.org")),
        )
        .await;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["errors"][0]["field"], "source.url");
    let (accepted, body) = api
        .send(
            "POST",
            "/api/v1/endpoints",
            Some(endpoint_on("edge.example.net")),
        )
        .await;
    assert_eq!(accepted.status(), StatusCode::CREATED, "{body}");

    let (narrowed, body) = api
        .send(
            "PATCH",
            &format!("/api/v1/auth-profiles/{}", profile["id"].as_str().unwrap()),
            Some(json!({ "version": 1, "allowed_hosts": ["cdn.example.com"] })),
        )
        .await;
    assert_eq!(narrowed.status(), StatusCode::CONFLICT, "{body}");
    assert_eq!(problem_code(&body), "conflict");
}

#[tokio::test]
async fn endpoints_can_be_listed_by_the_auth_profile_they_use() {
    // What a 409 "the profile is used by 2 endpoints" needs to be actionable.
    let api = Api::new();
    let (_, profile) = api
        .send("POST", "/api/v1/auth-profiles", Some(profile_body("Token")))
        .await;
    for (name, with_profile) in [("Sports 1", true), ("Sports 2", false), ("Sports 3", true)] {
        let mut channel = channel_body(name);
        if with_profile {
            channel["endpoints"][0]["auth_profile_id"] = profile["id"].clone();
        }
        let (created, body) = api.send("POST", "/api/v1/channels", Some(channel)).await;
        assert_eq!(created.status(), StatusCode::CREATED, "{body}");
    }

    let (response, page) = api
        .send(
            "GET",
            &format!(
                "/api/v1/endpoints?auth_profile_id={}",
                profile["id"].as_str().unwrap()
            ),
            None,
        )
        .await;

    assert_eq!(response.status(), StatusCode::OK, "{page}");
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{page}");
    assert!(items.iter().all(|e| e["auth_profile_id"] == profile["id"]));
}

#[tokio::test]
async fn deleting_a_profile_in_use_is_409() {
    let api = Api::new();
    let (_, profile) = api
        .send("POST", "/api/v1/auth-profiles", Some(profile_body("Token")))
        .await;
    let mut channel = channel_body("Sports 1");
    channel["endpoints"][0]["auth_profile_id"] = profile["id"].clone();
    api.send("POST", "/api/v1/channels", Some(channel)).await;

    let (response, body) = api
        .send(
            "DELETE",
            &format!(
                "/api/v1/auth-profiles/{}?version=1",
                profile["id"].as_str().unwrap()
            ),
            None,
        )
        .await;

    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(problem_code(&body), "conflict");
    assert!(api.store.audit_entries().len() >= 2);
}

// --- copy full URL ----------------------------------------------------------------------------

/// A JWT-shaped path token, in pieces so no source line holds one.
const PATH_TOKEN: &str = concat!(
    "eyJ",
    "hbGciOiJIUzI1NiJ9",
    ".",
    "eyJ",
    "zdWIiOiJ4In0",
    ".",
    "c2lnbmF0dXJlLXZhbHVl"
);

/// The id of the one endpoint of a new channel, whose URL holds `PATH_TOKEN` in its path and a
/// query value, with the auth profile given.
async fn endpoint_with_tokens(api: &Api, auth_profile_id: Option<&str>) -> String {
    let mut endpoint = json!({
        "name": "primary",
        "source": {
            "kind": "static",
            "url": format!("https://cdn.example.com/job1/{PATH_TOKEN}/master.m3u8?t=stale-copy-value"),
        },
    });
    if let Some(id) = auth_profile_id {
        endpoint["auth_profile_id"] = json!(id);
    }
    let (response, body) = api
        .send(
            "POST",
            "/api/v1/channels",
            Some(json!({ "name": "Sports 1", "endpoints": [endpoint] })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED, "{body}");
    let channel = body["id"].as_str().unwrap();
    let (_, endpoints) = api
        .send(
            "GET",
            &format!("/api/v1/endpoints?channel_id={channel}"),
            None,
        )
        .await;
    endpoints["items"][0]["id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn copy_full_url_fills_a_request_log_url_from_the_endpoint_url() {
    let api = Api::new();
    let id = endpoint_with_tokens(&api, None).await;
    let path = format!("/api/v1/endpoints/{id}/full-url");

    // A rendition the ladder lists relative to the endpoint's URL, as its record shows it. A
    // viewer may: it reads the endpoint's URL whole anyway (owner decision 9).
    let shown = "https://cdn.example.com/job1/REDACTED/720p/index.m3u8";
    let (response, body, _) = api
        .call(
            Role::Viewer,
            request("POST", &path, Some(json!({ "url": shown }))),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({ "url": format!("https://cdn.example.com/job1/{PATH_TOKEN}/720p/index.m3u8") })
    );

    // The endpoint's own request, with its query value.
    let (_, body) = api
        .send(
            "POST",
            &path,
            Some(json!({ "url": "https://cdn.example.com/job1/REDACTED/master.m3u8?t=REDACTED" })),
        )
        .await;
    assert_eq!(
        body["url"],
        format!("https://cdn.example.com/job1/{PATH_TOKEN}/master.m3u8?t=stale-copy-value")
    );
}

#[tokio::test]
async fn copy_full_url_refuses_what_its_endpoint_url_does_not_hold_and_says_where() {
    let api = Api::new();
    let (_, profile) = api
        .send("POST", "/api/v1/auth-profiles", Some(profile_body("Token")))
        .await;
    let id = endpoint_with_tokens(&api, profile["id"].as_str()).await;
    let path = format!("/api/v1/endpoints/{id}/full-url");

    for (shown, reason) in [
        (
            "https://edge.example.com/job1/REDACTED/720p/index.m3u8",
            "is not on the scheme, host and port of the endpoint's URL",
        ),
        (
            "https://cdn.example.com/other/REDACTED/720p/index.m3u8",
            "has a redacted piece in path segment 2",
        ),
        // The auth profile sets `t`: on the wire its value is the credential's, never shown,
        // whatever old value the endpoint's URL still holds.
        (
            "https://cdn.example.com/job1/REDACTED/master.m3u8?t=REDACTED",
            "has query parameter 1, which the auth profile sets",
        ),
    ] {
        let (response, body, text) = api
            .call(
                Role::Viewer,
                request("POST", &path, Some(json!({ "url": shown }))),
            )
            .await;
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body}"
        );
        assert_eq!(problem_code(&body), "validation_failed");
        assert_eq!(body["errors"][0]["field"], "url");
        assert!(
            body["errors"][0]["reason"]
                .as_str()
                .unwrap()
                .starts_with(reason),
            "{body}"
        );
        for secret in [PATH_TOKEN, "stale-copy-value", SECRET] {
            assert!(!text.contains(secret), "{text}");
        }
    }

    let unknown = format!("/api/v1/endpoints/{}/full-url", Uuid::from_u128(7));
    let (response, body) = api
        .send(
            "POST",
            &unknown,
            Some(json!({ "url": "https://cdn.example.com/a.m3u8" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn another_tenant_cannot_copy_a_full_url_and_gets_404() {
    let api = Api::new();
    let id = endpoint_with_tokens(&api, None).await;
    let path = format!("/api/v1/endpoints/{id}/full-url");
    let stranger = Actor::new(
        TenantId::from_uuid(Uuid::from_u128(0xcccc)),
        UserId::from_uuid(Uuid::from_u128(0xdddd)),
        Role::Viewer,
    );

    // Each URL fills for the endpoint's own tenant, so only the tenant stops the stranger.
    for shown in [
        "https://cdn.example.com/job1/REDACTED/720p/index.m3u8",
        "https://cdn.example.com/job1/REDACTED/master.m3u8?t=REDACTED",
    ] {
        let (own, _, text) = api
            .call(
                Role::Viewer,
                request("POST", &path, Some(json!({ "url": shown }))),
            )
            .await;
        assert_eq!(own.status(), StatusCode::OK, "{text}");

        let (response, body, text) = api
            .call_as(
                stranger.clone(),
                request("POST", &path, Some(json!({ "url": shown }))),
            )
            .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{text}");
        assert_eq!(problem_code(&body), "not_found");
        for secret in [PATH_TOKEN, "stale-copy-value"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

// --- probe profiles and the document ----------------------------------------------------------

#[tokio::test]
async fn the_built_in_probe_profiles_are_listed() {
    let api = Api::new();

    let (_, body, _) = api
        .call(Role::Viewer, request("GET", "/api/v1/probe-profiles", None))
        .await;

    insta::assert_json_snapshot!("probe_profiles", body);
}

#[tokio::test]
async fn the_probe_profiles_are_listed_a_page_at_a_time_and_a_bad_page_is_refused_unquoted() {
    let api = Api::new();
    for name in ["Early", "Night", "Late"] {
        probe_profile(&api, name).await;
    }
    let names = |page: &Value| -> Vec<String> {
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|profile| profile["name"].as_str().unwrap().to_owned())
            .collect()
    };

    let mut pages = Vec::new();
    let mut path = "/api/v1/probe-profiles?limit=2".to_owned();
    loop {
        let (response, page, _) = api.call(Role::Viewer, request("GET", &path, None)).await;
        assert_eq!(response.status(), StatusCode::OK, "{page}");
        pages.push(names(&page));
        let Some(cursor) = page["next_cursor"].as_str() else {
            assert_eq!(page["next_cursor"], Value::Null);
            break;
        };
        assert!(pages.len() < 10, "the walk repeats itself: {pages:?}");
        path = format!("/api/v1/probe-profiles?limit=2&cursor={cursor}");
    }
    assert_eq!(
        pages,
        [
            vec!["light", "standard"],
            vec!["full", "Early"],
            vec!["Night", "Late"]
        ]
    );
    // Without a limit, a page holds 50.
    let (_, all, _) = api
        .call(Role::Viewer, request("GET", "/api/v1/probe-profiles", None))
        .await;
    assert_eq!(names(&all).len(), 6);

    let forged = "not-a-cursor-we-issued";
    for (query, field, sent) in [
        ("limit=0", "limit", None),
        ("limit=201", "limit", Some("201")),
        ("limit=200", "", None),
        ("limit=1", "", None),
        (&format!("cursor={forged}") as &str, "cursor", Some(forged)),
    ] {
        let (response, body, _) = api
            .call(
                Role::Viewer,
                request("GET", &format!("/api/v1/probe-profiles?{query}"), None),
            )
            .await;
        if field.is_empty() {
            assert_eq!(response.status(), StatusCode::OK, "{query}: {body}");
            continue;
        }
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{query}: {body}"
        );
        assert_eq!(problem_code(&body), "validation_failed", "{query}");
        assert_eq!(
            body["errors"].as_array().unwrap().len(),
            1,
            "{query}: {body}"
        );
        assert_eq!(body["errors"][0]["field"], field, "{query}");
        if field == "limit" {
            assert_eq!(body["errors"][0]["reason"], "must be 1 to 200", "{query}");
        }
        if let Some(sent) = sent {
            assert!(!body.to_string().contains(sent), "{query}: {body}");
        }
    }
}

fn probe_profile_body(name: &str) -> Value {
    json!({
        "name": name,
        "description": "Judged by the wall clock",
        "kind": "standard",
        // The second entry is the kind's default: dropped, not refused.
        "check_severities": { "timestamps_ahead": "degraded", "manifest_unreachable": "down" }
    })
}

/// The tenant's probe profile `name`, created: its id and its path.
async fn probe_profile(api: &Api, name: &str) -> (Value, String) {
    let (response, body) = api
        .send(
            "POST",
            "/api/v1/probe-profiles",
            Some(probe_profile_body(name)),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED, "{body}");
    let path = format!("/api/v1/probe-profiles/{}", body["id"].as_str().unwrap());
    (body["id"].clone(), path)
}

#[tokio::test]
async fn a_probe_profile_is_created_with_its_overrides_only_and_listed_after_the_built_ins() {
    let api = Api::new();

    let (response, created) = api
        .send(
            "POST",
            "/api/v1/probe-profiles",
            Some(probe_profile_body("Wall clock")),
        )
        .await;

    assert_eq!(response.status(), StatusCode::CREATED, "{created}");
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/api/v1/probe-profiles/{}", created["id"].as_str().unwrap())
    );
    insta::assert_json_snapshot!("probe_profile_created", created);
    let (_, listed, _) = api
        .call(Role::Viewer, request("GET", "/api/v1/probe-profiles", None))
        .await;
    let names: Vec<_> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|profile| profile["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["light", "standard", "full", "Wall clock"]);
    assert_eq!(listed["next_cursor"], Value::Null);
    let entries = api.store.audit_entries();
    let entry = entries.last().unwrap();
    assert_eq!(entry.action, "probe_profile.created");
}

#[tokio::test]
async fn a_probe_profile_update_replaces_its_severities_and_cannot_change_its_kind() {
    let api = Api::new();
    let (_, path) = probe_profile(&api, "Wall clock").await;

    let (response, updated) = api
        .send(
            "PATCH",
            &path,
            Some(json!({
                "version": 1,
                "description": "Demoted",
                "check_severities": { "live_edge": "degraded" }
            })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK, "{updated}");
    assert_eq!(updated["version"], 2);
    assert_eq!(updated["name"], "Wall clock", "a name left out stays");
    assert_eq!(updated["kind"], "standard");
    assert_eq!(
        updated["check_severities"],
        json!({ "live_edge": "degraded" })
    );
    // The audit entry says which severities changed: a demoted `down` check stands out.
    let entries = api.store.audit_entries();
    let entry = entries.last().unwrap();
    assert_eq!(entry.action, "probe_profile.updated");
    insta::assert_json_snapshot!("probe_profile_update_audit", entry.details);

    // The kind is fixed once created: an update that names one is refused as it is read.
    let (response, body) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 2, "kind": "full" })),
        )
        .await;
    assert_eq!(
        response.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "{body}"
    );
    let (_, still) = api.send("GET", &path, None).await;
    assert_eq!(
        (still["kind"].clone(), still["version"].clone()),
        (json!("standard"), json!(2))
    );

    let (stale, conflict) = api
        .send(
            "PATCH",
            &path,
            Some(json!({ "version": 1, "name": "Late" })),
        )
        .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(problem_code(&conflict), "version_conflict");
}

#[tokio::test]
async fn every_invalid_probe_profile_field_is_listed_in_one_422() {
    let api = Api::new();

    let (response, body) = api
        .send(
            "POST",
            "/api/v1/probe-profiles",
            Some(json!({
                "name": " ",
                "description": "x".repeat(501),
                "kind": "standard",
                "check_severities": { "not_a_check": "down" }
            })),
        )
        .await;

    assert_eq!(
        response.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "{body}"
    );
    let fields: Vec<_> = body["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|error| error["field"].as_str().unwrap())
        .collect();
    assert_eq!(fields, ["name", "description", "check_severities"]);
    assert!(!body.to_string().contains("not_a_check"), "{body}");
    for invalid in [
        json!({ "name": "A", "kind": "huge", "check_severities": {} }),
        json!({ "name": "A", "kind": "full", "check_severities": { "live_edge": "fatal" } }),
    ] {
        let (response, body) = api
            .send("POST", "/api/v1/probe-profiles", Some(invalid))
            .await;
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body}"
        );
        assert_eq!(problem_code(&body), "validation_failed");
    }
    let (response, body) = api
        .send(
            "POST",
            "/api/v1/probe-profiles",
            Some(probe_profile_body("standard")),
        )
        .await;
    assert_eq!(
        response.status(),
        StatusCode::CONFLICT,
        "a built-in's name: {body}"
    );
    assert_eq!(problem_code(&body), "conflict");
}

#[tokio::test]
async fn the_built_in_probe_profiles_cannot_be_changed_or_deleted() {
    let api = Api::new();
    let path = "/api/v1/probe-profiles/00000000-0000-0000-0000-000000000b02";

    let (patched, body) = api
        .send(
            "PATCH",
            path,
            Some(json!({ "version": 1, "check_severities": { "live_edge": "advisory" } })),
        )
        .await;
    assert_eq!(patched.status(), StatusCode::CONFLICT, "{body}");
    assert_eq!(problem_code(&body), "conflict");
    let (deleted, body) = api.send("DELETE", &format!("{path}?version=1"), None).await;
    assert_eq!(deleted.status(), StatusCode::CONFLICT, "{body}");
    assert_eq!(api.store.audit_entries().len(), 0);
    let (_, standard) = api.send("GET", path, None).await;
    assert_eq!(standard["check_severities"], json!({}));
}

#[tokio::test]
async fn a_probe_profile_in_use_is_not_deleted_and_an_unused_one_is() {
    let api = Api::new();
    let (id, path) = probe_profile(&api, "Wall clock").await;
    let mut channel = channel_body("Sports 1");
    channel["endpoints"][0]["probe_profile_id"] = id.clone();
    let (created, body) = api.send("POST", "/api/v1/channels", Some(channel)).await;
    assert_eq!(created.status(), StatusCode::CREATED, "{body}");

    let (in_use, body) = api.send("DELETE", &format!("{path}?version=1"), None).await;
    assert_eq!(in_use.status(), StatusCode::CONFLICT, "{body}");
    assert_eq!(problem_code(&body), "conflict");
    assert!(
        !body["detail"].as_str().unwrap().contains("auth_profile_id"),
        "{body}"
    );

    let (_, unused) = probe_profile(&api, "Unused").await;
    let (stale, _) = api
        .send("DELETE", &format!("{unused}?version=9"), None)
        .await;
    let (done, _) = api
        .send("DELETE", &format!("{unused}?version=1"), None)
        .await;
    let (gone, _) = api.send("GET", &unused, None).await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(done.status(), StatusCode::NO_CONTENT);
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    let entries = api.store.audit_entries();
    assert_eq!(entries.last().unwrap().action, "probe_profile.deleted");
}

#[tokio::test]
async fn another_tenants_probe_profile_is_neither_seen_nor_used() {
    let api = Api::new();
    let (id, path) = probe_profile(&api, "Wall clock").await;
    let stranger = Actor::new(
        TenantId::from_uuid(Uuid::from_u128(0xcccc)),
        UserId::from_uuid(Uuid::from_u128(0xdddd)),
        Role::Admin,
    );

    let (read, _, _) = api
        .call_as(stranger.clone(), request("GET", &path, None))
        .await;
    let (_, listed, _) = api
        .call_as(
            stranger.clone(),
            request("GET", "/api/v1/probe-profiles", None),
        )
        .await;
    let (_, channel, _) = api
        .call_as(
            stranger.clone(),
            request(
                "POST",
                "/api/v1/channels",
                Some(json!({ "name": "Theirs" })),
            ),
        )
        .await;
    let (used, body, _) = api
        .call_as(
            stranger,
            request(
                "POST",
                "/api/v1/endpoints",
                Some(json!({
                    "channel_id": channel["id"],
                    "name": "primary",
                    "source": { "kind": "static", "url": "https://cdn.example.com/live.m3u8" },
                    "probe_profile_id": id
                })),
            ),
        )
        .await;

    assert_eq!(read.status(), StatusCode::NOT_FOUND);
    assert_eq!(listed["items"].as_array().unwrap().len(), 3, "{listed}");
    assert_eq!(used.status(), StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["errors"][0]["field"], "probe_profile_id");
}

#[tokio::test]
async fn every_check_kind_is_listed_with_its_default_severity() {
    let api = Api::new();

    let (response, body, _) = api
        .call(Role::Viewer, request("GET", "/api/v1/check-kinds", None))
        .await;

    assert_eq!(response.status(), StatusCode::OK);
    let kinds: Vec<_> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|info| info["kind"].as_str().unwrap())
        .collect();
    let expected: Vec<_> = stonefly_domain::probe::CheckKind::ALL
        .iter()
        .map(|kind| kind.as_str())
        .collect();
    assert_eq!(kinds, expected);
    insta::assert_json_snapshot!("check_kinds", body);
}

#[tokio::test]
async fn the_openapi_document_describes_the_new_routes_and_write_only_secrets() {
    let api = Api::new();

    let (_, doc) = api.send("GET", "/api/openapi.json", None).await;

    for (path, methods) in [
        ("/api/v1/channels", &["get", "post"][..]),
        ("/api/v1/channels/{id}", &["get", "patch", "delete"][..]),
        ("/api/v1/endpoints", &["get", "post"][..]),
        ("/api/v1/endpoints/{id}", &["get", "patch", "delete"][..]),
        ("/api/v1/endpoints/{id}/full-url", &["post"][..]),
        ("/api/v1/auth-profiles", &["get", "post"][..]),
        (
            "/api/v1/auth-profiles/{id}",
            &["get", "patch", "delete"][..],
        ),
        ("/api/v1/probe-profiles", &["get", "post"][..]),
        (
            "/api/v1/probe-profiles/{id}",
            &["get", "patch", "delete"][..],
        ),
        ("/api/v1/check-kinds", &["get"][..]),
    ] {
        for method in methods {
            assert!(doc["paths"][path][method].is_object(), "{method} {path}");
        }
    }
    for (path, method, operation) in [
        ("/api/v1/probe-profiles", "get", "listProbeProfiles"),
        ("/api/v1/probe-profiles", "post", "createProbeProfile"),
        ("/api/v1/probe-profiles/{id}", "patch", "updateProbeProfile"),
        (
            "/api/v1/probe-profiles/{id}",
            "delete",
            "deleteProbeProfile",
        ),
        ("/api/v1/check-kinds", "get", "listCheckKinds"),
    ] {
        assert_eq!(doc["paths"][path][method]["operationId"], operation);
    }
    let schemas = &doc["components"]["schemas"];
    for (schema, fields) in [
        (
            "CreateProbeProfile",
            &["name", "description", "kind", "check_severities"][..],
        ),
        (
            "UpdateProbeProfile",
            &["version", "name", "description", "check_severities"][..],
        ),
        (
            "CheckKindInfo",
            &["kind", "default_severity", "description"][..],
        ),
        ("ProbeProfile", &["version", "check_severities"][..]),
        ("ProbeProfilePage", &["items", "next_cursor"][..]),
    ] {
        for field in fields {
            assert!(
                schemas[schema]["properties"][field].is_object(),
                "{schema}.{field}"
            );
        }
    }
    assert!(
        schemas["UpdateProbeProfile"]["properties"]["kind"].is_null(),
        "the kind is fixed once created"
    );
    // The probe profiles are paged like every other tenant-owned list.
    let params: Vec<_> = doc["paths"]["/api/v1/probe-profiles"]["get"]["parameters"]
        .as_array()
        .map(|params| {
            params
                .iter()
                .map(|param| param["name"].as_str().unwrap())
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(params, ["limit", "cursor"]);
    assert_eq!(
        doc["paths"]["/api/v1/probe-profiles"]["get"]["responses"]["200"]["content"]["application/json"]
            ["schema"]["$ref"],
        "#/components/schemas/ProbeProfilePage"
    );
    let input = doc["components"]["schemas"]["CredentialInput"].to_string();
    assert!(input.contains("\"writeOnly\":true"), "{input}");
}
