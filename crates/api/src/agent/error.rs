//! The agent listener's errors: protocol problem documents with the codes agents act on.

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use stonefly_application::AppError;
use stonefly_protocol::{Problem, StaleGeneration};

use crate::error::ApiError;

/// Every failure of an agent request. Each maps to one status and one `code`.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    /// No token, a malformed one, or one that is unknown or revoked.
    #[error("a valid agent token is required")]
    Unauthenticated,
    /// The agent id is not registered under this token: register (again).
    #[error("this agent is not registered; register again")]
    UnknownAgent,
    /// The token already has as many live agents as allowed.
    #[error("{0}")]
    TooManyAgents(String),
    #[error("protocol version {0} is not served here; this server speaks version 1")]
    UnsupportedProtocol(u32),
    #[error("{0}")]
    PayloadTooLarge(String),
    /// A report value breaks a domain rule; nothing of the batch was stored.
    #[error("{0}")]
    InvalidReport(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    /// Some reports came from sessions that lost their assignment; the rest were stored.
    #[error("stale generation")]
    StaleGeneration(Box<StaleGeneration>),
    /// What the public API's shared layers and extractors answer (malformed JSON, timeouts,
    /// body limits), passed through with their own codes.
    #[error(transparent)]
    Api(#[from] ApiError),
}

impl AgentError {
    fn problem(&self) -> Problem {
        let (status, code) = match self {
            Self::Unauthenticated => (401, "unauthenticated"),
            Self::UnknownAgent => (404, "unknown_agent"),
            Self::TooManyAgents(_) => (429, "too_many_agents"),
            Self::UnsupportedProtocol(_) => (400, "unsupported_protocol"),
            Self::PayloadTooLarge(_) => (413, "payload_too_large"),
            Self::InvalidReport(_) => (422, "invalid_report"),
            Self::NotFound(_) => (404, "not_found"),
            Self::Conflict(_) => (409, "conflict"),
            Self::StaleGeneration(stale) => return stale.problem.clone(),
            Self::Api(err) => {
                let problem = err.problem();
                return Problem {
                    type_uri: problem.type_uri.to_owned(),
                    title: problem.title,
                    status: problem.status,
                    detail: problem.detail,
                    code: problem.code.to_owned(),
                };
            }
        };
        Problem::new(status, code, &self.to_string())
    }
}

impl IntoResponse for AgentError {
    fn into_response(self) -> Response {
        let problem = self.problem();
        let status =
            StatusCode::from_u16(problem.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = match &self {
            Self::StaleGeneration(stale) => serde_json::to_vec(stale.as_ref()),
            Self::Unauthenticated
            | Self::UnknownAgent
            | Self::TooManyAgents(_)
            | Self::UnsupportedProtocol(_)
            | Self::PayloadTooLarge(_)
            | Self::InvalidReport(_)
            | Self::NotFound(_)
            | Self::Conflict(_)
            | Self::Api(_) => serde_json::to_vec(&problem),
        };
        match body {
            Ok(body) => (
                status,
                [(header::CONTENT_TYPE, "application/problem+json")],
                body,
            )
                .into_response(),
            Err(_) => status.into_response(),
        }
    }
}

impl From<AppError> for AgentError {
    fn from(err: AppError) -> Self {
        match err {
            AppError::NotFound { entity: "agent" } => Self::UnknownAgent,
            AppError::NotFound { entity } => Self::NotFound(format!("{entity} not found")),
            AppError::Conflict(what) => Self::Conflict(what),
            AppError::Validation(_)
            | AppError::Forbidden(_)
            | AppError::VersionConflict { .. }
            | AppError::TooManyProbeTests { .. }
            | AppError::Secrets(_)
            | AppError::Unavailable(_)
            | AppError::Internal(_) => Self::Api(ApiError::from(err)),
        }
    }
}

pub(crate) async fn not_found(uri: axum::http::Uri) -> AgentError {
    AgentError::NotFound(format!("no agent route at {}", uri.path()))
}

pub(crate) async fn method_not_allowed(
    method: axum::http::Method,
    uri: axum::http::Uri,
) -> AgentError {
    AgentError::Api(crate::error::method_not_allowed(method, uri).await)
}
