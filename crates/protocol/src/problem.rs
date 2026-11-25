//! The error document of every refused request.

use serde::{Deserialize, Serialize};

/// An RFC 9457 problem document, as the public API sends them, with `code` for machines.
///
/// Codes an agent acts on: `unauthenticated` (401: the token is wrong or revoked; stop and
/// alert), `unknown_agent` (404: register again), `too_many_agents` (429: the token already has
/// as many live agents as the server allows; retry the registration with backoff, as agents
/// that stopped age out after the liveness timeout), `unsupported_protocol` (400),
/// `payload_too_large` (413: split the batch), `stale_generation` (409, sent as a
/// [`StaleGeneration`](crate::StaleGeneration)), `unavailable` (503: retry with backoff).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    #[serde(rename = "type", default = "about_blank")]
    pub type_uri: String,
    #[serde(default)]
    pub title: String,
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub code: String,
}

fn about_blank() -> String {
    "about:blank".to_owned()
}

impl Problem {
    pub fn new(status: u16, code: &str, detail: &str) -> Self {
        Self {
            type_uri: about_blank(),
            title: title(status).to_owned(),
            status,
            detail: Some(detail.to_owned()),
            code: code.to_owned(),
        }
    }
}

/// The reason phrase of the statuses this protocol uses.
fn title(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Error",
    }
}
