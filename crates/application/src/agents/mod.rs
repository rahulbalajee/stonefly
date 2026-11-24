//! Probe agents: their tokens, their registration and heartbeats, what they are assigned, the
//! probe tests they run, and the console's view of them.
//!
//! Agents are not users. They authenticate with an agent token, which belongs to a tenant and
//! a region, and every use case here takes the [`AgentPrincipal`] the token resolves to
//! instead of an actor. That is also why these services may open secrets: they serve only the
//! agent listener, whose state the public API never holds (ADR 0013, ADR 0014).

mod directory;
mod probe_tests;
mod service;
mod tokens;

pub use directory::AgentDirectory;
pub use probe_tests::{NewProbeTest, ProbeTestService};
pub use service::{
    AgentAssignment, AgentService, AgentSettings, FailedProbeTest, PollView, ProbeTestJobView,
    RegisterAnswer, Registered, Registration,
};
pub use tokens::{AgentTokenService, CreatedToken};

use stonefly_domain::agents::{AgentTokenId, Region};
use stonefly_domain::identity::TenantId;

/// Who an agent request is from: the token it presented. Every agent using one token shares
/// its tenant and region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPrincipal {
    pub token_id: AgentTokenId,
    pub tenant: TenantId,
    pub region: Region,
}

/// A 64-bit FNV-1a digest in hex: a version stamp computed the same way by every replica and
/// every release, which a library hasher does not promise. Not for anything an adversary picks.
pub(crate) fn digest(parts: impl IntoIterator<Item = impl AsRef<[u8]>>) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.as_ref() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // A separator no part contains, so ("ab", "c") and ("a", "bc") differ.
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::digest;

    #[test]
    fn digests_are_stable_and_separate_their_parts() {
        assert_eq!(digest([""; 0]), "cbf29ce484222325");
        assert_eq!(digest(["a"]), digest(["a"]));
        assert_ne!(digest(["ab", "c"]), digest(["a", "bc"]));
        assert_eq!(digest(["a"]).len(), 16);
    }
}
