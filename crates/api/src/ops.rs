use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use metrics_exporter_prometheus::PrometheusHandle;
use serde::Serialize;
use stonefly_application::ports::DependencyCheck;

use crate::error::{ApiError, Problem, error_chain, problem_response};

/// State for the internal operations listener.
#[derive(Clone)]
pub struct OpsState {
    checks: Arc<[Arc<dyn DependencyCheck>]>,
    accepting: Arc<AtomicBool>,
    metrics: PrometheusHandle,
    check_timeout: Duration,
}

impl std::fmt::Debug for OpsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpsState")
            .field(
                "checks",
                &self.checks.iter().map(|c| c.name()).collect::<Vec<_>>(),
            )
            .field("accepting", &self.accepting.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl OpsState {
    pub fn new(
        checks: Vec<Arc<dyn DependencyCheck>>,
        metrics: PrometheusHandle,
        check_timeout: Duration,
    ) -> Self {
        Self {
            checks: checks.into(),
            accepting: Arc::new(AtomicBool::new(true)),
            metrics,
            check_timeout,
        }
    }

    /// From now on readiness fails, so the load balancer stops sending new requests while
    /// in-flight ones finish.
    pub fn begin_shutdown(&self) {
        self.accepting.store(false, Ordering::SeqCst);
    }
}

/// `/livez`, `/readyz` and `/metrics`. Served on a separate port that the gateway never routes.
pub fn ops_router(state: OpsState) -> Router {
    Router::new()
        .route("/livez", get(livez))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .fallback(crate::error::not_found)
        .with_state(state)
}

#[derive(Debug, Serialize)]
struct Status {
    status: &'static str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    checks: BTreeMap<&'static str, String>,
}

/// The process is up. Deliberately checks nothing else: a database outage must not make
/// Kubernetes restart healthy pods.
async fn livez() -> impl IntoResponse {
    axum::Json(Status {
        status: "ok",
        checks: BTreeMap::new(),
    })
}

/// The process can serve traffic: not shutting down, and every dependency answers in time.
async fn readyz(State(state): State<OpsState>) -> Response {
    if !state.accepting.load(Ordering::SeqCst) {
        return not_ready("shutting down".to_owned());
    }
    let mut results = BTreeMap::new();
    let mut failed = Vec::new();
    for check in state.checks.iter() {
        let outcome = match tokio::time::timeout(state.check_timeout, check.check()).await {
            Ok(Ok(())) => "ok".to_owned(),
            Ok(Err(err)) => {
                tracing::warn!(dependency = check.name(), error = %error_chain(&err), "readiness check failed");
                "unavailable".to_owned()
            }
            Err(_) => {
                tracing::warn!(dependency = check.name(), "readiness check timed out");
                "timed out".to_owned()
            }
        };
        if outcome != "ok" {
            failed.push(format!("{}: {outcome}", check.name()));
        }
        results.insert(check.name(), outcome);
    }
    if failed.is_empty() {
        axum::Json(Status {
            status: "ready",
            checks: results,
        })
        .into_response()
    } else {
        not_ready(failed.join(", "))
    }
}

fn not_ready(detail: String) -> Response {
    let mut problem: Problem = ApiError::Unavailable.problem();
    problem.detail = Some(detail);
    problem_response(&problem)
}

async fn metrics(State(state): State<OpsState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        state.metrics.render(),
    )
}
