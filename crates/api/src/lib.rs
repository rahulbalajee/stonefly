//! HTTP transport for the control plane.
//!
//! Handlers translate HTTP into calls on the application services and translate the results
//! back. They hold no business rules. Two routers are exposed:
//!
//! * [`router`]: the public API under `/api`, plus its OpenAPI document and reference page.
//! * [`ops_router`]: liveness, readiness and metrics on a separate internal port that is never
//!   routed through the gateway.
//! * [`agent_router`]: the agent protocol (`/agent/v1`) on a port of its own, for probe agents
//!   only and never routed through the gateway either.

mod agent;
mod agents;
mod alert_rules;
mod auth;
mod auth_profiles;
mod channels;
mod endpoints;
mod error;
mod events;
mod extract;
mod fields;
mod me;
mod middleware;
mod mutes;
mod notification_channels;
mod notification_routes;
mod openapi;
mod ops;
mod probe_profiles;
mod probe_tests;
mod problems;
mod records;
mod schedules;
mod state;
mod status;

use axum::Router;
use axum::routing::get;
use utoipa_scalar::{Scalar, Servable};

pub use agent::{AgentError, AgentState, LongPoll, agent_router, record_memory_reset};
pub use auth::{
    AuthError, Authenticated, Authenticator, DevAuthRefused, DevAuthenticator, Environment,
};
pub use error::{ApiError, FieldError, Problem};
pub use events::{EventHub, EventStreamSettings};
pub use middleware::{HttpLimits, apply_layers};
pub use openapi::openapi;
pub use ops::{OpsState, ops_router};
pub use state::AppState;

/// The public API router with every layer applied.
pub fn router(state: AppState, limits: &HttpLimits) -> Router {
    let (api, spec) = openapi::api_router();
    let spec_json = std::sync::Arc::new(spec.clone());
    let docs = Router::new()
        .route(
            "/api/openapi.json",
            get(move || {
                let spec = spec_json.clone();
                async move { axum::Json(spec.as_ref().clone()) }
            }),
        )
        .merge(Scalar::with_url("/api/docs", spec));
    // The method fallback applies to the routes that exist when it is set, so it comes last.
    let app = api
        .merge(docs)
        .fallback(error::not_found)
        .method_not_allowed_fallback(error::method_not_allowed)
        .with_state(state);
    apply_layers(app, limits)
}
