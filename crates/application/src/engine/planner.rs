//! Where each endpoint goes: the live agent of its tenant that can probe it and weighs most
//! for it (ADR 0013).

use stonefly_domain::agents::{Unsupported, rendezvous_owner};

use crate::ports::{AssignmentPlanner, LiveAgent, PlaceableEndpoint, Placement};

/// Rendezvous hashing over the capable live agents.
///
/// Phase 1 endpoints carry no regions, so every live agent of the endpoint's tenant is a
/// candidate whatever its region; Phase 7 narrows the candidates to the endpoint's regions and
/// places it once per region.
#[derive(Debug, Clone, Copy, Default)]
pub struct RendezvousPlanner;

/// The reason shown for a disabled or deleted endpoint.
pub const NOT_PROBED: &str = "not probed: the endpoint is disabled or deleted";
/// The reason shown when the tenant has no live agent at all.
pub const NO_LIVE_AGENT: &str = "no live agent";

impl AssignmentPlanner for RendezvousPlanner {
    fn place(&self, agents: &[LiveAgent], endpoint: &PlaceableEndpoint) -> Placement {
        if !endpoint.probed {
            return Placement::Nobody(NOT_PROBED.to_owned());
        }
        let mut tenant_agents = agents
            .iter()
            .filter(|agent| agent.tenant_id == endpoint.tenant_id)
            .peekable();
        if tenant_agents.peek().is_none() {
            return Placement::Nobody(NO_LIVE_AGENT.to_owned());
        }
        let mut first_missing: Option<Unsupported> = None;
        let capable: Vec<_> = tenant_agents
            .filter(
                |agent| match agent.capabilities.supports(&endpoint.requirements) {
                    Ok(()) => true,
                    Err(missing) => {
                        first_missing.get_or_insert(missing);
                        false
                    }
                },
            )
            .map(|agent| agent.id)
            .collect();
        match rendezvous_owner(endpoint.id, capable) {
            Some(agent) => Placement::Agent(agent),
            None => Placement::Nobody(
                first_missing.map_or_else(|| NO_LIVE_AGENT.to_owned(), |m| m.to_string()),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use stonefly_domain::agents::{AgentId, Capabilities, Region, Requirements};
    use stonefly_domain::identity::TenantId;
    use stonefly_domain::monitoring::{
        ChannelId, CredentialKind, EndpointId, SourceKind, StreamFormat,
    };
    use uuid::Uuid;

    use super::*;

    fn tenant(n: u128) -> TenantId {
        TenantId::from_uuid(Uuid::from_u128(n))
    }

    fn agent(n: u128, tenant_n: u128, capabilities: Capabilities) -> LiveAgent {
        LiveAgent {
            id: AgentId::from_uuid(Uuid::from_u128(n)),
            tenant_id: tenant(tenant_n),
            region: Region::parse("home").unwrap(),
            capabilities,
        }
    }

    fn endpoint(probed: bool, credential: Option<CredentialKind>) -> PlaceableEndpoint {
        PlaceableEndpoint {
            id: EndpointId::from_uuid(Uuid::from_u128(0xe1)),
            tenant_id: tenant(1),
            channel_id: ChannelId::from_uuid(Uuid::from_u128(0xc1)),
            probed,
            requirements: Requirements {
                source: SourceKind::Static,
                format: StreamFormat::Hls,
                credential,
            },
        }
    }

    #[test]
    fn a_disabled_endpoint_goes_nowhere() {
        let agents = [agent(1, 1, Capabilities::all())];
        assert_eq!(
            RendezvousPlanner.place(&agents, &endpoint(false, None)),
            Placement::Nobody(NOT_PROBED.to_owned())
        );
    }

    #[test]
    fn only_agents_of_the_endpoints_tenant_are_candidates() {
        let agents = [agent(1, 2, Capabilities::all())];
        assert_eq!(
            RendezvousPlanner.place(&agents, &endpoint(true, None)),
            Placement::Nobody(NO_LIVE_AGENT.to_owned())
        );
        let agents = [
            agent(1, 2, Capabilities::all()),
            agent(2, 1, Capabilities::all()),
        ];
        assert_eq!(
            RendezvousPlanner.place(&agents, &endpoint(true, None)),
            Placement::Agent(AgentId::from_uuid(Uuid::from_u128(2)))
        );
    }

    #[test]
    fn an_endpoint_no_agent_can_probe_names_the_kind_missing() {
        let mut without_credentials = Capabilities::all();
        without_credentials.credential_kinds.clear();
        let agents = [agent(1, 1, without_credentials)];
        assert_eq!(
            RendezvousPlanner.place(&agents, &endpoint(true, Some(CredentialKind::Static))),
            Placement::Nobody("no agent supports credential kind static".to_owned())
        );
        assert_eq!(
            RendezvousPlanner.place(&agents, &endpoint(true, None)),
            Placement::Agent(AgentId::from_uuid(Uuid::from_u128(1)))
        );
    }
}
