//! Agent-facing services against in-memory fakes: tokens shown once and resolved by hash,
//! registration bound to the token, the assignment set and its version, credentials opened only
//! here, ingestion's time window, fencing and heartbeat, probe tests and the console's agent
//! list with their permissions.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use jiff::{SignedDuration, Timestamp};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use stonefly_application::AppError;
use stonefly_application::agents::{
    AgentDirectory, AgentPrincipal, AgentService, AgentSettings, AgentTokenService, NewProbeTest,
    ProbeTestService, RegisterAnswer, Registered, Registration,
};
use stonefly_application::ingest::{
    BatchInput, BatchOutcome, IngestService, IngestWindow, judge_report,
};
use stonefly_application::monitoring::{
    AuthProfileService, CreateAuthProfile, IngestScrubber, ProbeSecrets, RETIRED_CREDENTIAL_KEPT,
    RecordScrubber, UNOPENED_CREDENTIAL_RETRY, UpdateAuthProfile,
};
use stonefly_application::ports::{
    AgentRecord, AssignedProfile, Clock, EndpointCredential, IdGenerator, IngestOutcome,
    IngestStore, IngestUnit, LadderInput, MemoryReset, MemoryResetCause, Page, PageRequest,
    PollInput, ProbeTestStatus, ReadInput, RepoError, ReportInput, ReportJudge, RequestedProfile,
    SampleInput,
};
use stonefly_domain::agents::{AgentId, AgentName, Capabilities, Region};
use stonefly_domain::identity::{Actor, Forbidden, Permission, Role, TenantId, UserId};
use stonefly_domain::monitoring::{
    AllowedHosts, AuthProfileName, ChannelId, Credential, Endpoint, EndpointId, EndpointName,
    EndpointSource, Labels, NewEndpoint, PlaybackUrl, ProbeProfileId, StaticCredential,
    StreamFormat,
};
use stonefly_domain::probe::{
    EndpointState, FailureKind, FetchFailure, LadderOutcome, LadderRead, LadderSnapshot,
    ProfileKind, ReadOutcome, RenditionKey, RenditionRead, RenditionSnapshot, SampleOutcome,
    SegmentSample, SpecWarning, Status,
};
use stonefly_testkit::{
    FakeCipher, FakeTokenMinter, FixedClock, InMemoryAgentStore, InMemoryMonitoringStore,
    SequentialIds,
};
use uuid::Uuid;

const TENANT: u128 = 0xaaaa;
const SECRET_VALUE: &str = "header-secret-value";

struct Harness {
    agents: Arc<InMemoryAgentStore>,
    monitoring: Arc<InMemoryMonitoringStore>,
    cipher: Arc<FakeCipher>,
    secrets: Arc<ProbeSecrets>,
    clock: Arc<FixedClock>,
    tokens: AgentTokenService,
    service: Arc<AgentService>,
    ingest: IngestService,
    tests: ProbeTestService,
    directory: AgentDirectory,
    auth: AuthProfileService,
}

fn harness() -> Harness {
    let agents = Arc::new(InMemoryAgentStore::default());
    let monitoring = Arc::new(InMemoryMonitoringStore::default());
    let cipher = Arc::new(FakeCipher::default());
    let clock = Arc::new(FixedClock::default_start());
    let ids = Arc::new(SequentialIds::default());
    let secrets = Arc::new(ProbeSecrets::new(monitoring.clone(), cipher.clone()));
    let service = Arc::new(AgentService::new(
        agents.clone(),
        agents.clone(),
        secrets.clone(),
        clock.clone(),
        // Its own sequence, so the first agent registered is `agent()`, the second 0xa2.
        Arc::new(SequentialIds::starting_after(0xa0)),
        AgentSettings::default(),
    ));
    Harness {
        tokens: AgentTokenService::new(
            agents.clone(),
            Arc::new(FakeTokenMinter::default()),
            clock.clone(),
            ids.clone(),
        ),
        ingest: IngestService::new(
            agents.clone(),
            service.clone(),
            Arc::new(IngestScrubber::new(secrets.clone(), clock.clone())),
            clock.clone(),
            ids.clone(),
            IngestWindow::default(),
        ),
        tests: ProbeTestService::new(
            agents.clone(),
            Arc::new(RecordScrubber::new(monitoring.clone(), cipher.clone())),
            clock.clone(),
            ids.clone(),
            ProbeTestService::DEFAULT_TTL,
        ),
        directory: AgentDirectory::new(
            agents.clone(),
            clock.clone(),
            SignedDuration::from_secs(15),
        ),
        auth: AuthProfileService::new(monitoring.clone(), cipher.clone(), clock.clone(), ids),
        cipher,
        secrets,
        service,
        agents,
        monitoring,
        clock,
    }
}

fn tenant() -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(TENANT))
}

fn actor(role: Role) -> Actor {
    Actor::new(tenant(), UserId::from_uuid(Uuid::from_u128(0xbbbb)), role)
}

fn agent() -> AgentId {
    AgentId::from_uuid(Uuid::from_u128(0xa1))
}

fn registration() -> Registration {
    Registration {
        name: AgentName::parse("agent-0").unwrap(),
        agent_version: "0.1.0".to_owned(),
        protocol_version: 1,
        capabilities: Capabilities::all(),
    }
}

async fn principal(h: &Harness) -> AgentPrincipal {
    let created = h
        .tokens
        .create(
            tenant(),
            AgentName::parse("home agents").unwrap(),
            Region::parse("home").unwrap(),
        )
        .await
        .unwrap();
    h.tokens
        .authenticate(created.secret.expose_secret())
        .await
        .unwrap()
        .unwrap()
}

/// A token fields at most `max_agents_per_token` live agents: a leaked token cannot register
/// agents without end (to win endpoints and collect their credentials). Agents that stopped
/// age out after the liveness timeout and free their places; a revoked token registers none.
#[tokio::test]
async fn a_token_registers_at_most_its_cap_of_live_agents() {
    let h = harness();
    let who = principal(&h).await;
    let service = AgentService::new(
        h.agents.clone(),
        h.agents.clone(),
        Arc::new(ProbeSecrets::new(h.monitoring.clone(), h.cipher.clone())),
        h.clock.clone(),
        Arc::new(SequentialIds::starting_after(0xa0)),
        AgentSettings {
            max_agents_per_token: 2,
            ..AgentSettings::default()
        },
    );
    for _ in 0..2 {
        assert!(matches!(
            service.register(&who, registration()).await.unwrap(),
            RegisterAnswer::Registered(_)
        ));
    }
    assert_eq!(
        service.register(&who, registration()).await.unwrap(),
        RegisterAnswer::AtCapacity { max: 2 }
    );
    // One keeps polling, the other stopped: after the liveness timeout one place is free.
    h.clock.advance(SignedDuration::from_secs(10));
    service
        .heartbeat(&who, AgentId::from_uuid(Uuid::from_u128(0xa1)), None)
        .await
        .unwrap();
    h.clock.advance(SignedDuration::from_secs(6));
    let RegisterAnswer::Registered(third) = service.register(&who, registration()).await.unwrap()
    else {
        panic!("not registered");
    };
    // A fresh id, never one of the agents before it (the refused registration used 0xa3).
    assert_eq!(third.agent_id, AgentId::from_uuid(Uuid::from_u128(0xa4)));
    assert_eq!(
        service.register(&who, registration()).await.unwrap(),
        RegisterAnswer::AtCapacity { max: 2 }
    );

    h.tokens.revoke(tenant(), who.token_id).await.unwrap();
    assert_eq!(
        service.register(&who, registration()).await.unwrap(),
        RegisterAnswer::Revoked
    );
}

fn endpoint(n: u128, auth: Option<stonefly_domain::monitoring::AuthProfileId>) -> Endpoint {
    Endpoint::new(NewEndpoint {
        id: EndpointId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(),
        channel_id: ChannelId::from_uuid(Uuid::from_u128(10)),
        name: EndpointName::parse(&format!("cdn {n}")).unwrap(),
        labels: Labels::default(),
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn.example.com/live/master.m3u8").unwrap(),
        },
        auth_profile_id: auth,
        probe_profile_id: ProbeProfileId::STANDARD,
        enabled: true,
        now: Timestamp::constant(1_800_000_000, 0),
    })
}

fn plus(h: &Harness, seconds: f64) -> Timestamp {
    use stonefly_application::ports::Clock;
    h.clock
        .now()
        .checked_add(SignedDuration::from_secs_f64(seconds))
        .unwrap()
}

fn ok_read(at: Timestamp, sequence: u64) -> ReadInput {
    ReadInput {
        read: RenditionRead {
            rendition: RenditionKey::parse("v.m3u8").unwrap(),
            started_at: at,
            elapsed: SignedDuration::from_millis(50),
            outcome: ReadOutcome::Ok(RenditionSnapshot {
                target_duration: SignedDuration::from_secs(6),
                newest_sequence: sequence,
                segment_count: 5,
                newest_segment_duration: SignedDuration::from_secs(6),
                newest_segment_start: None,
                mean_segment_duration: SignedDuration::from_secs(6),
                cadence_spread: None,
                ended: false,
                gaps: None,
                timeline_breaks: Vec::new(),
                timeline_breaks_known_from: sequence.saturating_sub(4),
                spec_warnings: Vec::new(),
                longest_segment_duration: None,
                skipped_segments: None,
            }),
        },
        stored: json!({}),
        bytes: 100,
    }
}

