//! `/api/v1/channels`: the logical streams operators name, with labels.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stonefly_application::monitoring::{CreateChannel, UpdateChannel};
use stonefly_application::ports::Page;
use stonefly_domain::alerting::ScheduleId;
use stonefly_domain::monitoring::{Channel, ChannelChanges, ChannelId, ChannelName};
use stonefly_domain::{ValidationError, ValidationErrors, Validator};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::{Authenticated, Authorized, ChannelsWrite};
use crate::endpoints::EndpointInput;
use crate::error::ApiError;
use crate::extract::{ApiJson, ApiPath, ApiQuery};
use crate::fields::{
    VersionParam, labels_from, labels_to, next_cursor, present, selector_and_page,
};
use crate::problems::{CreateProblems, DeleteProblems, GetProblems, ListProblems, UpdateProblems};
use crate::state::AppState;

/// At most this many endpoints are created with a channel in one request.
const MAX_INLINE_ENDPOINTS: usize = 20;

/// A logical stream, as operators name it. Its endpoints are listed by
/// `GET /api/v1/endpoints?channel_id=...`.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = Channel)]
pub(crate) struct ChannelResponse {
    id: Uuid,
    name: String,
    labels: BTreeMap<String, String>,
    /// The schedule saying when the channel is expected live; null: always.
    schedule_id: Option<Uuid>,
    /// Send it back with an update or delete; it moves on every change.
    version: i64,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    created_at: Timestamp,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    updated_at: Timestamp,
}

impl From<Channel> for ChannelResponse {
    fn from(channel: Channel) -> Self {
        Self {
            id: channel.id().as_uuid(),
            name: channel.name().as_str().to_owned(),
            labels: labels_to(channel.labels()),
            schedule_id: channel.schedule_id().map(|id| id.as_uuid()),
            version: channel.version(),
            created_at: channel.created_at(),
            updated_at: channel.updated_at(),
        }
    }
}

/// One page of channels, oldest first.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ChannelPage {
    items: Vec<ChannelResponse>,
    /// Pass as `cursor` for the next page; null on the last page.
    next_cursor: Option<String>,
}

