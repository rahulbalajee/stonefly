//! `/api/v1/notification-routes`: which notification channels hear of which incidents. Every
//! route that matches an incident applies, and the union of their channels receives it. Every
//! tenant starts with "Pages" (critical) and "Chat" (critical and warning), stored rows edited
//! like any other.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stonefly_application::alerting::{CreateRoute, UpdateRoute};
use stonefly_application::ports::Page;
use stonefly_domain::alerting::{
    IncidentSeverity, NotificationChannelId, Route, RouteId, RouteName, RouteTarget,
};
use stonefly_domain::{ValidationErrors, Validator};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::alert_rules::SeverityDto;
use crate::auth::{AlertingWrite, Authenticated, Authorized};
use crate::channels::created;
use crate::error::ApiError;
use crate::extract::{ApiJson, ApiPath, ApiQuery};
use crate::fields::{PageParams, VersionParam, next_cursor, selector_from, selector_to};
use crate::problems::{CreateProblems, DeleteProblems, GetProblems, ListProblems, UpdateProblems};
use crate::state::AppState;

/// A notification route.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = NotificationRoute)]
pub(crate) struct NotificationRouteResponse {
    id: Uuid,
    name: String,
    /// The incident severities the route takes.
    #[schema(inline)]
    severities: Vec<SeverityDto>,
    /// The channel labels it takes incidents of: every entry must match. `{}` takes every
    /// channel.
    selector: BTreeMap<String, String>,
    /// The notification channels it sends to, ordered by id. Empty sends nothing.
    channel_ids: Vec<Uuid>,
    /// Send it back with an update or delete; it moves on every change.
    version: i64,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    created_at: Timestamp,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    updated_at: Timestamp,
}

impl From<Route> for NotificationRouteResponse {
    fn from(route: Route) -> Self {
        let target = route.target();
        Self {
            id: route.id().as_uuid(),
            name: route.name().as_str().to_owned(),
            severities: target.severities().map(SeverityDto::from).collect(),
            selector: selector_to(target.selector()),
            channel_ids: target.channels().map(|id| id.as_uuid()).collect(),
            version: route.version(),
            created_at: route.created_at(),
            updated_at: route.updated_at(),
        }
    }
}

/// One page of notification routes, oldest first.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct NotificationRoutePage {
    items: Vec<NotificationRouteResponse>,
    /// Pass as `cursor` for the next page; null on the last page.
    next_cursor: Option<String>,
}

impl From<Page<Route>> for NotificationRoutePage {
    fn from(page: Page<Route>) -> Self {
        Self {
            next_cursor: next_cursor(&page),
            items: page
                .items
                .into_iter()
                .map(NotificationRouteResponse::from)
                .collect(),
        }
    }
}

fn channel_ids(raw: Vec<Uuid>) -> Vec<NotificationChannelId> {
    raw.into_iter()
        .map(NotificationChannelId::from_uuid)
        .collect()
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = CreateNotificationRoute)]
pub(crate) struct CreateNotificationRouteRequest {
    /// 1 to 100 characters, unique in the tenant ignoring case.
    name: String,
    /// At least one of `critical` and `warning`.
    #[schema(inline)]
    severities: Vec<SeverityDto>,
    /// Label keys to values a channel must all have. Default `{}`: every channel.
    #[serde(default)]
    selector: BTreeMap<String, String>,
    /// Notification channels of this tenant, at most 32. Default none.
    #[serde(default)]
    channel_ids: Vec<Uuid>,
}

impl CreateNotificationRouteRequest {
    fn into_command(self) -> Result<CreateRoute, ValidationErrors> {
        let mut v = Validator::default();
        let name = v.check(RouteName::parse(&self.name));
        let selector = v.check(selector_from(self.selector));
        let target = selector.and_then(|selector| {
            v.check_all(RouteTarget::new(
                self.severities.into_iter().map(IncidentSeverity::from),
                selector,
                channel_ids(self.channel_ids),
            ))
        });
        v.finish(|| {
            Some(CreateRoute {
                name: name?,
                target: target?,
            })
        })
    }
}

/// The fields to change; a field left out stays as it is, and is checked with the ones sent.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = UpdateNotificationRoute)]
pub(crate) struct UpdateNotificationRouteRequest {
    /// The version you read.
    version: i64,
    name: Option<String>,
    #[schema(inline)]
    severities: Option<Vec<SeverityDto>>,
    /// Replaces the whole selector.
    selector: Option<BTreeMap<String, String>>,
    /// Replaces the whole list.
    channel_ids: Option<Vec<Uuid>>,
}

