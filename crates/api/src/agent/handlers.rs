//! The agent listener's handlers.

use std::time::Instant;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use jiff::SignedDuration;
use serde::Deserialize;
use stonefly_application::agents::Registration;
use stonefly_application::ingest::BatchInput;
use stonefly_domain::agents::{AgentId, AgentName};
use stonefly_protocol as protocol;
use uuid::Uuid;

use super::auth::AgentAuth;
use super::{AgentError, AgentState, convert};
use crate::error::ApiError;
use crate::extract::{ApiJson, ApiPath, ApiQuery};

/// `POST /agent/v1/register`.
pub(super) async fn register(
    State(state): State<AgentState>,
    AgentAuth(who): AgentAuth,
    ApiJson(request): ApiJson<protocol::RegisterRequest>,
) -> Result<Json<protocol::RegisterResponse>, AgentError> {
    if !protocol::SUPPORTED_VERSIONS.contains(&request.protocol_version) {
        return Err(AgentError::UnsupportedProtocol(request.protocol_version));
    }
    let name = AgentName::parse(&request.name).map_err(|err| ApiError::Validation(err.into()))?;
    if request.agent_version.is_empty() || request.agent_version.len() > 64 {
        return Err(
            ApiError::BadRequest("agent_version must be 1 to 64 characters".to_owned()).into(),
        );
    }
    let (capabilities, unknown) = request.capabilities.to_domain();
    if !unknown.is_empty() {
        // A newer agent: it registers with what this server knows.
        tracing::warn!(
            agent_id = %request.agent_id,
            unknown = ?unknown,
            "agent advertises kinds this server does not know; ignoring them"
        );
    }
    let agent_id = AgentId::from_uuid(request.agent_id);
    let registered = state
        .agents
        .register(
            &who,
            Registration {
                agent_id,
                name,
                agent_version: request.agent_version.clone(),
                protocol_version: request.protocol_version,
                capabilities,
            },
        )
        .await?;
    tracing::info!(
        agent_id = %agent_id,
        region = %registered.region,
        agent_version = %request.agent_version,
        "agent registered"
    );
    Ok(Json(protocol::RegisterResponse {
        agent_id: request.agent_id,
        region: registered.region.as_str().to_owned(),
        protocol_version: protocol::PROTOCOL_VERSION,
        server_time: registered.server_time,
        liveness_timeout: registered.liveness_timeout,
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct AssignmentsQuery {
    agent_id: Uuid,
    #[serde(default)]
    version: Option<String>,
    /// The agent's clock minus the server's, in milliseconds, as it last measured it.
    #[serde(default)]
    clock_offset_ms: Option<i64>,
}

/// `GET /agent/v1/assignments`: the long poll and heartbeat. Answers at once when the set
/// differs from `version` or a probe test waits, and otherwise when the hold expires.
pub(super) async fn assignments(
    State(state): State<AgentState>,
    AgentAuth(who): AgentAuth,
    ApiQuery(query): ApiQuery<AssignmentsQuery>,
) -> Result<Json<protocol::AssignmentsResponse>, AgentError> {
    let agent = AgentId::from_uuid(query.agent_id);
    let offset = query.clock_offset_ms.map(SignedDuration::from_millis);
    let started = Instant::now();
    let view = loop {
        let view = state
            .agents
            .poll(&who, agent, query.version.as_deref(), offset)
            .await?;
        if view.has_news() || started.elapsed() + state.long_poll.recheck > state.long_poll.hold {
            break view;
        }
        tokio::time::sleep(state.long_poll.recheck).await;
    };
    for (endpoint, reason) in &view.withheld {
        // The endpoint turns unknown once its reports stop; this says why.
        tracing::warn!(
            agent_id = %agent,
            endpoint_id = %endpoint,
            reason,
            "assignment withheld: its credential could not be opened"
        );
    }
    Ok(Json(protocol::AssignmentsResponse {
        version: view.version,
        server_time: view.server_time,
        assignments: view
            .assignments
            .as_ref()
            .map(|set| set.iter().map(convert::assignment).collect()),
        probe_tests: view.probe_tests.iter().map(convert::probe_test).collect(),
    }))
}

/// `POST /agent/v1/observations`.
pub(super) async fn observations(
    State(state): State<AgentState>,
    AgentAuth(who): AgentAuth,
    ApiJson(batch): ApiJson<protocol::ObservationBatch>,
) -> Result<Json<protocol::BatchReceipt>, AgentError> {
    let count = batch.observation_count();
    if count > protocol::MAX_OBSERVATIONS_PER_BATCH {
        return Err(AgentError::PayloadTooLarge(format!(
            "{count} observations in one batch; the most is {}: split it",
            protocol::MAX_OBSERVATIONS_PER_BATCH
        )));
    }
    let reports = batch
        .reports
        .iter()
        .map(|report| {
            convert::report(report).map_err(|reason| {
                AgentError::InvalidReport(format!("endpoint {}: {reason}", report.endpoint_id))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let outcome = state
        .ingest
        .ingest(
            &who,
            BatchInput {
                agent: AgentId::from_uuid(batch.agent_id),
                batch_id: batch.batch_id,
                reports,
            },
        )
        .await?;
    if outcome.refused_too_old > 0 || outcome.refused_too_new > 0 {
        tracing::warn!(
            agent_id = %batch.agent_id,
            too_old = outcome.refused_too_old,
            too_new = outcome.refused_too_new,
            "observations outside the time window dropped"
        );
    }
    let receipt = protocol::BatchReceipt {
        stored: outcome.stored.iter().map(|id| id.as_uuid()).collect(),
        duplicates: outcome.duplicates.iter().map(|id| id.as_uuid()).collect(),
        refused_too_old: outcome.refused_too_old,
        refused_too_new: outcome.refused_too_new,
    };
    if outcome.fenced.is_empty() {
        Ok(Json(receipt))
    } else {
        let fenced = outcome
            .fenced
            .iter()
            .map(|(endpoint, current)| protocol::FencedEndpoint {
                endpoint_id: endpoint.as_uuid(),
                current_generation: *current,
            })
            .collect();
        Err(AgentError::StaleGeneration(Box::new(
            protocol::StaleGeneration::new(fenced, receipt),
        )))
    }
}

/// `POST /agent/v1/probe-tests/{id}/result`. The agent is the one that claimed the test; its id
/// comes in the `agent_id` query parameter, as on the long poll.
pub(super) async fn probe_test_result(
    State(state): State<AgentState>,
    AgentAuth(who): AgentAuth,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(query): ApiQuery<AgentQuery>,
    ApiJson(result): ApiJson<protocol::ProbeTestResult>,
) -> Result<StatusCode, AgentError> {
    let stored = serde_json::to_value(&result).map_err(|_| ApiError::Internal)?;
    state
        .agents
        .complete_probe_test(&who, AgentId::from_uuid(query.agent_id), id, &stored)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub(super) struct AgentQuery {
    agent_id: Uuid,
}
