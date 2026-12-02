use std::sync::Arc;

use jiff::SignedDuration;
use stonefly_domain::alerting::{
    NewSchedule, Schedule, ScheduleChanges, ScheduleId, ScheduleName, ScheduleSpec, ScheduleZone,
    Window,
};
use stonefly_domain::identity::{Actor, Permission};

use super::{details, written};
use crate::AppError;
use crate::ports::{Clock, IdGenerator, Page, PageRequest, ScheduleRepository};

const ENTITY: &str = "schedule";

/// A new schedule: its name and the spec, already checked as a whole.
#[derive(Debug, Clone)]
pub struct CreateSchedule {
    pub name: ScheduleName,
    pub spec: ScheduleSpec,
}

/// The fields to change; `None` leaves a field as it is. Any part of the spec that is sent is
/// checked together with the stored parts, as one spec.
#[derive(Debug, Clone)]
pub struct UpdateSchedule {
    /// The version the caller read.
    pub version: i64,
    pub name: Option<ScheduleName>,
    pub zone: Option<ScheduleZone>,
    pub windows: Option<Vec<Window>>,
    pub start_grace: Option<SignedDuration>,
    pub end_grace: Option<SignedDuration>,
}

/// Schedules: when stream channels are expected live (ADR 0020).
pub struct ScheduleService {
    schedules: Arc<dyn ScheduleRepository>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
}

impl std::fmt::Debug for ScheduleService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScheduleService").finish_non_exhaustive()
    }
}

impl ScheduleService {
    pub fn new(
        schedules: Arc<dyn ScheduleRepository>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        Self {
            schedules,
            clock,
            ids,
        }
    }

    pub async fn list(&self, actor: &Actor, page: PageRequest) -> Result<Page<Schedule>, AppError> {
        actor.require(Permission::SchedulesRead)?;
        Ok(self.schedules.list(actor.tenant(), page).await?)
    }

    pub async fn get(&self, actor: &Actor, id: ScheduleId) -> Result<Schedule, AppError> {
        actor.require(Permission::SchedulesRead)?;
        self.find(actor, id).await
    }

    pub async fn create(&self, actor: &Actor, cmd: CreateSchedule) -> Result<Schedule, AppError> {
        actor.require(Permission::SchedulesWrite)?;
        let now = self.clock.now();
        let schedule = Schedule::new(NewSchedule {
            id: ScheduleId::from_uuid(self.ids.new_id()),
            tenant_id: actor.tenant(),
            name: cmd.name,
            spec: cmd.spec,
            now,
        });
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "schedule.created",
            "schedule",
            schedule.id().as_uuid(),
            details::schedule(&schedule),
        );
        let outcome = self.schedules.insert(&schedule, &audit).await?;
        written(ENTITY, Some(schedule.name().as_str()), outcome)?;
        Ok(schedule)
    }

    pub async fn update(
        &self,
        actor: &Actor,
        id: ScheduleId,
        cmd: UpdateSchedule,
    ) -> Result<Schedule, AppError> {
        actor.require(Permission::SchedulesWrite)?;
        let current = self.find(actor, id).await?;
        if current.version() != cmd.version {
            return Err(AppError::VersionConflict {
                entity: ENTITY,
                current: current.version(),
            });
        }
        // A rename alone leaves the stored spec as it is, unchecked: a rule tightened since it
        // was saved must not stop an unrelated change.
        let spec = if cmd.zone.is_none()
            && cmd.windows.is_none()
            && cmd.start_grace.is_none()
            && cmd.end_grace.is_none()
        {
            None
        } else {
            let stored = current.spec();
            Some(ScheduleSpec::new(
                cmd.zone.unwrap_or_else(|| stored.zone().clone()),
                cmd.windows.unwrap_or_else(|| stored.windows().to_vec()),
                cmd.start_grace.unwrap_or(stored.start_grace()),
                cmd.end_grace.unwrap_or(stored.end_grace()),
            )?)
        };
        let now = self.clock.now();
        let changes = ScheduleChanges {
            name: cmd.name,
            spec,
        };
        let Some(next) = current.apply(changes, now) else {
            return Ok(current);
        };
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "schedule.updated",
            "schedule",
            id.as_uuid(),
            details::change(details::schedule(&current), details::schedule(&next)),
        );
        let outcome = self.schedules.update(&next, cmd.version, &audit).await?;
        written(ENTITY, Some(next.name().as_str()), outcome)?;
        Ok(next)
    }

    /// Refused while a stream channel follows the schedule.
    pub async fn delete(
        &self,
        actor: &Actor,
        id: ScheduleId,
        version: i64,
    ) -> Result<(), AppError> {
        actor.require(Permission::SchedulesWrite)?;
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
            "schedule.deleted",
            "schedule",
            id.as_uuid(),
            details::schedule(&current),
        );
        let outcome = self
            .schedules
            .delete(actor.tenant(), id, version, now, &audit)
            .await?;
        written(ENTITY, Some(current.name().as_str()), outcome)
    }

    async fn find(&self, actor: &Actor, id: ScheduleId) -> Result<Schedule, AppError> {
        self.schedules
            .get(actor.tenant(), id)
            .await?
            .ok_or(AppError::NotFound { entity: ENTITY })
    }
}