fn report(endpoint: u128, generation: i64, reads: Vec<ReadInput>) -> ReportInput {
    ReportInput {
        endpoint_id: EndpointId::from_uuid(Uuid::from_u128(endpoint)),
        generation,
        clock_offset: None,
        polls: reads
            .into_iter()
            .map(|read| PollInput {
                ladder: None,
                renditions: vec![read],
            })
            .collect(),
        samples: Vec::new(),
    }
}

// --- tokens -----------------------------------------------------------------------------------

#[tokio::test]
async fn a_token_is_returned_once_stored_as_a_hash_and_refused_once_revoked() {
    let h = harness();
    let created = h
        .tokens
        .create(
            tenant(),
            AgentName::parse("home agents").unwrap(),
            Region::parse("home").unwrap(),
        )
        .await
        .unwrap();
    let secret = created.secret.expose_secret().to_owned();
    // The record and its Debug never show the token.
    assert!(!format!("{created:?}").contains(&secret));
    let principal = h.tokens.authenticate(&secret).await.unwrap().unwrap();
    assert_eq!(principal.tenant, tenant());
    assert_eq!(principal.region.as_str(), "home");
    assert_eq!(h.tokens.authenticate("not-a-token").await.unwrap(), None);
    // The audit entries name the token, never its value.
    let audit = h.agents.audit_entries();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].action, "agent_token.created");
    assert!(!audit[0].details.to_string().contains(&secret));

    let again = h
        .tokens
        .create(
            tenant(),
            AgentName::parse("Home Agents").unwrap(),
            Region::parse("home").unwrap(),
        )
        .await;
    assert!(matches!(again, Err(AppError::Conflict(_))), "{again:?}");

    h.tokens.revoke(tenant(), created.token.id).await.unwrap();
    assert_eq!(h.tokens.authenticate(&secret).await.unwrap(), None);
    assert!(matches!(
        h.tokens.revoke(tenant(), created.token.id).await,
        Err(AppError::NotFound { .. })
    ));
    assert_eq!(h.tokens.list(tenant()).await.unwrap().len(), 1);
}

// --- registration and assignments ------------------------------------------------------------

#[tokio::test]
async fn an_agent_must_register_before_it_polls_and_keeps_its_token() {
    let h = harness();
    let who = principal(&h).await;
    assert!(matches!(
        h.service.poll(&who, agent(), None, None).await,
        Err(AppError::NotFound { entity: "agent" })
    ));
    let RegisterAnswer::Registered(registered) =
        h.service.register(&who, registration()).await.unwrap()
    else {
        panic!("not registered");
    };
    // The id is minted by the server, never chosen by the agent.
    assert_eq!(registered.agent_id, agent());
    assert_eq!(registered.region.as_str(), "home");
    assert_eq!(registered.liveness_timeout, SignedDuration::from_secs(15));

    // Another token's agents cannot use the id: a registration of theirs is a new agent.
    let other = h
        .tokens
        .create(
            tenant(),
            AgentName::parse("second").unwrap(),
            Region::parse("home").unwrap(),
        )
        .await
        .unwrap();
    let thief = h
        .tokens
        .authenticate(other.secret.expose_secret())
        .await
        .unwrap()
        .unwrap();
    let RegisterAnswer::Registered(theirs) =
        h.service.register(&thief, registration()).await.unwrap()
    else {
        panic!("not registered");
    };
    assert_ne!(theirs.agent_id, agent());
    assert!(matches!(
        h.service.poll(&thief, agent(), None, None).await,
        Err(AppError::NotFound { entity: "agent" })
    ));
}

/// Only an agent's own token can say it stopped, and once it has, every call of it is an
/// unknown agent's, a held poll's recheck included; saying it again is harmless. A revoked
/// token says nothing (ADR 0013).
#[tokio::test]
async fn a_deregistered_agent_is_gone_and_only_its_own_token_can_deregister_it() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let other = h
        .tokens
        .create(
            tenant(),
            AgentName::parse("second").unwrap(),
            Region::parse("home").unwrap(),
        )
        .await
        .unwrap();
    let thief = h
        .tokens
        .authenticate(other.secret.expose_secret())
        .await
        .unwrap()
        .unwrap();
    let RegisterAnswer::Registered(theirs) =
        h.service.register(&thief, registration()).await.unwrap()
    else {
        panic!("not registered");
    };
    let unknown =
        |result: Result<_, AppError>| matches!(result, Err(AppError::NotFound { entity: "agent" }));

    assert!(unknown(h.service.deregister(&thief, agent()).await));
    h.service.poll(&who, agent(), None, None).await.unwrap();
    for _ in 0..2 {
        h.service.deregister(&who, agent()).await.unwrap();
    }
    assert!(unknown(
        h.service.poll(&who, agent(), None, None).await.map(|_| ())
    ));
    assert!(unknown(
        h.service.recheck(&who, agent(), None).await.map(|_| ())
    ));
    assert!(unknown(h.service.heartbeat(&who, agent(), None).await));

    h.tokens.revoke(tenant(), thief.token_id).await.unwrap();
    assert!(unknown(h.service.deregister(&thief, theirs.agent_id).await));
    let records = h.agents.agents();
    let gone = |id: AgentId| {
        records
            .iter()
            .find(|record| record.id == id)
            .unwrap()
            .deregistered_at
    };
    assert!(gone(agent()).is_some());
    assert_eq!(gone(theirs.agent_id), None);
}

#[tokio::test]
async fn the_assignment_set_is_sent_whole_when_its_version_changes() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();

    let empty = h.service.poll(&who, agent(), None, None).await.unwrap();
    assert_eq!(empty.assignments.as_ref().map(Vec::len), Some(0));
    let unchanged = h
        .service
        .poll(&who, agent(), Some(&empty.version), None)
        .await
        .unwrap();
    assert!(unchanged.assignments.is_none());
    assert!(!unchanged.has_news());

    h.agents.assign(endpoint(20, None), Some(agent()), 1, None);
    let one = h
        .service
        .poll(
            &who,
            agent(),
            Some(&empty.version),
            Some(SignedDuration::from_millis(30)),
        )
        .await
        .unwrap();
    assert_ne!(one.version, empty.version);
    let assignments = one.assignments.as_ref().unwrap();
    assert_eq!(assignments.len(), 1);
    assert_eq!(assignments[0].generation, 1);
    assert!(assignments[0].credential.is_none());
    // The poll is a heartbeat and records the clock offset the agent measured.
    assert_eq!(
        h.agents.agents()[0].clock_offset,
        Some(SignedDuration::from_millis(30))
    );

    // A new generation is a new version, even for the same endpoint.
    h.agents.assign(endpoint(20, None), Some(agent()), 2, None);
    let moved = h
        .service
        .poll(&who, agent(), Some(&one.version), None)
        .await
        .unwrap();
    assert_ne!(moved.version, one.version);
    assert_eq!(moved.assignments.unwrap()[0].generation, 2);
}

#[tokio::test]
async fn credentials_are_opened_for_the_agent_with_their_allowed_hosts() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let profile = h
        .auth
        .create(
            &actor(Role::Admin),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: AllowedHosts::parse(&["cdn.example.com"]).unwrap(),
                credential: Credential::Static(
                    StaticCredential::new(
                        vec![("X-Token".to_owned(), SecretString::from(SECRET_VALUE))],
                        Vec::new(),
                        Vec::new(),
                        None,
                    )
                    .unwrap(),
                ),
            },
        )
        .await
        .unwrap();
    let assigned = AssignedProfile {
        id: profile.id(),
        allowed_hosts: profile.allowed_hosts().clone(),
        version: profile.version(),
    };
    h.agents.assign(
        endpoint(20, Some(profile.id())),
        Some(agent()),
        1,
        Some(assigned),
    );
    // A profile that no longer exists: its endpoint is withheld, not sent without a credential.
    let gone = AssignedProfile {
        id: stonefly_domain::monitoring::AuthProfileId::from_uuid(Uuid::from_u128(0xdead)),
        allowed_hosts: AllowedHosts::parse(&["cdn.example.com"]).unwrap(),
        version: 1,
    };
    h.agents
        .assign(endpoint(21, Some(gone.id)), Some(agent()), 1, Some(gone));
    // Nor is one whose profile the assignment read did not find at all.
    h.agents
        .assign(endpoint(22, Some(profile.id())), Some(agent()), 1, None);

    let view = h.service.poll(&who, agent(), None, None).await.unwrap();
    let assignments = view.assignments.unwrap();
    assert_eq!(assignments.len(), 1);
    let Some(Credential::Static(credential)) = &assignments[0].credential else {
        panic!("no credential");
    };
    let header = credential.headers().next().unwrap();
    assert_eq!(header.1.expose_secret(), SECRET_VALUE);
    assert!(
        assignments[0]
            .allowed_hosts
            .as_ref()
            .unwrap()
            .permits("cdn.example.com")
    );
    assert_eq!(
        view.withheld.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        [
            EndpointId::from_uuid(Uuid::from_u128(21)),
            EndpointId::from_uuid(Uuid::from_u128(22))
        ]
    );
    assert!(
        view.withheld
            .iter()
            .all(|(_, reason)| reason.contains("no longer exists")),
        "{:?}",
        view.withheld
    );
    // Nothing about the secret reached the monitoring store's audit trail from this path.
    assert!(
        h.monitoring
            .audit_entries()
            .iter()
            .all(|entry| !entry.details.to_string().contains(SECRET_VALUE))
    );
}

