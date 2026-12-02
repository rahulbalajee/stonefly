//! Router tests with in-memory fakes: every layer and handler, no network, no database.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use http_body_util::BodyExt;
use jiff::SignedDuration;
use metrics_exporter_prometheus::PrometheusBuilder;
use serde_json::Value;
use stonefly_api::{
    AppState, DevAuthenticator, Environment, EventHub, EventStreamSettings, HttpLimits, OpsState,
    apply_layers, ops_router, router,
};
use stonefly_application::agents::{AgentDirectory, ProbeTestService};
use stonefly_application::alerting::{
    AlertRuleService, MuteService, NotificationChannelService, RouteService, ScheduleService,
};
use stonefly_application::identity::{IdentityService, ProvisionUser};
use stonefly_application::monitoring::{
    AuthProfileService, ChannelService, EndpointService, EndpointUrlService, ProbeProfileService,
    RecordScrubber,
};
use stonefly_application::status::{EventSettings, StatusEvents, StatusService, StatusSettings};
use stonefly_domain::identity::{DisplayName, Email, Role, TenantName, TenantSlug};
use stonefly_infra_http::Redaction;
use stonefly_testkit::{
    FakeCipher, FakeSigningSecrets, FakeStatusFeed, FixedClock, InMemoryAgentStore,
    InMemoryAlertingStore, InMemoryIdentityStore, InMemoryMonitoringStore, InMemoryStatusStore,
    SequentialIds, SwitchableCheck,
};
use tower::ServiceExt;

const LIMITS: HttpLimits = HttpLimits {
    request_timeout: Duration::from_millis(200),
    body_limit_bytes: 1024,
};

fn dev_profile() -> ProvisionUser {
    ProvisionUser {
        tenant_slug: TenantSlug::parse("default").unwrap(),
        tenant_name: TenantName::parse("Default").unwrap(),
        email: Email::parse("dev@stonefly.local").unwrap(),
        display_name: DisplayName::parse("Developer").unwrap(),
        role: Role::Admin,
    }
}

fn identity(store: &Arc<InMemoryIdentityStore>) -> Arc<IdentityService> {
    Arc::new(IdentityService::new(
        store.clone(),
        store.clone(),
        Arc::new(FixedClock::default_start()),
        Arc::new(SequentialIds::default()),
    ))
}

fn api() -> (Router, Arc<InMemoryIdentityStore>) {
    let store = Arc::new(InMemoryIdentityStore::default());
    let identity = identity(&store);
    let auth = DevAuthenticator::new(Environment::Local, identity.clone(), dev_profile()).unwrap();
    let monitoring = Arc::new(InMemoryMonitoringStore::default());
    let clock = Arc::new(FixedClock::default_start());
    let ids = Arc::new(SequentialIds::default());
    let agents = Arc::new(InMemoryAgentStore::default());
    let scrubber = Arc::new(RecordScrubber::new(
        monitoring.clone(),
        Arc::new(FakeCipher::default()),
    ));
    let state = AppState {
        identity,
        auth: Arc::new(auth),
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
        events: EventHub::new(
            Arc::new(StatusEvents::new(
                Arc::new(FakeStatusFeed::default()),
                clock.clone(),
                EventSettings::default(),
            )),
            EventStreamSettings::default(),
        ),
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
    (router(state, &LIMITS), store)
}

async fn send(app: Router, request: Request<Body>) -> (Response, Value) {
    let response = app.oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (Response::from_parts(parts, Body::empty()), json)
}

fn get_request(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).unwrap()
}

fn content_type(response: &Response) -> &str {
    response.headers()[header::CONTENT_TYPE].to_str().unwrap()
}

#[tokio::test]
async fn me_returns_the_dev_user_with_role_and_permissions() {
    let (app, _) = api();

    let (response, body) = send(app, get_request("/api/v1/me")).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body["email"], "dev@stonefly.local");
    assert_eq!(body["display_name"], "Developer");
    assert_eq!(body["role"], "admin");
    assert_eq!(
        body["permissions"],
        serde_json::json!([
            "view_monitoring",
            "manage_monitoring",
            "manage_alerting",
            "administer",
            "channels:read",
            "channels:write",
            "auth_profiles:read",
            "auth_profiles:write",
            "probe_tests:run",
            "agents:read",
            "alerting:read",
            "alerting:write",
            "schedules:read",
            "schedules:write"
        ])
    );
    assert!(response.headers().contains_key("x-request-id"));
}

#[tokio::test]
async fn me_reports_a_store_outage_as_503_problem() {
    let (app, store) = api();
    store.set_available(false);

    let (response, body) = send(app, get_request("/api/v1/me")).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(content_type(&response), "application/problem+json");
    assert_eq!(body["code"], "unavailable");
    assert_eq!(body["status"], 503);
}

