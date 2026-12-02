use std::sync::Arc;

use serde_json::Value;
use stonefly_domain::identity::{Actor, Permission};
use stonefly_domain::monitoring::{
    NamedProbeProfile, NewProbeProfile, ProbeProfileChanges, ProbeProfileDescription,
    ProbeProfileId, ProbeProfileName,
};
use stonefly_domain::probe::{CheckKind, CheckSeverities, ProfileKind};

use super::{Fields, details, written};
use crate::AppError;
use crate::ports::{Clock, IdGenerator, Page, PageRequest, ProbeProfileRepository};

#[derive(Debug)]
pub struct CreateProbeProfile {
    pub name: ProbeProfileName,
    pub description: ProbeProfileDescription,
    /// Whose probing it uses: what agents fetch for its endpoints. Fixed once created.
    pub kind: ProfileKind,
    /// Entries equal to a kind's default are dropped, not refused.
    pub check_severities: CheckSeverities,
}

/// A field left out stays as it is. There is no kind: it is fixed once created.
#[derive(Debug)]
pub struct UpdateProbeProfile {
    /// The version the caller read.
    pub version: i64,
    pub name: Option<ProbeProfileName>,
    pub description: Option<ProbeProfileDescription>,
    /// Replaces every override.
    pub check_severities: Option<CheckSeverities>,
}

/// The probe profiles endpoints choose from: the built-ins, which nobody changes, and a
/// tenant's own, which change how their endpoints are judged and never what is fetched.
pub struct ProbeProfileService {
    profiles: Arc<dyn ProbeProfileRepository>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
}

impl std::fmt::Debug for ProbeProfileService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeProfileService")
            .finish_non_exhaustive()
    }
}

const ENTITY: &str = "probe profile";

/// Why a built-in is not changed: every tenant shares it.
const BUILTIN: &str = "the built-in probe profiles are shared by every tenant and cannot be \
                       changed or deleted; create a profile of the same kind instead";

impl ProbeProfileService {
    pub fn new(
        profiles: Arc<dyn ProbeProfileRepository>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        Self {
            profiles,
            clock,
            ids,
        }
    }

    pub async fn list(
        &self,
        actor: &Actor,
        page: PageRequest,
    ) -> Result<Page<NamedProbeProfile>, AppError> {
        actor.require(Permission::ChannelsRead)?;
        Ok(self.profiles.list(actor.tenant(), page).await?)
    }

    pub async fn get(
        &self,
        actor: &Actor,
        id: ProbeProfileId,
    ) -> Result<NamedProbeProfile, AppError> {
        actor.require(Permission::ChannelsRead)?;
        self.find(actor, id).await
    }

    /// Every check kind a profile's severities can name, in the order a status reason is
    /// chosen. Read as the probe profiles are.
    pub fn check_kinds(&self, actor: &Actor) -> Result<&'static [CheckKind], AppError> {
        actor.require(Permission::ChannelsRead)?;
        Ok(&CheckKind::ALL)
    }

    pub async fn create(
        &self,
        actor: &Actor,
        cmd: CreateProbeProfile,
    ) -> Result<NamedProbeProfile, AppError> {
        actor.require(Permission::ProbeProfilesWrite)?;
        let id = ProbeProfileId::from_uuid(self.ids.new_id());
        let now = self.clock.now();
        let profile = NamedProbeProfile::new(NewProbeProfile {
            id,
            tenant_id: actor.tenant(),
            name: cmd.name,
            description: cmd.description,
            kind: cmd.kind,
            check_severities: cmd.check_severities,
        });
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "probe_profile.created",
            "probe_profile",
            id.as_uuid(),
            details::probe_profile(&profile),
        );
        let outcome = self.profiles.insert(&profile, now, &audit).await?;
        written(ENTITY, profile.name().as_str(), outcome, Fields::Endpoint)?;
        Ok(profile)
    }

    /// Changes how the profile's endpoints are judged, from their next report on: nothing of
    /// their probing restarts. Demoting a check that makes a stream down is allowed; the audit
    /// entry lists every severity that changed, with its value before and after.
    pub async fn update(
        &self,
        actor: &Actor,
        id: ProbeProfileId,
        cmd: UpdateProbeProfile,
    ) -> Result<NamedProbeProfile, AppError> {
        actor.require(Permission::ProbeProfilesWrite)?;
        let current = self.editable(actor, id).await?;
        if current.version() != cmd.version {
            return Err(AppError::VersionConflict {
                entity: ENTITY,
                current: current.version(),
            });
        }
        let changes = ProbeProfileChanges {
            name: cmd.name,
            description: cmd.description,
            check_severities: cmd.check_severities,
        };
        let Some(next) = current.apply(changes) else {
            return Ok(current);
        };
        let mut change = details::change(
            details::probe_profile(&current),
            details::probe_profile(&next),
        );
        if let Value::Object(fields) = &mut change {
            fields.insert(
                "severities_changed".to_owned(),
                details::severity_changes(&current.severity_changes(&next)),
            );
        }
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            self.clock.now(),
            "probe_profile.updated",
            "probe_profile",
            id.as_uuid(),
            change,
        );
        let outcome = self.profiles.update(&next, cmd.version, &audit).await?;
        written(ENTITY, next.name().as_str(), outcome, Fields::Endpoint)?;
        Ok(next)
    }

    /// Refused while an endpoint still uses the profile.
    pub async fn delete(
        &self,
        actor: &Actor,
        id: ProbeProfileId,
        version: i64,
    ) -> Result<(), AppError> {
        actor.require(Permission::ProbeProfilesWrite)?;
        let current = self.editable(actor, id).await?;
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
            "probe_profile.deleted",
            "probe_profile",
            id.as_uuid(),
            details::probe_profile(&current),
        );
        let outcome = self
            .profiles
            .delete(actor.tenant(), id, version, now, &audit)
            .await?;
        written(ENTITY, current.name().as_str(), outcome, Fields::Endpoint)?;
        Ok(())
    }

    /// The tenant's own profile `id`: a built-in is found but refused, since every tenant
    /// shares it.
    async fn editable(
        &self,
        actor: &Actor,
        id: ProbeProfileId,
    ) -> Result<NamedProbeProfile, AppError> {
        let profile = self.find(actor, id).await?;
        if profile.is_builtin() {
            return Err(AppError::Conflict(BUILTIN.to_owned()));
        }
        Ok(profile)
    }

    async fn find(&self, actor: &Actor, id: ProbeProfileId) -> Result<NamedProbeProfile, AppError> {
        self.profiles
            .get(actor.tenant(), id)
            .await?
            .ok_or(AppError::NotFound { entity: ENTITY })
    }
}
