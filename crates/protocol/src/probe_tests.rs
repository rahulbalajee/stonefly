//! Probe tests: the console's Test button, run by an agent so the API never fetches a URL.

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::assignments::{Credential, Source};
use crate::observations::{Failure, RequestRecord, SpecWarning};

/// A probe test an agent has claimed. It fetches the URL once, as a probe session's first
/// round would, and posts a [`ProbeTestResult`] before `deadline`; after it the test has
/// expired and the result is refused.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeTestJob {
    pub id: Uuid,
    pub format: String,
    pub source: Source,
    #[serde(default)]
    pub credential: Option<Credential>,
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    pub deadline: Timestamp,
}

/// `POST /agent/v1/probe-tests/{id}/result?agent_id=..`, from the agent that claimed the test.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeTestResult {
    pub started_at: Timestamp,
    /// Every request the test made, in order, redacted as observations are.
    #[serde(default)]
    pub requests: Vec<RequestRecord>,
    pub outcome: ProbeTestOutcome,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeTestOutcome {
    Ok(ProbeTestFindings),
    Failed(Failure),
}

/// What the URL turned out to be, for an operator deciding whether to save it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeTestFindings {
    /// `ladder` (a multivariant playlist) or `rendition` (a media playlist).
    pub manifest: String,
    #[serde(default)]
    pub renditions: Vec<RenditionSummary>,
    #[serde(default)]
    pub target_duration: Option<SignedDuration>,
    /// No end-of-stream marker: a live stream.
    #[serde(default)]
    pub live: Option<bool>,
    /// Whether segments carry wall-clock timestamps, which the live-edge check needs.
    #[serde(default)]
    pub program_date_time: Option<bool>,
    /// `none`, or the encryption method the playlist declares.
    #[serde(default)]
    pub encryption: Option<String>,
    /// Breaches of the specification that players tolerate, with their lines.
    #[serde(default)]
    pub diagnostics: Vec<SpecWarning>,
    /// Advice in words, such as a server-side ad insertion URL that would open an ad session
    /// on every reload.
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenditionSummary {
    pub key: String,
    #[serde(default)]
    pub bandwidth: Option<u64>,
    #[serde(default)]
    pub resolution: Option<String>,
    #[serde(default)]
    pub codecs: Option<String>,
}
