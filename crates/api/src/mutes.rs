//! `/api/v1/mutes`: spans during which the incidents of matching channels still open and
//! resolve, shown as muted, but notify nobody. A planned maintenance window is a mute made in
//! advance.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stonefly_application::alerting::{CreateMute, UpdateMute};
use stonefly_application::ports::Page;
use stonefly_domain::alerting::{Mute, MuteId, MuteReason};
use stonefly_domain::{ValidationErrors, Validator};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::{AlertingWrite, Authenticated, Authorized};
use crate::channels::created;
use crate::error::ApiError;
use crate::extract::{ApiJson, ApiPath, ApiQuery};
use crate::fields::{PageParams, VersionParam, next_cursor, selector_from, selector_to};
use crate::problems::{CreateProblems, DeleteProblems, GetProblems, ListProblems, UpdateProblems};
use crate::state::AppState;

/// A mute.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = Mute)]
pub(crate) struct MuteResponse {
    id: Uuid,
    /// The channel labels it mutes: every entry must match. `{}` mutes every channel.
    selector: BTreeMap<String, String>,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    starts_at: Timestamp,
    /// RFC 3339, UTC. Triggers it held back go out then, for incidents still open.
    #[schema(value_type = String, format = DateTime)]
    ends_at: Timestamp,
    reason: String,
    /// Send it back with an update or delete; it moves on every change.
    version: i64,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    created_at: Timestamp,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    updated_at: Timestamp,
}

impl From<Mute> for MuteResponse {
    fn from(mute: Mute) -> Self {
        Self {
            id: mute.id().as_uuid(),
            selector: selector_to(mute.selector()),
            starts_at: mute.span().starts_at(),
            ends_at: mute.span().ends_at(),
            reason: mute.reason().as_str().to_owned(),
            version: mute.version(),
            created_at: mute.created_at(),
            updated_at: mute.updated_at(),
        }
    }
}

/// One page of mutes, oldest first.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct MutePage {
    items: Vec<MuteResponse>,
    /// Pass as `cursor` for the next page; null on the last page.
    next_cursor: Option<String>,
}

impl From<Page<Mute>> for MutePage {
    fn from(page: Page<Mute>) -> Self {
        Self {
            next_cursor: next_cursor(&page),
            items: page.items.into_iter().map(MuteResponse::from).collect(),
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = CreateMute)]
pub(crate) struct CreateMuteRequest {
    /// Label keys to values a channel must all have to be muted. Required: send `{}` to mute
    /// every channel.
    selector: BTreeMap<String, String>,
    /// RFC 3339.
    #[schema(value_type = String, format = DateTime)]
    starts_at: Timestamp,
    /// RFC 3339: after `starts_at`, in the future, and at most 31 days after `starts_at`.
    #[schema(value_type = String, format = DateTime)]
    ends_at: Timestamp,
    /// 1 to 500 characters, shown with every incident it mutes.
    reason: String,
}

impl CreateMuteRequest {
    fn into_command(self) -> Result<CreateMute, ValidationErrors> {
        let mut v = Validator::default();
        let selector = v.check(selector_from(self.selector));
        let reason = v.check(MuteReason::parse(&self.reason));
        let (starts_at, ends_at) = (self.starts_at, self.ends_at);
        v.finish(|| {
            Some(CreateMute {
                selector: selector?,
                starts_at,
                ends_at,
                reason: reason?,
            })
        })
    }
}

/// The fields to change; a field left out stays as it is. A new start or end is checked with
/// the stored other one.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = UpdateMute)]
pub(crate) struct UpdateMuteRequest {
    /// The version you read.
    version: i64,
    /// Replaces the whole selector.
    selector: Option<BTreeMap<String, String>>,
    #[schema(value_type = Option<String>, format = DateTime)]
    starts_at: Option<Timestamp>,
    #[schema(value_type = Option<String>, format = DateTime)]
    ends_at: Option<Timestamp>,
    reason: Option<String>,
}

impl UpdateMuteRequest {
    fn into_command(self) -> Result<UpdateMute, ValidationErrors> {
        let mut v = Validator::default();
        let selector = self.selector.map(|raw| v.check(selector_from(raw)));
        let reason = self.reason.map(|raw| v.check(MuteReason::parse(&raw)));
        let (version, starts_at, ends_at) = (self.version, self.starts_at, self.ends_at);
        v.finish(|| {
            Some(UpdateMute {
                version,
                selector: match selector {
                    Some(selector) => Some(selector?),
                    None => None,
                },
                starts_at,
                ends_at,
                reason: match reason {
                    Some(reason) => Some(reason?),
                    None => None,
                },
            })
        })
    }
}

/// List mutes, oldest first, ended ones included.
#[utoipa::path(
    get,
    path = "/mutes",
    tag = "alerting",
    operation_id = "listMutes",
    params(PageParams),
    responses((status = 200, description = "One page of mutes", body = MutePage), ListProblems)
)]
pub(crate) async fn list_mutes(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiQuery(params): ApiQuery<PageParams>,
) -> Result<Json<MutePage>, ApiError> {
    let page = state.mutes.list(&actor, params.page()?).await?;
    Ok(Json(page.into()))
}

