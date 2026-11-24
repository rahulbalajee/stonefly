//! Probe agents: who they are, what they can probe, and which of them owns an endpoint.
//!
//! Agents are stateless workers that hold one long-lived probe session per assigned endpoint
//! (ADR 0004). They authenticate with an agent token, advertise the kinds they support, and
//! the engine gives each endpoint to one live agent by rendezvous hashing (ADR 0013).

use std::collections::BTreeSet;
use std::fmt;

use uuid::Uuid;

use crate::ValidationError;
use crate::monitoring::{CredentialKind, EndpointId, SourceKind, StreamFormat};

/// Identifies one agent process. The server mints it at registration (an agent never picks
/// it, or it could grind one that wins chosen endpoints), so a restarted process is a new
/// agent: its old sessions are gone, and its endpoints move with a new generation instead of
/// being taken for still running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AgentId(Uuid);

impl AgentId {
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    pub const fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// How an agent token is written: this prefix and [`AGENT_TOKEN_HEX_DIGITS`] lowercase
/// hexadecimal characters, 256 random bits (ADR 0013). The prefix is there for secret
/// scanners: a leaked token matches `sfa_[0-9a-f]{64}`, a pattern specific enough for GitHub's
/// custom secret scanning patterns and the like to flag it without false alarms.
pub const AGENT_TOKEN_PREFIX: &str = "sfa_";

/// Hexadecimal characters after [`AGENT_TOKEN_PREFIX`]: 32 bytes.
pub const AGENT_TOKEN_HEX_DIGITS: usize = 64;

/// Whether `candidate` is written as an agent token: [`AGENT_TOKEN_PREFIX`] and exactly
/// [`AGENT_TOKEN_HEX_DIGITS`] lowercase hexadecimal characters, nothing around them. The form
/// says nothing of whether the token exists; the agent listener checks it before looking a
/// token up, so anything else is refused like an unknown token without a lookup.
pub fn has_agent_token_form(candidate: &str) -> bool {
    candidate
        .strip_prefix(AGENT_TOKEN_PREFIX)
        .is_some_and(|hex| {
            hex.len() == AGENT_TOKEN_HEX_DIGITS
                && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// Identifies an agent token: the credential a pool of agent processes shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AgentTokenId(Uuid);

impl AgentTokenId {
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    pub const fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl fmt::Display for AgentTokenId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Where agents probe from (`home`, `us-east-1`). Lowercase letters, digits and hyphens, 1 to
/// 63 characters, starting with a letter or digit, so it is safe in a label, a metric and a
/// Kubernetes name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Region(String);

impl Region {
    pub const MAX_LEN: usize = 63;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let region = raw.trim();
        let valid = !region.is_empty()
            && region.len() <= Self::MAX_LEN
            && region
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !region.starts_with('-');
        if valid {
            Ok(Self(region.to_owned()))
        } else {
            Err(ValidationError::new(
                "region",
                "must be 1 to 63 lowercase letters, digits and hyphens, not starting with a hyphen",
            ))
        }
    }

    /// Trusts a stored value.
    pub fn restore(raw: String) -> Self {
        Self(raw)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A name for people: an agent token's name (`home-pool`), or the name an agent process gives
/// itself (its pod name). 1 to 100 characters, no control characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AgentName(String);

impl AgentName {
    pub const MAX_LEN: usize = 100;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let name = raw.trim();
        if name.is_empty() || name.chars().count() > Self::MAX_LEN {
            return Err(ValidationError::new(
                "name",
                format!("must be 1 to {} characters long", Self::MAX_LEN),
            ));
        }
        if name.chars().any(char::is_control) {
            return Err(ValidationError::new(
                "name",
                "must not contain control characters",
            ));
        }
        Ok(Self(name.to_owned()))
    }

    /// Trusts a stored value.
    pub fn restore(raw: String) -> Self {
        Self(raw)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AgentName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The kinds an agent can probe with: how it gets a stream's URL, what credentials it can add
/// to a request, and which manifest formats it reads. An agent advertises them on every
/// registration, so an older agent is never given a stream it cannot probe, and a new kind
/// rolls out by upgrading agents first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub source_kinds: BTreeSet<SourceKind>,
    pub credential_kinds: BTreeSet<CredentialKind>,
    pub formats: BTreeSet<StreamFormat>,
}

impl Capabilities {
    /// Every kind this build of Stonefly knows.
    pub fn all() -> Self {
        Self {
            source_kinds: SourceKind::ALL.into_iter().collect(),
            credential_kinds: CredentialKind::ALL.into_iter().collect(),
            formats: StreamFormat::ALL.into_iter().collect(),
        }
    }

    /// Whether these capabilities cover everything `needs` lists; the first kind missing when
    /// they do not, in the order source, format, credential.
    pub fn supports(&self, needs: &Requirements) -> Result<(), Unsupported> {
        if !self.source_kinds.contains(&needs.source) {
            return Err(Unsupported::Source(needs.source));
        }
        if !self.formats.contains(&needs.format) {
            return Err(Unsupported::Format(needs.format));
        }
        match needs.credential {
            Some(kind) if !self.credential_kinds.contains(&kind) => {
                Err(Unsupported::Credential(kind))
            }
            Some(_) | None => Ok(()),
        }
    }
}

/// What probing one endpoint needs from an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Requirements {
    pub source: SourceKind,
    pub format: StreamFormat,
    /// `None` when the endpoint has no auth profile.
    pub credential: Option<CredentialKind>,
}

/// A kind no candidate agent supports. Its message is what the console shows for an endpoint
/// no agent can serve, instead of a silent "unknown".
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unsupported {
    #[error("no agent supports source kind {0}")]
    Source(SourceKind),
    #[error("no agent supports format {0}")]
    Format(StreamFormat),
    #[error("no agent supports credential kind {0}")]
    Credential(CredentialKind),
}

/// The rendezvous weight of an agent for an endpoint. The live agent with the highest weight
/// owns the endpoint (highest random weight hashing), so when an agent goes, only its own
/// endpoints move, and when one comes, it takes only endpoints for which it now weighs most.
///
/// The function is ours and fixed, not a library hasher: every replica and every release must
/// compute the same owner, or the engines of two versions would move endpoints back and forth
/// during a rollout. It mixes the 128-bit ids with the 64-bit finaliser of MurmurHash3
/// (`fmix64`), which spreads every input bit over the whole output; the endpoint's bits enter
/// before the agent's, so the agents' order for each endpoint is an independent shuffle.
pub fn rendezvous_weight(agent: AgentId, endpoint: EndpointId) -> u64 {
    let (endpoint_high, endpoint_low) = halves(endpoint.as_uuid());
    let (agent_high, agent_low) = halves(agent.as_uuid());
    let mut h = fmix64(endpoint_high ^ 0x9e37_79b9_7f4a_7c15);
    h = fmix64(h ^ endpoint_low);
    h = fmix64(h ^ agent_high);
    fmix64(h ^ agent_low)
}

/// The owner of `endpoint` among `agents`: the highest weight, ties (which need a 64-bit
/// collision) broken by the larger agent id so the choice never depends on the order given.
pub fn rendezvous_owner(
    endpoint: EndpointId,
    agents: impl IntoIterator<Item = AgentId>,
) -> Option<AgentId> {
    agents
        .into_iter()
        .max_by_key(|agent| (rendezvous_weight(*agent, endpoint), *agent))
}

fn halves(id: Uuid) -> (u64, u64) {
    let (high, low) = id.as_u64_pair();
    (high, low)
}

/// MurmurHash3's 64-bit finaliser.
fn fmix64(mut k: u64) -> u64 {
    k ^= k >> 33;
    k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
    k ^= k >> 33;
    k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    k ^= k >> 33;
    k
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regions_are_dns_labels() {
        assert_eq!(Region::parse(" home ").unwrap().as_str(), "home");
        assert_eq!(Region::parse("us-east-1").unwrap().to_string(), "us-east-1");
        for bad in ["", "Home", "-home", "us_east", "a b", &"r".repeat(64)] {
            assert!(Region::parse(bad).is_err(), "accepted {bad:?}");
        }
        assert_eq!(Region::restore("x".to_owned()).as_str(), "x");
    }

    #[test]
    fn names_are_bounded_and_printable() {
        assert_eq!(
            AgentName::parse(" stonefly-agent-7d9f ").unwrap().as_str(),
            "stonefly-agent-7d9f"
        );
        for bad in ["", "  ", "a\nb", &"n".repeat(101)] {
            assert!(AgentName::parse(bad).is_err(), "accepted {bad:?}");
        }
        assert_eq!(AgentName::restore("p".to_owned()).to_string(), "p");
    }

    #[test]
    fn capabilities_name_the_first_kind_missing() {
        let needs = Requirements {
            source: SourceKind::Static,
            format: StreamFormat::Hls,
            credential: Some(CredentialKind::Static),
        };
        assert_eq!(Capabilities::all().supports(&needs), Ok(()));
        assert_eq!(
            Capabilities::default().supports(&needs),
            Err(Unsupported::Source(SourceKind::Static))
        );
        let no_formats = Capabilities {
            formats: BTreeSet::new(),
            ..Capabilities::all()
        };
        assert_eq!(
            no_formats.supports(&needs).unwrap_err().to_string(),
            "no agent supports format hls"
        );
        let no_credentials = Capabilities {
            credential_kinds: BTreeSet::new(),
            ..Capabilities::all()
        };
        assert_eq!(
            no_credentials.supports(&needs).unwrap_err().to_string(),
            "no agent supports credential kind static"
        );
        let public = Requirements {
            credential: None,
            ..needs
        };
        assert_eq!(no_credentials.supports(&public), Ok(()));
    }

    #[test]
    fn ids_show_their_uuid() {
        let id = Uuid::from_u128(7);
        assert_eq!(AgentId::from_uuid(id).to_string(), id.to_string());
        assert_eq!(AgentTokenId::from_uuid(id).as_uuid(), id);
        assert_eq!(AgentTokenId::from_uuid(id).to_string(), id.to_string());
    }
}