/// What an endpoint or a probe test names decides which profile it runs with: one that named a
/// profile the read did not find, or found another, is gone, never one that runs without.
#[test]
fn a_named_profile_the_read_did_not_find_is_gone_never_none() {
    use stonefly_domain::monitoring::AuthProfileId;
    let id = |n: u128| AuthProfileId::from_uuid(Uuid::from_u128(n));
    let found = |n: u128| AssignedProfile {
        id: id(n),
        allowed_hosts: AllowedHosts::parse(&["cdn.example.com"]).unwrap(),
        version: 1,
    };
    assert_eq!(
        RequestedProfile::resolve(None, None),
        RequestedProfile::None
    );
    assert_eq!(
        RequestedProfile::resolve(None, Some(found(1))),
        RequestedProfile::None
    );
    assert_eq!(
        RequestedProfile::resolve(Some(id(1)), Some(found(1))),
        RequestedProfile::Found(found(1))
    );
    assert_eq!(
        RequestedProfile::resolve(Some(id(1)), None),
        RequestedProfile::Gone(id(1))
    );
    assert_eq!(
        RequestedProfile::resolve(Some(id(1)), Some(found(2))),
        RequestedProfile::Gone(id(1))
    );
    assert_eq!(RequestedProfile::Found(found(1)).found(), Some(&found(1)));
    assert_eq!(RequestedProfile::Gone(id(1)).found(), None);
}

async fn profile_with_secret(h: &Harness) -> AssignedProfile {
    let profile = h
        .auth
        .create(
            &actor(Role::Admin),
            CreateAuthProfile {
                name: AuthProfileName::parse("CDN token").unwrap(),
                allowed_hosts: AllowedHosts::parse(&["cdn.example.com"]).unwrap(),
                credential: Credential::Static(
                    StaticCredential::new(
                        vec![("X-Token".to_owned(), SecretString::from(SECRET_VALUE))],
                        Vec::new(),
                        Vec::new(),
                        None,
                    )
                    .unwrap(),
                ),
            },
        )
        .await
        .unwrap();
    AssignedProfile {
        id: profile.id(),
        allowed_hosts: profile.allowed_hosts().clone(),
        version: profile.version(),
    }
}

/// An assignment whose credential this server cannot open is withheld, and the version the
/// agent is given says so: its next poll is answered with the set again, so the endpoint is
/// sent once the credential opens. A held poll does not open it again on every recheck, and a
/// set still lacking the same endpoint is not news, so a lasting failure never makes the agent
/// poll in a loop.
#[tokio::test]
async fn a_withheld_assignment_is_sent_once_its_credential_opens() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let profile = profile_with_secret(&h).await;
    h.agents.assign(
        endpoint(20, Some(profile.id)),
        Some(agent()),
        1,
        Some(profile.clone()),
    );
    h.agents.assign(endpoint(21, None), Some(agent()), 1, None);

    // The key that sealed it is not loaded (a rotation gone wrong, a missing key file).
    h.cipher.set_configured(false);
    let first = h.service.poll(&who, agent(), None, None).await.unwrap();
    assert_eq!(first.assignments.as_ref().map(Vec::len), Some(1));
    assert_eq!(
        first.withheld.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        [EndpointId::from_uuid(Uuid::from_u128(20))]
    );
    // Still failing: neither a recheck nor the next poll has news for the agent.
    let held = h
        .service
        .recheck(&who, agent(), Some(&first.version))
        .await
        .unwrap()
        .unwrap();
    assert!(!held.has_news() && held.withheld.is_empty());
    let next = h
        .service
        .poll(&who, agent(), Some(&first.version), None)
        .await
        .unwrap();
    assert!(!next.has_news());
    assert_eq!(next.withheld.len(), 1);

    // The key is back: a recheck still waits for the next poll, which sends the whole set.
    h.cipher.set_configured(true);
    let held = h
        .service
        .recheck(&who, agent(), Some(&first.version))
        .await
        .unwrap()
        .unwrap();
    assert!(!held.has_news());
    let healed = h
        .service
        .poll(&who, agent(), Some(&first.version), None)
        .await
        .unwrap();
    assert!(healed.withheld.is_empty());
    let set = healed.assignments.unwrap();
    assert_eq!(set.len(), 2);
    assert!(set.iter().any(|a| a.credential.is_some()));
    assert_ne!(healed.version, first.version);
    assert!(!healed.version.contains('+'));
}

/// A credential that cannot be read because a dependency is down is not withheld: the poll
/// fails with an error the agent retries, rather than serving a set without the endpoint.
#[tokio::test]
async fn a_credential_that_cannot_be_read_just_now_fails_the_poll_for_a_retry() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let profile = profile_with_secret(&h).await;
    h.agents.assign(
        endpoint(20, Some(profile.id)),
        Some(agent()),
        1,
        Some(profile),
    );
    h.monitoring.set_available(false);
    let refused = h.service.poll(&who, agent(), None, None).await;
    assert!(
        matches!(refused, Err(AppError::Unavailable(_))),
        "{refused:?}"
    );
    h.monitoring.set_available(true);
    let view = h.service.poll(&who, agent(), None, None).await.unwrap();
    assert_eq!(view.assignments.unwrap().len(), 1);
}

/// A probe test whose credential cannot be opened is never handed out without it: it is
/// completed as failed, with a reason the console can show, and reported for the log.
#[tokio::test]
async fn a_probe_test_whose_credential_cannot_be_opened_is_failed_with_its_reason() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let profile = profile_with_secret(&h).await;
    let test = h
        .tests
        .create(
            &actor(Role::Operator),
            NewProbeTest {
                auth_profile_id: Some(profile.id),
                ..new_test()
            },
        )
        .await
        .unwrap();
    h.cipher.set_configured(false);
    let view = h.service.poll(&who, agent(), None, None).await.unwrap();
    assert!(view.probe_tests.is_empty());
    assert_eq!(view.failed_probe_tests.len(), 1);
    assert_eq!(view.failed_probe_tests[0].id, test.id);
    assert_eq!(view.failed_probe_tests[0].auth_profile, Some(profile.id));
    // Reading a test back scrubs its result with the same credential (ADR 0016), so the read
    // fails while the credential cannot be opened, and works once it can.
    assert!(matches!(
        h.tests.get(&actor(Role::Operator), test.id).await,
        Err(AppError::Secrets(_))
    ));
    h.cipher.set_configured(true);
    let done = h.tests.get(&actor(Role::Operator), test.id).await.unwrap();
    assert_eq!(done.status, ProbeTestStatus::Completed);
    let result = done.result.unwrap();
    assert_eq!(result["outcome"]["failed"]["kind"], "blocked");
    let detail = result["outcome"]["failed"]["detail"].as_str().unwrap();
    assert!(detail.starts_with("not run:"), "{detail}");
    assert!(!result.to_string().contains(SECRET_VALUE));
}

// --- ingestion --------------------------------------------------------------------------------

#[tokio::test]
async fn ingestion_judges_fences_and_drops_observations_outside_the_window() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    h.agents.assign(endpoint(20, None), Some(agent()), 1, None);
    h.agents.assign(endpoint(21, None), Some(agent()), 3, None);

    let outcome = h
        .ingest
        .ingest(
            &who,
            BatchInput {
                agent: agent(),
                batch_id: Uuid::from_u128(1),
                reports: vec![
                    report(
                        20,
                        1,
                        vec![
                            // Too old, too new, and fine.
                            ok_read(plus(&h, -301.0), 1),
                            ok_read(plus(&h, 31.0), 2),
                            ok_read(plus(&h, -2.0), 3),
                        ],
                    ),
                    report(21, 2, vec![ok_read(plus(&h, -1.0), 1)]),
                ],
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome.refused_too_old, 1);
    assert_eq!(outcome.refused_too_new, 1);
    assert_eq!(outcome.stored, [EndpointId::from_uuid(Uuid::from_u128(20))]);
    assert_eq!(
        outcome.fenced,
        [(EndpointId::from_uuid(Uuid::from_u128(21)), Some(3))]
    );
    assert_eq!(outcome.changes.len(), 1);
    assert_eq!(outcome.changes[0].1.to, Status::Up);
    let stored = h
        .agents
        .stored(EndpointId::from_uuid(Uuid::from_u128(20)))
        .unwrap();
    assert_eq!(stored.polls, 1);

    // A report left empty by the window is not sent to the store at all.
    let outcome = h
        .ingest
        .ingest(
            &who,
            BatchInput {
                agent: agent(),
                batch_id: Uuid::from_u128(2),
                reports: vec![report(20, 1, vec![ok_read(plus(&h, -600.0), 1)])],
            },
        )
        .await
        .unwrap();
    assert!(outcome.stored.is_empty() && outcome.duplicates.is_empty());
    assert_eq!(outcome.refused_too_old, 1);
}

