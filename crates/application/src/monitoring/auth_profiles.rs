use std::sync::Arc;

use serde_json::Value;
use stonefly_domain::identity::{Actor, Permission, TenantId};
use stonefly_domain::monitoring::{
    AuthProfile, AuthProfileChanges, AuthProfileId, AuthProfileName, Credential, NewAuthProfile,
};

use super::{Fields, credential_codec, details, written};
use crate::AppError;
use crate::ports::{
    AuthProfileRepository, Cipher, Clock, IdGenerator, Page, PageRequest, SealedSecret,
    SecretContext,
};

#[derive(Debug)]
pub struct CreateAuthProfile {
    pub name: AuthProfileName,
    pub credential: Credential,
}

/// `credential: None` keeps the stored secret: an operator can rename a profile without
/// knowing its values, which no API returns.
#[derive(Debug)]
pub struct UpdateAuthProfile {
    /// The version the caller read.
    pub version: i64,
    pub name: Option<AuthProfileName>,
    pub credential: Option<Credential>,
}

pub struct AuthProfileService {
    profiles: Arc<dyn AuthProfileRepository>,
    cipher: Arc<dyn Cipher>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
}

impl std::fmt::Debug for AuthProfileService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthProfileService").finish_non_exhaustive()
    }
}

const ENTITY: &str = "auth profile";

impl AuthProfileService {
    pub fn new(
        profiles: Arc<dyn AuthProfileRepository>,
        cipher: Arc<dyn Cipher>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        Self {
            profiles,
            cipher,
            clock,
            ids,
        }
    }

    pub async fn list(
        &self,
        actor: &Actor,
        page: PageRequest,
    ) -> Result<Page<AuthProfile>, AppError> {
        actor.require(Permission::AuthProfilesRead)?;
        Ok(self.profiles.list(actor.tenant(), page).await?)
    }

    pub async fn get(&self, actor: &Actor, id: AuthProfileId) -> Result<AuthProfile, AppError> {
        actor.require(Permission::AuthProfilesRead)?;
        self.find(actor, id).await
    }

    pub async fn create(
        &self,
        actor: &Actor,
        cmd: CreateAuthProfile,
    ) -> Result<AuthProfile, AppError> {
        actor.require(Permission::AuthProfilesWrite)?;
        let id = AuthProfileId::from_uuid(self.ids.new_id());
        let sealed = self.seal(actor.tenant(), id, &cmd.credential).await?;
        let now = self.clock.now();
        let profile = AuthProfile::new(NewAuthProfile {
            id,
            tenant_id: actor.tenant(),
            name: cmd.name,
            summary: cmd.credential.summary(),
            now,
        });
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "auth_profile.created",
            "auth_profile",
            id.as_uuid(),
            details::auth_profile(&profile),
        );
        let outcome = self.profiles.insert(&profile, &sealed, &audit).await?;
        written(ENTITY, profile.name().as_str(), outcome, Fields::Endpoint)?;
        Ok(profile)
    }

    pub async fn update(
        &self,
        actor: &Actor,
        id: AuthProfileId,
        cmd: UpdateAuthProfile,
    ) -> Result<AuthProfile, AppError> {
        actor.require(Permission::AuthProfilesWrite)?;
        let current = self.find(actor, id).await?;
        if current.version() != cmd.version {
            return Err(AppError::VersionConflict {
                entity: ENTITY,
                current: current.version(),
            });
        }
        let sealed = match &cmd.credential {
            Some(credential) => Some(self.seal(actor.tenant(), id, credential).await?),
            None => None,
        };
        let now = self.clock.now();
        let changes = AuthProfileChanges {
            name: cmd.name,
            summary: cmd.credential.as_ref().map(Credential::summary),
        };
        let Some(next) = current.apply(changes, now) else {
            return Ok(current);
        };
        let mut change = details::change(
            details::auth_profile(&current),
            details::auth_profile(&next),
        );
        if let Value::Object(fields) = &mut change {
            fields.insert(
                "credential_replaced".to_owned(),
                Value::Bool(sealed.is_some()),
            );
        }
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "auth_profile.updated",
            "auth_profile",
            id.as_uuid(),
            change,
        );
        let outcome = self
            .profiles
            .update(&next, sealed.as_ref(), cmd.version, &audit)
            .await?;
        written(ENTITY, next.name().as_str(), outcome, Fields::Endpoint)?;
        Ok(next)
    }

    /// Refused while an endpoint still uses the profile. Its secret is erased with it.
    pub async fn delete(
        &self,
        actor: &Actor,
        id: AuthProfileId,
        version: i64,
    ) -> Result<(), AppError> {
        actor.require(Permission::AuthProfilesWrite)?;
        let current = self.find(actor, id).await?;
        if current.version() != version {
            return Err(AppError::VersionConflict {
                entity: ENTITY,
                current: current.version(),
            });
        }
        let now = self.clock.now();
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "auth_profile.deleted",
            "auth_profile",
            id.as_uuid(),
            details::auth_profile(&current),
        );
        let outcome = self
            .profiles
            .delete(actor.tenant(), id, version, now, &audit)
            .await?;
        written(ENTITY, current.name().as_str(), outcome, Fields::Endpoint)?;
        Ok(())
    }

    /// The opened credential of a profile, for the agent assignment path (PR 1.4). Not exposed
    /// on the public API: secrets are write-only there. `None` when the profile does not exist.
    pub async fn credential(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
    ) -> Result<Option<Credential>, AppError> {
        let Some(sealed) = self.profiles.sealed_credential(tenant, id).await? else {
            return Ok(None);
        };
        let plaintext = self
            .cipher
            .open(&sealed, &SecretContext::auth_profile(tenant, id))
            .await?;
        credential_codec::decode(&plaintext).map(Some)
    }

    async fn seal(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
        credential: &Credential,
    ) -> Result<SealedSecret, AppError> {
        let plaintext = credential_codec::encode(credential)?;
        Ok(self
            .cipher
            .seal(&plaintext, &SecretContext::auth_profile(tenant, id))
            .await?)
    }

    async fn find(&self, actor: &Actor, id: AuthProfileId) -> Result<AuthProfile, AppError> {
        self.profiles
            .get(actor.tenant(), id)
            .await?
            .ok_or(AppError::NotFound { entity: ENTITY })
    }
}
