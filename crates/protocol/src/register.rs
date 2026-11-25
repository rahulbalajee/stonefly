//! Registration: an agent process says who it is and what it can probe, and that it stops.

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use stonefly_domain::agents;
use stonefly_domain::monitoring::{CredentialKind, SourceKind, StreamFormat};
use uuid::Uuid;

/// `POST /agent/v1/register`, sent at start and again whenever the server answers
/// `unknown_agent`. Each registration is a new agent: the server mints its id, so an agent
/// cannot choose an id to win the endpoints it wants (rendezvous weights are public), and a
/// token's live agents are capped (429 `too_many_agents` beyond the cap).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterRequest {
    /// For people: the pod or host name.
    pub name: String,
    /// The agent's build version.
    pub agent_version: String,
    pub protocol_version: u32,
    pub capabilities: Capabilities,
}

/// The answer to a registration. The region is the agent token's: an agent cannot choose it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterResponse {
    /// Minted by the server for this registration. The agent sends it with every request for
    /// the rest of its process, and registers again (getting a new one) when the server
    /// answers `unknown_agent`.
    pub agent_id: Uuid,
    pub region: String,
    pub protocol_version: u32,
    /// The server's clock when it answered, from which the agent starts measuring its offset.
    pub server_time: Timestamp,
    /// An agent whose last poll is older than this is dead and its endpoints move.
    pub liveness_timeout: SignedDuration,
}

/// `POST /agent/v1/deregister`, answered 204: the agent stops and hands its endpoints over
/// now rather than one liveness timeout after its last request. Sent once, on a graceful
/// shutdown, after the agent's last batch was delivered: from the answer on the server treats
/// the agent as gone (its requests are answered `unknown_agent`) and moves its endpoints at
/// the engine's next pass, each with a new generation. Sending it again changes nothing and
/// is answered 204 again, so a lost answer may be retried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeregisterRequest {
    /// The id the agent registered with.
    pub agent_id: Uuid,
}

/// The kinds an agent supports, by their stable names. Names, not enums, so an agent that
/// knows a kind this server does not (a newer agent) still registers: the server keeps the
/// kinds it knows and logs the rest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    #[serde(default)]
    pub source_kinds: Vec<String>,
    #[serde(default)]
    pub credential_kinds: Vec<String>,
    #[serde(default)]
    pub formats: Vec<String>,
}

impl Capabilities {
    /// The kinds this build knows, and a description of each one it does not.
    pub fn to_domain(&self) -> (agents::Capabilities, Vec<String>) {
        let mut known = agents::Capabilities::default();
        let mut unknown = Vec::new();
        for name in &self.source_kinds {
            match SourceKind::parse(name) {
                Ok(kind) => {
                    known.source_kinds.insert(kind);
                }
                Err(_) => unknown.push(format!("source kind {}", printable(name))),
            }
        }
        for name in &self.credential_kinds {
            match CredentialKind::parse(name) {
                Ok(kind) => {
                    known.credential_kinds.insert(kind);
                }
                Err(_) => unknown.push(format!("credential kind {}", printable(name))),
            }
        }
        for name in &self.formats {
            match StreamFormat::parse(name) {
                Ok(format) => {
                    known.formats.insert(format);
                }
                Err(_) => unknown.push(format!("format {}", printable(name))),
            }
        }
        (known, unknown)
    }
}

impl From<&agents::Capabilities> for Capabilities {
    fn from(capabilities: &agents::Capabilities) -> Self {
        Self {
            source_kinds: capabilities
                .source_kinds
                .iter()
                .map(|kind| kind.as_str().to_owned())
                .collect(),
            credential_kinds: capabilities
                .credential_kinds
                .iter()
                .map(|kind| kind.as_str().to_owned())
                .collect(),
            formats: capabilities
                .formats
                .iter()
                .map(|format| format.as_str().to_owned())
                .collect(),
        }
    }
}

/// A name an agent sent, cut and stripped of control characters before it reaches a log.
fn printable(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(64).collect()
}
