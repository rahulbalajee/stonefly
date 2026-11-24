use std::sync::Arc;

use stonefly_domain::identity::{Actor, Permission};
use stonefly_domain::monitoring::{NamedProbeProfile, ProbeProfileId};

use crate::AppError;
use crate::ports::ProbeProfileRepository;

/// The probe profiles endpoints choose from. Read-only: the built-ins cannot be changed.
pub struct ProbeProfileService {
    profiles: Arc<dyn ProbeProfileRepository>,
}

impl std::fmt::Debug for ProbeProfileService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeProfileService")
            .finish_non_exhaustive()
    }
}

impl ProbeProfileService {
    pub fn new(profiles: Arc<dyn ProbeProfileRepository>) -> Self {
        Self { profiles }
    }

    pub async fn list(&self, actor: &Actor) -> Result<Vec<NamedProbeProfile>, AppError> {
        actor.require(Permission::ChannelsRead)?;
        Ok(self.profiles.list(actor.tenant()).await?)
    }

    pub async fn get(
        &self,
        actor: &Actor,
        id: ProbeProfileId,
    ) -> Result<NamedProbeProfile, AppError> {
        actor.require(Permission::ChannelsRead)?;
        self.profiles
            .get(actor.tenant(), id)
            .await?
            .ok_or(AppError::NotFound {
                entity: "probe profile",
            })
    }
}
