//! The operations port: `/livez`, `/readyz` and `/metrics`, as the server serves them (same
//! paths, same bodies, a problem document when not ready), on an address no public network
//! reaches.

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use metrics_exporter_prometheus::PrometheusHandle;
use serde::Serialize;
use stonefly_agent_core::health::{Health, Liveness, Readiness};
use stonefly_protocol::Problem;

#[derive(Clone)]
pub(crate) struct OpsState {
    pub(crate) health: Health,
    pub(crate) metrics: Option<PrometheusHandle>,
}

pub(crate) fn ops_router(state: OpsState) -> Router {
    Router::new()
        .route("/livez", get(livez))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .fallback(not_found)
        .with_state(state)
}

#[derive(Serialize)]
struct Status {
    status: &'static str,
}

/// The process is up and every part the agent cannot work without (the assignments poll, the
/// supervisor, the uploader) still runs: one that ended leaves an agent that looks healthy and
/// does nothing, so Kubernetes must restart it. A control-plane outage does not count: the
/// agent keeps probing through it, and a restart would not help.
async fn livez(State(state): State<OpsState>) -> Response {
    match state.health.liveness() {
        Liveness::Alive => axum::Json(Status { status: "ok" }).into_response(),
        Liveness::Broken(why) => problem(&Problem::new(503, "unavailable", &why)),
    }
}

/// Registered and polling in time, and not shutting down.
async fn readyz(State(state): State<OpsState>) -> Response {
    match state.health.readiness() {
        Readiness::Ready => axum::Json(Status { status: "ready" }).into_response(),
        Readiness::NotReady(reason) => problem(&Problem::new(503, "unavailable", &reason)),
    }
}

async fn metrics(State(state): State<OpsState>) -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        state
            .metrics
            .as_ref()
            .map(PrometheusHandle::render)
            .unwrap_or_default(),
    )
        .into_response()
}

async fn not_found() -> Response {
    problem(&Problem::new(404, "not_found", "no such route"))
}

fn problem(problem: &Problem) -> Response {
    let status = StatusCode::from_u16(problem.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    match serde_json::to_vec(problem) {
        Ok(body) => (
            status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            body,
        )
            .into_response(),
        Err(_) => status.into_response(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;

    async fn get(app: &Router, path: &str) -> (StatusCode, String, String) {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|value| value.to_str().unwrap().to_owned())
            .unwrap_or_default();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            content_type,
            String::from_utf8(body.to_vec()).unwrap(),
        )
    }

    #[tokio::test]
    async fn the_ops_routes_answer_as_the_servers_do() {
        let health = Health::default();
        let app = ops_router(OpsState {
            health: health.clone(),
            metrics: None,
        });
        assert_eq!(get(&app, "/livez").await.2, r#"{"status":"ok"}"#);

        let (status, content_type, body) = get(&app, "/readyz").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(content_type, "application/problem+json");
        assert!(body.contains("not registered"), "{body}");

        health.registered(std::time::Duration::from_secs(15));
        health.polled();
        assert_eq!(get(&app, "/readyz").await.2, r#"{"status":"ready"}"#);
        health.stopping();
        assert!(get(&app, "/readyz").await.2.contains("shutting down"));

        let (status, content_type, _) = get(&app, "/metrics").await;
        assert_eq!(status, StatusCode::OK);
        assert!(content_type.starts_with("text/plain"));
        assert_eq!(get(&app, "/nope").await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn livez_fails_once_a_part_the_agent_needs_has_ended() {
        let health = Health::default();
        let app = ops_router(OpsState {
            health: health.clone(),
            metrics: None,
        });
        assert_eq!(get(&app, "/livez").await.0, StatusCode::OK);
        health.broken("the supervisor ended: it panicked".to_owned());
        let (status, content_type, body) = get(&app, "/livez").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(content_type, "application/problem+json");
        assert!(body.contains("the supervisor ended"), "{body}");
    }
}
