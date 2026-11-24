//! The agent listener: `/agent/v1` on its own port (8081), for probe agents only (ADR 0003,
//! ADR 0013).
//!
//! Never routed by the public gateway, and the only place credentials leave the server: the
//! assignment payload carries each endpoint's opened credential. Handlers translate between
//! the protocol crate's messages and the application services; they hold no rules.
//!
//! Every request needs `Authorization: Bearer <agent token>`; every error is a problem
//! document whose `code` the agent acts on (see [`stonefly_protocol::Problem`]). A token not
//! of the agent token's form (`sfa_` and 64 lowercase hexadecimal characters) is refused before
//! any lookup.

mod auth;
mod convert;
mod error;
mod handlers;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::routing::{get, post};
use stonefly_application::agents::{AgentService, AgentTokenService};
use stonefly_application::ingest::IngestService;

use crate::middleware::{HttpLimits, apply_layers};

pub use error::AgentError;
pub use handlers::record_memory_reset;

/// What the agent listener's handlers call.
#[derive(Clone)]
pub struct AgentState {
    pub tokens: Arc<AgentTokenService>,
    pub agents: Arc<AgentService>,
    pub ingest: Arc<IngestService>,
    pub long_poll: LongPoll,
}

impl std::fmt::Debug for AgentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentState")
            .field("long_poll", &self.long_poll)
            .finish_non_exhaustive()
    }
}

/// How the assignments long poll waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LongPoll {
    /// The longest a poll is held when nothing changes (25 s by default): below the agent's
    /// own timeout and the listener's request timeout.
    pub hold: Duration,
    /// How often a held poll looks again. Each look is also a heartbeat, so it must be well
    /// under the liveness timeout.
    pub recheck: Duration,
}

impl Default for LongPoll {
    fn default() -> Self {
        Self {
            hold: Duration::from_secs(25),
            recheck: Duration::from_secs(1),
        }
    }
}

/// The agent listener's router with the standard layers. Its limits are its own: a long poll
/// outlives the public API's request timeout, and a batch of 500 observations with their
/// request records outgrows its body limit.
pub fn agent_router(state: AgentState, limits: &HttpLimits) -> Router {
    let routes = Router::new()
        .route("/agent/v1/register", post(handlers::register))
        .route("/agent/v1/assignments", get(handlers::assignments))
        .route("/agent/v1/observations", post(handlers::observations))
        .route(
            "/agent/v1/probe-tests/{id}/result",
            post(handlers::probe_test_result),
        )
        .fallback(error::not_found)
        .method_not_allowed_fallback(error::method_not_allowed)
        .with_state(state);
    apply_layers(routes, limits)
}