impl From<Page<Channel>> for ChannelPage {
    fn from(page: Page<Channel>) -> Self {
        Self {
            next_cursor: next_cursor(&page),
            items: page.items.into_iter().map(ChannelResponse::from).collect(),
        }
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct ChannelListParams {
    /// Label selector: comma-separated `key=value` terms that must all match, for example
    /// `customer=Example Sports,tier=premium`.
    labels: Option<String>,
    /// Page size, 1 to 200. Default 50.
    limit: Option<u32>,
    /// The `next_cursor` of the previous page.
    cursor: Option<String>,
}

/// A new channel, with its first endpoints if any. All or nothing: one invalid endpoint
/// refuses the whole request.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = CreateChannel)]
pub(crate) struct CreateChannelRequest {
    /// 1 to 200 characters, unique in the tenant ignoring case.
    name: String,
    /// Keys: 1 to 63 of lowercase a-z, 0-9, `.`, `_`, `-`, `/`. Values: up to 128 characters,
    /// no `,` or `=`. At most 32.
    #[serde(default)]
    labels: BTreeMap<String, String>,
    /// The schedule saying when the channel is expected live. Default: none, always expected
    /// live.
    #[serde(default)]
    schedule_id: Option<Uuid>,
    /// Up to 20 endpoints to create with the channel.
    #[serde(default)]
    endpoints: Vec<EndpointInput>,
}

/// Errors of an endpoint inside a channel request carry `endpoints.` before their field and
/// the endpoint's position in their reason.
fn inline_error(error: &ValidationError, position: usize) -> ValidationError {
    let field = match error.field.as_ref() {
        "name" => "endpoints.name",
        "labels" => "endpoints.labels",
        "format" => "endpoints.format",
        "source.url" => "endpoints.source.url",
        "source.kind" => "endpoints.source.kind",
        _ => "endpoints",
    };
    ValidationError::new(field, format!("endpoint {position}: {}", error.reason))
}

impl CreateChannelRequest {
    fn into_command(self) -> Result<CreateChannel, ValidationErrors> {
        let mut v = Validator::default();
        let name = v.check(ChannelName::parse(&self.name));
        let labels = v.check(labels_from(self.labels));
        if self.endpoints.len() > MAX_INLINE_ENDPOINTS {
            v.push(ValidationError::new(
                "endpoints",
                format!("at most {MAX_INLINE_ENDPOINTS} endpoints can be created with a channel"),
            ));
        }
        let mut endpoints = Vec::with_capacity(self.endpoints.len());
        for (index, input) in self.endpoints.into_iter().enumerate() {
            match input.into_spec() {
                Ok(spec) => endpoints.push(spec),
                Err(errors) => {
                    for error in errors.as_slice() {
                        v.push(inline_error(error, index + 1));
                    }
                }
            }
        }
        v.finish(|| {
            Some(CreateChannel {
                name: name?,
                labels: labels?,
                schedule_id: self.schedule_id.map(ScheduleId::from_uuid),
                endpoints,
            })
        })
    }
}

/// The fields to change; a field left out stays as it is.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = UpdateChannel)]
pub(crate) struct UpdateChannelRequest {
    /// The version you read.
    version: i64,
    name: Option<String>,
    /// Replaces every label.
    labels: Option<BTreeMap<String, String>>,
    /// Left out: unchanged. `null`: no schedule, always expected live.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<Uuid>, nullable)]
    schedule_id: Option<Option<Uuid>>,
}

impl UpdateChannelRequest {
    fn into_command(self) -> Result<UpdateChannel, ValidationErrors> {
        let mut v = Validator::default();
        let name = self.name.map(|raw| v.check(ChannelName::parse(&raw)));
        let labels = self.labels.map(|raw| v.check(labels_from(raw)));
        let version = self.version;
        v.finish(|| {
            Some(UpdateChannel {
                version,
                changes: ChannelChanges {
                    name: match name {
                        Some(name) => Some(name?),
                        None => None,
                    },
                    labels: match labels {
                        Some(labels) => Some(labels?),
                        None => None,
                    },
                    schedule_id: self
                        .schedule_id
                        .map(|schedule| schedule.map(ScheduleId::from_uuid)),
                },
            })
        })
    }
}

pub(crate) fn created(location: &str, body: impl Serialize) -> Response {
    let mut response = (StatusCode::CREATED, Json(body)).into_response();
    if let Ok(value) = HeaderValue::from_str(location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

/// List channels, oldest first, optionally filtered by labels.
#[utoipa::path(
    get,
    path = "/channels",
    tag = "channels",
    operation_id = "listChannels",
    params(ChannelListParams),
    responses((status = 200, description = "One page of channels", body = ChannelPage), ListProblems)
)]
pub(crate) async fn list_channels(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiQuery(params): ApiQuery<ChannelListParams>,
) -> Result<Json<ChannelPage>, ApiError> {
    let (selector, page) = selector_and_page(
        params.labels.as_deref(),
        params.limit,
        params.cursor.as_deref(),
    )?;
    let page = state.channels.list(&actor, &selector, page).await?;
    Ok(Json(page.into()))
}

/// Create a channel, optionally with its first endpoints in the same request.
#[utoipa::path(
    post,
    path = "/channels",
    tag = "channels",
    operation_id = "createChannel",
    request_body = CreateChannelRequest,
    responses(
        (status = 201, description = "Created; `Location` names it", body = ChannelResponse,
            headers(("Location" = String, description = "The channel's URL"))),
        CreateProblems
    )
)]
pub(crate) async fn create_channel(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsWrite>,
    ApiJson(body): ApiJson<CreateChannelRequest>,
) -> Result<Response, ApiError> {
    let channel = state.channels.create(&actor, body.into_command()?).await?;
    let location = format!("/api/v1/channels/{}", channel.id());
    Ok(created(&location, ChannelResponse::from(channel)))
}

/// One channel.
#[utoipa::path(
    get,
    path = "/channels/{id}",
    tag = "channels",
    operation_id = "getChannel",
    params(("id" = Uuid, Path, description = "Channel id")),
    responses((status = 200, description = "The channel", body = ChannelResponse), GetProblems)
)]
pub(crate) async fn get_channel(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<ChannelResponse>, ApiError> {
    let channel = state.channels.get(&actor, ChannelId::from_uuid(id)).await?;
    Ok(Json(channel.into()))
}

/// Change a channel's name, labels or schedule. Send the version you read.
#[utoipa::path(
    patch,
    path = "/channels/{id}",
    tag = "channels",
    operation_id = "updateChannel",
    params(("id" = Uuid, Path, description = "Channel id")),
    request_body = UpdateChannelRequest,
    responses((status = 200, description = "The channel as stored", body = ChannelResponse), UpdateProblems)
)]
pub(crate) async fn update_channel(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<UpdateChannelRequest>,
) -> Result<Json<ChannelResponse>, ApiError> {
    let channel = state
        .channels
        .update(&actor, ChannelId::from_uuid(id), body.into_command()?)
        .await?;
    Ok(Json(channel.into()))
}

/// Delete a channel and every endpoint in it. Their history is kept.
#[utoipa::path(
    delete,
    path = "/channels/{id}",
    tag = "channels",
    operation_id = "deleteChannel",
    params(("id" = Uuid, Path, description = "Channel id"), VersionParam),
    responses((status = 204, description = "Deleted"), DeleteProblems)
)]
pub(crate) async fn delete_channel(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(params): ApiQuery<VersionParam>,
) -> Result<StatusCode, ApiError> {
    state
        .channels
        .delete(&actor, ChannelId::from_uuid(id), params.version)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
