use std::sync::Arc;

use jiff::Timestamp;
use stonefly_domain::alerting::{Mute, MuteChanges, MuteId, MuteReason, MuteSpan, NewMute};
use stonefly_domain::identity::{Actor, Permission};
use stonefly_domain::monitoring::LabelSelector;

use super::{details, written};
use crate::AppError;
use crate::ports::{Clock, IdGenerator, MuteRepository, Page, PageRequest};

const ENTITY: &str = "mute";

/// A new mute. Its span is checked against the clock when it is stored: it must end after it
/// starts, in the future, and within 31 days of its start.
#[derive(Debug, Clone)]
pub struct CreateMute {
    pub selector: LabelSelector,
    pub starts_at: Timestamp,
    pub ends_at: Timestamp,
    pub reason: MuteReason,
}

/// The fields to change; `None` leaves a field as it is. A start or an end that is sent is
/// checked with the stored other one, as one span.
#[derive(Debug, Clone)]
pub struct UpdateMute {
    /// The version the caller read.
    pub version: i64,
    pub selector: Option<LabelSelector>,
    pub starts_at: Option<Timestamp>,
    pub ends_at: Option<Timestamp>,
    pub reason: Option<MuteReason>,
}

/// Mutes: spans during which the incidents of matching channels notify nobody.
pub struct MuteService {
    mutes: Arc<dyn MuteRepository>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
}

impl std::fmt::Debug for MuteService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MuteService").finish_non_exhaustive()
    }
}

impl MuteService {
    pub fn new(
        mutes: Arc<dyn MuteRepository>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        Self { mutes, clock, ids }
    }

    pub async fn list(&self, actor: &Actor, page: PageRequest) -> Result<Page<Mute>, AppError> {
        actor.require(Permission::AlertingRead)?;
        Ok(self.mutes.list(actor.tenant(), page).await?)
    }

    pub async fn get(&self, actor: &Actor, id: MuteId) -> Result<Mute, AppError> {
        actor.require(Permission::AlertingRead)?;
        self.find(actor, id).await
    }

    pub async fn create(&self, actor: &Actor, cmd: CreateMute) -> Result<Mute, AppError> {
        actor.require(Permission::AlertingWrite)?;
        let now = self.clock.now();
        let span = MuteSpan::new(cmd.starts_at, cmd.ends_at, now)?;
        let mute = Mute::new(NewMute {
            id: MuteId::from_uuid(self.ids.new_id()),
            tenant_id: actor.tenant(),
            selector: cmd.selector,
            span,
            reason: cmd.reason,
            created_by: Some(actor.user()),
            now,
        });
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "mute.created",
            "mute",
            mute.id().as_uuid(),
            details::mute(&mute),
        );
        let outcome = self.mutes.insert(&mute, &audit).await?;
        written(ENTITY, None, outcome)?;
        Ok(mute)
    }

    pub async fn update(
        &self,
        actor: &Actor,
        id: MuteId,
        cmd: UpdateMute,
    ) -> Result<Mute, AppError> {
        actor.require(Permission::AlertingWrite)?;
        let current = self.find(actor, id).await?;
        if current.version() != cmd.version {
            return Err(AppError::VersionConflict {
                entity: ENTITY,
                current: current.version(),
            });
        }
        let now = self.clock.now();
        let span = match (cmd.starts_at, cmd.ends_at) {
            (None, None) => None,
            (starts_at, ends_at) => {
                let stored = current.span();
                Some(MuteSpan::new(
                    starts_at.unwrap_or(stored.starts_at()),
                    ends_at.unwrap_or(stored.ends_at()),
                    now,
                )?)
            }
        };
        let changes = MuteChanges {
            selector: cmd.selector,
            span,
            reason: cmd.reason,
        };
        let Some(next) = current.apply(changes, now) else {
            return Ok(current);
        };
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "mute.updated",
            "mute",
            id.as_uuid(),
            details::change(details::mute(&current), details::mute(&next)),
        );
        let outcome = self.mutes.update(&next, cmd.version, &audit).await?;
        written(ENTITY, None, outcome)?;
        Ok(next)
    }

    pub async fn delete(&self, actor: &Actor, id: MuteId, version: i64) -> Result<(), AppError> {
        actor.require(Permission::AlertingWrite)?;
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
            "mute.deleted",
            "mute",
            id.as_uuid(),
            details::mute(&current),
        );
        let outcome = self
            .mutes
            .delete(actor.tenant(), id, version, now, &audit)
            .await?;
        written(ENTITY, None, outcome)
    }

    async fn find(&self, actor: &Actor, id: MuteId) -> Result<Mute, AppError> {
        self.mutes
            .get(actor.tenant(), id)
            .await?
            .ok_or(AppError::NotFound { entity: ENTITY })
    }
}
