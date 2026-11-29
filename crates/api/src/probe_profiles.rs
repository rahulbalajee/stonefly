//! `/api/v1/probe-profiles`: how much of a stream is fetched. The built-ins, read-only.

use axum::Json;
use axum::extract::State;
use serde::Serialize;
use stonefly_domain::monitoring::{NamedProbeProfile, ProbeProfileId};
use stonefly_domain::probe::{ProfileKind, RenditionSelection, SegmentSampling};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::Authenticated;
use crate::error::ApiError;
use crate::extract::ApiPath;
use crate::problems::GetProblems;
use crate::state::AppState;

/// The rule profile a probe profile is built on.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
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
    kind: ProfileKindDto,
    /// Built-ins are shared by every tenant and cannot be changed.
    builtin: bool,
    renditions: RenditionSelectionDto,
    segment_sampling: SegmentSamplingDto,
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
        }
    }
}

/// The probe profiles an endpoint can select: the three built-ins, lightest first.
#[utoipa::path(
    get,
    path = "/probe-profiles",
    tag = "probe_profiles",
    operation_id = "listProbeProfiles",
    responses((status = 200, description = "Every probe profile", body = Vec<ProbeProfileResponse>), GetProblems)
)]
pub(crate) async fn list_probe_profiles(
    State(state): State<AppState>,
    Authenticated(actor): Authenticated,
) -> Result<Json<Vec<ProbeProfileResponse>>, ApiError> {
    let profiles = state.probe_profiles.list(&actor).await?;
    Ok(Json(profiles.into_iter().map(Into::into).collect()))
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
