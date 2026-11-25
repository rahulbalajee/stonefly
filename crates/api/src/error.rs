use std::error::Error as StdError;

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use stonefly_application::AppError;
use stonefly_application::ports::CipherError;
use stonefly_domain::ValidationErrors;
use stonefly_domain::identity::Permission;
use utoipa::ToSchema;

/// One rejected input of a `validation_failed` problem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct FieldError {
    /// The input, as a dotted path into the request (`name`, `source.url`,
    /// `credential.headers`). A path never contains a key the caller chose, such as a header
    /// name: it stops at the object that holds it.
    pub field: String,
    /// The rule it broke, in words an operator can act on. Never echoes a secret.
    pub reason: String,
}

/// An RFC 9457 problem document, the body of every error response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Problem {
    /// Always `about:blank`; `code` carries the machine-readable kind.
    #[serde(rename = "type")]
    pub type_uri: &'static str,
    /// Short summary of the status, the same for every occurrence.
    pub title: String,
    pub status: u16,
    /// What went wrong in this occurrence, safe to show to the caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Stable machine-readable error kind, for example `not_found`, `validation_failed` or
    /// `version_conflict`.
    pub code: &'static str,
    /// Every rejected input of a `validation_failed` problem, so a form can mark each field at
    /// once. Absent on other problems.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<FieldError>,
}

/// Every failure a handler can return. Each variant maps to exactly one status and code.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("authentication required")]
    Unauthenticated,
    #[error("missing permission {0}")]
    Forbidden(Permission),
    #[error("{0}")]
    NotFound(String),
    #[error("method {method} is not allowed on {path}")]
    MethodNotAllowed { method: String, path: String },
    /// The request cannot be read: malformed JSON, or a query string that does not parse.
    #[error("{0}")]
    BadRequest(String),
    #[error("the request body must be JSON, sent as application/json")]
    UnsupportedMediaType,
    #[error(transparent)]
    Validation(ValidationErrors),
    /// The caller saved over a version that is no longer current. Reload and retry.
    #[error(
        "the {entity} was changed since you read it (version {current} is current); reload it and try again"
    )]
    VersionConflict { entity: &'static str, current: i64 },
    #[error("{0}")]
    Conflict(String),
    #[error("request body larger than {limit} bytes")]
    PayloadTooLarge { limit: usize },
    /// A body without a declared length grew past the limit while it was read.
    #[error("request body larger than the server accepts")]
    BodyTooLarge,
    #[error("request took longer than the server allows")]
    Timeout,
    #[error("a dependency is unavailable")]
    Unavailable,
    /// The caller's user or tenant already has as many event streams open on this server as
    /// it may.
    #[error("this {per} already has {limit} event streams open on this server; close one first")]
    TooManyStreams { per: &'static str, limit: usize },
    /// The caller resumes event streams faster than the server allows.
    #[error("event streams are resumed faster than this server allows; try again in a few seconds")]
    TooManyResumes,
    /// The tenant already has as many probe tests waiting for or running on an agent as it
    /// may.
    #[error(
        "this tenant already has {limit} probe tests waiting or running; try again when one \
         finishes, within 30 seconds"
    )]
    TooManyProbeTests { limit: u32 },
    /// The server has no key to seal or open secrets with (a local server without a key file).
    #[error("secret encryption is not configured on this server")]
    SecretsUnavailable,
    #[error("internal error")]
    Internal,
}