/// Create a mute.
#[utoipa::path(
    post,
    path = "/mutes",
    tag = "alerting",
    operation_id = "createMute",
    request_body = CreateMuteRequest,
    responses(
        (status = 201, description = "Created; `Location` names it", body = MuteResponse,
            headers(("Location" = String, description = "The mute's URL"))),
        CreateProblems
    )
)]
pub(crate) async fn create_mute(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<AlertingWrite>,
    ApiJson(body): ApiJson<CreateMuteRequest>,
) -> Result<Response, ApiError> {
    let mute = state.mutes.create(&actor, body.into_command()?).await?;
    let location = format!("/api/v1/mutes/{}", mute.id());
    Ok(created(&location, MuteResponse::from(mute)))
}

/// One mute.
#[utoipa::path(
    get,
    path = "/mutes/{id}",
    tag = "alerting",
    operation_id = "getMute",
    params(("id" = Uuid, Path, description = "Mute id")),
    responses((status = 200, description = "The mute", body = MuteResponse), GetProblems)
)]
pub(crate) async fn get_mute(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<MuteResponse>, ApiError> {
    let mute = state.mutes.get(&actor, MuteId::from_uuid(id)).await?;
    Ok(Json(mute.into()))
}

/// Change a mute. Send the version you read.
#[utoipa::path(
    patch,
    path = "/mutes/{id}",
    tag = "alerting",
    operation_id = "updateMute",
    params(("id" = Uuid, Path, description = "Mute id")),
    request_body = UpdateMuteRequest,
    responses((status = 200, description = "The mute as stored", body = MuteResponse), UpdateProblems)
)]
pub(crate) async fn update_mute(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<AlertingWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<UpdateMuteRequest>,
) -> Result<Json<MuteResponse>, ApiError> {
    let mute = state
        .mutes
        .update(&actor, MuteId::from_uuid(id), body.into_command()?)
        .await?;
    Ok(Json(mute.into()))
}

/// Delete a mute. Triggers it held back go out at once, for incidents still open.
#[utoipa::path(
    delete,
    path = "/mutes/{id}",
    tag = "alerting",
    operation_id = "deleteMute",
    params(("id" = Uuid, Path, description = "Mute id"), VersionParam),
    responses((status = 204, description = "Deleted"), DeleteProblems)
)]
pub(crate) async fn delete_mute(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<AlertingWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(params): ApiQuery<VersionParam>,
) -> Result<StatusCode, ApiError> {
    state
        .mutes
        .delete(&actor, MuteId::from_uuid(id), params.version)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
