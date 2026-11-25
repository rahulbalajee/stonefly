//! Assignments: which endpoints an agent probes, with everything it needs to probe them.

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use stonefly_domain::probe;
use uuid::Uuid;

use crate::probe_tests::ProbeTestJob;
use crate::secret::SecretValue;

/// The answer to the long poll `GET /agent/v1/assignments?agent_id=..&version=..`.
///
/// The server answers as soon as the agent's set of assignments differs from `version` (or a
/// probe test waits for it), and otherwise after the long-poll timeout with the set unchanged.
/// Every poll is also the agent's heartbeat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssignmentsResponse {
    /// Opaque. Send it back on the next poll; it changes whenever any assignment, generation or
    /// endpoint configuration in the set changes.
    pub version: String,
    /// The server's clock when it answered. The agent's clock offset is its own clock at the
    /// midpoint of the request minus this.
    pub server_time: Timestamp,
    /// The whole set, when it differs from the version the agent sent; `None` when unchanged.
    /// An endpoint missing from a new set is no longer the agent's: stop its session.
    #[serde(default)]
    pub assignments: Option<Vec<Assignment>>,
    /// Probe tests this agent has claimed and must run now.
    #[serde(default)]
    pub probe_tests: Vec<ProbeTestJob>,
}

/// One endpoint to probe.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Assignment {
    pub endpoint_id: Uuid,
    pub channel_id: Uuid,
    /// The fencing token. Every observation of this session carries it; once the endpoint has
    /// moved to another agent (a higher generation), the server refuses this one's reports
    /// with 409 and the agent must stop the session.
    pub generation: i64,
    /// Changes whenever anything that shapes the session changes (the URL, the credential, the
    /// probe settings). The agent restarts the session when it does.
    pub config_version: String,
    /// The manifest format, by its stable name (`hls`).
    pub format: String,
    pub source: Source,
    /// The opened credential of the endpoint's auth profile, if it has one.
    #[serde(default)]
    pub credential: Option<Credential>,
    /// The hosts the credential may be sent to. The agent checks every request's host,
    /// redirects included, against them before adding the credential.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    pub probe: ProbeSettings,
}

/// Where the playback URL comes from. Each kind carries its own configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    /// Probe this URL as it is.
    Static { url: String },
}

/// What the agent adds to every request on the endpoint's allowed hosts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Credential {
    /// Fixed headers, query parameters and cookies, as `[name, value]` pairs, and an
    /// `Authorization: Bearer` token.
    Static {
        #[serde(default)]
        headers: Vec<(String, SecretValue)>,
        #[serde(default)]
        query_parameters: Vec<(String, SecretValue)>,
        #[serde(default)]
        cookies: Vec<(String, SecretValue)>,
        #[serde(default)]
        bearer_token: Option<SecretValue>,
    },
}

/// How much of the stream to fetch. Spelled out rather than named, so a profile with its own
/// settings needs no agent release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeSettings {
    /// The profile's name, for logs and the console (`standard`).
    pub profile: String,
    pub renditions: RenditionSelection,
    pub sampling: Sampling,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenditionSelection {
    /// The highest and the lowest bandwidth.
    TopAndBottom,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Sampling {
    /// The newest segment of the lowest rendition, this often.
    LowestEvery { every: SignedDuration },
    /// The newest segment of each rendition this often, staggered across renditions.
    EachRenditionEvery { every: SignedDuration },
    /// Every new segment of every rendition.
    EveryNewSegment {},
}

impl From<&probe::ProbeProfile> for ProbeSettings {
    fn from(profile: &probe::ProbeProfile) -> Self {
        Self {
            profile: profile.kind.as_str().to_owned(),
            renditions: match profile.renditions {
                probe::RenditionSelection::TopAndBottom => RenditionSelection::TopAndBottom,
                probe::RenditionSelection::All => RenditionSelection::All,
            },
            sampling: match profile.sampling {
                probe::SegmentSampling::LowestEvery(every) => Sampling::LowestEvery { every },
                probe::SegmentSampling::EachRenditionEvery(every) => {
                    Sampling::EachRenditionEvery { every }
                }
                probe::SegmentSampling::EveryNewSegment => Sampling::EveryNewSegment {},
            },
        }
    }
}
