//! `/api/v1/probe-profiles`: how much of a stream is fetched and how its findings are judged.
//! The built-ins are shared and read-only; a tenant's own profile uses one built-in kind's
//! probing and its own check severities. `/api/v1/check-kinds` lists what those severities
//! can name.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use stonefly_application::monitoring::{CreateProbeProfile, UpdateProbeProfile};
use stonefly_application::ports::Page;
use stonefly_domain::monitoring::{
    NamedProbeProfile, ProbeProfileDescription, ProbeProfileId, ProbeProfileName,
    parse_check_severities,
};
use stonefly_domain::probe::{
    CheckKind, CheckSeverities, ProfileKind, RenditionSelection, SegmentSampling,
};
use stonefly_domain::{ValidationError, ValidationErrors, Validator};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::{Authenticated, Authorized, ProbeProfilesWrite};
use crate::channels::created;
use crate::error::ApiError;
use crate::extract::{ApiJson, ApiPath, ApiQuery};
use crate::fields::{VersionParam, next_cursor, page_request};
use crate::problems::{CreateProblems, DeleteProblems, GetProblems, ListProblems, UpdateProblems};
use crate::state::AppState;
use crate::status::SeverityDto;

/// The rule profile a probe profile is built on: the built-in whose probing it uses.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = ProbeProfileKind)]
pub(crate) enum ProfileKindDto {
    Light,
    Standard,
    Full,
}

impl From<ProfileKind> for ProfileKindDto {
    fn from(kind: ProfileKind) -> Self {
        match kind {
            ProfileKind::Light => Self::Light,
            ProfileKind::Standard => Self::Standard,
            ProfileKind::Full => Self::Full,
        }
    }
}

impl From<ProfileKindDto> for ProfileKind {
    fn from(kind: ProfileKindDto) -> Self {
        match kind {
            ProfileKindDto::Light => Self::Light,
            ProfileKindDto::Standard => Self::Standard,
            ProfileKindDto::Full => Self::Full,
        }
    }
}

/// Which renditions an agent reloads.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = RenditionSelection)]
pub(crate) enum RenditionSelectionDto {
    /// The highest and the lowest bandwidth.
    TopAndBottom,
    All,
}

/// Which segments an agent downloads and times.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
#[schema(as = SegmentSampling)]
pub(crate) enum SegmentSamplingDto {
    /// The newest segment of the lowest rendition, at this interval.
    LowestEvery { interval_seconds: i64 },
    /// The newest segment of each rendition at this interval, staggered.
    EachRenditionEvery { interval_seconds: i64 },
    /// Every new segment of every rendition.
    EveryNewSegment,
}

/// A probe profile an endpoint can select.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = ProbeProfile)]
pub(crate) struct ProbeProfileResponse {
    id: Uuid,
    name: String,
    description: String,
    /// The built-in whose probing it uses. Fixed once created.
    kind: ProfileKindDto,
    /// Built-ins are shared by every tenant and cannot be changed.
    builtin: bool,
    renditions: RenditionSelectionDto,
    segment_sampling: SegmentSamplingDto,
    /// Send it back with an update or delete; it moves on every change.
    version: i64,
    /// The check kinds judged other than by their default severity (see `listCheckKinds`),
    /// each to the severity its findings carry. Empty for the built-ins.
    #[schema(value_type = BTreeMap<String, SeverityDto>)]
    check_severities: BTreeMap<&'static str, SeverityDto>,
}

impl From<NamedProbeProfile> for ProbeProfileResponse {
    fn from(named: NamedProbeProfile) -> Self {
        let profile = named.profile();
        Self {
            id: named.id().as_uuid(),
            name: named.name().as_str().to_owned(),
            description: named.description().as_str().to_owned(),
            kind: named.kind().into(),
            builtin: named.is_builtin(),
            renditions: match profile.renditions {
                RenditionSelection::TopAndBottom => RenditionSelectionDto::TopAndBottom,
                RenditionSelection::All => RenditionSelectionDto::All,
            },
            segment_sampling: match profile.sampling {
                SegmentSampling::LowestEvery(every) => SegmentSamplingDto::LowestEvery {
                    interval_seconds: every.as_secs(),
                },
                SegmentSampling::EachRenditionEvery(every) => {
                    SegmentSamplingDto::EachRenditionEvery {
                        interval_seconds: every.as_secs(),
                    }
                }
                SegmentSampling::EveryNewSegment => SegmentSamplingDto::EveryNewSegment,
            },
            version: named.version(),
            check_severities: named
                .check_severities()
                .overrides()
                .iter()
                .map(|(kind, severity)| (kind.as_str(), (*severity).into()))
                .collect(),
        }
    }
}