impl UpdateNotificationRouteRequest {
    fn into_command(self) -> Result<UpdateRoute, ValidationErrors> {
        let mut v = Validator::default();
        let name = self.name.map(|raw| v.check(RouteName::parse(&raw)));
        let selector = self.selector.map(|raw| v.check(selector_from(raw)));
        let version = self.version;
        let severities = self
            .severities
            .map(|raw| raw.into_iter().map(IncidentSeverity::from).collect());
        let channel_ids = self.channel_ids.map(channel_ids);
        v.finish(|| {
            Some(UpdateRoute {
                version,
                name: match name {
                    Some(name) => Some(name?),
                    None => None,
                },
                severities,
                selector: match selector {
                    Some(selector) => Some(selector?),
                    None => None,
                },
                channel_ids,
            })
        })
    }
}

/// List notification routes, oldest first.
#[utoipa::path(
    get,
    path = "/notification-routes",
    tag = "alerting",
    operation_id = "listNotificationRoutes",
    params(PageParams),
    responses((status = 200, description = "One page of notification routes", body = NotificationRoutePage), ListProblems)
)]
pub(crate) async fn list_notification_routes(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiQuery(params): ApiQuery<PageParams>,
) -> Result<Json<NotificationRoutePage>, ApiError> {
    let page = state
        .notification_routes
        .list(&actor, params.page()?)
        .await?;
    Ok(Json(page.into()))
}

/// Create a notification route.
#[utoipa::path(
    post,
    path = "/notification-routes",
    tag = "alerting",
    operation_id = "createNotificationRoute",
    request_body = CreateNotificationRouteRequest,
    responses(
        (status = 201, description = "Created; `Location` names it", body = NotificationRouteResponse,
            headers(("Location" = String, description = "The notification route's URL"))),
        CreateProblems
    )
)]
pub(crate) async fn create_notification_route(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<AlertingWrite>,
    ApiJson(body): ApiJson<CreateNotificationRouteRequest>,
) -> Result<Response, ApiError> {
    let route = state
        .notification_routes
        .create(&actor, body.into_command()?)
        .await?;
    let location = format!("/api/v1/notification-routes/{}", route.id());
    Ok(created(&location, NotificationRouteResponse::from(route)))
}

/// One notification route.
#[utoipa::path(
    get,
    path = "/notification-routes/{id}",
    tag = "alerting",
    operation_id = "getNotificationRoute",
    params(("id" = Uuid, Path, description = "Notification route id")),
    responses((status = 200, description = "The notification route", body = NotificationRouteResponse), GetProblems)
)]
pub(crate) async fn get_notification_route(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<NotificationRouteResponse>, ApiError> {
    let route = state
        .notification_routes
        .get(&actor, RouteId::from_uuid(id))
        .await?;
    Ok(Json(route.into()))
}

/// Change a notification route. Send the version you read.
#[utoipa::path(
    patch,
    path = "/notification-routes/{id}",
    tag = "alerting",
    operation_id = "updateNotificationRoute",
    params(("id" = Uuid, Path, description = "Notification route id")),
    request_body = UpdateNotificationRouteRequest,
    responses((status = 200, description = "The notification route as stored", body = NotificationRouteResponse), UpdateProblems)
)]
pub(crate) async fn update_notification_route(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<AlertingWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<UpdateNotificationRouteRequest>,
) -> Result<Json<NotificationRouteResponse>, ApiError> {
    let route = state
        .notification_routes
        .update(&actor, RouteId::from_uuid(id), body.into_command()?)
        .await?;
    Ok(Json(route.into()))
}

/// Delete a notification route. Its channels stay.
#[utoipa::path(
    delete,
    path = "/notification-routes/{id}",
    tag = "alerting",
    operation_id = "deleteNotificationRoute",
    params(("id" = Uuid, Path, description = "Notification route id"), VersionParam),
    responses((status = 204, description = "Deleted"), DeleteProblems)
)]
pub(crate) async fn delete_notification_route(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<AlertingWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(params): ApiQuery<VersionParam>,
) -> Result<StatusCode, ApiError> {
    state
        .notification_routes
        .delete(&actor, RouteId::from_uuid(id), params.version)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
