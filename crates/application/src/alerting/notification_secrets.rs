//! Opening notification channel secrets for delivery.

use std::sync::Arc;

use stonefly_domain::alerting::NotificationChannelId;
use stonefly_domain::identity::TenantId;

use super::channel_codec;
use crate::AppError;
use crate::ports::{
    Cipher, NotificationChannelRepository, OpenedChannel, RepoError, SecretContext,
};

/// Opens a notification channel's secret for the process that delivers (plan 4.6), the one
/// place such a secret leaves storage.
///
/// It takes no actor and checks no permission, which is why it is a service of its own: the
/// public API's state never holds one, so the secrets stay write-only there, as
/// [`crate::monitoring::ProbeSecrets`] keeps auth profile credentials.
pub struct NotificationSecrets {
    channels: Arc<dyn NotificationChannelRepository>,
    cipher: Arc<dyn Cipher>,
}

impl std::fmt::Debug for NotificationSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotificationSecrets")
            .finish_non_exhaustive()
    }
}

impl NotificationSecrets {
    pub fn new(channels: Arc<dyn NotificationChannelRepository>, cipher: Arc<dyn Cipher>) -> Self {
        Self { channels, cipher }
    }

    /// The live channel with its opened secret, `None` when there is no such channel. A
    /// ciphertext that does not open (another key, another channel's, another tenant's, an
    /// older generation's, tampered) is an error, never a channel without its secret; so is a
    /// secret of another kind than the channel's.
    pub async fn open(
        &self,
        tenant: TenantId,
        id: NotificationChannelId,
    ) -> Result<Option<OpenedChannel>, AppError> {
        let Some(channel) = self.channels.get(tenant, id).await? else {
            return Ok(None);
        };
        let Some(stored) = self.channels.sealed_secret(tenant, id).await? else {
            return Ok(None);
        };
        let plaintext = self
            .cipher
            .open(
                &stored.sealed,
                &SecretContext::notification_channel(tenant, id, stored.generation),
            )
            .await?;
        let secret = channel_codec::decode(&plaintext)?;
        if secret.kind() != channel.kind() {
            return Err(AppError::Internal(RepoError::Corrupt(
                "a notification channel's secret is of another kind than the channel".into(),
            )));
        }
        Ok(Some(OpenedChannel {
            id,
            tenant_id: tenant,
            config: channel.config().clone(),
            secret,
        }))
    }
}