/// One page of probe profiles: the built-ins first, then the tenant's own, oldest first.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ProbeProfilePage {
    items: Vec<ProbeProfileResponse>,
    /// Pass as `cursor` for the next page; null on the last page.
    next_cursor: Option<String>,
}

impl From<Page<NamedProbeProfile>> for ProbeProfilePage {
    fn from(page: Page<NamedProbeProfile>) -> Self {
        Self {
            next_cursor: next_cursor(&page),
            items: page
                .items
                .into_iter()
                .map(ProbeProfileResponse::from)
                .collect(),
        }
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct ProbeProfileListParams {
    /// Page size, 1 to 200. Default 50.
    limit: Option<u32>,
    /// The `next_cursor` of the previous page.
    cursor: Option<String>,
}

/// Check severities as sent: each kind's name to a severity. A name that is no check kind is
/// a field error, never quoted back.
fn severities(sent: &BTreeMap<String, SeverityDto>) -> Result<CheckSeverities, ValidationError> {
    parse_check_severities(
        sent.iter()
            .map(|(kind, severity)| (kind.as_str(), (*severity).into())),
    )
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = CreateProbeProfile)]
pub(crate) struct CreateProbeProfileRequest {
    /// 1 to 100 characters, unique among the tenant's profiles and the built-ins, ignoring
    /// case.
    name: String,
    /// Up to 500 characters on one line. Empty when left out.
    #[serde(default)]
    description: String,
    /// The built-in whose probing it uses: which renditions and segments agents fetch. Fixed
    /// once created.
    kind: ProfileKindDto,
    /// Check kind (see `listCheckKinds`) to the severity its findings should carry. A kind left
    /// out keeps its default; an entry equal to the default is dropped, not refused.
    #[serde(default)]
    #[schema(value_type = BTreeMap<String, SeverityDto>)]
    check_severities: BTreeMap<String, SeverityDto>,
}

impl CreateProbeProfileRequest {
    fn into_command(self) -> Result<CreateProbeProfile, ValidationErrors> {
        let mut v = Validator::default();
        let name = v.check(ProbeProfileName::parse(&self.name));
        let description = v.check(ProbeProfileDescription::parse(&self.description));
        let check_severities = v.check(severities(&self.check_severities));
        v.finish(|| {
            Some(CreateProbeProfile {
                name: name?,
                description: description?,
                kind: self.kind.into(),
                check_severities: check_severities?,
            })
        })
    }
}

/// The fields to change; a field left out stays as it is. There is no `kind`: it is fixed
/// once created, so an update changes how endpoints are judged and never what is fetched.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = UpdateProbeProfile)]
pub(crate) struct UpdateProbeProfileRequest {
    /// The version you read.
    version: i64,
    name: Option<String>,
    description: Option<String>,
    /// Replaces every override; `{}` puts every kind back to its default. Demoting a check
    /// that makes a stream down is allowed, and the audit log records it.
    #[schema(value_type = Option<BTreeMap<String, SeverityDto>>)]
    check_severities: Option<BTreeMap<String, SeverityDto>>,
}

impl UpdateProbeProfileRequest {
    fn into_command(self) -> Result<UpdateProbeProfile, ValidationErrors> {
        let mut v = Validator::default();
        let name = self.name.map(|raw| v.check(ProbeProfileName::parse(&raw)));
        let description = self
            .description
            .map(|raw| v.check(ProbeProfileDescription::parse(&raw)));
        let check_severities = self.check_severities.map(|raw| v.check(severities(&raw)));
        let version = self.version;
        v.finish(|| {
            Some(UpdateProbeProfile {
                version,
                name: match name {
                    Some(name) => Some(name?),
                    None => None,
                },
                description: match description {
                    Some(description) => Some(description?),
                    None => None,
                },
                check_severities: match check_severities {
                    Some(severities) => Some(severities?),
                    None => None,
                },
            })
        })
    }
}

/// A check kind a probe profile's `check_severities` can name.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = CheckKindInfo)]
pub(crate) struct CheckKindInfoResponse {
    /// The name `check_severities` and a status's `checks[].kind` use.
    kind: &'static str,
    /// What its findings do when no probe profile says otherwise.
    default_severity: SeverityDto,
    /// What it looks for, in plain words.
    description: &'static str,
}

impl From<CheckKind> for CheckKindInfoResponse {
    fn from(kind: CheckKind) -> Self {
        Self {
            kind: kind.as_str(),
            default_severity: kind.default_severity().into(),
            description: kind.description(),
        }
    }
}

/// The probe profiles an endpoint can select: the three built-ins, lightest first, then the
/// tenant's own, oldest first. Paged like the other lists; the built-ins open the first page.
#[utoipa::path(
    get,
    path = "/probe-profiles",
    tag = "probe_profiles",
    operation_id = "listProbeProfiles",
    params(ProbeProfileListParams),
    responses((status = 200, description = "One page of probe profiles", body = ProbeProfilePage), ListProblems)
)]
pub(crate) async fn list_probe_profiles(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiQuery(params): ApiQuery<ProbeProfileListParams>,
) -> Result<Json<ProbeProfilePage>, ApiError> {
    let mut v = Validator::default();
    let page = page_request(&mut v, params.limit, params.cursor.as_deref());
    let page = v.finish(|| page)?;
    let page = state.probe_profiles.list(&actor, page).await?;
    Ok(Json(page.into()))
}

