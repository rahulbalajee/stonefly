//! `/api/v1/endpoints`: the places a channel is watched from.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stonefly_application::monitoring::{EndpointSpec, UpdateEndpoint};
use stonefly_application::ports::{EndpointFilter, Page};
use stonefly_domain::monitoring::{
    AuthProfileId, ChannelId, Endpoint, EndpointChanges, EndpointId, EndpointName, EndpointSource,
    PlaybackUrl, ProbeProfileId, StreamFormat,
};
use stonefly_domain::{ValidationError, ValidationErrors, Validator};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::{Authenticated, Authorized, ChannelsRead, ChannelsWrite};
use crate::channels::created;
use crate::error::ApiError;
use crate::extract::{ApiJson, ApiPath, ApiQuery};
use crate::fields::{
    VersionParam, labels_from, labels_to, next_cursor, present, selector_and_page,
};
use crate::problems::{
    CreateProblems, DeleteProblems, FullUrlProblems, GetProblems, ListProblems, UpdateProblems,
};
use crate::state::AppState;

/// The streaming format an endpoint serves.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = StreamFormat)]
pub(crate) enum StreamFormatDto {
    /// HTTP Live Streaming.
    #[default]
    Hls,
}

impl From<StreamFormatDto> for StreamFormat {
    fn from(format: StreamFormatDto) -> Self {
        match format {
            StreamFormatDto::Hls => Self::Hls,
        }
    }
}

impl From<StreamFormat> for StreamFormatDto {
    fn from(format: StreamFormat) -> Self {
        match format {
            StreamFormat::Hls => Self::Hls,
        }
    }
}

/// Where the playback URL comes from. `kind` picks the source; each kind has its own fields.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[schema(as = EndpointSource)]
pub(crate) enum SourceDto {
    /// The stored URL, used as is.
    Static {
        /// The playlist URL: `http` or `https`, no user name or password (credentials belong
        /// in an auth profile), no fragment, at most 4096 characters.
        url: String,
    },
}

impl SourceDto {
    pub(crate) fn into_domain(self) -> Result<EndpointSource, ValidationError> {
        match self {
            Self::Static { url } => {
                PlaybackUrl::parse(&url).map(|url| EndpointSource::Static { url })
            }
        }
    }
}

impl From<&EndpointSource> for SourceDto {
    fn from(source: &EndpointSource) -> Self {
        match source {
            EndpointSource::Static { url } => Self::Static {
                url: url.as_str().to_owned(),
            },
        }
    }
}

/// An endpoint created inside a new channel.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = NewEndpoint)]
pub(crate) struct EndpointInput {
    /// 1 to 100 characters, unique in the channel ignoring case (`primary`, `cdn-b`).
    name: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    format: StreamFormatDto,
    source: SourceDto,
    /// The auth profile whose credential every request carries. The URL's host must be one of
    /// the profile's allowed hosts.
    #[serde(default)]
    auth_profile_id: Option<Uuid>,
    /// Default: the standard built-in profile.
    #[serde(default)]
    probe_profile_id: Option<Uuid>,
    /// Default true. A disabled endpoint keeps its configuration but is not probed.
    #[serde(default = "enabled_by_default")]
    enabled: bool,
}

fn enabled_by_default() -> bool {
    true
}

impl EndpointInput {
    pub(crate) fn into_spec(self) -> Result<EndpointSpec, ValidationErrors> {
        spec(
            &self.name,
            self.labels,
            self.format,
            self.source,
            self.auth_profile_id,
            self.probe_profile_id,
            self.enabled,
        )
    }
}

fn spec(
    name: &str,
    labels: BTreeMap<String, String>,
    format: StreamFormatDto,
    source: SourceDto,
    auth_profile_id: Option<Uuid>,
    probe_profile_id: Option<Uuid>,
    enabled: bool,
) -> Result<EndpointSpec, ValidationErrors> {
    let mut v = Validator::default();
    let name = v.check(EndpointName::parse(name));
    let labels = v.check(labels_from(labels));
    let source = v.check(source.into_domain());
    v.finish(|| {
        Some(EndpointSpec {
            name: name?,
            labels: labels?,
            format: format.into(),
            source: source?,
            auth_profile_id: auth_profile_id.map(AuthProfileId::from_uuid),
            probe_profile_id: probe_profile_id.map(ProbeProfileId::from_uuid),
            enabled,
        })
    })
}

/// A new endpoint in an existing channel.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = CreateEndpoint)]
pub(crate) struct CreateEndpointRequest {
    channel_id: Uuid,
    /// 1 to 100 characters, unique in the channel ignoring case.
    name: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    format: StreamFormatDto,
    source: SourceDto,
    #[serde(default)]
    auth_profile_id: Option<Uuid>,
    /// Default: the standard built-in profile.
    #[serde(default)]
    probe_profile_id: Option<Uuid>,
    /// Default true.
    #[serde(default = "enabled_by_default")]
    enabled: bool,
}