// --- scrubbing at ingestion -------------------------------------------------------------------

/// A query value with a space and a slash, so its percent-encoded forms differ from it.
const QUERY_SECRET: &str = "q s3cr3t/value";

/// A profile whose credential has a header value and a query value.
async fn profile_with(h: &Harness, header: &str, query: &str) -> AssignedProfile {
    profile_named(h, "CDN query token", header, query).await
}

async fn profile_named(h: &Harness, name: &str, header: &str, query: &str) -> AssignedProfile {
    let profile = h
        .auth
        .create(
            &actor(Role::Admin),
            CreateAuthProfile {
                name: AuthProfileName::parse(name).unwrap(),
                allowed_hosts: AllowedHosts::parse(&["cdn.example.com"]).unwrap(),
                credential: query_credential(header, query),
            },
        )
        .await
        .unwrap();
    AssignedProfile {
        id: profile.id(),
        allowed_hosts: profile.allowed_hosts().clone(),
        version: profile.version(),
    }
}

/// Replaces the profile's credential with one whose query value is `query`, as an operator
/// rotating a CDN token does: a new generation of its sealed secret.
async fn replace_credential(
    h: &Harness,
    profile: &AssignedProfile,
    query: &str,
) -> AssignedProfile {
    let replaced = h
        .auth
        .update(
            &actor(Role::Admin),
            profile.id,
            UpdateAuthProfile {
                version: profile.version,
                name: None,
                allowed_hosts: None,
                credential: Some(query_credential(SECRET_VALUE, query)),
            },
        )
        .await
        .unwrap();
    AssignedProfile {
        version: replaced.version(),
        ..profile.clone()
    }
}

/// Assigns endpoint `n` to the agent with `profile` as its auth profile (none for `None`): what
/// ingestion's lookup of the endpoint's credential then reads.
fn assign_with(h: &Harness, n: u128, profile: Option<&AssignedProfile>) {
    h.agents.assign(
        endpoint(n, profile.map(|profile| profile.id)),
        Some(agent()),
        1,
        profile.cloned(),
    );
}

fn query_credential(header: &str, query: &str) -> Credential {
    Credential::Static(
        StaticCredential::new(
            vec![("X-Token".to_owned(), SecretString::from(header.to_owned()))],
            vec![("token".to_owned(), SecretString::from(query.to_owned()))],
            Vec::new(),
            None,
        )
        .unwrap(),
    )
}

/// A round and a sample whose every record, and the details the state machine keeps, quote
/// `secret`: as sent, upper-cased, percent-encoded and form-encoded.
fn report_quoting(h: &Harness, endpoint: u128, at: f64, secret: &str) -> ReportInput {
    let encoded = secret.replace(' ', "%20").replace('/', "%2F");
    let form = secret.replace(' ', "+").replace('/', "%2f");
    let request = json!({
        "url": format!("https://cdn.example.com/live/v.m3u8?token={secret}"),
        "elapsed": "PT0.05S",
        "headers": [{ "name": "x-echo", "value": secret.to_uppercase() }],
        "redirects": [{ "status": 302, "to": format!("https://edge.example.com/v.m3u8?token={encoded}") }],
    });
    let mut ok = ok_read(plus(h, at), 7);
    ok.stored = json!({ "rendition": "v.m3u8", "request": request });
    let failed = ReadInput {
        read: RenditionRead {
            rendition: RenditionKey::parse("a.m3u8").unwrap(),
            started_at: plus(h, at),
            elapsed: SignedDuration::from_millis(40),
            outcome: ReadOutcome::Failed(FetchFailure {
                kind: FailureKind::HttpStatus(403),
                detail: format!("refused token={form}"),
            }),
        },
        stored: json!({
            "rendition": "a.m3u8",
            "outcome": { "failed": { "kind": "http_status", "status": 403, "detail": format!("refused token={form}") } },
            "request": { "url": format!("https://cdn.example.com/live/a.m3u8?token={encoded}") },
        }),
        bytes: 0,
    };
    let sample = SampleInput {
        sample: SegmentSample {
            rendition: RenditionKey::parse("v.m3u8").unwrap(),
            sequence: 7,
            started_at: plus(h, at),
            segment_duration: SignedDuration::from_secs(6),
            outcome: SampleOutcome::Failed(FetchFailure {
                kind: FailureKind::Timeout,
                detail: format!("timed out on token={secret}"),
            }),
        },
        request: Some(json!({ "url": format!("https://cdn.example.com/live/7.ts?token={form}") })),
        bytes: 10,
    };
    ReportInput {
        endpoint_id: EndpointId::from_uuid(Uuid::from_u128(endpoint)),
        generation: 1,
        clock_offset: None,
        polls: vec![PollInput {
            ladder: None,
            renditions: vec![ok, failed],
        }],
        samples: vec![sample],
    }
}

/// Everything stored for the endpoint, as text: records, state and status changes.
fn stored_text(h: &Harness, endpoint: u128) -> String {
    let stored = h
        .agents
        .stored(EndpointId::from_uuid(Uuid::from_u128(endpoint)))
        .unwrap();
    format!(
        "{} {:?} {:?}",
        serde_json::to_string(&stored.records).unwrap(),
        stored.state,
        stored.changes
    )
}

/// Whether `text` holds `secret` in any form a URL or a header carries it in.
fn quotes(text: &str, secret: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    [
        secret.to_owned(),
        secret.replace(' ', "%20").replace('/', "%2f"),
        secret.replace(' ', "+").replace('/', "%2f"),
    ]
    .iter()
    .any(|form| lowered.contains(&form.to_ascii_lowercase()))
}

async fn ingest_one(
    h: &Harness,
    who: &AgentPrincipal,
    batch: u128,
    report: ReportInput,
) -> BatchOutcome {
    h.ingest
        .ingest(
            who,
            BatchInput {
                agent: agent(),
                batch_id: Uuid::from_u128(batch),
                reports: vec![report],
            },
        )
        .await
        .unwrap()
}

/// Ingestion scrubs an agent's records of the endpoint's credential before storing them, as
/// sent and as a URL carries it, and the free text the state machine keeps (a failure's
/// detail): what the database holds is clean whatever the agent missed.
#[tokio::test]
async fn ingestion_stores_records_scrubbed_of_the_endpoints_credential() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let profile = profile_with(&h, SECRET_VALUE, QUERY_SECRET).await;
    h.agents.assign(
        endpoint(20, Some(profile.id)),
        Some(agent()),
        1,
        Some(profile),
    );

    let mut report = report_quoting(&h, 20, -2.0, QUERY_SECRET);
    report.polls[0].renditions[0].stored["request"]["headers"][0]["value"] =
        json!(SECRET_VALUE.to_uppercase());
    // A ladder whose playlist warning quotes a tokenised line: the ladder's history keeps it.
    report.polls[0].ladder = Some(LadderInput {
        read: LadderRead {
            started_at: plus(&h, -2.0),
            outcome: LadderOutcome::Ok(LadderSnapshot {
                renditions: vec![
                    RenditionKey::parse("v.m3u8").unwrap(),
                    RenditionKey::parse("a.m3u8").unwrap(),
                ],
                spec_warnings: vec![SpecWarning {
                    line: Some(3),
                    message: format!("URI=\"k.key?token={QUERY_SECRET}\" is not quoted"),
                    code: None,
                }],
            }),
        },
        stored: json!({ "outcome": { "ok": { "renditions": ["v.m3u8", "a.m3u8"] } } }),
        bytes: 300,
    });
    let outcome = ingest_one(&h, &who, 1, report).await;
    assert_eq!(outcome.stored, [EndpointId::from_uuid(Uuid::from_u128(20))]);
    assert!(outcome.records_withheld.is_empty());

    let text = stored_text(&h, 20);
    assert!(!quotes(&text, QUERY_SECRET), "{text}");
    assert!(!quotes(&text, SECRET_VALUE), "{text}");
    let stored = h
        .agents
        .stored(EndpointId::from_uuid(Uuid::from_u128(20)))
        .unwrap();
    assert!(
        stored.state.history().ladder().spec_warnings()[0]
            .message
            .contains("token=REDACTED")
    );
    // The ladder read, the two rendition reads, the sample's request and its failure.
    assert_eq!(
        stored.records[1]["request"]["url"],
        "https://cdn.example.com/live/v.m3u8?token=REDACTED"
    );
    assert_eq!(
        stored.records[1]["request"]["redirects"][0]["to"],
        "https://edge.example.com/v.m3u8?token=REDACTED"
    );
    assert_eq!(
        stored.records[2]["outcome"]["failed"]["detail"],
        "refused token=REDACTED"
    );
    assert_eq!(
        stored.records[3]["url"],
        "https://cdn.example.com/live/7.ts?token=REDACTED"
    );
    assert_eq!(stored.records[4]["detail"], "timed out on token=REDACTED");
}

