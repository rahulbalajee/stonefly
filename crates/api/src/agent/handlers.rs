//! The agent listener's handlers.

use std::time::Instant;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use jiff::SignedDuration;
use serde::Deserialize;
use stonefly_application::agents::{PollView, RegisterAnswer, Registration};
use stonefly_application::ingest::BatchInput;
use stonefly_application::ports::MemoryReset;
use stonefly_domain::ValidationError;
use stonefly_domain::agents::{AgentId, AgentName};
use stonefly_domain::probe::EndpointState;
use stonefly_protocol as protocol;
use uuid::Uuid;

use super::auth::AgentAuth;
use super::batch::BatchJson;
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
            token_id = %who.token_id,
            name = %name,
            unknown = ?unknown,
            "agent advertises kinds this server does not know; ignoring them"
        );
    }
    let answer = state
        .agents
        .register(
            &who,
            Registration {
                name,
                agent_version: request.agent_version.clone(),
                protocol_version: request.protocol_version,
                capabilities,
            },
        )
        .await?;
    let registered = match answer {
        RegisterAnswer::Registered(registered) => registered,
        RegisterAnswer::AtCapacity { max } => {
            tracing::warn!(
                token_id = %who.token_id,
                max,
                "agent registration refused: the token has as many live agents as allowed"
            );
            return Err(AgentError::TooManyAgents(format!(
                "this agent token already has {max} live agents, the most allowed \
                 (STONEFLY_AGENT_MAX_PER_TOKEN); retry after the liveness timeout, once an agent \
                 that stopped has aged out"
            )));
        }
        RegisterAnswer::Revoked => return Err(AgentError::Unauthenticated),
    };
    tracing::info!(
        agent_id = %registered.agent_id,
        region = %registered.region,
        agent_version = %request.agent_version,
        "agent registered"
    );
    Ok(Json(protocol::RegisterResponse {
        agent_id: registered.agent_id.as_uuid(),
        region: registered.region.as_str().to_owned(),
        protocol_version: protocol::PROTOCOL_VERSION,
        server_time: registered.server_time,
        liveness_timeout: registered.liveness_timeout,
    }))
}

