//! Opening sealed secrets for the agents that probe with them.

use std::sync::Arc;

use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{AuthProfileId, Credential};

use super::credential_codec;
use crate::AppError;
use crate::ports::{AuthProfileRepository, Cipher, SecretContext};

/// Opens auth profile credentials for the agent assignment path (PR 1.4), the one place a
/// secret leaves the server: an agent needs it to probe.
///
/// It takes no actor, because agents authenticate with agent tokens, not as users, and so it
/// checks no permission. That is why it is a service of its own: the public API's state
/// (`AppState`) never holds one where a handler can reach it, and secrets stay write-only
/// there. Only the agent listener's state does, and the public reads' [`super::RecordScrubber`]
/// keeps one private to find the values it replaces, never to return them.
pub struct ProbeSecrets {
    profiles: Arc<dyn AuthProfileRepository>,
    cipher: Arc<dyn Cipher>,
}

impl std::fmt::Debug for ProbeSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeSecrets").finish_non_exhaustive()
    }
}

impl ProbeSecrets {
    pub fn new(profiles: Arc<dyn AuthProfileRepository>, cipher: Arc<dyn Cipher>) -> Self {
        Self { profiles, cipher }
    }

    /// The opened credential of a live profile, `None` when there is none. A ciphertext that
    /// does not open (another key, another context, tampering) is an error, never an empty
    /// credential.
    pub async fn credential(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
    ) -> Result<Option<Credential>, AppError> {
        Ok(self
            .credential_and_generation(tenant, id)
            .await?
            .map(|(credential, _)| credential))
    }

    /// [`Self::credential`], with the generation of the sealed secret it was opened from: what
    /// a cache of opened credentials keys it by. It can be newer than a generation read just
    /// before, when the credential was replaced in between.
    pub async fn credential_and_generation(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
    ) -> Result<Option<(Credential, i64)>, AppError> {
        let Some(stored) = self.profiles.sealed_credential(tenant, id).await? else {
            return Ok(None);
        };
        let plaintext = self
            .cipher
            .open(
                &stored.sealed,
                &SecretContext::auth_profile(tenant, id, stored.generation),
            )
            .await?;
        let credential = credential_codec::decode(&plaintext)?;
        Ok(Some((credential, stored.generation)))
    }
}