/// The window drops before the scrub: a report the window empties never has its endpoint's
/// credential opened, and a read it drops from a kept report (one that starts inside the
/// window but completes past it) is never stored, scrubbed or not.
#[tokio::test]
async fn observations_the_window_drops_are_neither_scrubbed_nor_stored() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let profile = profile_with(&h, SECRET_VALUE, QUERY_SECRET).await;
    assign_with(&h, 20, Some(&profile));
    let opens = h.cipher.opens();
    let id = EndpointId::from_uuid(Uuid::from_u128(20));

    // Both reads start 2 s ago and complete a day later: nothing of the report is left.
    let mut late = report_quoting(&h, 20, -2.0, QUERY_SECRET);
    for read in &mut late.polls[0].renditions {
        read.read.elapsed = SignedDuration::from_hours(24);
    }
    late.samples.clear();
    let outcome = ingest_one(&h, &who, 1, late).await;
    assert_eq!(outcome.refused_too_new, 2);
    assert!(outcome.stored.is_empty() && outcome.records_withheld.is_empty());
    assert_eq!(
        h.cipher.opens(),
        opens,
        "opened for a report with nothing to store"
    );
    assert!(h.agents.stored(id).is_none());

    // Only the failed read completes past the window: it goes, the rest is stored scrubbed.
    let mut mixed = report_quoting(&h, 20, -1.0, QUERY_SECRET);
    mixed.polls[0].renditions[1].read.elapsed = SignedDuration::from_hours(24);
    let outcome = ingest_one(&h, &who, 2, mixed).await;
    assert_eq!(outcome.refused_too_new, 1);
    assert_eq!(outcome.stored, [id]);
    assert_eq!(h.cipher.opens(), opens + 1);
    let stored = h.agents.stored(id).unwrap();
    // The kept read, then the sample's request and its failure.
    let renditions: Vec<_> = stored
        .records
        .iter()
        .filter_map(|record| record.get("rendition"))
        .collect();
    assert_eq!(renditions, [&json!("v.m3u8")], "{:?}", stored.records);
    assert_eq!(stored.records.len(), 3, "{:?}", stored.records);
    assert!(!quotes(&stored_text(&h, 20), QUERY_SECRET));
}

/// A credential that cannot be opened never stops ingestion: the observation is judged and
/// stored, and the records that could carry a value are withheld (the request records go,
/// details are emptied), never stored as they came. It is not tried again on every batch, and
/// once it opens the records are scrubbed and kept again.
#[tokio::test]
async fn a_credential_that_cannot_be_opened_withholds_records_not_observations() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let profile = profile_with(&h, SECRET_VALUE, QUERY_SECRET).await;
    h.agents.assign(
        endpoint(20, Some(profile.id)),
        Some(agent()),
        1,
        Some(profile),
    );
    h.cipher.set_configured(false);
    let opens = h.cipher.opens();

    let outcome = ingest_one(&h, &who, 1, report_quoting(&h, 20, -2.0, QUERY_SECRET)).await;
    let id = EndpointId::from_uuid(Uuid::from_u128(20));
    assert_eq!(outcome.stored, [id]);
    assert_eq!(outcome.records_withheld, [id]);
    assert_eq!(outcome.changes.len(), 1, "the observation was judged");
    let text = stored_text(&h, 20);
    assert!(!quotes(&text, QUERY_SECRET), "{text}");
    let stored = h.agents.stored(id).unwrap();
    assert_eq!((stored.polls, stored.samples), (1, 1));
    assert_eq!(stored.records[0]["request"], Value::Null);
    assert_eq!(stored.records[0]["rendition"], "v.m3u8");
    assert_eq!(stored.records[1]["outcome"]["failed"]["detail"], "");
    assert_eq!(stored.records[1]["outcome"]["failed"]["status"], 403);
    // The sample keeps no request, and its failure no detail.
    assert_eq!(
        stored.records[2],
        json!({ "kind": "timeout", "status": null, "detail": "" })
    );
    assert_eq!(h.cipher.opens(), opens + 1);

    // Working again, but not asked again until the retry is due.
    h.cipher.set_configured(true);
    let outcome = ingest_one(&h, &who, 2, report_quoting(&h, 20, -1.0, QUERY_SECRET)).await;
    assert_eq!(outcome.records_withheld, [id]);
    assert_eq!(h.cipher.opens(), opens + 1);

    h.clock.advance(UNOPENED_CREDENTIAL_RETRY);
    let outcome = ingest_one(&h, &who, 3, report_quoting(&h, 20, -1.0, QUERY_SECRET)).await;
    assert!(outcome.records_withheld.is_empty());
    assert_eq!(h.cipher.opens(), opens + 2);
    let stored = h.agents.stored(id).unwrap();
    let newest = &stored.records[stored.records.len() - 4];
    assert_eq!(
        newest["request"]["url"],
        "https://cdn.example.com/live/v.m3u8?token=REDACTED"
    );
    assert!(!quotes(&stored_text(&h, 20), QUERY_SECRET));
}

/// A credential is opened once per generation of its sealed secret, whichever endpoints use it
/// and however many batches they send; replaced, it is opened again at the next batch, and the
/// value it replaced is still looked for while reports made with it may arrive.
#[tokio::test]
async fn an_opened_credential_is_reused_until_it_is_replaced() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let profile = profile_with(&h, SECRET_VALUE, QUERY_SECRET).await;
    for n in [20, 21] {
        assign_with(&h, n, Some(&profile));
    }
    let opens = h.cipher.opens();
    for batch in 1..=3 {
        let reports = [20, 21]
            .map(|n| {
                report_quoting(
                    &h,
                    n,
                    -3.0 + f64::from(u32::try_from(batch).unwrap()) * 0.5,
                    QUERY_SECRET,
                )
            })
            .to_vec();
        let outcome = h
            .ingest
            .ingest(
                &who,
                BatchInput {
                    agent: agent(),
                    batch_id: Uuid::from_u128(batch),
                    reports,
                },
            )
            .await
            .unwrap();
        assert_eq!(outcome.stored.len(), 2);
    }
    assert_eq!(
        h.cipher.opens(),
        opens + 1,
        "opened once for both endpoints and every batch"
    );

    // The credential is replaced: a new generation, opened at the next batch.
    let renewed = replace_credential(&h, &profile, "n3w/s3cr3t value").await;
    for n in [20, 21] {
        assign_with(&h, n, Some(&renewed));
    }
    // A late report made with the old value, and one with the new.
    let outcome = h
        .ingest
        .ingest(
            &who,
            BatchInput {
                agent: agent(),
                batch_id: Uuid::from_u128(10),
                reports: vec![
                    report_quoting(&h, 20, -1.0, QUERY_SECRET),
                    report_quoting(&h, 21, -1.0, "n3w/s3cr3t value"),
                ],
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome.stored.len(), 2);
    assert_eq!(h.cipher.opens(), opens + 2);
    assert!(!quotes(&stored_text(&h, 20), QUERY_SECRET));
    assert!(!quotes(&stored_text(&h, 21), "n3w/s3cr3t value"));

    // Past the window no observation made with the old value is stored, and it is no longer
    // looked for.
    h.clock.advance(RETIRED_CREDENTIAL_KEPT);
    ingest_one(&h, &who, 11, report_quoting(&h, 20, -1.0, QUERY_SECRET)).await;
    assert!(quotes(&stored_text(&h, 20), QUERY_SECRET));
    assert_eq!(h.cipher.opens(), opens + 2);
}

/// A credential replaced between a batch's lookup of it and its opening is cached as the
/// generation that was opened, not the one the lookup read: the next batch, which reads that
/// generation, finds it opened, and the credential the endpoint used before is still looked
/// for. Cached under the generation it was asked for, it was opened again and the oldest
/// credential forgotten.
#[tokio::test]
async fn a_credential_replaced_while_a_batch_looks_it_up_is_cached_as_opened() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let first = profile_with(&h, SECRET_VALUE, QUERY_SECRET).await;
    assign_with(&h, 20, Some(&first));
    ingest_one(&h, &who, 1, report_quoting(&h, 20, -3.0, QUERY_SECRET)).await;
    let opens = h.cipher.opens();

    // Replaced twice: the batch's lookup read the second, its open finds the third.
    let second = replace_credential(&h, &first, "s3cond/s3cr3t value").await;
    let third = replace_credential(&h, &second, "th1rd/s3cr3t value").await;
    assign_with(&h, 20, Some(&second));
    ingest_one(
        &h,
        &who,
        2,
        report_quoting(&h, 20, -2.0, "th1rd/s3cr3t value"),
    )
    .await;
    assert_eq!(h.cipher.opens(), opens + 1);
    assert!(!quotes(&stored_text(&h, 20), "th1rd/s3cr3t value"));

    // The next lookup reads the third: no open, and a late report made with the first is
    // still scrubbed.
    assign_with(&h, 20, Some(&third));
    ingest_one(&h, &who, 3, report_quoting(&h, 20, -1.0, QUERY_SECRET)).await;
    assert_eq!(h.cipher.opens(), opens + 1, "the third was opened once");
    assert!(!quotes(&stored_text(&h, 20), QUERY_SECRET));
}