/// `POST /agent/v1/deregister`: the agent stops and hands its endpoints over at the engine's
/// next pass instead of one liveness timeout after its last request (ADR 0013). 204 every
/// time, a repeat included; 404 `unknown_agent` for an id no agent of this token has.
pub(super) async fn deregister(
    State(state): State<AgentState>,
    AgentAuth(who): AgentAuth,
    ApiJson(request): ApiJson<protocol::DeregisterRequest>,
) -> Result<StatusCode, AgentError> {
    let agent = AgentId::from_uuid(request.agent_id);
    state.agents.deregister(&who, agent).await?;
    tracing::info!(
        agent_id = %agent,
        "agent deregistered: its endpoints move at the engine's next pass"
    );
    Ok(StatusCode::NO_CONTENT)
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
    if offset
        .is_some_and(|offset| offset.unsigned_abs() > protocol::MAX_CLOCK_OFFSET.unsigned_abs())
    {
        // Stored on the agent and shown in the console: bounded as a report's offset is.
        return Err(ApiError::Validation(
            ValidationError::new(
                "clock_offset_ms",
                "must be within 24 hours of the server's clock either way",
            )
            .into(),
        )
        .into());
    }
    let started = Instant::now();
    // The arrival is the heartbeat; the rechecks are not (ADR 0013), so an agent that stops
    // polling is dead one liveness timeout after its last request, however long a hold.
    let mut view = state
        .agents
        .poll(&who, agent, query.version.as_deref(), offset)
        .await?;
    // Every look is recorded before a recheck replaces it: a look that withholds an assignment
    // or fails a probe test can still have no news (an agent already in step), and the hold
    // would otherwise drop what it did unlogged and uncounted. Each failure is in one look
    // only (a failed test is completed, and a recheck does not reopen what the agent's version
    // says was withheld), so each is recorded once.
    record_unopened(agent, &view);
    while !view.has_news() && started.elapsed() + state.long_poll.recheck <= state.long_poll.hold {
        tokio::select! {
            // Shutting down: answer now with the unchanged version, and the agent polls again
            // (another replica, or this one restarted) instead of holding up the shutdown.
            () = state.shutdown.cancelled() => break,
            () = tokio::time::sleep(state.long_poll.recheck) => {}
        }
        view = state
            .agents
            .recheck(&who, agent, query.version.as_deref())
            .await?
            .ok_or(AgentError::Unauthenticated)?;
        record_unopened(agent, &view);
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

/// Logs and counts what one look could not hand out because a credential did not open: the
/// assignments it withheld and the probe tests it failed. Never the value.
fn record_unopened(agent: AgentId, view: &PollView) {
    for (endpoint, reason) in &view.withheld {
        // The endpoint turns unknown once its reports stop; this says why.
        tracing::warn!(
            agent_id = %agent,
            endpoint_id = %endpoint,
            reason,
            "assignment withheld: its credential could not be opened"
        );
        // stonefly_assignment_, never stonefly_agent_: that prefix is the agent binary's.
        metrics::counter!(
            "stonefly_assignment_credentials_withheld_total",
            "kind" => "assignment"
        )
        .increment(1);
    }
    for failed in &view.failed_probe_tests {
        tracing::warn!(
            agent_id = %agent,
            probe_test_id = %failed.id,
            auth_profile_id = ?failed.auth_profile.map(|id| id.as_uuid()),
            reason = %failed.reason,
            "probe test failed: its credential could not be opened"
        );
        metrics::counter!(
            "stonefly_assignment_credentials_withheld_total",
            "kind" => "probe_test"
        )
        .increment(1);
    }
}

/// `POST /agent/v1/observations`.
pub(super) async fn observations(
    State(state): State<AgentState>,
    AgentAuth(who): AgentAuth,
    BatchJson(batch): BatchJson,
) -> Result<Json<protocol::BatchReceipt>, AgentError> {
    let count = batch.observation_count();
    if count > protocol::MAX_OBSERVATIONS_PER_BATCH {
        return Err(AgentError::PayloadTooLarge(format!(
            "{count} observations in one batch; the most is {}: split it",
            protocol::MAX_OBSERVATIONS_PER_BATCH
        )));
    }
    batch
        .check_endpoints()
        .map_err(|err| AgentError::InvalidReport(err.to_string()))?;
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
    for reset in &outcome.memory_resets {
        record_memory_reset(reset, "ingest");
    }
    if !outcome.records_withheld.is_empty() {
        // Their credential could not be opened to scrub them: status and counts were stored,
        // the records that could carry a secret value were not (ADR 0015).
        tracing::warn!(
            agent_id = %batch.agent_id,
            endpoints = outcome.records_withheld.len(),
            "observations stored without their records: the endpoint's credential did not open"
        );
        metrics::counter!("stonefly_ingest_records_withheld_total")
            .increment(u64::try_from(outcome.records_withheld.len()).unwrap_or(u64::MAX));
    }
    if outcome.refused_too_old > 0 || outcome.refused_too_new > 0 {
        tracing::warn!(
            agent_id = %batch.agent_id,
            too_old = outcome.refused_too_old,
            too_new = outcome.refused_too_new,
            "observations outside the time window dropped"
        );
    }
    if !outcome.newer_format.is_empty() {
        // A rollout: a newer build judges these endpoints. Retried, the batch can reach one of
        // its replicas; what was stored here is then recognised as a duplicate.
        for (endpoint, stored_format) in &outcome.newer_format {
            tracing::warn!(
                agent_id = %batch.agent_id,
                endpoint_id = %endpoint,
                stored_format,
                current_format = EndpointState::MEMORY_FORMAT,
                "report refused for a retry: a newer build is judging this endpoint"
            );
        }
        metrics::counter!("stonefly_state_newer_format_refusals_total")
            .increment(u64::try_from(outcome.newer_format.len()).unwrap_or(u64::MAX));
        return Err(ApiError::Unavailable.into());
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

/// Logs and counts an endpoint whose stored memory was set aside (ADR 0015). Each one cuts a
/// status history short: the endpoint reads unknown until its checks have measured afresh. A
/// burst after a deploy is the expected cost of a raised `MEMORY_FORMAT`; any other is a
/// rollout mixing builds, or a change of the stored form that kept the number.
pub fn record_memory_reset(reset: &MemoryReset, source: &'static str) {
    tracing::warn!(
        endpoint_id = %reset.endpoint,
        stored_format = reset.stored_format,
        memory_format = EndpointState::MEMORY_FORMAT,
        cause = reset.cause.as_str(),
        source,
        "stored probe state set aside: the endpoint measures afresh"
    );
    metrics::counter!(
        "stonefly_state_memory_resets_total",
        "cause" => reset.cause.as_str(),
        "source" => source
    )
    .increment(1);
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
