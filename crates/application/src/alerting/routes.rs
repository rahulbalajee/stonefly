use std::sync::Arc;

use stonefly_domain::alerting::{
    IncidentSeverity, NewRoute, NotificationChannelId, Route, RouteChanges, RouteId, RouteName,
    RouteTarget,
};
use stonefly_domain::identity::{Actor, Permission};
use stonefly_domain::monitoring::LabelSelector;

use super::{details, written};
use crate::AppError;
use crate::ports::{Clock, IdGenerator, Page, PageRequest, RouteRepository};

const ENTITY: &str = "notification route";

#[derive(Debug, Clone)]
pub struct CreateRoute {
    pub name: RouteName,
    pub target: RouteTarget,
}

/// The fields to change; `None` leaves a field as it is. The parts of the target are checked
/// together with the stored parts an update leaves out. `channel_ids` replaces the whole list.
#[derive(Debug, Clone)]
pub struct UpdateRoute {
    /// The version the caller read.
    pub version: i64,
    pub name: Option<RouteName>,
    pub severities: Option<Vec<IncidentSeverity>>,
    pub selector: Option<LabelSelector>,
    pub channel_ids: Option<Vec<NotificationChannelId>>,
}

/// Notification routes, the seeded "Pages" and "Chat" among them: stored rows like any other,
/// edited and deleted the same way.
pub struct RouteService {
    routes: Arc<dyn RouteRepository>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
}

impl std::fmt::Debug for RouteService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouteService").finish_non_exhaustive()
    }
}

impl RouteService {
    pub fn new(
        routes: Arc<dyn RouteRepository>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        Self { routes, clock, ids }
    }

    pub async fn list(&self, actor: &Actor, page: PageRequest) -> Result<Page<Route>, AppError> {
        actor.require(Permission::AlertingRead)?;
        Ok(self.routes.list(actor.tenant(), page).await?)
    }

    pub async fn get(&self, actor: &Actor, id: RouteId) -> Result<Route, AppError> {
        actor.require(Permission::AlertingRead)?;
        self.find(actor, id).await
    }

    pub async fn create(&self, actor: &Actor, cmd: CreateRoute) -> Result<Route, AppError> {
        actor.require(Permission::AlertingWrite)?;
        let now = self.clock.now();
        let route = Route::new(NewRoute {
            id: RouteId::from_uuid(self.ids.new_id()),
            tenant_id: actor.tenant(),
            name: cmd.name,
            target: cmd.target,
            now,
        });
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "notification_route.created",
            "notification_route",
            route.id().as_uuid(),
            details::route(&route),
        );
        let outcome = self.routes.insert(&route, &audit).await?;
        written(ENTITY, Some(route.name().as_str()), outcome)?;
        Ok(route)
    }

    pub async fn update(
        &self,
        actor: &Actor,
        id: RouteId,
        cmd: UpdateRoute,
    ) -> Result<Route, AppError> {
        actor.require(Permission::AlertingWrite)?;
        let current = self.find(actor, id).await?;
        if current.version() != cmd.version {
            return Err(AppError::VersionConflict {
                entity: ENTITY,
                current: current.version(),
            });
        }
        let target = match (cmd.severities, cmd.selector, cmd.channel_ids) {
            (None, None, None) => None,
            (severities, selector, channels) => {
                let stored = current.target();
                Some(RouteTarget::new(
                    severities.unwrap_or_else(|| stored.severities().collect()),
                    selector.unwrap_or_else(|| stored.selector().clone()),
                    channels.unwrap_or_else(|| stored.channels().collect()),
                )?)
            }
        };
        let now = self.clock.now();
        let changes = RouteChanges {
            name: cmd.name,
            target,
        };
        let Some(next) = current.apply(changes, now) else {
            return Ok(current);
        };
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "notification_route.updated",
            "notification_route",
            id.as_uuid(),
            details::change(details::route(&current), details::route(&next)),
        );
        let outcome = self.routes.update(&next, cmd.version, &audit).await?;
        written(ENTITY, Some(next.name().as_str()), outcome)?;
        Ok(next)
    }

    pub async fn delete(&self, actor: &Actor, id: RouteId, version: i64) -> Result<(), AppError> {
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
            "notification_route.deleted",
            "notification_route",
            id.as_uuid(),
            details::route(&current),
        );
        let outcome = self
            .routes
            .delete(actor.tenant(), id, version, now, &audit)
            .await?;
        written(ENTITY, Some(current.name().as_str()), outcome)
    }

    async fn find(&self, actor: &Actor, id: RouteId) -> Result<Route, AppError> {
        self.routes
            .get(actor.tenant(), id)
            .await?
            .ok_or(AppError::NotFound { entity: ENTITY })
    }
}