/// A replaced credential is still looked for when its successor did not open at first: the
/// records are withheld until it opens, then scrubbed of both.
#[tokio::test]
async fn a_replaced_credential_is_looked_for_after_its_successor_failed_to_open() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let first = profile_with(&h, SECRET_VALUE, QUERY_SECRET).await;
    assign_with(&h, 20, Some(&first));
    ingest_one(&h, &who, 1, report_quoting(&h, 20, -3.0, QUERY_SECRET)).await;

    let second = replace_credential(&h, &first, "s3cond/s3cr3t value").await;
    assign_with(&h, 20, Some(&second));
    h.cipher.set_configured(false);
    let id = EndpointId::from_uuid(Uuid::from_u128(20));
    let outcome = ingest_one(&h, &who, 2, report_quoting(&h, 20, -2.0, QUERY_SECRET)).await;
    assert_eq!(outcome.records_withheld, [id]);

    h.cipher.set_configured(true);
    h.clock.advance(UNOPENED_CREDENTIAL_RETRY);
    let outcome = ingest_one(&h, &who, 3, report_quoting(&h, 20, -1.0, QUERY_SECRET)).await;
    assert!(outcome.records_withheld.is_empty());
    assert!(!quotes(&stored_text(&h, 20), QUERY_SECRET));
}

/// A credential that never opened cannot be looked for, so once it is replaced the records stay
/// withheld while reports made with it may still arrive, and are kept again after that.
#[tokio::test]
async fn records_stay_withheld_while_reports_made_with_a_credential_that_never_opened_arrive() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let first = profile_with(&h, SECRET_VALUE, QUERY_SECRET).await;
    assign_with(&h, 20, Some(&first));
    h.cipher.set_configured(false);
    let id = EndpointId::from_uuid(Uuid::from_u128(20));
    let outcome = ingest_one(&h, &who, 1, report_quoting(&h, 20, -3.0, QUERY_SECRET)).await;
    assert_eq!(outcome.records_withheld, [id]);

    // Replaced with one that opens: reports made with the first may still arrive.
    h.cipher.set_configured(true);
    let second = replace_credential(&h, &first, "s3cond/s3cr3t value").await;
    assign_with(&h, 20, Some(&second));
    let outcome = ingest_one(&h, &who, 2, report_quoting(&h, 20, -2.0, QUERY_SECRET)).await;
    assert_eq!(outcome.records_withheld, [id]);
    assert!(!quotes(&stored_text(&h, 20), QUERY_SECRET));

    h.clock.advance(RETIRED_CREDENTIAL_KEPT);
    let outcome = ingest_one(
        &h,
        &who,
        3,
        report_quoting(&h, 20, -1.0, "s3cond/s3cr3t value"),
    )
    .await;
    assert!(outcome.records_withheld.is_empty());
    assert!(!quotes(&stored_text(&h, 20), "s3cond/s3cr3t value"));
}

/// An endpoint given another auth profile, or none, keeps its assignment's generation (ADR
/// 0015), so reports its session made with the old credential can still arrive: that
/// credential's values are looked for until [`RETIRED_CREDENTIAL_KEPT`] has passed.
#[tokio::test]
async fn an_endpoint_moved_off_a_profile_has_its_values_looked_for_a_while() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let first = profile_with(&h, SECRET_VALUE, QUERY_SECRET).await;
    let other = profile_named(&h, "Other CDN", "other-header-value", "0ther/s3cr3t value").await;
    assign_with(&h, 20, Some(&first));
    ingest_one(&h, &who, 1, report_quoting(&h, 20, -4.0, QUERY_SECRET)).await;

    // Given another profile: a late report made with the first.
    assign_with(&h, 20, Some(&other));
    ingest_one(&h, &who, 2, report_quoting(&h, 20, -3.0, QUERY_SECRET)).await;
    assert!(!quotes(&stored_text(&h, 20), QUERY_SECRET));

    // Given none: late reports made with either.
    assign_with(&h, 20, None);
    ingest_one(
        &h,
        &who,
        3,
        report_quoting(&h, 20, -2.0, "0ther/s3cr3t value"),
    )
    .await;
    ingest_one(&h, &who, 4, report_quoting(&h, 20, -1.5, QUERY_SECRET)).await;
    let text = stored_text(&h, 20);
    assert!(!quotes(&text, "0ther/s3cr3t value"), "{text}");
    assert!(!quotes(&text, QUERY_SECRET), "{text}");

    // Past the window, no report made with them is stored, and they are no longer looked for.
    h.clock.advance(RETIRED_CREDENTIAL_KEPT);
    ingest_one(
        &h,
        &who,
        5,
        report_quoting(&h, 20, -1.0, "0ther/s3cr3t value"),
    )
    .await;
    assert!(quotes(&stored_text(&h, 20), "0ther/s3cr3t value"));
}

/// The time window is judged on the server's clock: an agent whose clock is six minutes behind
/// (or one ahead) and that reports its offset has its observations kept, and one that reports
/// none is judged by its own times.
#[tokio::test]
async fn the_time_window_corrects_each_report_by_its_clock_offset() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    h.agents.assign(endpoint(20, None), Some(agent()), 1, None);
    h.agents.assign(endpoint(21, None), Some(agent()), 1, None);
    h.agents.assign(endpoint(22, None), Some(agent()), 1, None);
    let skewed = |endpoint: u128, skew: f64, offset: Option<f64>| {
        let mut report = report(endpoint, 1, vec![ok_read(plus(&h, skew - 1.0), 1)]);
        report.clock_offset = offset.map(SignedDuration::from_secs_f64);
        report
    };
    let outcome = h
        .ingest
        .ingest(
            &who,
            BatchInput {
                agent: agent(),
                batch_id: Uuid::from_u128(1),
                reports: vec![
                    skewed(20, -360.0, Some(-360.0)),
                    skewed(21, 60.0, Some(60.0)),
                    skewed(22, -360.0, None),
                ],
            },
        )
        .await
        .unwrap();
    assert_eq!(
        outcome.stored,
        [
            EndpointId::from_uuid(Uuid::from_u128(20)),
            EndpointId::from_uuid(Uuid::from_u128(21)),
        ]
    );
    assert_eq!((outcome.refused_too_old, outcome.refused_too_new), (1, 0));
}

/// A rendition read is judged when it completes, so its completion must be inside the window as
/// well as its start: a read that starts in the window but whose elapsed time (the protocol
/// allows up to a day) carries its completion past the future bound is dropped and counted as
/// too new, as an observation from the future is. Kept, it moved the endpoint's clock and its
/// status changes to that future time, and every later observation was judged at it. A read
/// that starts too long ago is still counted once, as too old, however long it took.
#[tokio::test]
async fn a_rendition_read_completing_past_the_window_is_dropped_as_too_new() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    h.agents.assign(endpoint(20, None), Some(agent()), 1, None);
    let endpoint_20 = EndpointId::from_uuid(Uuid::from_u128(20));
    let took = |at: Timestamp, sequence: u64, seconds: f64| {
        let mut read = ok_read(at, sequence);
        read.read.elapsed = SignedDuration::from_secs_f64(seconds);
        read
    };
    let send = |batch: u128, reads: Vec<ReadInput>| {
        h.ingest.ingest(
            &who,
            BatchInput {
                agent: agent(),
                batch_id: Uuid::from_u128(batch),
                reports: vec![report(20, 1, reads)],
            },
        )
    };
    let outcome = send(
        1,
        vec![
            ok_read(plus(&h, -4.0), 1),
            // Starts in the window and completes a day later.
            took(plus(&h, -3.0), 2, 86_400.0),
            // Completes 31 s ahead, one past the bound.
            took(plus(&h, 28.0), 3, 3.0),
            // Too old to start with: once, as too old, whether or not it completes in time.
            took(plus(&h, -301.0), 4, 2.0),
            took(plus(&h, -301.0), 5, 400.0),
        ],
    )
    .await
    .unwrap();
    assert_eq!((outcome.refused_too_old, outcome.refused_too_new), (2, 2));
    let stored = h.agents.stored(endpoint_20).unwrap();
    assert_eq!(stored.polls, 1);
    // Each read completes 50 ms after it starts.
    let completed = |at: f64| {
        plus(&h, at)
            .checked_add(SignedDuration::from_millis(50))
            .unwrap()
    };
    let first = completed(-4.0);
    assert_eq!(stored.state.last_observation_at(), Some(first));
    assert!(stored.changes.iter().all(|change| change.at == first));

    // The next ordinary read is judged at its own time, not at a day ahead.
    let outcome = send(2, vec![ok_read(plus(&h, -1.0), 2)]).await.unwrap();
    assert_eq!((outcome.refused_too_old, outcome.refused_too_new), (0, 0));
    let stored = h.agents.stored(endpoint_20).unwrap();
    assert_eq!(stored.state.last_observation_at(), Some(completed(-1.0)));

    // A completion right at the bound is in the window.
    let outcome = send(3, vec![took(plus(&h, 28.0), 3, 2.0)]).await.unwrap();
    assert_eq!((outcome.refused_too_old, outcome.refused_too_new), (0, 0));
    let stored = h.agents.stored(endpoint_20).unwrap();
    assert_eq!(stored.state.last_observation_at(), Some(plus(&h, 30.0)));
}