#[tokio::test]
async fn an_unsupported_method_is_a_405_problem_with_an_allow_header() {
    for (method, path) in [
        ("POST", "/api/v1/me"),
        ("DELETE", "/api/v1/me"),
        ("PUT", "/api/openapi.json"),
    ] {
        let (app, _) = api();
        let request = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();

        let (response, body) = send(app, request).await;

        assert_eq!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "{method} {path}"
        );
        assert_eq!(content_type(&response), "application/problem+json");
        assert_eq!(body["code"], "method_not_allowed");
        assert_eq!(
            body["detail"],
            format!("method {method} is not allowed on {path}")
        );
        let allow = response.headers()[header::ALLOW].to_str().unwrap();
        assert!(allow.contains("GET"), "{method} {path}: Allow: {allow}");
    }
}

#[tokio::test]
async fn an_invented_method_is_a_405_problem_and_its_echo_is_capped() {
    let (app, _) = api();
    let long_method = "X".repeat(200);
    let request = Request::builder()
        .method(long_method.as_str())
        .uri("/api/v1/me")
        .body(Body::empty())
        .unwrap();

    let (response, body) = send(app, request).await;

    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body["code"], "method_not_allowed");
    assert_eq!(
        body["detail"],
        format!("method {} is not allowed on /api/v1/me", "X".repeat(32))
    );
}

#[tokio::test]
async fn unknown_route_is_a_404_problem() {
    let (app, _) = api();

    let (response, body) = send(app, get_request("/api/v1/nothing-here")).await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(content_type(&response), "application/problem+json");
    assert_eq!(body["type"], "about:blank");
    assert_eq!(body["code"], "not_found");
    assert_eq!(body["detail"], "no resource at /api/v1/nothing-here");
}

#[tokio::test]
async fn caller_request_id_is_echoed_back() {
    let (app, _) = api();
    let request = Request::get("/api/v1/me")
        .header("x-request-id", "trace-me-123")
        .body(Body::empty())
        .unwrap();

    let (response, _) = send(app, request).await;

    assert_eq!(response.headers()["x-request-id"], "trace-me-123");
}

#[tokio::test]
async fn openapi_document_lists_the_routes() {
    let (app, _) = api();

    let (response, body) = send(app, get_request("/api/openapi.json")).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(body["paths"]["/api/v1/me"]["get"].is_object(), "{body}");
}

#[tokio::test]
async fn declared_body_over_the_limit_is_rejected_before_it_is_read() {
    let (app, _) = api();
    let request = Request::post("/api/v1/me")
        .header(header::CONTENT_LENGTH, "4096")
        .body(Body::from(vec![b'x'; 4096]))
        .unwrap();

    let (response, body) = send(app, request).await;

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["code"], "payload_too_large");
}

#[tokio::test]
async fn a_panicking_handler_becomes_a_500_problem() {
    let app = apply_layers(
        Router::new().route(
            "/boom",
            get(|| async {
                #[allow(clippy::panic, reason = "the point of the test")]
                {
                    panic!("kaboom")
                }
                #[allow(unreachable_code, reason = "keeps the handler's return type")]
                ""
            }),
        ),
        &LIMITS,
    );

    let (response, body) = send(app, get_request("/boom")).await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["code"], "internal");
}

#[tokio::test(start_paused = true)]
async fn a_slow_handler_times_out_with_a_503_problem() {
    let app = apply_layers(
        Router::new().route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                "late"
            }),
        ),
        &LIMITS,
    );

    let (response, body) = send(app, get_request("/slow")).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["code"], "request_timeout");
}

#[test]
fn dev_authentication_is_refused_in_production() {
    let store = Arc::new(InMemoryIdentityStore::default());
    let refused = DevAuthenticator::new(Environment::Production, identity(&store), dev_profile());
    assert!(refused.is_err());
}

fn ops() -> (Router, OpsState, Arc<SwitchableCheck>) {
    let check = Arc::new(SwitchableCheck::healthy("postgres"));
    let state = OpsState::new(
        vec![check.clone()],
        PrometheusBuilder::new().build_recorder().handle(),
        Duration::from_millis(100),
    );
    (ops_router(state.clone()), state, check)
}

#[tokio::test]
async fn livez_is_ok_even_when_a_dependency_is_down() {
    let (app, _, check) = ops();
    check.set_healthy(false);

    let (response, body) = send(app, get_request("/livez")).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body["status"], "ok");
}

#[tokio::test]
async fn readyz_reports_each_dependency() {
    let (app, _, check) = ops();

    let (response, body) = send(app.clone(), get_request("/readyz")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body["checks"]["postgres"], "ok");

    check.set_healthy(false);
    let (response, body) = send(app, get_request("/readyz")).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["detail"], "postgres: unavailable");
}

#[tokio::test]
async fn readyz_fails_once_shutdown_begins() {
    let (app, state, _) = ops();
    state.begin_shutdown();

    let (response, body) = send(app, get_request("/readyz")).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["detail"], "shutting down");
}

#[tokio::test]
async fn metrics_are_served_as_prometheus_text() {
    let (app, _, _) = ops();

    let (response, _) = send(app, get_request("/metrics")).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(content_type(&response).starts_with("text/plain"));
}
