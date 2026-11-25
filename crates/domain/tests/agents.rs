//! Rendezvous assignment: which live agent probes an endpoint.
//!
//! The engine recomputes ownership every two seconds from the live agents alone, on whichever
//! replica takes the turn, so the rule must be a pure function of the agent and endpoint ids,
//! stable across processes and releases, and must move as few endpoints as possible when an
//! agent comes or goes.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::collections::BTreeMap;

use proptest::prelude::*;
use stonefly_domain::agents::{
    AGENT_TOKEN_PREFIX, AgentId, has_agent_token_form, rendezvous_owner, rendezvous_weight,
};
use stonefly_domain::monitoring::EndpointId;
use uuid::Uuid;

fn agent(n: u128) -> AgentId {
    AgentId::from_uuid(Uuid::from_u128(n))
}

fn endpoint(n: u128) -> EndpointId {
    EndpointId::from_uuid(Uuid::from_u128(n))
}

fn owners(endpoints: &[EndpointId], agents: &[AgentId]) -> BTreeMap<EndpointId, AgentId> {
    endpoints
        .iter()
        .map(|e| (*e, rendezvous_owner(*e, agents.iter().copied()).unwrap()))
        .collect()
}

/// The weights are part of the stored state's meaning (every replica and every release must
/// agree on an owner), so their values are pinned: changing the function moves every endpoint
/// at once on upgrade and must be a deliberate decision. The expected values were computed by
/// a separate implementation of the same function (Python), not read back from this one.
#[test]
fn weights_are_pinned() {
    assert_eq!(
        rendezvous_weight(agent(1), endpoint(1)),
        0xe904_cfcc_463c_34ae
    );
    assert_eq!(
        rendezvous_weight(agent(1), endpoint(2)),
        0xae4c_443b_8509_0753
    );
    assert_eq!(
        rendezvous_weight(agent(2), endpoint(1)),
        0x7893_66d9_04d1_dced
    );
}

#[test]
fn no_agents_means_no_owner() {
    assert_eq!(rendezvous_owner(endpoint(1), std::iter::empty()), None);
}

#[test]
fn the_owner_does_not_depend_on_the_order_agents_are_listed_in() {
    let agents: Vec<_> = (1..=5).map(agent).collect();
    let mut reversed = agents.clone();
    reversed.reverse();
    for n in 1..200 {
        assert_eq!(
            rendezvous_owner(endpoint(n), agents.iter().copied()),
            rendezvous_owner(endpoint(n), reversed.iter().copied()),
        );
    }
}

#[test]
fn endpoints_spread_over_the_agents() {
    let agents: Vec<_> = (1..=4).map(|n| agent(0x1000 + n)).collect();
    let endpoints: Vec<_> = (1..=4000)
        .map(|n| endpoint(0x0190_0000_0000_7000_8000_0000_0000_0000 + n))
        .collect();
    let mut counts: BTreeMap<AgentId, usize> = BTreeMap::new();
    for owner in owners(&endpoints, &agents).values() {
        *counts.entry(*owner).or_default() += 1;
    }
    for (agent, count) in counts {
        // 1,000 each on average; a fair split stays well inside 15%.
        assert!((850..=1150).contains(&count), "{agent}: {count}");
    }
}

proptest! {
    #[test]
    fn removing_an_agent_moves_only_its_own_endpoints(
        agent_ids in prop::collection::btree_set(any::<u128>(), 2..8),
        endpoint_ids in prop::collection::btree_set(any::<u128>(), 1..200),
        dead_index in any::<prop::sample::Index>(),
    ) {
        let agents: Vec<_> = agent_ids.into_iter().map(agent).collect();
        let endpoints: Vec<_> = endpoint_ids.into_iter().map(endpoint).collect();
        let dead = agents[dead_index.index(agents.len())];
        let survivors: Vec<_> = agents.iter().copied().filter(|a| *a != dead).collect();

        let before = owners(&endpoints, &agents);
        let after = owners(&endpoints, &survivors);
        for endpoint in &endpoints {
            if before[endpoint] == dead {
                prop_assert_ne!(after[endpoint], dead);
            } else {
                prop_assert_eq!(after[endpoint], before[endpoint]);
            }
        }
    }

    #[test]
    fn adding_an_agent_moves_endpoints_only_to_it(
        agent_ids in prop::collection::btree_set(any::<u128>(), 2..8),
        endpoint_ids in prop::collection::btree_set(any::<u128>(), 1..200),
    ) {
        let mut agents: Vec<_> = agent_ids.into_iter().map(agent).collect();
        let newcomer = agents.pop().unwrap();
        let endpoints: Vec<_> = endpoint_ids.into_iter().map(endpoint).collect();
        let before = owners(&endpoints, &agents);
        agents.push(newcomer);
        let after = owners(&endpoints, &agents);
        for endpoint in &endpoints {
            prop_assert!(after[endpoint] == before[endpoint] || after[endpoint] == newcomer);
        }
    }
}

// --- the agent token's form --------------------------------------------------------------------

/// `sfa_` and 64 lowercase hexadecimal characters, nothing else: the form secret scanners match
/// (`sfa_[0-9a-f]{64}`), and the only one the agent listener looks up.
#[test]
fn an_agent_token_is_sfa_and_64_lowercase_hex_characters() {
    let hex = "0123456789abcdef".repeat(4);
    let token = format!("{AGENT_TOKEN_PREFIX}{hex}");
    assert_eq!(AGENT_TOKEN_PREFIX, "sfa_");
    assert!(has_agent_token_form(&token));
    assert!(has_agent_token_form(&format!("sfa_{}", "f".repeat(64))));

    let refused = [
        String::new(),
        "sfa_".to_owned(),
        // No prefix, or another one.
        hex.clone(),
        format!("SFA_{hex}"),
        format!("sfb_{hex}"),
        format!("sfa-{hex}"),
        // One character short or long.
        format!("sfa_{}", &hex[1..]),
        format!("sfa_{hex}0"),
        // Uppercase or not hexadecimal.
        format!("sfa_{}", hex.to_uppercase()),
        format!("sfa_{}g", &hex[1..]),
        // Whitespace is the transport's to trim, never part of a token.
        format!("sfa_{} ", &hex[1..]),
        // Non-ASCII that is 64 bytes long but not 64 characters.
        format!("sfa_{}\u{e9}", &hex[2..]),
    ];
    for candidate in refused {
        assert!(!has_agent_token_form(&candidate), "{candidate:?}");
    }
}
