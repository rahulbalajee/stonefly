//! Router tests for the monitoring configuration API: status codes, problem documents, field
//! errors, versions, pages, write-only secrets and the OpenAPI description. In-memory fakes,
//! fixed clock and sequential ids, so response bodies are stable snapshots.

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
use serde_json::{Value, json};
use stonefly_api::{AppState, AuthError, Authenticator, HttpLimits, router};
use stonefly_application::identity::IdentityService;
use stonefly_application::monitoring::{
    AuthProfileService, ChannelService, EndpointService, ProbeProfileService,
};
use stonefly_domain::identity::{Actor, Role, TenantId, UserId};
use stonefly_testkit::{
    FakeCipher, FixedClock, InMemoryIdentityStore, InMemoryMonitoringStore, SequentialIds,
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

    fn app(&self, role: Role) -> Router {
        let identity_store = Arc::new(InMemoryIdentityStore::default());
        let state = AppState {
            identity: Arc::new(IdentityService::new(
                identity_store.clone(),
                identity_store,
                self.clock.clone(),
                self.ids.clone(),
            )),
            auth: Arc::new(As(actor(role))),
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
            auth_profiles: Arc::new(AuthProfileService::new(
                self.store.clone(),
                self.cipher.clone(),
                self.clock.clone(),
                self.ids.clone(),
            )),
            probe_profiles: Arc::new(ProbeProfileService::new(self.store.clone())),
        };
        router(state, &LIMITS)
    }

    async fn call(&self, role: Role, request: Request<Body>) -> (Response, Value, String) {
        let response = self.app(role).oneshot(request).await.unwrap();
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

    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(write.status(), StatusCode::FORBIDDEN);
    assert_eq!(body["detail"], "missing permission channels:write");
    assert_eq!(profile.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        profile_body_json["detail"],
        "missing permission auth_profiles:write"
    );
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
async fn the_openapi_document_describes_the_new_routes_and_write_only_secrets() {
    let api = Api::new();

    let (_, doc) = api.send("GET", "/api/openapi.json", None).await;

    for (path, methods) in [
        ("/api/v1/channels", &["get", "post"][..]),
        ("/api/v1/channels/{id}", &["get", "patch", "delete"][..]),
        ("/api/v1/endpoints", &["get", "post"][..]),
        ("/api/v1/endpoints/{id}", &["get", "patch", "delete"][..]),
        ("/api/v1/auth-profiles", &["get", "post"][..]),
        (
            "/api/v1/auth-profiles/{id}",
            &["get", "patch", "delete"][..],
        ),
        ("/api/v1/probe-profiles", &["get"][..]),
        ("/api/v1/probe-profiles/{id}", &["get"][..]),
    ] {
        for method in methods {
            assert!(doc["paths"][path][method].is_object(), "{method} {path}");
        }
    }
    let input = doc["components"]["schemas"]["CredentialInput"].to_string();
    assert!(input.contains("\"writeOnly\":true"), "{input}");
}