/// The fields to change; a field left out stays as it is. An endpoint never moves to another
/// channel.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = UpdateEndpoint)]
pub(crate) struct UpdateEndpointRequest {
    /// The version you read.
    version: i64,
    name: Option<String>,
    /// Replaces every label.
    labels: Option<BTreeMap<String, String>>,
    source: Option<SourceDto>,
    /// Left out: unchanged. `null`: no auth profile.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<Uuid>, nullable)]
    auth_profile_id: Option<Option<Uuid>>,
    probe_profile_id: Option<Uuid>,
    enabled: Option<bool>,
}

impl UpdateEndpointRequest {
    fn into_command(self) -> Result<UpdateEndpoint, ValidationErrors> {
        let mut v = Validator::default();
        let name = self.name.map(|raw| v.check(EndpointName::parse(&raw)));
        let labels = self.labels.map(|raw| v.check(labels_from(raw)));
        let source = self.source.map(|raw| v.check(raw.into_domain()));
        let (version, auth, probe, enabled) = (
            self.version,
            self.auth_profile_id,
            self.probe_profile_id,
            self.enabled,
        );
        v.finish(|| {
            Some(UpdateEndpoint {
                version,
                changes: EndpointChanges {
                    name: match name {
                        Some(name) => Some(name?),
                        None => None,
                    },
                    labels: match labels {
                        Some(labels) => Some(labels?),
                        None => None,
                    },
                    source: match source {
                        Some(source) => Some(source?),
                        None => None,
                    },
                    auth_profile_id: auth.map(|id| id.map(AuthProfileId::from_uuid)),
                    probe_profile_id: probe.map(ProbeProfileId::from_uuid),
                    enabled,
                },
            })
        })
    }
}

/// One place a channel is watched from.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = Endpoint)]
pub(crate) struct EndpointResponse {
    id: Uuid,
    channel_id: Uuid,
    name: String,
    labels: BTreeMap<String, String>,
    format: StreamFormatDto,
    source: SourceDto,
    auth_profile_id: Option<Uuid>,
    probe_profile_id: Uuid,
    enabled: bool,
    /// Send it back with an update or delete; it moves on every change.
    version: i64,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    created_at: Timestamp,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    updated_at: Timestamp,
}

impl From<Endpoint> for EndpointResponse {
    fn from(endpoint: Endpoint) -> Self {
        Self {
            id: endpoint.id().as_uuid(),
            channel_id: endpoint.channel_id().as_uuid(),
            name: endpoint.name().as_str().to_owned(),
            labels: labels_to(endpoint.labels()),
            format: endpoint.format().into(),
            source: endpoint.source().into(),
            auth_profile_id: endpoint.auth_profile_id().map(|id| id.as_uuid()),
            probe_profile_id: endpoint.probe_profile_id().as_uuid(),
            enabled: endpoint.enabled(),
            version: endpoint.version(),
            created_at: endpoint.created_at(),
            updated_at: endpoint.updated_at(),
        }
    }
}

/// One page of endpoints, oldest first.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct EndpointPage {
    items: Vec<EndpointResponse>,
    /// Pass as `cursor` for the next page; null on the last page.
    next_cursor: Option<String>,
}

impl From<Page<Endpoint>> for EndpointPage {
    fn from(page: Page<Endpoint>) -> Self {
        Self {
            next_cursor: next_cursor(&page),
            items: page.items.into_iter().map(EndpointResponse::from).collect(),
        }
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct EndpointListParams {
    /// Only the endpoints of this channel.
    channel_id: Option<Uuid>,
    /// Only the endpoints that use this auth profile: the ones to point elsewhere before the
    /// profile can be deleted or its allowed hosts narrowed.
    auth_profile_id: Option<Uuid>,
    /// Label selector on the endpoints' own labels: comma-separated `key=value` terms that must
    /// all match.
    labels: Option<String>,
    /// Page size, 1 to 200. Default 50.
    limit: Option<u32>,
    /// The `next_cursor` of the previous page.
    cursor: Option<String>,
}

/// List endpoints, oldest first, filtered by channel, auth profile or labels.
#[utoipa::path(
    get,
    path = "/endpoints",
    tag = "endpoints",
    operation_id = "listEndpoints",
    params(EndpointListParams),
    responses((status = 200, description = "One page of endpoints", body = EndpointPage), ListProblems)
)]
pub(crate) async fn list_endpoints(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiQuery(params): ApiQuery<EndpointListParams>,
) -> Result<Json<EndpointPage>, ApiError> {
    let (labels, page) = selector_and_page(
        params.labels.as_deref(),
        params.limit,
        params.cursor.as_deref(),
    )?;
    let filter = EndpointFilter {
        channel: params.channel_id.map(ChannelId::from_uuid),
        auth_profile: params.auth_profile_id.map(AuthProfileId::from_uuid),
        labels,
    };
    let page = state.endpoints.list(&actor, &filter, page).await?;
    Ok(Json(page.into()))
}