/// Create a probe profile of the tenant's own: a built-in kind's probing, judged by its own
/// check severities.
#[utoipa::path(
    post,
    path = "/probe-profiles",
    tag = "probe_profiles",
    operation_id = "createProbeProfile",
    request_body = CreateProbeProfileRequest,
    responses(
        (status = 201, description = "Created; `Location` names it", body = ProbeProfileResponse,
            headers(("Location" = String, description = "The probe profile's URL"))),
        CreateProblems
    )
)]
pub(crate) async fn create_probe_profile(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ProbeProfilesWrite>,
    ApiJson(body): ApiJson<CreateProbeProfileRequest>,
) -> Result<Response, ApiError> {
    let profile = state
        .probe_profiles
        .create(&actor, body.into_command()?)
        .await?;
    let location = format!("/api/v1/probe-profiles/{}", profile.id().as_uuid());
    Ok(created(&location, ProbeProfileResponse::from(profile)))
}

/// One probe profile.
#[utoipa::path(
    get,
    path = "/probe-profiles/{id}",
    tag = "probe_profiles",
    operation_id = "getProbeProfile",
    params(("id" = Uuid, Path, description = "Probe profile id")),
    responses((status = 200, description = "The probe profile", body = ProbeProfileResponse), GetProblems)
)]
pub(crate) async fn get_probe_profile(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<ProbeProfileResponse>, ApiError> {
    let profile = state
        .probe_profiles
        .get(&actor, ProbeProfileId::from_uuid(id))
        .await?;
    Ok(Json(profile.into()))
}

/// Change a probe profile's name, description or check severities. Send the version you read.
/// Its endpoints are judged by the new severities from their next report on; their probing
/// does not restart. A built-in is 409.
#[utoipa::path(
    patch,
    path = "/probe-profiles/{id}",
    tag = "probe_profiles",
    operation_id = "updateProbeProfile",
    params(("id" = Uuid, Path, description = "Probe profile id")),
    request_body = UpdateProbeProfileRequest,
    responses((status = 200, description = "The probe profile as stored", body = ProbeProfileResponse), UpdateProblems)
)]
pub(crate) async fn update_probe_profile(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ProbeProfilesWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<UpdateProbeProfileRequest>,
) -> Result<Json<ProbeProfileResponse>, ApiError> {
    let profile = state
        .probe_profiles
        .update(&actor, ProbeProfileId::from_uuid(id), body.into_command()?)
        .await?;
    Ok(Json(profile.into()))
}

/// Delete a probe profile of the tenant's own. Refused with 409 while an endpoint uses it, and
/// for a built-in.
#[utoipa::path(
    delete,
    path = "/probe-profiles/{id}",
    tag = "probe_profiles",
    operation_id = "deleteProbeProfile",
    params(("id" = Uuid, Path, description = "Probe profile id"), VersionParam),
    responses((status = 204, description = "Deleted"), DeleteProblems)
)]
pub(crate) async fn delete_probe_profile(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ProbeProfilesWrite>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(params): ApiQuery<VersionParam>,
) -> Result<StatusCode, ApiError> {
    state
        .probe_profiles
        .delete(&actor, ProbeProfileId::from_uuid(id), params.version)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Every check kind, with its default severity and what it looks for: what a probe profile's
/// `check_severities` can name. In the order a status reason is chosen.
#[utoipa::path(
    get,
    path = "/check-kinds",
    tag = "probe_profiles",
    operation_id = "listCheckKinds",
    responses((status = 200, description = "Every check kind", body = Vec<CheckKindInfoResponse>), GetProblems)
)]
pub(crate) async fn list_check_kinds(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
) -> Result<Json<Vec<CheckKindInfoResponse>>, ApiError> {
    let kinds = state.probe_profiles.check_kinds(&actor)?;
    Ok(Json(kinds.iter().copied().map(Into::into).collect()))
}
