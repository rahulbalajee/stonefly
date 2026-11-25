//! `/api/v1/agents`: the probe agents that registered for the tenant, live or not. Never any
//! token material.

use axum::Json;
use axum::extract::State;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stonefly_application::ports::{AgentRecord, Page};
use stonefly_domain::{ValidationErrors, Validator};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::{AgentsRead, Authorized};
use crate::error::ApiError;
use crate::extract::ApiQuery;
use crate::fields::{next_cursor, page_request};
use crate::problems::ListProblems;
use crate::state::AppState;

/// What an agent can probe.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = AgentCapabilities)]
pub(crate) struct CapabilitiesDto {
    /// Endpoint source kinds it resolves: `static`.
    source_kinds: Vec<String>,
    /// Auth profile credential kinds it can send: `static`.
    credential_kinds: Vec<String>,
    /// Stream formats it reads: `hls`.
    formats: Vec<String>,
}

/// A registered agent process. A restarted process registers as a new agent.
#[derive(Debug, Serialize, ToSchema)]
#[schema(as = Agent)]
pub(crate) struct AgentResponse {
    id: Uuid,
    name: String,
    region: String,
    /// The agent's build.
    version: String,
    protocol_version: u32,
    capabilities: CapabilitiesDto,
    /// RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    registered_at: Timestamp,
    /// Its newest poll, RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    last_seen_at: Timestamp,
    /// Seen within the liveness timeout and not deregistered: endpoints are assigned only to
    /// live agents.
    live: bool,
    /// When it said it was stopping, RFC 3339, UTC: from then on it is not live, and its
    /// endpoints move at the engine's next pass. Null while it runs, and for one that stopped
    /// without a word, which only `last_seen_at` tells.
    #[schema(value_type = Option<String>, format = DateTime)]
    deregistered_at: Option<Timestamp>,
    /// How far its clock is ahead of the server's (negative: behind), in milliseconds, as
    /// measured at its newest poll; null before the first measurement.
    clock_offset_ms: Option<i64>,
    /// Endpoints assigned to it now.
    assigned_endpoints: i64,
}

impl AgentResponse {
    fn new(agent: AgentRecord, live: bool) -> Self {
        let capabilities = &agent.capabilities;
        Self {
            id: agent.id.as_uuid(),
            name: agent.name.as_str().to_owned(),
            region: agent.region.as_str().to_owned(),
            version: agent.agent_version,
            protocol_version: agent.protocol_version,
            capabilities: CapabilitiesDto {
                source_kinds: capabilities
                    .source_kinds
                    .iter()
                    .map(|kind| kind.as_str().to_owned())
                    .collect(),
                credential_kinds: capabilities
                    .credential_kinds
                    .iter()
                    .map(|kind| kind.as_str().to_owned())
                    .collect(),
                formats: capabilities
                    .formats
                    .iter()
                    .map(|format| format.as_str().to_owned())
                    .collect(),
            },
            registered_at: agent.registered_at,
            last_seen_at: agent.last_seen_at,
            live,
            deregistered_at: agent.deregistered_at,
            clock_offset_ms: agent
                .clock_offset
                .and_then(|offset| i64::try_from(offset.as_millis()).ok()),
            assigned_endpoints: agent.assigned,
        }
    }
}

/// One page of agents, in registration order.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct AgentPage {
    /// When liveness was judged, RFC 3339, UTC.
    #[schema(value_type = String, format = DateTime)]
    as_of: Timestamp,
    items: Vec<AgentResponse>,
    /// Pass as `cursor` for the next page; null on the last page.
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct AgentListParams {
    /// `true`: only live agents; `false`: only those no longer seen or deregistered. Default:
    /// all.
    live: Option<bool>,
    /// Page size, 1 to 200. Default 50.
    limit: Option<u32>,
    /// The `next_cursor` of the previous page.
    cursor: Option<String>,
}

/// List the agents that registered for the tenant, with whether each is live.
#[utoipa::path(
    get,
    path = "/agents",
    tag = "agents",
    operation_id = "listAgents",
    params(AgentListParams),
    responses((status = 200, description = "One page of agents", body = AgentPage), ListProblems)
)]
pub(crate) async fn list_agents(
    State(state): State<AppState>,
    Authorized(actor, _): Authorized<AgentsRead>,
    ApiQuery(params): ApiQuery<AgentListParams>,
) -> Result<Json<AgentPage>, ApiError> {
    let mut v = Validator::default();
    let page = page_request(&mut v, params.limit, params.cursor.as_deref());
    let page = v
        .finish(|| page)
        .map_err(|errors: ValidationErrors| ApiError::from(errors))?;
    let (as_of, Page { items, next_after }) = state.agents.list(&actor, params.live, page).await?;
    let next = Page::<()> {
        items: Vec::new(),
        next_after,
    };
    Ok(Json(AgentPage {
        as_of,
        items: items
            .into_iter()
            .map(|(agent, live)| AgentResponse::new(agent, live))
            .collect(),
        next_cursor: next_cursor(&next),
    }))
}