/// Add an endpoint to a channel.
#[utoipa::path(
    post,
    path = "/endpoints",
    tag = "endpoints",
    operation_id = "createEndpoint",
    request_body = CreateEndpointRequest,
    responses(
        (status = 201, description = "Created; `Location` names it", body = EndpointResponse,
            headers(("Location" = String, description = "The endpoint's URL"))),
        CreateProblems
    )
)]
pub(crate) async fn create_endpoint(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsWrite>,
    ApiJson(body): ApiJson<CreateEndpointRequest>,
) -> Result<Response, ApiError> {
    let channel = ChannelId::from_uuid(body.channel_id);
    let spec = spec(
        &body.name,
        body.labels,
        body.format,
        body.source,
        body.auth_profile_id,
        body.probe_profile_id,
        body.enabled,
    )?;
    let endpoint = state.endpoints.create(&actor, channel, spec).await?;
    let location = format!("/api/v1/endpoints/{}", endpoint.id());
    Ok(created(&location, EndpointResponse::from(endpoint)))
}

/// One endpoint.
#[utoipa::path(
    get,
    path = "/endpoints/{id}",
    tag = "endpoints",
    operation_id = "getEndpoint",
    params(("id" = Uuid, Path, description = "Endpoint id")),
    responses((status = 200, description = "The endpoint", body = EndpointResponse), GetProblems)
)]
pub(crate) async fn get_endpoint(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<EndpointResponse>, ApiError> {
    let endpoint = state
        .endpoints
        .get(&actor, EndpointId::from_uuid(id))
        .await?;
    Ok(Json(endpoint.into()))
}

/// Change an endpoint. Send the version you read.
#[utoipa::path(
    patch,
    path = "/endpoints/{id}",
    tag = "endpoints",
    operation_id = "updateEndpoint",
    params(("id" = Uuid, Path, description = "Endpoint id")),
    request_body = UpdateEndpointRequest,
    responses((status = 200, description = "The endpoint as stored", body = EndpointResponse), UpdateProblems)
)]
pub(crate) async fn update_endpoint(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<UpdateEndpointRequest>,
) -> Result<Json<EndpointResponse>, ApiError> {
    let updated = state
        .endpoints
        .update(&actor, EndpointId::from_uuid(id), body.into_command()?)
        .await?;
    if let Some(reset) = &updated.memory_reset {
        // A new probe configuration: the endpoint reads unknown until it is measured again.
        crate::agent::record_memory_reset(reset, "config");
    }
    Ok(Json(updated.endpoint.into()))
}

/// Delete an endpoint. Its history is kept.
#[utoipa::path(
    delete,
    path = "/endpoints/{id}",
    tag = "endpoints",
    operation_id = "deleteEndpoint",
    params(("id" = Uuid, Path, description = "Endpoint id"), VersionParam),
    responses((status = 204, description = "Deleted"), DeleteProblems)
)]
pub(crate) async fn delete_endpoint(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(params): ApiQuery<VersionParam>,
) -> Result<StatusCode, ApiError> {
    state
        .endpoints
        .delete(&actor, EndpointId::from_uuid(id), params.version)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// A URL of an endpoint's request log, as the log shows it.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = FullUrlRequest)]
pub(crate) struct FullUrlRequest {
    /// The URL as recorded, with `REDACTED` where redaction hid a piece.
    url: String,
}

/// The URL with every redacted piece put back.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = FullUrl)]
pub(crate) struct FullUrlResponse {
    url: String,
}

/// The full URL of a request in this endpoint's request log: each piece redaction hid is put
/// back from the endpoint's own URL, at the same place, at view time. Records keep only the
/// redacted URL. A URL of another host, a redacted piece the endpoint's URL does not hold at
/// that place, or a query value the auth profile sets (its credential is write-only) is
/// refused with 422 on `url`, naming the part by position; nothing is guessed.
#[utoipa::path(
    post,
    path = "/endpoints/{id}/full-url",
    tag = "endpoints",
    operation_id = "fillEndpointUrl",
    params(("id" = Uuid, Path, description = "Endpoint id")),
    request_body = FullUrlRequest,
    responses((status = 200, description = "The URL filled back", body = FullUrlResponse), FullUrlProblems)
)]
pub(crate) async fn full_url(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ChannelsRead>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<FullUrlRequest>,
) -> Result<Json<FullUrlResponse>, ApiError> {
    let url = state
        .endpoint_urls
        .full_url(&actor, EndpointId::from_uuid(id), &body.url)
        .await?;
    Ok(Json(FullUrlResponse { url: url.into() }))
}
