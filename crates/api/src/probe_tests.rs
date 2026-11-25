//! `/api/v1/probe-tests`: the Test button. A test of an endpoint definition runs on an agent
//! before anything is saved; the console polls for its result.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stonefly_application::agents::NewProbeTest;
use stonefly_application::ports::{ProbeTest, ProbeTestStatus};
use stonefly_domain::monitoring::AuthProfileId;
use stonefly_domain::{ValidationErrors, Validator};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::{Authorized, ProbeTestsRun};
use crate::endpoints::{SourceDto, StreamFormatDto};
use crate::error::ApiError;
use crate::extract::{ApiJson, ApiPath};
use crate::problems::{GetProblems, ProbeTestProblems};
use crate::records::{self, ProbeTestResultDto};
use crate::state::AppState;

/// Where a test is.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = ProbeTestStatus)]
pub(crate) enum ProbeTestStatusDto {
    /// Waiting for an agent.
    Pending,
    /// An agent is running it.
    Running,
    /// `result` holds what the agent found.
    Completed,
    /// No agent finished it in time.
    Expired,
}

impl From<ProbeTestStatus> for ProbeTestStatusDto {
    fn from(status: ProbeTestStatus) -> Self {
        match status {
            ProbeTestStatus::Pending => Self::Pending,
            ProbeTestStatus::Running => Self::Running,
            ProbeTestStatus::Completed => Self::Completed,
            ProbeTestStatus::Expired => Self::Expired,
        }
    }
}

/// A test of an endpoint definition.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = ProbeTest)]
pub(crate) struct ProbeTestResponse {
    id: Uuid,
    status: ProbeTestStatusDto,
    format: StreamFormatDto,
    source: SourceDto,
    auth_profile_id: Option<Uuid>,
    /// The agent that ran it.
    agent_id: Option<Uuid>,
    /// What the agent found, once `completed`: every request it made, and either its findings
    /// (the ladder, target duration, live or VOD, program date-time, encryption and
    /// diagnostics) or why it failed. Secret values of the auth profile are replaced by
    /// `REDACTED`.
    result: Option<ProbeTestResultDto>,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    created_at: Timestamp,
    #[schema(value_type = Option<String>, format = DateTime)]
    claimed_at: Option<Timestamp>,
    #[schema(value_type = Option<String>, format = DateTime)]
    completed_at: Option<Timestamp>,
    /// Without a result by then it expires.
    #[schema(value_type = String, format = DateTime)]
    expires_at: Timestamp,
}

impl From<ProbeTest> for ProbeTestResponse {
    fn from(test: ProbeTest) -> Self {
        Self {
            id: test.id,
            status: test.status.into(),
            format: test.format.into(),
            source: SourceDto::from(&test.source),
            auth_profile_id: test.auth_profile_id.map(|id| id.as_uuid()),
            agent_id: test.agent_id.map(|id| id.as_uuid()),
            result: test.result.and_then(records::probe_test_result),
            created_at: test.created_at,
            claimed_at: test.claimed_at,
            completed_at: test.completed_at,
            expires_at: test.expires_at,
        }
    }
}

/// What to test: the fields of an endpoint that decide how it is fetched.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = NewProbeTest)]
pub(crate) struct CreateProbeTestRequest {
    #[serde(default)]
    format: StreamFormatDto,
    source: SourceDto,
    /// The auth profile whose credential the test sends. The URL's host must be one of its
    /// allowed hosts.
    #[serde(default)]
    auth_profile_id: Option<Uuid>,
}

impl CreateProbeTestRequest {
    fn into_command(self) -> Result<NewProbeTest, ValidationErrors> {
        let mut v = Validator::default();
        let source = v.check(self.source.into_domain());
        let format = self.format.into();
        let auth_profile_id = self.auth_profile_id.map(AuthProfileId::from_uuid);
        v.finish(|| {
            Some(NewProbeTest {
                format,
                source: source?,
                auth_profile_id,
            })
        })
    }
}

/// Test a stream before saving it. An agent picks the test up within seconds; poll the
/// test's URL until it is `completed` or `expired` (after 30 seconds). A tenant may have 10
/// tests waiting or running at once.
#[utoipa::path(
    post,
    path = "/probe-tests",
    tag = "probe_tests",
    operation_id = "createProbeTest",
    request_body = CreateProbeTestRequest,
    responses(
        (status = 202, description = "Queued; `Location` names it", body = ProbeTestResponse,
            headers(("Location" = String, description = "The test's URL"))),
        ProbeTestProblems
    )
)]
pub(crate) async fn create_probe_test(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ProbeTestsRun>,
    ApiJson(body): ApiJson<CreateProbeTestRequest>,
) -> Result<Response, ApiError> {
    let test = state
        .probe_tests
        .create(&actor, body.into_command()?)
        .await?;
    let location = format!("/api/v1/probe-tests/{}", test.id);
    let mut response = (StatusCode::ACCEPTED, Json(ProbeTestResponse::from(test))).into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&location) {
        response
            .headers_mut()
            .insert(axum::http::header::LOCATION, value);
    }
    Ok(response)
}

/// A probe test and, once an agent has run it, its result. Only the user who started it, or an
/// administrator, can read it; to anyone else it is not found.
#[utoipa::path(
    get,
    path = "/probe-tests/{id}",
    tag = "probe_tests",
    operation_id = "getProbeTest",
    params(("id" = Uuid, Path, description = "Probe test id")),
    responses((status = 200, description = "The probe test", body = ProbeTestResponse), GetProblems)
)]
pub(crate) async fn get_probe_test(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<ProbeTestsRun>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<ProbeTestResponse>, ApiError> {
    let test = state.probe_tests.get(&actor, id).await?;
    Ok(Json(test.into()))
}