/// A failed download still read bytes (a timeout or a cap can cut a body short after much of
/// it arrived): the probe's egress counts them. Byte sums saturate instead of wrapping.
#[test]
fn failed_downloads_count_their_bytes_and_byte_sums_never_wrap() {
    let at = Timestamp::constant(1_800_000_000, 0);
    let failed = SampleInput {
        sample: SegmentSample {
            rendition: RenditionKey::parse("v.m3u8").unwrap(),
            sequence: 7,
            started_at: at,
            segment_duration: SignedDuration::from_secs(6),
            outcome: SampleOutcome::Failed(FetchFailure {
                kind: FailureKind::Timeout,
                detail: "the body stopped after 5 s".to_owned(),
            }),
        },
        request: None,
        bytes: 1_234_567,
    };
    let mut huge = report(20, 1, Vec::new());
    huge.polls.push(PollInput {
        ladder: None,
        renditions: vec![
            ReadInput {
                bytes: u64::MAX / 2 + 1,
                ..ok_read(at, 1)
            },
            ReadInput {
                bytes: u64::MAX / 2 + 1,
                ..ok_read(at, 1)
            },
        ],
    });
    huge.samples.push(failed);
    let judged = judge_report(
        &mut EndpointState::new(),
        &huge,
        ProfileKind::Standard,
        stonefly_domain::probe::CheckSeverities::defaults(),
    );
    assert_eq!(judged.samples[0].bytes, 1_234_567);
    assert_eq!(judged.polls[0].bytes, u64::MAX);
}

/// Two reports of one endpoint in a batch share its batch id, so the store would take the
/// second for a retry of the first: the service refuses the batch instead.
#[tokio::test]
async fn a_batch_reporting_one_endpoint_twice_is_refused() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    h.agents.assign(endpoint(20, None), Some(agent()), 1, None);
    let refused = h
        .ingest
        .ingest(
            &who,
            BatchInput {
                agent: agent(),
                batch_id: Uuid::from_u128(1),
                reports: vec![
                    report(20, 1, vec![ok_read(plus(&h, -2.0), 1)]),
                    report(20, 1, vec![ok_read(plus(&h, -1.0), 2)]),
                ],
            },
        )
        .await;
    assert!(
        matches!(refused, Err(AppError::Validation(_))),
        "{refused:?}"
    );
    assert!(
        h.agents
            .stored(EndpointId::from_uuid(Uuid::from_u128(20)))
            .is_none()
    );
}

/// A memory the store could not read is set aside and reported, with the change to unknown
/// it caused ahead of what the report itself changed.
#[tokio::test]
async fn a_memory_set_aside_is_reported_in_the_batch_outcome() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    h.agents.assign(endpoint(20, None), Some(agent()), 1, None);
    let endpoint_20 = EndpointId::from_uuid(Uuid::from_u128(20));
    let batch = |n: u128, at: f64, sequence: u64| BatchInput {
        agent: agent(),
        batch_id: Uuid::from_u128(n),
        reports: vec![report(20, 1, vec![ok_read(plus(&h, at), sequence)])],
    };
    let first = h.ingest.ingest(&who, batch(1, -10.0, 1)).await.unwrap();
    assert!(first.memory_resets.is_empty());

    h.agents
        .make_memory_unreadable(endpoint_20, 0, MemoryResetCause::UnknownFormat);
    let outcome = h.ingest.ingest(&who, batch(2, -4.0, 2)).await.unwrap();
    assert_eq!(
        outcome.memory_resets,
        [MemoryReset {
            endpoint: endpoint_20,
            stored_format: 0,
            cause: MemoryResetCause::UnknownFormat,
        }]
    );
    assert_eq!(
        outcome
            .changes
            .iter()
            .map(|(endpoint, change)| (*endpoint, change.from, change.to))
            .collect::<Vec<_>>(),
        [
            (endpoint_20, Status::Up, Status::Unknown),
            (endpoint_20, Status::Unknown, Status::Up),
        ]
    );
}

/// Only this build's format is decoded; an earlier one is older, anything else (a later
/// format, zero, a negative number) is unknown.
#[test]
fn a_stored_format_is_this_builds_older_or_unknown() {
    assert_eq!(MemoryResetCause::of_format(3, 3), None);
    assert_eq!(
        MemoryResetCause::of_format(1, 3),
        Some(MemoryResetCause::OlderFormat)
    );
    assert_eq!(
        MemoryResetCause::of_format(2, 3),
        Some(MemoryResetCause::OlderFormat)
    );
    for unknown in [4, 0, -1, i64::MAX] {
        assert_eq!(
            MemoryResetCause::of_format(unknown, 3),
            Some(MemoryResetCause::UnknownFormat),
            "{unknown}"
        );
    }
    assert_eq!(MemoryResetCause::OlderFormat.as_str(), "older_format");
    assert_eq!(MemoryResetCause::UnknownFormat.as_str(), "unknown_format");
    assert_eq!(MemoryResetCause::Undecodable.as_str(), "undecodable");
}

#[tokio::test]
async fn ingestion_needs_a_registered_agent_of_the_token() {
    let h = harness();
    let who = principal(&h).await;
    let refused = h
        .ingest
        .ingest(
            &who,
            BatchInput {
                agent: agent(),
                batch_id: Uuid::from_u128(1),
                reports: Vec::new(),
            },
        )
        .await;
    assert!(matches!(
        refused,
        Err(AppError::NotFound { entity: "agent" })
    ));
}

/// A store that takes its time over each report, the later ones in the batch less, so they
/// finish first, and counts how many it holds at once. The endpoints in `failing` fail; the
/// odd ones are duplicates and the even ones stored.
#[derive(Default)]
struct SlowStore {
    running: AtomicUsize,
    most: AtomicUsize,
    started: Mutex<Vec<EndpointId>>,
    failing: Vec<EndpointId>,
}

#[async_trait::async_trait]
impl IngestStore for SlowStore {
    async fn credential_keys(
        &self,
        _tenant: TenantId,
        _endpoints: &[EndpointId],
    ) -> Result<Vec<EndpointCredential>, RepoError> {
        Ok(Vec::new())
    }

    async fn ingest(
        &self,
        unit: IngestUnit<'_>,
        _judge: &dyn ReportJudge,
        _ids: &dyn IdGenerator,
    ) -> Result<IngestOutcome, RepoError> {
        let endpoint = unit.report.endpoint_id;
        let position = {
            let mut started = self.started.lock().unwrap();
            started.push(endpoint);
            started.len()
        };
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        let delay = 40_u64.saturating_sub(4 * u64::try_from(position).unwrap());
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        self.running.fetch_sub(1, Ordering::SeqCst);
        if self.failing.contains(&endpoint) {
            return Err(RepoError::Unavailable("the database went away".into()));
        }
        // Odd endpoints were stored before, so each outcome tells whose it is.
        if endpoint.as_uuid().as_u128() % 2 == 1 {
            return Ok(IngestOutcome::Duplicate);
        }
        Ok(IngestOutcome::Stored {
            changes: Vec::new(),
            memory_reset: None,
        })
    }
}

fn endpoint_id(n: u128) -> EndpointId {
    EndpointId::from_uuid(Uuid::from_u128(n))
}

/// Ingestion over `store`, `limit` reports of a batch at once, and a batch of one report for
/// each of `endpoints` (registered, so the heartbeat passes).
async fn slow_ingest(
    store: Arc<SlowStore>,
    limit: usize,
    endpoints: std::ops::Range<u128>,
) -> Result<BatchOutcome, AppError> {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let ingest = IngestService::new(
        store,
        h.service.clone(),
        Arc::new(IngestScrubber::new(h.secrets.clone(), h.clock.clone())),
        h.clock.clone(),
        Arc::new(SequentialIds::default()),
        IngestWindow::default(),
    )
    .with_batch_concurrency(NonZeroUsize::new(limit).unwrap());
    let reports = endpoints
        .map(|n| report(n, 1, vec![ok_read(plus(&h, -1.0), 1)]))
        .collect();
    ingest
        .ingest(
            &who,
            BatchInput {
                agent: agent(),
                batch_id: Uuid::from_u128(1),
                reports,
            },
        )
        .await
}