impl ApiError {
    fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            Self::Unauthenticated => (StatusCode::UNAUTHORIZED, "unauthenticated"),
            Self::Forbidden(_) => (StatusCode::FORBIDDEN, "forbidden"),
            Self::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
            Self::MethodNotAllowed { .. } => (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed"),
            Self::BadRequest(_) => (StatusCode::BAD_REQUEST, "bad_request"),
            Self::UnsupportedMediaType => {
                (StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type")
            }
            Self::Validation(_) => (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"),
            Self::VersionConflict { .. } => (StatusCode::CONFLICT, "version_conflict"),
            Self::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
            Self::PayloadTooLarge { .. } | Self::BodyTooLarge => {
                (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
            }
            Self::Timeout => (StatusCode::SERVICE_UNAVAILABLE, "request_timeout"),
            Self::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
            Self::TooManyStreams { .. } => (StatusCode::TOO_MANY_REQUESTS, "too_many_streams"),
            Self::TooManyResumes => (StatusCode::TOO_MANY_REQUESTS, "too_many_resumes"),
            Self::TooManyProbeTests { .. } => {
                (StatusCode::TOO_MANY_REQUESTS, "too_many_probe_tests")
            }
            Self::SecretsUnavailable => (StatusCode::SERVICE_UNAVAILABLE, "secrets_unavailable"),
            Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        }
    }

    pub fn problem(&self) -> Problem {
        let (status, code) = self.status_and_code();
        Problem {
            type_uri: "about:blank",
            title: status.canonical_reason().unwrap_or("Error").to_owned(),
            status: status.as_u16(),
            detail: Some(self.to_string()),
            code,
            errors: match self {
                Self::Validation(errors) => errors
                    .as_slice()
                    .iter()
                    .map(|e| FieldError {
                        field: e.field.clone().into_owned(),
                        reason: e.reason.clone(),
                    })
                    .collect(),
                Self::Unauthenticated
                | Self::Forbidden(_)
                | Self::NotFound(_)
                | Self::MethodNotAllowed { .. }
                | Self::BadRequest(_)
                | Self::UnsupportedMediaType
                | Self::VersionConflict { .. }
                | Self::Conflict(_)
                | Self::PayloadTooLarge { .. }
                | Self::BodyTooLarge
                | Self::Timeout
                | Self::Unavailable
                | Self::TooManyStreams { .. }
                | Self::TooManyResumes
                | Self::TooManyProbeTests { .. }
                | Self::SecretsUnavailable
                | Self::Internal => Vec::new(),
            },
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        problem_response(&self.problem())
    }
}

pub(crate) fn problem_response(problem: &Problem) -> Response {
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

/// Renders an error and its causes on one line for the log.
pub(crate) fn error_chain(err: &dyn StdError) -> String {
    let mut chain = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        chain.push_str(": ");
        chain.push_str(&cause.to_string());
        source = cause.source();
    }
    chain
}

impl From<ValidationErrors> for ApiError {
    fn from(errors: ValidationErrors) -> Self {
        Self::Validation(errors)
    }
}

impl From<AppError> for ApiError {
    fn from(err: AppError) -> Self {
        match err {
            AppError::Validation(v) => Self::Validation(v),
            AppError::Forbidden(f) => Self::Forbidden(f.0),
            AppError::NotFound { entity } => Self::NotFound(format!("{entity} not found")),
            AppError::VersionConflict { entity, current } => {
                Self::VersionConflict { entity, current }
            }
            AppError::Conflict(what) => Self::Conflict(what),
            AppError::TooManyProbeTests { limit } => Self::TooManyProbeTests { limit },
            AppError::Secrets(CipherError::NotConfigured) => {
                tracing::warn!("a secret was needed but no secrets key is configured");
                Self::SecretsUnavailable
            }
            AppError::Secrets(CipherError::Unavailable(_)) => {
                tracing::warn!(error = %error_chain(&err), "key source unavailable");
                Self::Unavailable
            }
            AppError::Secrets(
                CipherError::UnknownKey(_)
                | CipherError::Open
                | CipherError::Malformed(_)
                | CipherError::Seal,
            ) => {
                tracing::error!(error = %error_chain(&err), "secret handling failed");
                Self::Internal
            }
            AppError::Unavailable(_) => {
                tracing::warn!(error = %error_chain(&err), "dependency unavailable");
                Self::Unavailable
            }
            AppError::Internal(_) => {
                tracing::error!(error = %error_chain(&err), "internal error");
                Self::Internal
            }
        }
    }
}

/// Fallback for every path no route matches.
pub(crate) async fn not_found(uri: axum::http::Uri) -> ApiError {
    ApiError::NotFound(format!("no resource at {}", uri.path()))
}

/// Fallback for a path that exists but not with this method. Axum keeps adding the `Allow`
/// header to the response, as RFC 9110 requires for a 405.
pub(crate) async fn method_not_allowed(
    method: axum::http::Method,
    uri: axum::http::Uri,
) -> ApiError {
    // The method can be any token a client invents; cap what is echoed back.
    let method: String = method.as_str().chars().take(32).collect();
    ApiError::MethodNotAllowed {
        method,
        path: uri.path().to_owned(),
    }
}