/// A batch's reports run side by side, never more of them than the limit, and each endpoint's
/// outcome comes back in the batch's order, though the later reports finish first.
#[tokio::test]
async fn a_batchs_reports_run_side_by_side_up_to_the_limit_and_answer_in_order() {
    for limit in [1, 3, 8] {
        let store = Arc::new(SlowStore::default());
        let outcome = slow_ingest(store.clone(), limit, 20..28).await.unwrap();
        assert_eq!(
            outcome.stored,
            [20, 22, 24, 26].map(endpoint_id),
            "limit {limit}"
        );
        assert_eq!(
            outcome.duplicates,
            [21, 23, 25, 27].map(endpoint_id),
            "limit {limit}"
        );
        assert_eq!(store.most.load(Ordering::SeqCst), limit, "limit {limit}");
    }
}

/// A report that fails does not stop the others: every report of the batch runs to its end,
/// and the batch then answers the failure, so the agent sends it again and the reports stored
/// meanwhile are recognised as duplicates.
#[tokio::test]
async fn a_failing_report_does_not_stop_the_rest_of_its_batch() {
    let store = Arc::new(SlowStore {
        failing: vec![endpoint_id(21)],
        ..SlowStore::default()
    });
    let refused = slow_ingest(store.clone(), 2, 20..26).await;
    assert!(
        matches!(refused, Err(AppError::Unavailable(_))),
        "{refused:?}"
    );
    assert_eq!(
        *store.started.lock().unwrap(),
        (20..26).map(endpoint_id).collect::<Vec<_>>()
    );
}

// --- probe tests and the console --------------------------------------------------------------

fn new_test() -> NewProbeTest {
    NewProbeTest {
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn.example.com/live/master.m3u8").unwrap(),
        },
        auth_profile_id: None,
    }
}

#[tokio::test]
async fn probe_tests_need_their_permission_and_reach_one_agent() {
    let h = harness();
    let refused = h.tests.create(&actor(Role::Viewer), new_test()).await;
    match refused {
        Err(AppError::Forbidden(Forbidden(p))) => assert_eq!(p, Permission::ProbeTestsRun),
        other => panic!("{other:?}"),
    }
    let test = h
        .tests
        .create(&actor(Role::Operator), new_test())
        .await
        .unwrap();
    assert_eq!(test.status, ProbeTestStatus::Pending);
    assert_eq!(test.expires_at, plus(&h, 30.0));
    let audit = h.agents.audit_entries();
    assert_eq!(audit.last().unwrap().action, "probe_test.requested");
    // The audit entry has the host, never the URL (a URL can carry a token).
    assert!(
        !audit
            .last()
            .unwrap()
            .details
            .to_string()
            .contains("master.m3u8")
    );

    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let view = h.service.poll(&who, agent(), None, None).await.unwrap();
    assert_eq!(view.probe_tests.len(), 1);
    assert!(view.has_news());
    let second = AgentId::from_uuid(Uuid::from_u128(0xa2));
    assert_eq!(
        h.service.register(&who, registration()).await.unwrap(),
        RegisterAnswer::Registered(Registered {
            agent_id: second,
            region: Region::parse("home").unwrap(),
            server_time: Clock::now(h.clock.as_ref()),
            liveness_timeout: SignedDuration::from_secs(15),
        })
    );
    assert!(
        h.service
            .poll(&who, second, None, None)
            .await
            .unwrap()
            .probe_tests
            .is_empty()
    );

    let result = json!({ "outcome": "reachable" });
    assert!(matches!(
        h.service
            .complete_probe_test(&who, second, test.id, &result)
            .await,
        Err(AppError::NotFound { .. })
    ));
    h.service
        .complete_probe_test(&who, agent(), test.id, &result)
        .await
        .unwrap();
    assert!(matches!(
        h.service
            .complete_probe_test(&who, agent(), test.id, &result)
            .await,
        Err(AppError::Conflict(_))
    ));
    let done = h.tests.get(&actor(Role::Operator), test.id).await.unwrap();
    assert_eq!(done.status, ProbeTestStatus::Completed);
    assert_eq!(done.result, Some(result));
}

/// A probe test's result is taken only from the agent that claimed it, presented with the
/// token that agent registered under: another token's caller naming that agent is refused as an
/// unknown agent, and the test keeps running.
#[tokio::test]
async fn a_probe_test_result_needs_the_agents_own_token() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let test = h
        .tests
        .create(&actor(Role::Operator), new_test())
        .await
        .unwrap();
    assert_eq!(
        h.service
            .poll(&who, agent(), None, None)
            .await
            .unwrap()
            .probe_tests
            .len(),
        1
    );
    let other = h
        .tokens
        .create(
            tenant(),
            AgentName::parse("second").unwrap(),
            Region::parse("home").unwrap(),
        )
        .await
        .unwrap();
    let thief = h
        .tokens
        .authenticate(other.secret.expose_secret())
        .await
        .unwrap()
        .unwrap();
    let result = json!({ "outcome": "forged" });
    let refused = h
        .service
        .complete_probe_test(&thief, agent(), test.id, &result)
        .await;
    assert!(
        matches!(refused, Err(AppError::NotFound { entity: "agent" })),
        "{refused:?}"
    );
    let still = h.tests.get(&actor(Role::Operator), test.id).await.unwrap();
    assert_eq!(still.status, ProbeTestStatus::Running);
    assert_eq!(still.result, None);
}

#[tokio::test]
async fn every_role_lists_agents_with_whether_they_are_alive() {
    let h = harness();
    let who = principal(&h).await;
    h.service.register(&who, registration()).await.unwrap();
    let all = PageRequest {
        after: None,
        limit: 50,
    };
    let (_, listed) = h
        .directory
        .list(&actor(Role::Viewer), None, all)
        .await
        .unwrap();
    assert_eq!(listed.items.len(), 1);
    assert!(listed.items[0].1);
    let (_, dead) = h
        .directory
        .list(&actor(Role::Viewer), Some(false), all)
        .await
        .unwrap();
    assert!(dead.items.is_empty());
    h.clock.advance(SignedDuration::from_secs(16));
    let (_, listed) = h
        .directory
        .list(&actor(Role::Viewer), None, all)
        .await
        .unwrap();
    assert!(!listed.items[0].1);
    let (_, live) = h
        .directory
        .list(&actor(Role::Viewer), Some(true), all)
        .await
        .unwrap();
    assert!(live.items.is_empty());
    let (_, dead) = h
        .directory
        .list(&actor(Role::Viewer), Some(false), all)
        .await
        .unwrap();
    assert_eq!(dead.items.len(), 1);
}

/// An agent that deregistered as it stopped is not live, however recently it was seen: the
/// engine moves its endpoints at its next pass, so the console must not show it serving them.
/// The stopping agent deregisters a second after its last heartbeat, well inside the 15 s
/// liveness timeout, so only its deregistration can make it not live.
#[tokio::test]
async fn a_deregistered_agent_is_listed_as_not_live_at_once() {
    let h = harness();
    let who = principal(&h).await;
    let RegisterAnswer::Registered(running) =
        h.service.register(&who, registration()).await.unwrap()
    else {
        panic!("not registered");
    };
    let RegisterAnswer::Registered(stopping) =
        h.service.register(&who, registration()).await.unwrap()
    else {
        panic!("not registered");
    };
    h.clock.advance(SignedDuration::from_secs(10));
    for agent in [running.agent_id, stopping.agent_id] {
        h.service.heartbeat(&who, agent, None).await.unwrap();
    }
    h.clock.advance(SignedDuration::from_secs(1));
    h.service.deregister(&who, stopping.agent_id).await.unwrap();
    let all = PageRequest {
        after: None,
        limit: 50,
    };
    let viewer = actor(Role::Viewer);
    let ids = |page: &Page<(AgentRecord, bool)>| {
        page.items
            .iter()
            .map(|(agent, live)| (agent.id, *live))
            .collect::<Vec<_>>()
    };
    let (at, listed) = h.directory.list(&viewer, None, all).await.unwrap();
    let mut expected = vec![(running.agent_id, true), (stopping.agent_id, false)];
    expected.sort_by_key(|(id, _)| id.as_uuid());
    assert_eq!(ids(&listed), expected);
    let gone = listed
        .items
        .iter()
        .find(|(agent, _)| agent.id == stopping.agent_id)
        .unwrap();
    assert_eq!(gone.0.deregistered_at, Some(at));
    let (_, live) = h.directory.list(&viewer, Some(true), all).await.unwrap();
    assert_eq!(ids(&live), [(running.agent_id, true)]);
    let (_, dead) = h.directory.list(&viewer, Some(false), all).await.unwrap();
    assert_eq!(ids(&dead), [(stopping.agent_id, false)]);
}
