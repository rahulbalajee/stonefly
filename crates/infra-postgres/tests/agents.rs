//! Agents, assignments, ingestion and the engine against a real PostgreSQL (ADR 0013, ADR
//! 0015): tokens stored hashed, fencing by generation, exactly one status change under two
//! ingesters, staleness and claims that skip each other's rows, rollups that are exact and
//! idempotent, and partitions created and dropped on a fixed clock. Start the database first:
//! `just deps-up`.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use stonefly_application::agents::{AgentDirectory, AgentPrincipal, AgentService, AgentSettings};
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::engine::{
    EngineService, EngineSettings, EngineStores, NOT_PROBED, RendezvousPlanner, RetentionPlan,
};
use stonefly_application::ingest::{
    BatchInput, IngestService, IngestWindow, heard_at, judge_report,
};
use stonefly_application::monitoring::{
    AuthProfileService, CreateAuthProfile, EndpointService, IngestScrubber, ProbeProfileService,
    ProbeSecrets, UpdateEndpoint, UpdateProbeProfile, UpdatedEndpoint,
};
use stonefly_application::ports::{
    AgentCap, AgentRegistration, AgentRepository, AgentSeen, AgentToken, AgentTokenRepository,
    AssignmentStore, CompleteOutcome, Expiry, IngestOutcome, IngestStore, IngestUnit, Judgement,
    MemoryReset, MemoryResetCause, PartitionStore, PollInput, ProbeTest, ProbeTestRepository,
    ProbeTestStatus, ReadInput, RegisterOutcome, RepoError, ReportInput, ReportJudge, RollupStore,
    SampleInput, StaleJudge, StalenessStore, Standing, TokenHash, WriteOutcome,
};
use stonefly_application::ports::{
    AuthProfileRepository, ChangeSource, ChannelRepository, EndpointRepository, Page, PageRequest,
    ProbeProfileRepository, StatusStore, TenantRepository, TimeRange,
};
use stonefly_domain::agents::{AgentId, AgentName, AgentTokenId, Capabilities, Region};
use stonefly_domain::identity::{Actor, Role, Tenant, TenantId, TenantName, TenantSlug, UserId};
use stonefly_domain::monitoring::{
    AllowedHosts, AuthProfile, AuthProfileId, AuthProfileName, Channel, ChannelId, ChannelName,
    Credential, CredentialSummary, Endpoint, EndpointChanges, EndpointId, EndpointName,
    EndpointSource, Labels, NamedProbeProfile, NewAuthProfile, NewChannel, NewEndpoint,
    NewProbeProfile, PlaybackUrl, ProbeProfileChanges, ProbeProfileDescription, ProbeProfileId,
    ProbeProfileName, StaticCredential, StreamFormat,
};
use stonefly_domain::probe::{
    CheckKind, CheckSeverities, EndpointState, FailureKind, FetchFailure, ProbeProfile,
    ProfileKind, ReadOutcome, RenditionKey, RenditionRead, RenditionSnapshot, SampleOutcome,
    SegmentSample, Severity, Status,
};
use stonefly_infra_postgres::{
    MAX_PASS_ADVANCE, PARTITION_LOCK_TIMEOUT, PgAgentRepository, PgAgentTokenRepository,
    PgAuthProfileRepository, PgChannelRepository, PgEndpointRepository, PgEngineStore,
    PgIngestStore, PgProbeProfileRepository, PgProbeTestRepository, PgStatusStore,
    PgTenantRepository, STATUS_TRANSACTION_TIMEOUT,
};
use stonefly_protocol as protocol;
use stonefly_testkit::{FakeCipher, FixedClock, SequentialIds};
use uuid::Uuid;

/// 2027-01-15T08:00:00Z, at microsecond precision as PostgreSQL stores it.
fn now() -> Timestamp {
    Timestamp::constant(1_800_000_000, 0)
}

fn plus(seconds: f64) -> Timestamp {
    now()
        .checked_add(SignedDuration::from_secs_f64(seconds))
        .unwrap()
}

const HOME: u128 = 1;
const OTHER: u128 = 2;
const CHANNEL: u128 = 10;
const ENDPOINT: u128 = 20;
const TOKEN: u128 = 30;
const AGENT_A: u128 = 40;
const AGENT_B: u128 = 41;

fn tenant(n: u128) -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(n))
}

fn endpoint_id(n: u128) -> EndpointId {
    EndpointId::from_uuid(Uuid::from_u128(n))
}

fn agent_id(n: u128) -> AgentId {
    AgentId::from_uuid(Uuid::from_u128(n))
}

fn audit(n: u128, tenant: TenantId, action: &'static str) -> AuditEntry {
    AuditEntry {
        id: Uuid::from_u128(n),
        tenant_id: tenant,
        occurred_at: now(),
        actor: AuditActor::System("test"),
        action,
        target_kind: "test",
        target_id: None,
        details: json!({}),
    }
}

async fn seed_tenants(pool: &PgPool) {
    let repo = PgTenantRepository::new(pool.clone());
    for (n, slug) in [(HOME, "home"), (OTHER, "other")] {
        let t = Tenant::new(
            tenant(n),
            TenantSlug::parse(slug).unwrap(),
            TenantName::parse(slug).unwrap(),
            now(),
        );
        repo.insert(&t, &audit(9000 + n, tenant(n), "tenant.created"))
            .await
            .unwrap();
    }
}

fn endpoint(n: u128, auth: Option<AuthProfileId>) -> Endpoint {
    Endpoint::new(NewEndpoint {
        id: endpoint_id(n),
        tenant_id: tenant(HOME),
        channel_id: ChannelId::from_uuid(Uuid::from_u128(CHANNEL)),
        name: EndpointName::parse(&format!("cdn {n}")).unwrap(),
        labels: Labels::default(),
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn.example.com/live/master.m3u8").unwrap(),
        },
        auth_profile_id: auth,
        probe_profile_id: ProbeProfileId::STANDARD,
        enabled: true,
        now: now(),
    })
}

/// A channel with endpoints `ENDPOINT..ENDPOINT + count`.
async fn seed_channel(pool: &PgPool, count: u128) -> Vec<Endpoint> {
    let channel = Channel::new(NewChannel {
        id: ChannelId::from_uuid(Uuid::from_u128(CHANNEL)),
        tenant_id: tenant(HOME),
        name: ChannelName::parse("Sports 1").unwrap(),
        labels: Labels::default(),
        now: now(),
    });
    let endpoints: Vec<_> = (0..count).map(|i| endpoint(ENDPOINT + i, None)).collect();
    let outcome = PgChannelRepository::new(pool.clone())
        .insert(
            &channel,
            &endpoints,
            &[audit(100, tenant(HOME), "channel.created")],
        )
        .await
        .unwrap();
    assert_eq!(outcome, WriteOutcome::Written);
    endpoints
}

fn token(n: u128, tenant_n: u128, name: &str) -> AgentToken {
    AgentToken {
        id: AgentTokenId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(tenant_n),
        name: AgentName::parse(name).unwrap(),
        region: Region::parse("home").unwrap(),
        created_at: now(),
        revoked_at: None,
    }
}

fn hash(byte: u8) -> TokenHash {
    TokenHash([byte; 32])
}

async fn seed_token(pool: &PgPool) {
    let outcome = PgAgentTokenRepository::new(pool.clone())
        .insert(
            &token(TOKEN, HOME, "home agents"),
            &hash(7),
            &audit(200, tenant(HOME), "agent_token.created"),
        )
        .await
        .unwrap();
    assert_eq!(outcome, WriteOutcome::Written);
}

fn registration(agent: u128, at: Timestamp) -> AgentRegistration {
    AgentRegistration {
        id: agent_id(agent),
        tenant_id: tenant(HOME),
        token_id: AgentTokenId::from_uuid(Uuid::from_u128(TOKEN)),
        region: Region::parse("home").unwrap(),
        name: AgentName::parse(&format!("agent {agent}")).unwrap(),
        agent_version: "0.1.0".to_owned(),
        protocol_version: 1,
        capabilities: Capabilities::all(),
        at,
    }
}

/// Room for every agent a test registers, all counted live.
fn roomy() -> AgentCap {
    AgentCap {
        live_since: plus(-3600.0),
        max: 64,
    }
}

async fn register(pool: &PgPool, agent: u128, at: Timestamp) {
    let outcome = PgAgentRepository::new(pool.clone())
        .register(&registration(agent, at), roomy())
        .await
        .unwrap();
    assert_eq!(outcome, RegisterOutcome::Registered);
}

/// Partitions for the test's clock, as the engine creates them at start.
async fn partitions(pool: &PgPool) {
    let plan = RetentionPlan::default();
    PgEngineStore::new(pool.clone())
        .maintain(&plan.at(now()))
        .await
        .unwrap()
        .unwrap();
}

/// Everything ingestion needs: tenant, channel, endpoints, a token, agent A live, partitions,
/// and every endpoint assigned (to A, the only agent).
async fn seed_assigned(pool: &PgPool, endpoints: u128) {
    seed_tenants(pool).await;
    seed_channel(pool, endpoints).await;
    seed_token(pool).await;
    register(pool, AGENT_A, now()).await;
    partitions(pool).await;
    let summary = PgEngineStore::new(pool.clone())
        .rebalance(now(), plus(-15.0), &RendezvousPlanner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.moved, u32::try_from(endpoints).unwrap());
}

fn key() -> RenditionKey {
    RenditionKey::parse("video/720p.m3u8").unwrap()
}

fn healthy(sequence: u64) -> RenditionSnapshot {
    RenditionSnapshot {
        target_duration: SignedDuration::from_secs(6),
        newest_sequence: sequence,
        segment_count: 5,
        newest_segment_duration: SignedDuration::from_secs(6),
        newest_segment_start: None,
        mean_segment_duration: SignedDuration::from_secs(6),
        cadence_spread: Some(SignedDuration::ZERO),
        ended: false,
        gaps: None,
        timeline_breaks: Vec::new(),
        timeline_breaks_known_from: sequence.saturating_sub(4),
        spec_warnings: Vec::new(),
        longest_segment_duration: None,
        skipped_segments: None,
    }
}

fn read(at: f64, outcome: ReadOutcome) -> ReadInput {
    ReadInput {
        read: RenditionRead {
            rendition: key(),
            started_at: plus(at),
            elapsed: SignedDuration::from_millis(80),
            outcome,
        },
        stored: json!({ "rendition": "video/720p.m3u8", "at": at }),
        bytes: 900,
    }
}

fn ok(at: f64, sequence: u64) -> ReadInput {
    read(at, ReadOutcome::Ok(healthy(sequence)))
}

fn failed(at: f64) -> ReadInput {
    read(
        at,
        ReadOutcome::Failed(FetchFailure {
            kind: FailureKind::HttpStatus(503),
            detail: "503 from the origin".to_owned(),
        }),
    )
}

fn sample(at: f64, sequence: u64) -> SampleInput {
    SampleInput {
        sample: SegmentSample {
            rendition: key(),
            sequence,
            started_at: plus(at),
            segment_duration: SignedDuration::from_secs(6),
            outcome: SampleOutcome::Downloaded {
                time_to_first_byte: SignedDuration::from_millis(40),
                total: SignedDuration::from_millis(600),
                bytes: 250_000,
            },
        },
        request: Some(json!({ "url": "https://cdn.example.com/live/seg.ts" })),
        bytes: 250_000,
    }
}

fn report(endpoint: u128, generation: i64, polls: Vec<ReadInput>) -> ReportInput {
    ReportInput {
        endpoint_id: endpoint_id(endpoint),
        generation,
        clock_offset: Some(SignedDuration::ZERO),
        polls: polls
            .into_iter()
            .map(|read| PollInput {
                ladder: None,
                renditions: vec![read],
            })
            .collect(),
        samples: Vec::new(),
    }
}

/// The ingestion service's judge, without the service.
struct Judge<'a>(&'a ReportInput);

impl ReportJudge for Judge<'_> {
    fn judge(
        &self,
        state: &mut EndpointState,
        profile: ProfileKind,
        severities: &CheckSeverities,
    ) -> Judgement {
        judge_report(state, self.0, profile, severities)
    }
}

async fn ingest(
    pool: &PgPool,
    agent: u128,
    batch: u128,
    report: &ReportInput,
    ids: &SequentialIds,
) -> IngestOutcome {
    PgIngestStore::new(pool.clone())
        .ingest(
            IngestUnit {
                tenant: tenant(HOME),
                agent: agent_id(agent),
                batch_id: Uuid::from_u128(batch),
                report,
                received_at: plus(30.0),
                heard_at: heard_at(report, plus(30.0)).unwrap(),
            },
            &Judge(report),
            ids,
        )
        .await
        .unwrap()
}

async fn changes(pool: &PgPool) -> Vec<(String, String, String)> {
    sqlx::query_as("select from_status, to_status, source from status_changes order by at, id")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn count(pool: &PgPool, table: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table}")))
        .fetch_one(pool)
        .await
        .unwrap()
}

// --- tokens and agents ------------------------------------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn tokens_are_found_by_hash_named_uniquely_and_revoked_for_good(pool: PgPool) {
    seed_tenants(&pool).await;
    let tokens = PgAgentTokenRepository::new(pool.clone());
    let home = token(TOKEN, HOME, "home agents");
    tokens
        .insert(
            &home,
            &hash(7),
            &audit(200, tenant(HOME), "agent_token.created"),
        )
        .await
        .unwrap();

    assert_eq!(
        tokens.find_live(&hash(7)).await.unwrap(),
        Some(home.clone())
    );
    assert_eq!(tokens.find_live(&hash(8)).await.unwrap(), None);
    // Names are unique among live tokens, ignoring case; another tenant may reuse one.
    assert_eq!(
        tokens
            .insert(
                &token(TOKEN + 1, HOME, "HOME AGENTS"),
                &hash(8),
                &audit(201, tenant(HOME), "agent_token.created"),
            )
            .await
            .unwrap(),
        WriteOutcome::NameTaken
    );
    assert_eq!(
        tokens
            .insert(
                &token(TOKEN + 2, OTHER, "home agents"),
                &hash(9),
                &audit(202, tenant(OTHER), "agent_token.created"),
            )
            .await
            .unwrap(),
        WriteOutcome::Written
    );

    let id = home.id;
    assert_eq!(
        tokens
            .revoke(tenant(OTHER), id, now(), &audit(203, tenant(OTHER), "x"))
            .await
            .unwrap(),
        WriteOutcome::NotFound
    );
    assert_eq!(
        tokens
            .revoke(
                tenant(HOME),
                id,
                plus(1.0),
                &audit(204, tenant(HOME), "agent_token.revoked")
            )
            .await
            .unwrap(),
        WriteOutcome::Written
    );
    assert_eq!(tokens.find_live(&hash(7)).await.unwrap(), None);
    assert_eq!(
        tokens
            .revoke(tenant(HOME), id, plus(2.0), &audit(205, tenant(HOME), "x"))
            .await
            .unwrap(),
        WriteOutcome::NotFound
    );
    let listed = tokens.list(tenant(HOME)).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].revoked_at, Some(plus(1.0)));
    // Only the hash is stored, and the audit rows carry no token material.
    let stored: Vec<u8> = sqlx::query_scalar("select token_hash from agent_tokens where id = $1")
        .bind(id.as_uuid())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, [7; 32]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_agent_id_belongs_to_the_token_that_registered_it(pool: PgPool) {
    seed_tenants(&pool).await;
    seed_token(&pool).await;
    let agents = PgAgentRepository::new(pool.clone());
    register(&pool, AGENT_A, plus(5.0)).await;
    PgAgentTokenRepository::new(pool.clone())
        .insert(
            &token(TOKEN + 1, HOME, "second"),
            &hash(8),
            &audit(201, tenant(HOME), "agent_token.created"),
        )
        .await
        .unwrap();
    let other = AgentTokenId::from_uuid(Uuid::from_u128(TOKEN + 1));
    assert!(
        !agents
            .touch(other, agent_id(AGENT_A), plus(7.0), None)
            .await
            .unwrap()
    );
    assert!(
        agents
            .touch(
                AgentTokenId::from_uuid(Uuid::from_u128(TOKEN)),
                agent_id(AGENT_A),
                plus(8.0),
                Some(SignedDuration::from_millis(-250)),
            )
            .await
            .unwrap()
    );
    let all = PageRequest {
        after: None,
        limit: 50,
    };
    let listed = agents
        .list(tenant(HOME), AgentSeen::Any, all)
        .await
        .unwrap()
        .items;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].last_seen_at, plus(8.0));
    assert_eq!(listed[0].registered_at, plus(5.0));
    assert_eq!(
        listed[0].clock_offset,
        Some(SignedDuration::from_millis(-250))
    );
    assert_eq!(listed[0].capabilities, Capabilities::all());
    assert!(
        agents
            .list(tenant(OTHER), AgentSeen::Any, all)
            .await
            .unwrap()
            .items
            .is_empty()
    );
}

/// Agents accumulate (a restarted process is a new agent), so the list is paged by id and
/// filters on when each was last seen.
#[sqlx::test(migrations = "../../migrations")]
async fn agents_are_listed_a_page_at_a_time_live_or_dead(pool: PgPool) {
    seed_tenants(&pool).await;
    seed_token(&pool).await;
    for (agent, seen) in [(AGENT_A, 0.0), (AGENT_B, 20.0), (AGENT_B + 1, 30.0)] {
        register(&pool, agent, plus(seen)).await;
    }
    let agents = PgAgentRepository::new(pool.clone());
    let first = agents
        .list(
            tenant(HOME),
            AgentSeen::Any,
            PageRequest {
                after: None,
                limit: 2,
            },
        )
        .await
        .unwrap();
    let ids = |page: &Page<_>| -> Vec<Uuid> {
        page.items
            .iter()
            .map(|agent: &stonefly_application::ports::AgentRecord| agent.id.as_uuid())
            .collect()
    };
    assert_eq!(
        ids(&first),
        [Uuid::from_u128(AGENT_A), Uuid::from_u128(AGENT_B)]
    );
    assert_eq!(first.next_after, Some(Uuid::from_u128(AGENT_B)));
    let second = agents
        .list(
            tenant(HOME),
            AgentSeen::Any,
            PageRequest {
                after: first.next_after,
                limit: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(ids(&second), [Uuid::from_u128(AGENT_B + 1)]);
    assert_eq!(second.next_after, None);
    let all = PageRequest {
        after: None,
        limit: 50,
    };
    let live = agents
        .list(tenant(HOME), AgentSeen::Live(plus(20.0)), all)
        .await
        .unwrap();
    assert_eq!(
        ids(&live),
        [Uuid::from_u128(AGENT_B), Uuid::from_u128(AGENT_B + 1)]
    );
    let dead = agents
        .list(tenant(HOME), AgentSeen::Gone(plus(20.0)), all)
        .await
        .unwrap();
    assert_eq!(ids(&dead), [Uuid::from_u128(AGENT_A)]);

    // One that deregistered as it stopped is gone at once, though seen within the timeout.
    register(&pool, AGENT_B + 2, plus(30.0)).await;
    let token = AgentTokenId::from_uuid(Uuid::from_u128(TOKEN));
    assert_eq!(
        agents
            .deregister(token, agent_id(AGENT_B + 2), plus(31.0))
            .await
            .unwrap(),
        Standing::Current
    );
    let live = agents
        .list(tenant(HOME), AgentSeen::Live(plus(20.0)), all)
        .await
        .unwrap();
    assert_eq!(
        ids(&live),
        [Uuid::from_u128(AGENT_B), Uuid::from_u128(AGENT_B + 1)]
    );
    let dead = agents
        .list(tenant(HOME), AgentSeen::Gone(plus(20.0)), all)
        .await
        .unwrap();
    assert_eq!(
        ids(&dead),
        [Uuid::from_u128(AGENT_A), Uuid::from_u128(AGENT_B + 2)]
    );
}

/// The console's agent list over PostgreSQL, in the case Codex raised: an agent heartbeats,
/// then deregisters as it stops a second later, well inside the liveness timeout. The list
/// shows it not live at once, whole and under either filter, as the engine judges it (its
/// endpoints move at the next pass); the agent that keeps polling stays live.
#[sqlx::test(migrations = "../../migrations")]
async fn an_agent_that_deregisters_after_its_heartbeat_is_listed_as_not_live(pool: PgPool) {
    seed_tenants(&pool).await;
    seed_token(&pool).await;
    let agents = PgAgentRepository::new(pool.clone());
    let token = AgentTokenId::from_uuid(Uuid::from_u128(TOKEN));
    for agent in [AGENT_A, AGENT_B] {
        register(&pool, agent, now()).await;
        assert!(
            agents
                .touch(token, agent_id(agent), plus(10.0), None)
                .await
                .unwrap()
        );
    }
    assert_eq!(
        agents
            .deregister(token, agent_id(AGENT_A), plus(11.0))
            .await
            .unwrap(),
        Standing::Current
    );
    let directory = AgentDirectory::new(
        Arc::new(agents),
        Arc::new(FixedClock::at(plus(12.0))),
        AgentSettings::default().liveness_timeout,
    );
    let viewer = Actor::new(
        tenant(HOME),
        UserId::from_uuid(Uuid::from_u128(0xbbbb)),
        Role::Viewer,
    );
    let all = PageRequest {
        after: None,
        limit: 50,
    };
    let listed = |live: Option<bool>| {
        let directory = &directory;
        let viewer = &viewer;
        async move {
            let (_, page) = directory.list(viewer, live, all).await.unwrap();
            page.items
                .into_iter()
                .map(|(agent, live)| (agent.id.as_uuid(), agent.deregistered_at, live))
                .collect::<Vec<_>>()
        }
    };
    let stopped = (Uuid::from_u128(AGENT_A), Some(plus(11.0)), false);
    let polling = (Uuid::from_u128(AGENT_B), None, true);
    assert_eq!(listed(None).await, [stopped, polling]);
    assert_eq!(listed(Some(true)).await, [polling]);
    assert_eq!(listed(Some(false)).await, [stopped]);
}

/// A token's live agents are capped, counted under the token row's lock so registrations at
/// once cannot both take the last place; agents that stopped do not count, and a revoked
/// token registers none.
#[sqlx::test(migrations = "../../migrations")]
async fn a_tokens_live_agents_are_capped_even_when_registering_at_once(pool: PgPool) {
    seed_tenants(&pool).await;
    seed_token(&pool).await;
    let agents = PgAgentRepository::new(pool.clone());
    let cap = AgentCap {
        live_since: plus(-15.0),
        max: 3,
    };
    // An agent last seen before the cap's window does not count.
    assert_eq!(
        agents
            .register(&registration(AGENT_A, plus(-60.0)), cap)
            .await
            .unwrap(),
        RegisterOutcome::Registered
    );
    // Every registration starts while the token row is held, so all of them are under way
    // at once when it is let go: without the lock on the token row they would each count
    // the same live agents, and all take a place.
    let mut gate = pool.begin().await.unwrap();
    sqlx::query("select 1 from agent_tokens where id = $1 for update")
        .bind(Uuid::from_u128(TOKEN))
        .execute(&mut *gate)
        .await
        .unwrap();
    // A connection for each, so none waits for another to finish.
    let wide = PgPoolOptions::new()
        .max_connections(10)
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let mut racing = tokio::task::JoinSet::new();
    for n in 0..8_u128 {
        let agents = PgAgentRepository::new(wide.clone());
        racing.spawn(async move {
            agents
                .register(&registration(AGENT_B + 10 + n, now()), cap)
                .await
                .unwrap()
        });
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    gate.commit().await.unwrap();
    let outcomes = racing.join_all().await;
    let registered = outcomes
        .iter()
        .filter(|outcome| **outcome == RegisterOutcome::Registered)
        .count();
    assert_eq!(registered, 3, "{outcomes:?}");
    assert_eq!(count(&pool, "agents").await, 4);

    PgAgentTokenRepository::new(pool.clone())
        .revoke(
            tenant(HOME),
            AgentTokenId::from_uuid(Uuid::from_u128(TOKEN)),
            plus(1.0),
            &audit(202, tenant(HOME), "agent_token.revoked"),
        )
        .await
        .unwrap();
    assert_eq!(
        agents
            .register(
                &registration(AGENT_B + 30, plus(2.0)),
                AgentCap {
                    live_since: plus(1000.0),
                    max: 3,
                }
            )
            .await
            .unwrap(),
        RegisterOutcome::Revoked
    );
}

/// A revoked token's agent is refused at its next request, and loses its endpoints at the
/// engine's next pass however recently it was seen: it is never handed another credential.
/// A held poll sees the revocation without touching the agent.
#[sqlx::test(migrations = "../../migrations")]
async fn a_revoked_tokens_agent_is_neither_touched_nor_live(pool: PgPool) {
    seed_tenants(&pool).await;
    seed_channel(&pool, 6).await;
    seed_token(&pool).await;
    let tokens = PgAgentTokenRepository::new(pool.clone());
    tokens
        .insert(
            &token(TOKEN + 1, HOME, "second"),
            &hash(8),
            &audit(201, tenant(HOME), "agent_token.created"),
        )
        .await
        .unwrap();
    register(&pool, AGENT_A, now()).await;
    let mut second = registration(AGENT_B, now());
    second.token_id = AgentTokenId::from_uuid(Uuid::from_u128(TOKEN + 1));
    let agents = PgAgentRepository::new(pool.clone());
    assert_eq!(
        agents.register(&second, roomy()).await.unwrap(),
        RegisterOutcome::Registered
    );
    let first = AgentTokenId::from_uuid(Uuid::from_u128(TOKEN));
    assert_eq!(
        agents.standing(first, agent_id(AGENT_A)).await.unwrap(),
        Standing::Current
    );
    assert_eq!(
        agents.standing(first, agent_id(AGENT_B)).await.unwrap(),
        Standing::Unknown
    );
    let engine = PgEngineStore::new(pool.clone());
    engine
        .rebalance(now(), plus(-15.0), &RendezvousPlanner)
        .await
        .unwrap()
        .unwrap();
    let held_by_b = |owners: &[(Uuid, Option<Uuid>, i64)]| {
        owners
            .iter()
            .filter(|(_, owner, _)| *owner == Some(Uuid::from_u128(AGENT_B)))
            .count()
    };
    assert!(held_by_b(&owners(&pool).await) > 0);

    tokens
        .revoke(
            tenant(HOME),
            second.token_id,
            plus(1.0),
            &audit(202, tenant(HOME), "agent_token.revoked"),
        )
        .await
        .unwrap();
    assert!(
        !agents
            .touch(second.token_id, agent_id(AGENT_B), plus(2.0), None)
            .await
            .unwrap()
    );
    assert_eq!(
        agents
            .standing(second.token_id, agent_id(AGENT_B))
            .await
            .unwrap(),
        Standing::Revoked
    );
    // Seen a moment ago, yet not live.
    let summary = engine
        .rebalance(plus(3.0), plus(-12.0), &RendezvousPlanner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.live_agents, 1);
    let after = owners(&pool).await;
    assert_eq!(held_by_b(&after), 0);
    assert!(
        after
            .iter()
            .all(|(_, owner, _)| *owner == Some(Uuid::from_u128(AGENT_A)))
    );
}

/// An agent that deregisters as it stops hands its endpoints over at the engine's next pass,
/// long before its liveness timeout: each moves with a new generation, so whatever it sends late
/// is fenced, and each keeps its stored state, so none reads unknown for the handover and the
/// new owner resumes from it. The agent is gone for its own requests, frees its place under
/// the token's cap at once, and a repeat changes nothing. Another tenant's token, an id nobody
/// has, or a revoked token mark nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn a_deregistered_agent_hands_its_endpoints_over_at_the_next_pass(pool: PgPool) {
    seed_assigned(&pool, 3).await;
    register(&pool, AGENT_B, now()).await;
    let ids = SequentialIds::default();
    for i in 0..3 {
        ingest(
            &pool,
            AGENT_A,
            10 + i,
            &report(ENDPOINT + i, 1, vec![ok(0.0, 100)]),
            &ids,
        )
        .await;
    }
    let before = changes(&pool).await;
    assert_eq!(before.len(), 3);
    let tokens = PgAgentTokenRepository::new(pool.clone());
    tokens
        .insert(
            &token(TOKEN + 1, OTHER, "their agents"),
            &hash(8),
            &audit(201, tenant(OTHER), "agent_token.created"),
        )
        .await
        .unwrap();
    let theirs = AgentTokenId::from_uuid(Uuid::from_u128(TOKEN + 1));
    let ours = AgentTokenId::from_uuid(Uuid::from_u128(TOKEN));
    let agents = PgAgentRepository::new(pool.clone());
    let a = agent_id(AGENT_A);

    assert_eq!(
        agents.deregister(theirs, a, plus(1.0)).await.unwrap(),
        Standing::Unknown
    );
    assert_eq!(
        agents
            .deregister(ours, agent_id(0xdead), plus(1.0))
            .await
            .unwrap(),
        Standing::Unknown
    );
    assert_eq!(agents.standing(ours, a).await.unwrap(), Standing::Current);

    for at in [1.0, 2.0] {
        assert_eq!(
            agents.deregister(ours, a, plus(at)).await.unwrap(),
            Standing::Current
        );
    }
    let deregistered_at = |records: Vec<stonefly_application::ports::AgentRecord>, agent| {
        records
            .into_iter()
            .find(|record| record.id == agent_id(agent))
            .unwrap()
            .deregistered_at
    };
    let all = PageRequest {
        after: None,
        limit: 50,
    };
    let listed = agents
        .list(tenant(HOME), AgentSeen::Any, all)
        .await
        .unwrap()
        .items;
    assert_eq!(deregistered_at(listed.clone(), AGENT_A), Some(plus(1.0)));
    assert_eq!(deregistered_at(listed, AGENT_B), None);
    assert_eq!(agents.standing(ours, a).await.unwrap(), Standing::Unknown);
    assert!(!agents.touch(ours, a, plus(2.0), None).await.unwrap());
    // Its place under the cap is free at once: B and a newcomer fit under a cap of two.
    let cap = AgentCap {
        live_since: plus(-15.0),
        max: 2,
    };
    assert_eq!(
        agents
            .register(&registration(AGENT_B + 1, plus(2.0)), cap)
            .await
            .unwrap(),
        RegisterOutcome::Registered
    );

    // Seen two seconds ago, yet not live: the next pass moves all three, to B or the newcomer.
    let summary = PgEngineStore::new(pool.clone())
        .rebalance(plus(2.0), plus(-13.0), &RendezvousPlanner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((summary.live_agents, summary.moved), (2, 3));
    let after = owners(&pool).await;
    assert!(
        after
            .iter()
            .all(|(_, owner, generation)| *owner != Some(a.as_uuid()) && *generation == 2),
        "{after:?}"
    );
    assert_eq!(
        ingest(
            &pool,
            AGENT_A,
            20,
            &report(ENDPOINT, 1, vec![ok(1.0, 101)]),
            &ids
        )
        .await,
        IngestOutcome::Fenced {
            current_generation: Some(2)
        }
    );
    for i in 0..3 {
        assert_eq!(state_row(&pool, ENDPOINT + i).await.0, "up");
    }
    assert_eq!(changes(&pool).await, before);
    // The new owner resumes from the stored state: a healthy read changes nothing.
    let (_, owner, _) = after[0];
    let new_owner = owner.unwrap().as_u128();
    let outcome = ingest(
        &pool,
        new_owner,
        21,
        &report(ENDPOINT, 2, vec![ok(6.0, 101)]),
        &ids,
    )
    .await;
    assert!(
        matches!(&outcome, IngestOutcome::Stored { changes, .. } if changes.is_empty()),
        "{outcome:?}"
    );

    // A token revoked meanwhile marks nothing.
    tokens
        .revoke(
            tenant(HOME),
            ours,
            plus(3.0),
            &audit(202, tenant(HOME), "agent_token.revoked"),
        )
        .await
        .unwrap();
    assert_eq!(
        agents
            .deregister(ours, agent_id(AGENT_B), plus(4.0))
            .await
            .unwrap(),
        Standing::Revoked
    );
    assert_eq!(
        deregistered_at(
            agents
                .list(tenant(HOME), AgentSeen::Any, all)
                .await
                .unwrap()
                .items,
            AGENT_B
        ),
        None
    );
}

/// No index of `agents` covers a column a heartbeat writes, so heartbeats can stay on their
/// page (HOT updates) instead of touching every index each second per agent.
#[sqlx::test(migrations = "../../migrations")]
async fn no_index_of_agents_covers_what_a_heartbeat_writes(pool: PgPool) {
    let indexes: Vec<String> =
        sqlx::query_scalar("select indexdef from pg_indexes where tablename = 'agents'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(
        indexes.iter().any(|def| def.contains("(token_id)")),
        "{indexes:?}"
    );
    for def in &indexes {
        assert!(
            !def.contains("last_seen_at") && !def.contains("clock_offset_ms"),
            "{def}"
        );
    }
}

/// The engine forgets agents dead past the retention that hold nothing, so the table does not
/// grow with every restart: an agent seen within the retention, or running a probe test, is
/// kept; a test a forgotten agent finished keeps its result.
#[sqlx::test(migrations = "../../migrations")]
async fn the_engine_forgets_agents_dead_past_the_retention_that_hold_nothing(pool: PgPool) {
    seed_tenants(&pool).await;
    seed_channel(&pool, 4).await;
    seed_token(&pool).await;
    let day = 86_400.0;
    // Long dead: one finished a probe test, one runs one; recently dead; live.
    register(&pool, AGENT_A, plus(-2.0 * day)).await;
    register(&pool, AGENT_B, plus(-2.0 * day)).await;
    register(&pool, AGENT_B + 1, plus(-3600.0)).await;
    register(&pool, AGENT_B + 2, now()).await;
    let tests = PgProbeTestRepository::new(pool.clone());
    let url = "https://cdn.example.com/live/master.m3u8";
    for (n, agent) in [(601, AGENT_A), (602, AGENT_B)] {
        tests
            .insert(
                &probe_test(n, None, url),
                &audit(n, tenant(HOME), "x"),
                ANY_OPEN,
            )
            .await
            .unwrap();
        sqlx::query(
            "update probe_tests set status = 'running', agent_id = $2, claimed_at = $3::timestamptz
              where id = $1",
        )
        .bind(Uuid::from_u128(n))
        .bind(Uuid::from_u128(agent))
        .bind(plus(-2.0 * day).to_string())
        .execute(&pool)
        .await
        .unwrap();
    }
    assert_eq!(
        tests
            .complete(
                tenant(HOME),
                Uuid::from_u128(601),
                agent_id(AGENT_A),
                &json!({ "outcome": "done" }),
                plus(-2.0 * day),
            )
            .await
            .unwrap(),
        CompleteOutcome::Completed
    );

    let server = server(&pool, now());
    let summary = server.engine.rebalance().await.unwrap().unwrap();
    assert_eq!(summary.forgotten, 1);
    let left: Vec<Uuid> = sqlx::query_scalar("select id from agents order by id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        left,
        [AGENT_B, AGENT_B + 1, AGENT_B + 2].map(Uuid::from_u128)
    );
    // Every endpoint is with the live agent, none with a forgotten one.
    assert!(
        owners(&pool)
            .await
            .iter()
            .all(|(_, owner, _)| *owner == Some(Uuid::from_u128(AGENT_B + 2)))
    );
    let finished = tests
        .get(tenant(HOME), Uuid::from_u128(601))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finished.status, ProbeTestStatus::Completed);
    assert_eq!(finished.agent_id, None);
    assert_eq!(finished.result, Some(json!({ "outcome": "done" })));
    // Nothing more to forget on the next turn.
    let again = server.engine.rebalance().await.unwrap().unwrap();
    assert_eq!(again.forgotten, 0);
}

// --- assignment -------------------------------------------------------------------------------

async fn owners(pool: &PgPool) -> Vec<(Uuid, Option<Uuid>, i64)> {
    sqlx::query_as("select endpoint_id, agent_id, generation from assignments order by endpoint_id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn rendezvous_moves_only_the_dead_agents_endpoints(pool: PgPool) {
    seed_tenants(&pool).await;
    seed_channel(&pool, 40).await;
    seed_token(&pool).await;
    for agent in [AGENT_A, AGENT_B, AGENT_B + 1] {
        register(&pool, agent, now()).await;
    }
    let engine = PgEngineStore::new(pool.clone());
    engine
        .rebalance(now(), plus(-15.0), &RendezvousPlanner)
        .await
        .unwrap()
        .unwrap();
    let before = owners(&pool).await;
    let held_by = |owners: &[(Uuid, Option<Uuid>, i64)], agent: u128| {
        owners
            .iter()
            .filter(|(_, owner, _)| *owner == Some(Uuid::from_u128(agent)))
            .count()
    };
    // Every agent got a share, every endpoint generation 1.
    for agent in [AGENT_A, AGENT_B, AGENT_B + 1] {
        assert!(held_by(&before, agent) > 0, "agent {agent} got nothing");
    }
    assert!(
        before
            .iter()
            .all(|(_, owner, g)| owner.is_some() && *g == 1)
    );

    // A again later; B and B+1 stay quiet past the liveness timeout... only B+1 does.
    let agents = PgAgentRepository::new(pool.clone());
    let token = AgentTokenId::from_uuid(Uuid::from_u128(TOKEN));
    for agent in [AGENT_A, AGENT_B] {
        agents
            .touch(token, agent_id(agent), plus(20.0), None)
            .await
            .unwrap();
    }
    let summary = engine
        .rebalance(plus(20.0), plus(5.0), &RendezvousPlanner)
        .await
        .unwrap()
        .unwrap();
    let after = owners(&pool).await;
    let dead = Some(Uuid::from_u128(AGENT_B + 1));
    for ((endpoint, old, generation), (_, new, new_generation)) in before.iter().zip(&after) {
        if *old == dead {
            assert_ne!(new, old, "{endpoint} stayed with the dead agent");
            assert_eq!(*new_generation, generation + 1);
        } else {
            assert_eq!(new, old, "{endpoint} moved although its agent is alive");
            assert_eq!(new_generation, generation);
        }
    }
    assert_eq!(
        summary.moved,
        u32::try_from(held_by(&before, AGENT_B + 1)).unwrap()
    );
    assert_eq!(summary.live_agents, 2);

    // Nothing changes when nothing changed.
    let again = engine
        .rebalance(plus(21.0), plus(6.0), &RendezvousPlanner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.moved, 0);
    assert_eq!(owners(&pool).await, after);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_disabled_endpoint_is_unassigned_with_a_reason_and_a_new_generation(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    sqlx::query("update endpoints set enabled = false where id = $1")
        .bind(Uuid::from_u128(ENDPOINT))
        .execute(&pool)
        .await
        .unwrap();
    let summary = PgEngineStore::new(pool.clone())
        .rebalance(plus(1.0), plus(-14.0), &RendezvousPlanner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((summary.moved, summary.unassigned), (1, 1));
    let (agent, generation, reason): (Option<Uuid>, i64, Option<String>) = sqlx::query_as(
        "select agent_id, generation, unassigned_reason from assignments where endpoint_id = $1",
    )
    .bind(Uuid::from_u128(ENDPOINT))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((agent, generation), (None, 2));
    assert_eq!(reason.as_deref(), Some(NOT_PROBED));
    assert!(
        PgAgentRepository::new(pool.clone())
            .assignments(tenant(HOME), agent_id(AGENT_A))
            .await
            .unwrap()
            .is_empty()
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_engine_rebalances_at_a_time(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    // The other replica's turn, held open.
    let mut other = pool.begin().await.unwrap();
    let locked: bool = sqlx::query_scalar("select pg_try_advisory_xact_lock($1)")
        .bind(0x5f0f_1a01_i64)
        .fetch_one(&mut *other)
        .await
        .unwrap();
    assert!(locked);
    let turn = PgEngineStore::new(pool.clone())
        .rebalance(plus(1.0), plus(-14.0), &RendezvousPlanner)
        .await
        .unwrap();
    assert_eq!(turn, None);
    other.rollback().await.unwrap();
}

// --- ingestion --------------------------------------------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn a_report_is_judged_and_stored_with_its_status_change(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let ids = SequentialIds::default();
    let mut first = report(ENDPOINT, 1, vec![ok(0.0, 100), ok(6.0, 101)]);
    first.samples.push(sample(6.5, 101));
    let outcome = ingest(&pool, AGENT_A, 1, &first, &ids).await;
    let IngestOutcome::Stored {
        changes: stored,
        memory_reset: None,
    } = outcome
    else {
        panic!("not stored: {outcome:?}");
    };
    assert_eq!(stored.len(), 1);
    assert_eq!(
        (stored[0].from, stored[0].to),
        (Status::Unknown, Status::Up)
    );
    assert_eq!(stored[0].at, plus(0.08));
    assert_eq!(
        changes(&pool).await,
        [("unknown".into(), "up".into(), "ingest".into())]
    );
    assert_eq!(count(&pool, "probe_polls").await, 2);
    assert_eq!(count(&pool, "segment_samples").await, 1);
    let (status, reason, stale_after): (String, String, Option<Timestamp>) = {
        let row: (String, String, Option<jiff_sqlx::Timestamp>) = sqlx::query_as(
            "select status, reason, stale_after from endpoint_state where endpoint_id = $1",
        )
        .bind(Uuid::from_u128(ENDPOINT))
        .fetch_one(&pool)
        .await
        .unwrap();
        (row.0, row.1, row.2.map(|t| t.to_jiff()))
    };
    assert_eq!(status, "up");
    assert_eq!(reason, "all checks pass");
    // The last observation (the sample at 6.5 s) plus max(15 s, 3 x 6 s).
    assert_eq!(stale_after, Some(plus(24.5)));
    let channel: String = sqlx::query_scalar("select status from channel_state")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(channel, "up");

    // The same batch again (a retry after a lost answer) writes nothing.
    assert_eq!(
        ingest(&pool, AGENT_A, 1, &first, &ids).await,
        IngestOutcome::Duplicate
    );
    assert_eq!(count(&pool, "probe_polls").await, 2);

    // Later failures turn it down; each poll records the status judged after it.
    let failing = report(
        ENDPOINT,
        1,
        (0..10).map(|i| failed(12.0 + f64::from(i) * 2.0)).collect(),
    );
    let IngestOutcome::Stored { changes: later, .. } =
        ingest(&pool, AGENT_A, 2, &failing, &ids).await
    else {
        panic!("not stored");
    };
    assert!(
        later.iter().any(|change| change.to == Status::Down),
        "{later:?}"
    );
    let last_poll: String =
        sqlx::query_scalar("select status from probe_polls order by observed_at desc limit 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(last_poll, "down");
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_report_from_an_old_generation_or_another_agent_is_fenced(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    register(&pool, AGENT_B, now()).await;
    let ids = SequentialIds::default();
    assert_eq!(
        ingest(
            &pool,
            AGENT_A,
            1,
            &report(ENDPOINT, 0, vec![ok(0.0, 1)]),
            &ids
        )
        .await,
        IngestOutcome::Fenced {
            current_generation: Some(1)
        }
    );
    assert_eq!(
        ingest(
            &pool,
            AGENT_B,
            2,
            &report(ENDPOINT, 1, vec![ok(0.0, 1)]),
            &ids
        )
        .await,
        IngestOutcome::Fenced {
            current_generation: Some(1)
        }
    );
    // An endpoint nobody was ever assigned is fenced too.
    assert_eq!(
        ingest(
            &pool,
            AGENT_A,
            3,
            &report(ENDPOINT + 5, 1, vec![ok(0.0, 1)]),
            &ids
        )
        .await,
        IngestOutcome::Fenced {
            current_generation: None
        }
    );
    assert_eq!(count(&pool, "probe_polls").await, 0);
    assert_eq!(count(&pool, "endpoint_state").await, 0);
}

/// Holds an endpoint's state row locked, as a slow ingestion would, until dropped or committed.
async fn hold_state(pool: &PgPool, endpoint: u128) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("select 1 from endpoint_state where endpoint_id = $1 for update")
        .bind(Uuid::from_u128(endpoint))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_ingesters_on_one_endpoint_record_exactly_one_status_change(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let ids = Arc::new(SequentialIds::default());
    // Create the state row (still unknown: a failed read changes nothing from unknown).
    ingest(
        &pool,
        AGENT_A,
        1,
        &report(ENDPOINT, 1, vec![failed(0.0)]),
        &ids,
    )
    .await;
    assert!(changes(&pool).await.is_empty());

    // Both replicas receive a healthy report while the row is held, so both reach the lock
    // before either judges. Only the first to get it may see the transition.
    let gate = hold_state(&pool, ENDPOINT).await;
    let mut replicas = Vec::new();
    for (batch, at) in [(2_u128, 1.0), (3, 2.0)] {
        let pool = pool.clone();
        let ids = ids.clone();
        replicas.push(tokio::spawn(async move {
            ingest(
                &pool,
                AGENT_A,
                batch,
                &report(ENDPOINT, 1, vec![ok(at, 7)]),
                &ids,
            )
            .await
        }));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    gate.commit().await.unwrap();
    for replica in replicas {
        assert!(matches!(
            replica.await.unwrap(),
            IngestOutcome::Stored { .. }
        ));
    }
    assert_eq!(
        changes(&pool).await,
        [("unknown".into(), "up".into(), "ingest".into())]
    );
    assert_eq!(count(&pool, "probe_polls").await, 3);
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_engine_cannot_move_an_endpoint_while_a_report_for_it_is_written(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    register(&pool, AGENT_B, now()).await;
    let ids = Arc::new(SequentialIds::default());
    ingest(
        &pool,
        AGENT_A,
        1,
        &report(ENDPOINT, 1, vec![ok(0.0, 1)]),
        &ids,
    )
    .await;

    // A report from A is past the fence and waiting for the state row...
    let gate = hold_state(&pool, ENDPOINT).await;
    let writer = {
        let pool = pool.clone();
        let ids = ids.clone();
        tokio::spawn(async move {
            ingest(
                &pool,
                AGENT_A,
                2,
                &report(ENDPOINT, 1, vec![ok(1.0, 2)]),
                &ids,
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    // ...when A dies and the engine moves its endpoint to B. The move waits for the report.
    let mover = {
        let pool = pool.clone();
        tokio::spawn(async move {
            PgEngineStore::new(pool)
                .rebalance(plus(40.0), plus(25.0), &OnlyAgent(AGENT_B))
                .await
                .unwrap()
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !mover.is_finished(),
        "the endpoint moved under a report being written"
    );
    gate.commit().await.unwrap();
    assert!(matches!(
        writer.await.unwrap(),
        IngestOutcome::Stored { .. }
    ));
    assert_eq!(mover.await.unwrap().unwrap().moved, 1);
    // And from now on A's reports are fenced.
    assert_eq!(
        ingest(
            &pool,
            AGENT_A,
            3,
            &report(ENDPOINT, 1, vec![ok(2.0, 3)]),
            &ids
        )
        .await,
        IngestOutcome::Fenced {
            current_generation: Some(2)
        }
    );
}

/// The other order: the engine's move is in flight when a report arrives. The fence waits for
/// the move to commit and then reads the new generation, so the report is fenced and never
/// written under the generation that just ended.
#[sqlx::test(migrations = "../../migrations")]
async fn a_report_arriving_during_a_move_waits_for_it_and_is_fenced(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    register(&pool, AGENT_B, now()).await;
    let ids = Arc::new(SequentialIds::default());
    // The engine's move, not yet committed: the update rebalance makes for a moved endpoint.
    let mut moving = pool.begin().await.unwrap();
    sqlx::query(
        "update assignments set agent_id = $2, generation = generation + 1 where endpoint_id = $1",
    )
    .bind(Uuid::from_u128(ENDPOINT))
    .bind(Uuid::from_u128(AGENT_B))
    .execute(&mut *moving)
    .await
    .unwrap();
    let writer = {
        let pool = pool.clone();
        let ids = ids.clone();
        tokio::spawn(async move {
            ingest(
                &pool,
                AGENT_A,
                1,
                &report(ENDPOINT, 1, vec![ok(0.0, 1)]),
                &ids,
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !writer.is_finished(),
        "a report was judged against an assignment being moved"
    );
    moving.commit().await.unwrap();
    assert_eq!(
        writer.await.unwrap(),
        IngestOutcome::Fenced {
            current_generation: Some(2)
        }
    );
    assert_eq!(count(&pool, "probe_polls").await, 0);
    assert_eq!(count(&pool, "endpoint_state").await, 0);
}

/// Places every probed endpoint on one agent, whoever is live: lets a test move endpoints
/// without waiting out a liveness timeout.
struct OnlyAgent(u128);

impl stonefly_application::ports::AssignmentPlanner for OnlyAgent {
    fn place(
        &self,
        _agents: &[stonefly_application::ports::LiveAgent],
        _endpoint: &stonefly_application::ports::PlaceableEndpoint,
    ) -> stonefly_application::ports::Placement {
        stonefly_application::ports::Placement::Agent(agent_id(self.0))
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn ingesting_a_thousand_observations_is_timed(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let ids = SequentialIds::default();
    // 500 polls and 500 samples: one batch at the protocol's limit.
    let mut big = report(
        ENDPOINT,
        1,
        (0..500_u32)
            .map(|i| ok(f64::from(i) * 0.5, u64::from(i / 12)))
            .collect(),
    );
    big.samples = (0..500_u32)
        .map(|i| sample(f64::from(i) * 0.5, u64::from(i)))
        .collect();
    let started = std::time::Instant::now();
    let outcome = ingest(&pool, AGENT_A, 1, &big, &ids).await;
    let elapsed = started.elapsed();
    assert!(matches!(outcome, IngestOutcome::Stored { .. }));
    assert_eq!(count(&pool, "probe_polls").await, 500);
    assert_eq!(count(&pool, "segment_samples").await, 500);
    // Reported, not asserted tightly: CI machines vary. A generous bound catches a regression
    // to one statement per row.
    eprintln!("ingested 1,000 observations in {elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

// --- staleness --------------------------------------------------------------------------------

struct EngineExpire;

impl StaleJudge for EngineExpire {
    fn expire(
        &self,
        state: &mut EndpointState,
        profile: ProfileKind,
        heard_at: Option<Timestamp>,
        now: Timestamp,
    ) -> Expiry {
        let thresholds = ProbeProfile::builtin(profile).thresholds;
        let Some(heard) = heard_at else {
            return Expiry::Expired(None);
        };
        match state.stale_after(heard, &thresholds) {
            Some(due) if now <= due => Expiry::NotYet { stale_after: due },
            Some(_) | None => Expiry::Expired(state.expire(heard, now, &thresholds)),
        }
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_engines_record_one_unknown_per_stale_endpoint(pool: PgPool) {
    seed_assigned(&pool, 6).await;
    let ids = Arc::new(SequentialIds::default());
    for i in 0..6 {
        ingest(
            &pool,
            AGENT_A,
            10 + i,
            &report(ENDPOINT + i, 1, vec![ok(0.0, 1)]),
            &ids,
        )
        .await;
    }
    // Stale after 15.08 s; nothing to do at 15 s.
    let engine = PgEngineStore::new(pool.clone());
    let early = engine
        .expire_stale(plus(15.0), 100, &EngineExpire, ids.as_ref())
        .await
        .unwrap();
    assert_eq!(early.examined, 0);

    let mut engines = Vec::new();
    for _ in 0..2 {
        let pool = pool.clone();
        let ids = ids.clone();
        engines.push(tokio::spawn(async move {
            PgEngineStore::new(pool)
                .expire_stale(plus(60.0), 100, &EngineExpire, ids.as_ref())
                .await
                .unwrap()
        }));
    }
    let mut changed = 0;
    for engine in engines {
        changed += engine.await.unwrap().changed;
    }
    assert_eq!(changed, 6);
    let unknowns: Vec<_> = changes(&pool)
        .await
        .into_iter()
        .filter(|(_, to, _)| to == "unknown")
        .collect();
    assert_eq!(unknowns.len(), 6);
    assert!(
        unknowns
            .iter()
            .all(|(from, _, source)| from == "up" && source == "staleness")
    );
    let channel: String = sqlx::query_scalar("select status from channel_state")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(channel, "unknown");
    // Nothing left to expire.
    let after = engine
        .expire_stale(plus(120.0), 100, &EngineExpire, ids.as_ref())
        .await
        .unwrap();
    assert_eq!(after.examined, 0);
}

#[sqlx::test(migrations = "../../migrations")]
async fn staleness_skips_a_row_an_ingestion_holds_instead_of_waiting(pool: PgPool) {
    seed_assigned(&pool, 2).await;
    let ids = SequentialIds::default();
    for i in 0..2 {
        ingest(
            &pool,
            AGENT_A,
            10 + i,
            &report(ENDPOINT + i, 1, vec![ok(0.0, 1)]),
            &ids,
        )
        .await;
    }
    let gate = hold_state(&pool, ENDPOINT).await;
    let pass = tokio::time::timeout(
        Duration::from_secs(3),
        PgEngineStore::new(pool.clone()).expire_stale(plus(60.0), 100, &EngineExpire, &ids),
    )
    .await
    .expect("the staleness pass waited for a locked row")
    .unwrap();
    assert_eq!((pass.examined, pass.changed), (1, 1));
    gate.rollback().await.unwrap();
}

/// Ingestion and the engine as the server runs them, over the pool, on a clock the test moves.
struct Server {
    clock: Arc<FixedClock>,
    cipher: Arc<FakeCipher>,
    scrubber: Arc<IngestScrubber>,
    agents: Arc<AgentService>,
    ingest: IngestService,
    engine: EngineService,
    who: AgentPrincipal,
}

fn server(pool: &PgPool, at: Timestamp) -> Server {
    let clock = Arc::new(FixedClock::at(at));
    let ids = Arc::new(SequentialIds::default());
    let cipher = Arc::new(FakeCipher::default());
    let secrets = Arc::new(ProbeSecrets::new(
        Arc::new(PgAuthProfileRepository::new(pool.clone())),
        cipher.clone(),
    ));
    let scrubber = Arc::new(IngestScrubber::new(secrets.clone(), clock.clone()));
    let agents = Arc::new(AgentService::new(
        Arc::new(PgAgentRepository::new(pool.clone())),
        Arc::new(PgProbeTestRepository::new(pool.clone())),
        secrets,
        clock.clone(),
        ids.clone(),
        AgentSettings::default(),
    ));
    let store = Arc::new(PgEngineStore::new(pool.clone()));
    Server {
        cipher,
        scrubber: scrubber.clone(),
        agents: agents.clone(),
        ingest: IngestService::new(
            Arc::new(PgIngestStore::new(pool.clone())),
            agents,
            scrubber,
            clock.clone(),
            ids.clone(),
            IngestWindow::default(),
        ),
        engine: EngineService::new(
            EngineStores {
                assignments: store.clone(),
                staleness: store.clone(),
                rollups: store.clone(),
                partitions: store,
                probe_tests: Arc::new(PgProbeTestRepository::new(pool.clone())),
            },
            clock.clone(),
            ids,
            EngineSettings::default(),
            RetentionPlan::default(),
        ),
        who: AgentPrincipal {
            token_id: AgentTokenId::from_uuid(Uuid::from_u128(TOKEN)),
            tenant: tenant(HOME),
            region: Region::parse("home").unwrap(),
        },
        clock,
    }
}

impl Server {
    async fn send(&self, batch: u128, report: ReportInput) {
        self.ingest
            .ingest(
                &self.who,
                BatchInput {
                    agent: agent_id(AGENT_A),
                    batch_id: Uuid::from_u128(batch),
                    reports: vec![report],
                },
            )
            .await
            .unwrap();
    }

    fn advance(&self, seconds: f64) {
        self.clock.advance(SignedDuration::from_secs_f64(seconds));
    }
}

async fn stale_after_of(pool: &PgPool, endpoint: u128) -> Option<Timestamp> {
    let stale: Option<jiff_sqlx::Timestamp> =
        sqlx::query_scalar("select stale_after from endpoint_state where endpoint_id = $1")
            .bind(Uuid::from_u128(endpoint))
            .fetch_one(pool)
            .await
            .unwrap();
    stale.map(|t| t.to_jiff())
}

/// An agent whose clock runs 16 s behind the server's (and that measured and reports it)
/// reports observations that look 16 s old by the server's clock. Staleness counts on the
/// server's clock from when each was heard, so the engine never turns the endpoint unknown
/// between two reports, which would wipe the history a slow starve is caught by. Counted from
/// the agent's times, the window closed 2 s after each report arrived.
#[sqlx::test(migrations = "../../migrations")]
async fn an_agent_clock_running_behind_never_expires_its_endpoints(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let skew = -16.0;
    let server = server(&pool, plus(41.0));
    for round in 0..6_u32 {
        let sent = 40.0 + 4.0 * f64::from(round);
        let mut sent_report = report(ENDPOINT, 1, vec![ok(sent + skew, u64::from(round) + 1)]);
        sent_report.clock_offset = Some(SignedDuration::from_secs_f64(skew));
        // Uploaded a second after the read, as the agent's uploader batches them.
        server.send(100 + u128::from(round), sent_report).await;
        assert_eq!(
            stale_after_of(&pool, ENDPOINT).await,
            Some(plus(sent + 0.08 + 18.0)),
            "round {round}: the read completed at {sent} s plus 80 ms on the server's clock"
        );
        // The engine looks before the next report arrives.
        server.advance(2.5);
        let pass = server.engine.expire_stale().await.unwrap();
        assert_eq!((pass.examined, pass.changed), (0, 0), "round {round}");
        server.advance(1.5);
    }
    assert_eq!(state_row(&pool, ENDPOINT).await.0, "up");
}

/// A batch older than one already stored (a retry that lost its turn) is stored and judged,
/// but staleness keeps counting from the newest observation heard, never back from an older one.
#[sqlx::test(migrations = "../../migrations")]
async fn an_older_batch_never_moves_staleness_back(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let server = server(&pool, plus(21.0));
    server.send(1, report(ENDPOINT, 1, vec![ok(20.0, 4)])).await;
    assert_eq!(stale_after_of(&pool, ENDPOINT).await, Some(plus(38.08)));
    server.send(2, report(ENDPOINT, 1, vec![ok(5.0, 2)])).await;
    assert_eq!(stale_after_of(&pool, ENDPOINT).await, Some(plus(38.08)));
}

/// A batch an agent kept retrying through a control-plane outage arrives at last, its reads
/// long past their staleness window. It is judged (its reads are real), but it is no news of
/// now: the endpoint is stale again at the engine's next pass instead of being taken as fresh
/// for another window, which counting from its arrival would have done. And the change it
/// caused is never stamped before the change to unknown it follows.
#[sqlx::test(migrations = "../../migrations")]
async fn a_delayed_batch_never_refreshes_an_endpoint_it_has_no_news_of(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let server = server(&pool, plus(1.0));
    server.send(1, report(ENDPOINT, 1, vec![ok(0.0, 1)])).await;
    server.advance(59.0);
    let silent = server.engine.expire_stale().await.unwrap();
    assert_eq!(silent.changed, 1);
    assert_eq!(state_row(&pool, ENDPOINT).await.0, "unknown");

    server
        .send(
            2,
            report(ENDPOINT, 1, vec![ok(2.0, 1), ok(6.0, 2), ok(10.0, 3)]),
        )
        .await;
    assert_eq!(stale_after_of(&pool, ENDPOINT).await, Some(plus(28.08)));
    server.advance(2.0);
    let again = server.engine.expire_stale().await.unwrap();
    assert_eq!(again.changed, 1);
    assert_eq!(state_row(&pool, ENDPOINT).await.0, "unknown");

    let changes = changes_of(&pool, ENDPOINT).await;
    let times: Vec<Timestamp> = changes.iter().map(|change| change.4).collect();
    assert!(
        times.windows(2).all(|pair| pair[0] <= pair[1]),
        "{changes:?}"
    );
    let (from, to, ..) = changes.last().unwrap();
    assert_eq!((from.as_str(), to.as_str()), ("up", "unknown"));
}

// --- channels follow their live endpoints -----------------------------------------------------

async fn channel_state(pool: &PgPool) -> Option<(String, Timestamp)> {
    sqlx::query_as::<_, (String, jiff_sqlx::Timestamp)>(
        "select status, status_since from channel_state where channel_id = $1",
    )
    .bind(Uuid::from_u128(CHANNEL))
    .fetch_optional(pool)
    .await
    .unwrap()
    .map(|(status, since)| (status, since.to_jiff()))
}

/// A channel's status is the worst of its live endpoints': deleting the endpoint that made it
/// down brings it back to the others' at once, not when one of them next changes.
#[sqlx::test(migrations = "../../migrations")]
async fn deleting_an_endpoint_brings_its_channel_status_in_step(pool: PgPool) {
    seed_assigned(&pool, 2).await;
    let ids = SequentialIds::default();
    ingest(
        &pool,
        AGENT_A,
        1,
        &report(ENDPOINT, 1, vec![ok(0.0, 100)]),
        &ids,
    )
    .await;
    ingest(&pool, AGENT_A, 2, &up_then_down(ENDPOINT + 1), &ids).await;
    assert_eq!(channel_state(&pool).await.unwrap().0, "down");
    let outcome = PgEndpointRepository::new(pool.clone())
        .delete(
            tenant(HOME),
            endpoint_id(ENDPOINT + 1),
            1,
            plus(90.0),
            Uuid::from_u128(0xc4a1),
            &audit(300, tenant(HOME), "endpoint.deleted"),
        )
        .await
        .unwrap();
    assert_eq!(outcome, WriteOutcome::Written);
    assert_eq!(
        channel_state(&pool).await,
        Some(("up".to_owned(), plus(90.0)))
    );
}

// --- a batch's reports side by side ---------------------------------------------------------

/// A pool with room for more connections than ingestion is given, on the test's database, so
/// only ingestion's own limit holds it back.
async fn roomy_pool(pool: &PgPool) -> PgPool {
    PgPoolOptions::new()
        .max_connections(8)
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap()
}

/// Ingests `report` through `store` as batch `batch` of agent A.
async fn ingest_through(
    store: &PgIngestStore,
    batch: u128,
    report: &ReportInput,
    ids: &SequentialIds,
) -> Result<IngestOutcome, RepoError> {
    store.ingest(unit(batch, report), &Judge(report), ids).await
}

/// Sessions of the test's database waiting for a row lock.
async fn waiting_for_locks(conn: &mut sqlx::PgConnection) -> i64 {
    sqlx::query_scalar(
        "select count(*) from pg_stat_activity
          where datname = current_database() and wait_event_type = 'Lock'",
    )
    .fetch_one(conn)
    .await
    .unwrap()
}

/// Ingestion never runs more transactions at once than the connections it is given, whatever
/// the batches: three reports held up behind their rows take two connections, and the third
/// waits for one of them before it begins.
#[sqlx::test(migrations = "../../migrations")]
async fn ingestion_runs_no_more_transactions_at_once_than_its_connections(pool: PgPool) {
    seed_assigned(&pool, 3).await;
    let ids = Arc::new(SequentialIds::default());
    for i in 0..3 {
        ingest(
            &pool,
            AGENT_A,
            10 + i,
            &report(ENDPOINT + i, 1, vec![ok(0.0, 1)]),
            &ids,
        )
        .await;
    }
    let store = Arc::new(
        PgIngestStore::new(roomy_pool(&pool).await)
            .with_connections(NonZeroUsize::new(2).unwrap(), Duration::from_secs(30)),
    );
    let mut gate = pool.begin().await.unwrap();
    sqlx::query("select 1 from endpoint_state for update")
        .execute(&mut *gate)
        .await
        .unwrap();
    let mut writers = Vec::new();
    for i in 0..3 {
        let (store, ids) = (store.clone(), ids.clone());
        writers.push(tokio::spawn(async move {
            let report = report(ENDPOINT + i, 1, vec![ok(2.0, 2)]);
            ingest_through(&store, 20 + i, &report, &ids).await
        }));
    }
    // Wait for the two transactions the connections allow to reach the lock, however slowly a
    // loaded machine schedules them; then hold, so a third that wrongly began would arrive too.
    // Read from a connection of its own: inside the gate's transaction pg_stat_activity is a
    // snapshot taken at the first read, so polling there would never see a later arrival.
    let mut watcher = pool.acquire().await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while waiting_for_locks(&mut watcher).await < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(waiting_for_locks(&mut watcher).await, 2);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(waiting_for_locks(&mut watcher).await, 2);
    gate.commit().await.unwrap();
    for writer in writers {
        assert!(matches!(
            writer.await.unwrap(),
            Ok(IngestOutcome::Stored { .. })
        ));
    }
}

/// A report that cannot get a connection within the wait is answered unavailable, for its
/// agent to send again, instead of queueing without end behind a burst.
#[sqlx::test(migrations = "../../migrations")]
async fn a_report_that_cannot_get_a_connection_in_time_is_answered_unavailable(pool: PgPool) {
    seed_assigned(&pool, 2).await;
    let ids = Arc::new(SequentialIds::default());
    ingest(
        &pool,
        AGENT_A,
        10,
        &report(ENDPOINT, 1, vec![ok(0.0, 1)]),
        &ids,
    )
    .await;
    let store = Arc::new(
        PgIngestStore::new(roomy_pool(&pool).await)
            .with_connections(NonZeroUsize::MIN, Duration::from_millis(300)),
    );
    let mut gate = pool.begin().await.unwrap();
    sqlx::query("select 1 from endpoint_state where endpoint_id = $1 for update")
        .bind(Uuid::from_u128(ENDPOINT))
        .execute(&mut *gate)
        .await
        .unwrap();
    let held = {
        let (store, ids) = (store.clone(), ids.clone());
        tokio::spawn(async move {
            let report = report(ENDPOINT, 1, vec![ok(2.0, 2)]);
            ingest_through(&store, 20, &report, &ids).await
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let other = report(ENDPOINT + 1, 1, vec![ok(2.0, 2)]);
    let refused = tokio::time::timeout(
        Duration::from_secs(5),
        ingest_through(&store, 21, &other, &ids),
    )
    .await
    .unwrap_or_else(|_| panic!("the report waited for a connection without end"));
    assert!(
        matches!(refused, Err(RepoError::Unavailable(_))),
        "{refused:?}"
    );
    gate.commit().await.unwrap();
    assert!(matches!(
        held.await.unwrap(),
        Ok(IngestOutcome::Stored { .. })
    ));
    assert_eq!(
        ingest_through(&store, 21, &other, &ids).await.unwrap(),
        IngestOutcome::Stored {
            changes: vec![stonefly_domain::probe::StatusChange {
                from: Status::Unknown,
                to: Status::Up,
                at: plus(2.08),
                reason: "all checks pass".to_owned(),
            }],
            memory_reset: None,
        }
    );
}

/// A batch whose reports run side by side, every endpoint of one channel changing status three
/// times in it, records each endpoint's changes once and in order, takes turns on the channel's row
/// without deadlocking, and leaves the channel's status right.
#[sqlx::test(migrations = "../../migrations")]
async fn a_batch_ingested_side_by_side_records_every_change_once_and_the_channel_right(
    pool: PgPool,
) {
    seed_assigned(&pool, 6).await;
    let server = server(&pool, plus(30.0));
    let ingest = IngestService::new(
        Arc::new(
            PgIngestStore::new(roomy_pool(&pool).await)
                .with_connections(NonZeroUsize::new(6).unwrap(), Duration::from_secs(30)),
        ),
        server.agents.clone(),
        server.scrubber.clone(),
        server.clock.clone(),
        Arc::new(SequentialIds::default()),
        IngestWindow::default(),
    )
    .with_batch_concurrency(NonZeroUsize::new(6).unwrap());
    let outcome = ingest
        .ingest(
            &server.who,
            BatchInput {
                agent: agent_id(AGENT_A),
                batch_id: Uuid::from_u128(1),
                reports: (0..6).map(|i| up_then_down(ENDPOINT + i)).collect(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        outcome.stored,
        (0..6)
            .map(|i| endpoint_id(ENDPOINT + i))
            .collect::<Vec<_>>()
    );
    for i in 0..6 {
        let changes: Vec<(String, String)> = changes_of(&pool, ENDPOINT + i)
            .await
            .into_iter()
            .map(|(from, to, _, _, _)| (from, to))
            .collect();
        assert_eq!(
            changes,
            [
                ("unknown".to_owned(), "up".to_owned()),
                ("up".to_owned(), "degraded".to_owned()),
                ("degraded".to_owned(), "down".to_owned())
            ],
            "endpoint {i}"
        );
    }
    assert_eq!(channel_state(&pool).await.unwrap().0, "down");
}

// --- the time bound of a transaction that records status changes (ADR 0015) ------------------

/// Holds the channel's state row, as another endpoint's slow writer of the same channel would:
/// every status change of the channel queues behind it, after its id is minted.
async fn hold_channel(pool: &PgPool) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("select 1 from channel_state where channel_id = $1 for update")
        .bind(Uuid::from_u128(CHANNEL))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

/// Short enough for a test, long enough that the work itself never reaches it.
const TEST_BOUND: Duration = Duration::from_secs(1);

/// How long a test waits for a bounded transaction to be cut before calling the bound broken.
const CUT_WITHIN: Duration = Duration::from_secs(6);

fn unit(batch: u128, report: &ReportInput) -> IngestUnit<'_> {
    IngestUnit {
        tenant: tenant(HOME),
        agent: agent_id(AGENT_A),
        batch_id: Uuid::from_u128(batch),
        report,
        received_at: plus(30.0),
        heard_at: heard_at(report, plus(30.0)).unwrap(),
    }
}

/// A change minted in a transaction that is then held up (here behind the channel's lock) must
/// commit within the bound or not at all: the resume of the event stream looks back a fixed
/// window from an event's id, and a change committed later than that after its id would be
/// missed. Cut at the bound, the transaction stores nothing, its error says to retry, and the
/// batch the agent then sends again is stored once, with its change.
#[sqlx::test(migrations = "../../migrations")]
async fn an_ingestion_held_past_its_time_bound_is_cut_and_its_retry_stored_once(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let ids = SequentialIds::default();
    ingest(
        &pool,
        AGENT_A,
        1,
        &report(ENDPOINT, 1, vec![ok(0.0, 100)]),
        &ids,
    )
    .await;
    let before = changes(&pool).await;
    assert_eq!(before.len(), 1);
    let store = PgIngestStore::new(pool.clone()).with_transaction_timeout(TEST_BOUND);
    let down = report(
        ENDPOINT,
        1,
        (1..=10).map(|i| failed(f64::from(i) * 2.0)).collect(),
    );

    let gate = hold_channel(&pool).await;
    let cut = tokio::time::timeout(
        CUT_WITHIN,
        store.ingest(unit(2, &down), &Judge(&down), &ids),
    )
    .await
    .unwrap_or_else(|_| panic!("the transaction was not cut at its bound"));
    assert!(matches!(cut, Err(RepoError::Unavailable(_))), "{cut:?}");
    gate.commit().await.unwrap();
    // Nothing of it was stored: no change, no poll, and the batch is not taken as seen.
    assert_eq!(changes(&pool).await, before);
    assert_eq!(count(&pool, "probe_polls").await, 1);
    assert_eq!(state_row(&pool, ENDPOINT).await.0, "up");

    let retried = store
        .ingest(unit(2, &down), &Judge(&down), &ids)
        .await
        .unwrap();
    assert!(
        matches!(&retried, IngestOutcome::Stored { changes, .. } if !changes.is_empty()),
        "{retried:?}"
    );
    let after = changes(&pool).await;
    assert_eq!(after.len(), before.len() + 2, "{after:?}");
    assert_eq!(state_row(&pool, ENDPOINT).await.0, "down");
    assert_eq!(
        store
            .ingest(unit(2, &down), &Judge(&down), &ids)
            .await
            .unwrap(),
        IngestOutcome::Duplicate
    );
}

/// The staleness pass mints its change to unknown the same way: held up past the bound, its
/// transaction is cut and the endpoint is expired by the next pass, once.
#[sqlx::test(migrations = "../../migrations")]
async fn a_staleness_pass_held_past_its_time_bound_is_cut_and_the_next_one_expires(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let ids = SequentialIds::default();
    ingest(
        &pool,
        AGENT_A,
        1,
        &report(ENDPOINT, 1, vec![ok(0.0, 100)]),
        &ids,
    )
    .await;
    let store = PgEngineStore::new(pool.clone()).with_transaction_timeout(TEST_BOUND);
    let later = plus(120.0);

    let gate = hold_channel(&pool).await;
    let cut = tokio::time::timeout(
        CUT_WITHIN,
        store.expire_stale(later, 10, &EngineExpire, &ids),
    )
    .await
    .unwrap_or_else(|_| panic!("the transaction was not cut at its bound"));
    assert!(matches!(cut, Err(RepoError::Unavailable(_))), "{cut:?}");
    gate.commit().await.unwrap();
    assert_eq!(state_row(&pool, ENDPOINT).await.0, "up");
    assert_eq!(changes(&pool).await.len(), 1);

    let pass = store
        .expire_stale(later, 10, &EngineExpire, &ids)
        .await
        .unwrap();
    assert_eq!((pass.examined, pass.changed), (1, 1));
    assert_eq!(state_row(&pool, ENDPOINT).await.0, "unknown");
    assert_eq!(changes(&pool).await.len(), 2);
}

/// Deleting an endpoint moves its channel's status, so its transaction is bounded too.
#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_delete_held_past_its_time_bound_is_cut_and_can_be_sent_again(pool: PgPool) {
    seed_assigned(&pool, 2).await;
    let ids = SequentialIds::default();
    ingest(&pool, AGENT_A, 1, &up_then_down(ENDPOINT + 1), &ids).await;
    let repo = PgEndpointRepository::new(pool.clone()).with_transaction_timeout(TEST_BOUND);
    let entry = audit(300, tenant(HOME), "endpoint.deleted");
    let delete = || {
        repo.delete(
            tenant(HOME),
            endpoint_id(ENDPOINT + 1),
            1,
            plus(90.0),
            Uuid::from_u128(0xc4a1),
            &entry,
        )
    };

    let gate = hold_channel(&pool).await;
    let cut = tokio::time::timeout(CUT_WITHIN, delete())
        .await
        .unwrap_or_else(|_| panic!("the transaction was not cut at its bound"));
    assert!(matches!(cut, Err(RepoError::Unavailable(_))), "{cut:?}");
    gate.commit().await.unwrap();
    let live: bool = sqlx::query_scalar("select deleted_at is null from endpoints where id = $1")
        .bind(Uuid::from_u128(ENDPOINT + 1))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(live, "the cut delete left the endpoint as it was");

    assert_eq!(delete().await.unwrap(), WriteOutcome::Written);
}

// --- scrubbing at ingestion -------------------------------------------------------------------

/// A query value with a space and a slash, so its percent-encoded forms differ from it.
const QUERY_SECRET: &str = "q s3cr3t/value";
const HEADER_SECRET: &str = "header-secret-value";

/// An auth profile with a header and a query value, sealed as the API seals it, given to the
/// endpoint.
async fn give_credential(server: &Server, pool: &PgPool, endpoint: u128) {
    let admin = Actor::new(
        tenant(HOME),
        UserId::from_uuid(Uuid::from_u128(6)),
        Role::Admin,
    );
    sqlx::query(
        "insert into users (id, tenant_id, email, display_name, role, created_at, updated_at, version)
         values ($1, $2, 'admin@example.com', 'Admin', 'admin', now(), now(), 1)",
    )
    .bind(admin.user().as_uuid())
    .bind(tenant(HOME).as_uuid())
    .execute(pool)
    .await
    .unwrap();
    let profile = AuthProfileService::new(
        Arc::new(PgAuthProfileRepository::new(pool.clone())),
        server.cipher.clone(),
        server.clock.clone(),
        Arc::new(SequentialIds::starting_after(2_000_000)),
    )
    .create(
        &admin,
        CreateAuthProfile {
            name: AuthProfileName::parse("cdn query token").unwrap(),
            allowed_hosts: AllowedHosts::parse(&["cdn.example.com"]).unwrap(),
            credential: Credential::Static(
                StaticCredential::new(
                    vec![("X-Token".to_owned(), SecretString::from(HEADER_SECRET))],
                    vec![("token".to_owned(), SecretString::from(QUERY_SECRET))],
                    Vec::new(),
                    None,
                )
                .unwrap(),
            ),
        },
    )
    .await
    .unwrap();
    sqlx::query("update endpoints set auth_profile_id = $1 where id = $2")
        .bind(profile.id().as_uuid())
        .bind(Uuid::from_u128(endpoint))
        .execute(pool)
        .await
        .unwrap();
}

/// The request record an agent that missed the secret would send: the query value in the URL
/// percent-encoded, the header value echoed, a redirect carrying it form-encoded.
fn leaky_request(path: &str) -> protocol::RequestRecord {
    protocol::RequestRecord {
        url: format!("https://cdn.example.com/live/{path}?token=q%20s3cr3t%2Fvalue"),
        status: Some(200),
        server_ip: Some("192.0.2.10".parse().unwrap()),
        time_to_first_byte: Some(SignedDuration::from_millis(20)),
        elapsed: SignedDuration::from_millis(80),
        bytes: 900,
        headers: vec![protocol::Header {
            name: "x-echo".to_owned(),
            value: HEADER_SECRET.to_uppercase(),
        }],
        redirects: vec![protocol::Redirect {
            status: 302,
            to: format!("https://edge.example.com/live/{path}?token=q+s3cr3t%2fvalue"),
        }],
    }
}

/// A healthy read and a refused one, then a failed download, each record and detail quoting
/// the endpoint's secrets.
fn leaky_report(endpoint: u128, at: f64) -> ReportInput {
    let quoted = |read: RenditionRead| ReadInput {
        stored: serde_json::to_value(protocol::RenditionRead::from_domain(
            &read,
            Some(leaky_request("video/720p.m3u8")),
        ))
        .unwrap(),
        read,
        bytes: 900,
    };
    let healthy = quoted(RenditionRead {
        rendition: key(),
        started_at: plus(at),
        elapsed: SignedDuration::from_millis(80),
        outcome: ReadOutcome::Ok(healthy(100)),
    });
    let refused = quoted(RenditionRead {
        rendition: key(),
        started_at: plus(at + 2.0),
        elapsed: SignedDuration::from_millis(80),
        outcome: ReadOutcome::Failed(FetchFailure {
            kind: FailureKind::HttpStatus(403),
            detail: format!("403 for token={QUERY_SECRET}"),
        }),
    });
    let sample = SegmentSample {
        rendition: key(),
        sequence: 100,
        started_at: plus(at + 1.0),
        segment_duration: SignedDuration::from_secs(6),
        outcome: SampleOutcome::Failed(FetchFailure {
            kind: FailureKind::Timeout,
            detail: format!("timed out, sent {HEADER_SECRET}"),
        }),
    };
    ReportInput {
        endpoint_id: endpoint_id(endpoint),
        generation: 1,
        clock_offset: Some(SignedDuration::ZERO),
        polls: vec![
            PollInput {
                ladder: None,
                renditions: vec![healthy],
            },
            PollInput {
                ladder: None,
                renditions: vec![refused],
            },
        ],
        samples: vec![SampleInput {
            sample,
            request: Some(serde_json::to_value(leaky_request("video/720p/100.ts")).unwrap()),
            bytes: 300,
        }],
    }
}

/// Every column ingestion wrote for the endpoint, as text: records, state (memory included)
/// and status changes.
async fn everything_stored(pool: &PgPool, endpoint: u128) -> String {
    let rows: Vec<String> = sqlx::query_scalar(
        "select t::text from probe_polls t where endpoint_id = $1
         union all select t::text from segment_samples t where endpoint_id = $1
         union all select t::text from endpoint_state t where endpoint_id = $1
         union all select t::text from status_changes t where endpoint_id = $1",
    )
    .bind(Uuid::from_u128(endpoint))
    .fetch_all(pool)
    .await
    .unwrap();
    rows.join("\n")
}

/// Whether `text` holds a secret in a form a URL or a header carries it in.
fn quotes_a_secret(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    [
        QUERY_SECRET,
        "q%20s3cr3t%2fvalue",
        "q+s3cr3t%2fvalue",
        HEADER_SECRET,
    ]
    .iter()
    .any(|form| lowered.contains(form))
}

/// What ingestion stores is already scrubbed of the endpoint's secrets, in every form the agent
/// could have let through: the records, the failure details and the state built from them.
#[sqlx::test(migrations = "../../migrations")]
async fn ingestion_stores_records_and_state_scrubbed_of_the_endpoints_secrets(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let server = server(&pool, plus(30.0));
    give_credential(&server, &pool, ENDPOINT).await;

    let outcome = server
        .ingest
        .ingest(
            &server.who,
            BatchInput {
                agent: agent_id(AGENT_A),
                batch_id: Uuid::from_u128(1),
                reports: vec![leaky_report(ENDPOINT, 0.0)],
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome.stored, [endpoint_id(ENDPOINT)]);
    assert!(outcome.records_withheld.is_empty());
    let stored = everything_stored(&pool, ENDPOINT).await;
    assert!(!quotes_a_secret(&stored), "{stored}");
    let records: Vec<Value> = sqlx::query_scalar(
        "select renditions -> 0 from probe_polls where endpoint_id = $1 order by observed_at",
    )
    .bind(Uuid::from_u128(ENDPOINT))
    .fetch_all(&pool)
    .await
    .unwrap();
    let read: protocol::RenditionRead = serde_json::from_value(records[1].clone()).unwrap();
    let request = read.request.unwrap();
    assert_eq!(
        request.url,
        "https://cdn.example.com/live/video/720p.m3u8?token=REDACTED"
    );
    assert_eq!(request.headers[0].value, "REDACTED");
    assert_eq!(
        read.outcome,
        protocol::ReadOutcome::Failed(protocol::Failure {
            kind: protocol::FailureKind::HttpStatus,
            status: Some(403),
            detail: "403 for token=REDACTED".to_owned(),
        })
    );
    // The refused read's detail is kept in the endpoint's memory, scrubbed.
    let memory: String =
        sqlx::query_scalar("select memory::text from endpoint_state where endpoint_id = $1")
            .bind(Uuid::from_u128(ENDPOINT))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(memory.contains("403 for token=REDACTED"), "{memory}");
}

/// A credential that cannot be opened at ingestion never stops it: the observation is judged
/// and stored with its status, and the parts of its records that could carry a secret are
/// withheld (request records null, details empty), never stored as they came. The records
/// still decode as the protocol's.
#[sqlx::test(migrations = "../../migrations")]
async fn a_credential_that_cannot_be_opened_stores_the_observation_without_its_records(
    pool: PgPool,
) {
    seed_assigned(&pool, 1).await;
    let server = server(&pool, plus(30.0));
    give_credential(&server, &pool, ENDPOINT).await;
    server.cipher.set_configured(false);

    let outcome = server
        .ingest
        .ingest(
            &server.who,
            BatchInput {
                agent: agent_id(AGENT_A),
                batch_id: Uuid::from_u128(1),
                reports: vec![leaky_report(ENDPOINT, 0.0)],
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome.stored, [endpoint_id(ENDPOINT)]);
    assert_eq!(outcome.records_withheld, [endpoint_id(ENDPOINT)]);
    assert_eq!(outcome.changes.len(), 1, "judged as ever: unknown to up");
    let stored = everything_stored(&pool, ENDPOINT).await;
    assert!(!quotes_a_secret(&stored), "{stored}");
    let polls: Vec<(String, Value)> = sqlx::query_as(
        "select status, renditions -> 0 from probe_polls where endpoint_id = $1
          order by observed_at",
    )
    .bind(Uuid::from_u128(ENDPOINT))
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(polls.len(), 2);
    let refused: protocol::RenditionRead = serde_json::from_value(polls[1].1.clone()).unwrap();
    assert_eq!(refused.request, None);
    assert_eq!(
        refused.outcome,
        protocol::ReadOutcome::Failed(protocol::Failure {
            kind: protocol::FailureKind::HttpStatus,
            status: Some(403),
            detail: String::new(),
        })
    );
    let (request, failure): (Option<Value>, Value) =
        sqlx::query_as("select request, failure from segment_samples where endpoint_id = $1")
            .bind(Uuid::from_u128(ENDPOINT))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(request, None);
    assert_eq!(
        failure,
        json!({ "kind": "timeout", "status": null, "detail": "" })
    );
}

/// The delete records its channel's move in `channel_changes`, which the event stream resumes
/// from with the same lookback as status changes (ADR 0017), so it is bounded the same way:
/// held up after recording the move (here behind the audit log, its last write), it is cut at
/// its bound and keeps neither the move nor the delete; sent again, it records the move once.
#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_delete_held_after_recording_its_channel_move_is_cut_at_its_bound(
    pool: PgPool,
) {
    seed_assigned(&pool, 2).await;
    let ids = SequentialIds::default();
    ingest(
        &pool,
        AGENT_A,
        1,
        &report(ENDPOINT, 1, vec![ok(0.0, 100)]),
        &ids,
    )
    .await;
    ingest(&pool, AGENT_A, 2, &up_then_down(ENDPOINT + 1), &ids).await;
    assert_eq!(channel_state(&pool).await.unwrap().0, "down");
    let repo = PgEndpointRepository::new(pool.clone()).with_transaction_timeout(TEST_BOUND);
    let entry = audit(300, tenant(HOME), "endpoint.deleted");
    let delete = || {
        repo.delete(
            tenant(HOME),
            endpoint_id(ENDPOINT + 1),
            1,
            plus(90.0),
            Uuid::from_u128(0xc4a1),
            &entry,
        )
    };
    let moves = || async {
        sqlx::query_as::<_, (Uuid, String, String, String)>(
            "select id, from_status, to_status, cause from channel_changes order by id",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };

    // An insert into the audit log waits for this lock, so the delete is held after it
    // recorded the move.
    let mut gate = pool.begin().await.unwrap();
    sqlx::query("lock table audit_log in share mode")
        .execute(&mut *gate)
        .await
        .unwrap();
    let cut = tokio::time::timeout(CUT_WITHIN, delete())
        .await
        .unwrap_or_else(|_| panic!("the transaction was not cut at its bound"));
    assert!(matches!(cut, Err(RepoError::Unavailable(_))), "{cut:?}");
    gate.commit().await.unwrap();
    assert_eq!(moves().await, []);
    assert_eq!(channel_state(&pool).await.unwrap().0, "down");

    assert_eq!(delete().await.unwrap(), WriteOutcome::Written);
    assert_eq!(
        moves().await,
        [(
            Uuid::from_u128(0xc4a1),
            "down".to_owned(),
            "up".to_owned(),
            "endpoint_deleted".to_owned()
        )]
    );
}

/// The event stream's resume holds only while every status change and channel move commits
/// within [`STATUS_TRANSACTION_TIMEOUT`] of taking its id (ADR 0017), so the database refuses
/// one written by a transaction without that bound or with a longer one: a writer that forgets
/// the bound fails at its first test instead of skipping events in production.
#[sqlx::test(migrations = "../../migrations")]
async fn a_change_is_refused_outside_a_transaction_bounded_as_resumes_need(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let bound = STATUS_TRANSACTION_TIMEOUT.as_millis();
    let rows = [
        "insert into status_changes
            (id, tenant_id, endpoint_id, channel_id, from_status, to_status, at, reason,
             source, recorded_at)
         values (gen_random_uuid(), $1, $2, $3, 'unknown', 'up', now(), 'test', 'ingest', now())",
        "insert into channel_changes
            (id, tenant_id, channel_id, from_status, to_status, at, cause, endpoint_id,
             recorded_at)
         values (gen_random_uuid(), $1, $3, 'down', 'up', now(), 'endpoint_deleted', $2, now())",
    ];
    for row in rows {
        for (set, kept) in [
            (None, false),
            (Some(0), false),
            (Some(bound + 1), false),
            (Some(bound), true),
            // A shorter bound, as the tests give their transactions, is as safe.
            (Some(5_000), true),
        ] {
            let mut tx = pool.begin().await.unwrap();
            if let Some(millis) = set {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "set local transaction_timeout = {millis}"
                )))
                .execute(&mut *tx)
                .await
                .unwrap();
            }
            let written = sqlx::query(row)
                .bind(tenant(HOME).as_uuid())
                .bind(Uuid::from_u128(ENDPOINT))
                .bind(Uuid::from_u128(CHANNEL))
                .execute(&mut *tx)
                .await;
            assert_eq!(written.is_ok(), kept, "{row} with {set:?}: {written:?}");
            tx.rollback().await.unwrap();
        }
    }
}

/// Each committed change's lag from its id to its commit is measured, for the lookback to be
/// checked against; a transaction that never commits, or stores no change, adds nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn the_commit_lag_of_every_committed_status_change_is_measured(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _local = metrics::set_default_local_recorder(&recorder);
    let lag_count = || {
        handle
            .render()
            .lines()
            .find_map(|line| {
                line.strip_prefix("stonefly_status_change_commit_lag_seconds_count ")
                    .map(|n| n.parse::<u64>().unwrap())
            })
            .unwrap_or(0)
    };
    let ids = SequentialIds::default();
    // A failed first read changes nothing (unknown stays unknown).
    ingest(
        &pool,
        AGENT_A,
        1,
        &report(ENDPOINT, 1, vec![failed(0.0)]),
        &ids,
    )
    .await;
    assert_eq!(lag_count(), 0);
    // Up, degraded, then down: three changes, three measurements.
    ingest(&pool, AGENT_A, 2, &up_then_down(ENDPOINT), &ids).await;
    assert_eq!(lag_count(), 3);
    // Cut before its commit: nothing measured.
    let store = PgIngestStore::new(pool.clone()).with_transaction_timeout(TEST_BOUND);
    let up = report(ENDPOINT, 1, vec![ok(25.0, 107)]);
    let gate = hold_channel(&pool).await;
    let cut = tokio::time::timeout(CUT_WITHIN, store.ingest(unit(3, &up), &Judge(&up), &ids))
        .await
        .unwrap_or_else(|_| panic!("the transaction was not cut at its bound"));
    assert!(cut.is_err());
    gate.commit().await.unwrap();
    assert_eq!(lag_count(), 3);
}

// --- the stored memory's format ---------------------------------------------------------------

/// Rewrites an endpoint's stored memory as another build, or a damaged row, would have left it.
async fn store_memory(pool: &PgPool, endpoint: u128, format: i32, memory: Value) {
    sqlx::query("update endpoint_state set memory = $2, memory_format = $3 where endpoint_id = $1")
        .bind(Uuid::from_u128(endpoint))
        .bind(memory)
        .bind(format)
        .execute(pool)
        .await
        .unwrap();
}

/// Sets when the row was last written, as a build that stopped writing it long ago leaves it.
async fn written_at(pool: &PgPool, endpoint: u128, at: Timestamp) {
    sqlx::query("update endpoint_state set updated_at = $2::timestamptz where endpoint_id = $1")
        .bind(Uuid::from_u128(endpoint))
        .bind(at.to_string())
        .execute(pool)
        .await
        .unwrap();
}

/// One endpoint's status changes in order: from, to, source, reason and time.
async fn changes_of(
    pool: &PgPool,
    endpoint: u128,
) -> Vec<(String, String, String, String, Timestamp)> {
    let rows: Vec<(String, String, String, String, jiff_sqlx::Timestamp)> = sqlx::query_as(
        "select from_status, to_status, source, reason, at from status_changes
          where endpoint_id = $1 order by at, id",
    )
    .bind(Uuid::from_u128(endpoint))
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(from, to, source, reason, at)| (from, to, source, reason, at.to_jiff()))
        .collect()
}

async fn state_row(pool: &PgPool, endpoint: u128) -> (String, String, i32, Option<Timestamp>) {
    let row: (String, String, i32, Option<jiff_sqlx::Timestamp>) = sqlx::query_as(
        "select status, reason, memory_format, last_observation_at from endpoint_state
          where endpoint_id = $1",
    )
    .bind(Uuid::from_u128(endpoint))
    .fetch_one(pool)
    .await
    .unwrap();
    (row.0, row.1, row.2, row.3.map(|t| t.to_jiff()))
}

/// Up, then down after twenty seconds of failed reads.
fn up_then_down(endpoint: u128) -> ReportInput {
    let mut reads = vec![ok(0.0, 100)];
    reads.extend((1..=10).map(|i| failed(f64::from(i) * 2.0)));
    report(endpoint, 1, reads)
}

fn current_format() -> i32 {
    i32::try_from(EndpointState::MEMORY_FORMAT).unwrap()
}

/// A memory stored in an older format, in one this build does not know, or in this build's
/// format but not decoding, is never decoded blindly: the endpoint measures afresh, leaves down
/// for unknown with a recorded change (never staying down on measurements it can no longer
/// show), and the next reads judge it from nothing. The row is then written in this build's
/// format, so it happens once.
#[sqlx::test(migrations = "../../migrations")]
async fn a_memory_this_build_cannot_read_is_set_aside_and_the_endpoint_measures_afresh(
    pool: PgPool,
) {
    seed_assigned(&pool, 3).await;
    let ids = SequentialIds::default();
    for i in 0..3 {
        ingest(&pool, AGENT_A, 10 + i, &up_then_down(ENDPOINT + i), &ids).await;
        assert_eq!(state_row(&pool, ENDPOINT + i).await.0, "down");
    }
    let (_, _, _, last) = state_row(&pool, ENDPOINT).await;
    let memory: Value =
        sqlx::query_scalar("select memory from endpoint_state where endpoint_id = $1")
            .bind(Uuid::from_u128(ENDPOINT))
            .fetch_one(&pool)
            .await
            .unwrap();
    // An earlier number (with a memory that would still decode: it is set aside all the same),
    // a later one, and this build's number holding something else.
    store_memory(&pool, ENDPOINT, current_format() - 1, memory.clone()).await;
    store_memory(&pool, ENDPOINT + 1, current_format() + 1, memory).await;
    // Left by a newer build rolled back: not written for longer than the grace it is given.
    written_at(&pool, ENDPOINT + 1, plus(-3600.0)).await;
    store_memory(
        &pool,
        ENDPOINT + 2,
        current_format(),
        json!({ "history": [] }),
    )
    .await;

    // The number before this build's is an older format once there is one; before that it is
    // no format at all. Either way the cause is the one `of_format` gives (unit tested).
    let earlier = MemoryResetCause::of_format(
        i64::from(current_format() - 1),
        EndpointState::MEMORY_FORMAT,
    )
    .unwrap();
    let causes = [
        (current_format() - 1, earlier),
        (current_format() + 1, MemoryResetCause::UnknownFormat),
        (current_format(), MemoryResetCause::Undecodable),
    ];
    for (i, (format, cause)) in (0_u128..).zip(causes) {
        let outcome = ingest(
            &pool,
            AGENT_A,
            20 + i,
            &report(ENDPOINT + i, 1, vec![ok(25.0, 107)]),
            &ids,
        )
        .await;
        let IngestOutcome::Stored {
            changes: reported,
            memory_reset,
        } = outcome
        else {
            panic!("not stored: {outcome:?}");
        };
        // Reported for the transport to log and count, with the change it caused first.
        assert_eq!(
            memory_reset,
            Some(MemoryReset {
                endpoint: endpoint_id(ENDPOINT + i),
                stored_format: i64::from(format),
                cause,
            })
        );
        assert_eq!(
            reported
                .iter()
                .map(|change| (change.from, change.to))
                .collect::<Vec<_>>(),
            [
                (Status::Down, Status::Unknown),
                (Status::Unknown, Status::Up)
            ]
        );
        let changes = changes_of(&pool, ENDPOINT + i).await;
        let transitions: Vec<_> = changes
            .iter()
            .map(|(from, to, source, _, _)| (from.as_str(), to.as_str(), source.as_str()))
            .collect();
        assert_eq!(
            transitions[transitions.len() - 3..],
            [
                ("degraded", "down", "ingest"),
                ("down", "unknown", "ingest"),
                ("unknown", "up", "ingest"),
            ],
            "endpoint {i}"
        );
        let (_, _, _, reason, at) = &changes[changes.len() - 2];
        assert!(reason.contains("measuring afresh"), "{reason}");
        assert_eq!(
            Some(*at),
            last,
            "stamped at the last observation it had seen"
        );
        let (status, reason, format, _) = state_row(&pool, ENDPOINT + i).await;
        assert_eq!(
            (status.as_str(), reason.as_str()),
            ("up", "all checks pass")
        );
        assert_eq!(format, current_format());
    }
    let channel: String = sqlx::query_scalar("select status from channel_state")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(channel, "up");

    // Written back in this build's format: the next report resumes from it.
    let before = changes_of(&pool, ENDPOINT).await.len();
    let outcome = ingest(
        &pool,
        AGENT_A,
        30,
        &report(ENDPOINT, 1, vec![ok(28.0, 108)]),
        &ids,
    )
    .await;
    assert!(
        matches!(
            outcome,
            IngestOutcome::Stored {
                memory_reset: None,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(changes_of(&pool, ENDPOINT).await.len(), before);
}

/// During a rollout a newer build judges the endpoint whose memory it wrote lately: this build
/// leaves the row alone, ingestion and staleness alike, so the two never set each other's
/// memory aside in turn. A row the newer build stopped writing (a rollback) is taken over once
/// the grace has passed, so no endpoint stays frozen.
#[sqlx::test(migrations = "../../migrations")]
async fn a_memory_a_newer_build_writes_is_left_to_it_until_it_stops(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let ids = SequentialIds::default();
    ingest(&pool, AGENT_A, 10, &up_then_down(ENDPOINT), &ids).await;
    let newer = current_format() + 1;
    store_memory(&pool, ENDPOINT, newer, json!({ "from": "the future" })).await;
    let snapshot = || async {
        sqlx::query_as::<_, (String, Value, i32, Vec<Uuid>, String)>(
            "select status, memory, memory_format, recent_batches, updated_at::text
               from endpoint_state where endpoint_id = $1",
        )
        .bind(Uuid::from_u128(ENDPOINT))
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let before = snapshot().await;
    let changes = changes_of(&pool, ENDPOINT).await.len();

    let outcome = ingest(
        &pool,
        AGENT_A,
        11,
        &report(ENDPOINT, 1, vec![ok(25.0, 107)]),
        &ids,
    )
    .await;
    assert_eq!(
        outcome,
        IngestOutcome::NewerFormat {
            stored_format: i64::from(newer)
        }
    );
    // Past its staleness, within the grace: the newer build's engine expires it, not this one.
    let engine = PgEngineStore::new(pool.clone());
    let pass = engine
        .expire_stale(plus(80.0), 100, &EngineExpire, &ids)
        .await
        .unwrap();
    assert_eq!(pass.examined, 0);
    assert_eq!(snapshot().await, before);
    assert_eq!(count(&pool, "probe_polls").await, 11);
    assert_eq!(changes_of(&pool, ENDPOINT).await.len(), changes);

    // The newer build has not written it for longer than the grace: taken over.
    let pass = engine
        .expire_stale(plus(95.0), 100, &EngineExpire, &ids)
        .await
        .unwrap();
    assert_eq!(pass.examined, 1);
    assert_eq!(
        pass.memory_resets,
        [MemoryReset {
            endpoint: endpoint_id(ENDPOINT),
            stored_format: i64::from(newer),
            cause: MemoryResetCause::UnknownFormat,
        }]
    );
    assert_eq!(state_row(&pool, ENDPOINT).await.2, current_format());
}

/// The staleness pass reads the memory too: an unreadable one is set aside the same way, and
/// the endpoint, already unknown afresh, is not expired a second time.
#[sqlx::test(migrations = "../../migrations")]
async fn the_staleness_pass_sets_an_unreadable_memory_aside_too(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let ids = SequentialIds::default();
    ingest(&pool, AGENT_A, 10, &up_then_down(ENDPOINT), &ids).await;
    store_memory(&pool, ENDPOINT, current_format() + 1, json!(null)).await;
    written_at(&pool, ENDPOINT, plus(-3600.0)).await;

    let before = changes_of(&pool, ENDPOINT).await.len();

    let pass = PgEngineStore::new(pool.clone())
        .expire_stale(plus(60.0), 100, &EngineExpire, &ids)
        .await
        .unwrap();
    assert_eq!((pass.examined, pass.changed), (1, 1));
    assert_eq!(
        pass.memory_resets,
        [MemoryReset {
            endpoint: endpoint_id(ENDPOINT),
            stored_format: i64::from(current_format() + 1),
            cause: MemoryResetCause::UnknownFormat,
        }]
    );
    let changes = changes_of(&pool, ENDPOINT).await;
    assert_eq!(changes.len(), before + 1, "one change, not a second expiry");
    let (from, to, source, reason, _) = changes.last().unwrap();
    assert_eq!(
        (from.as_str(), to.as_str(), source.as_str()),
        ("down", "unknown", "staleness")
    );
    assert!(reason.contains("measuring afresh"), "{reason}");
    let (status, reason, format, _) = state_row(&pool, ENDPOINT).await;
    assert_eq!(status, "unknown");
    assert!(reason.contains("measuring afresh"), "{reason}");
    assert_eq!(format, current_format());
}

// --- a new probe configuration measures afresh (ADR 0015) -------------------------------------

/// An operator of the home tenant, with the user row their audit entries point at.
async fn operator(pool: &PgPool) -> Actor {
    let actor = Actor::new(
        tenant(HOME),
        UserId::from_uuid(Uuid::from_u128(5)),
        Role::Operator,
    );
    sqlx::query(
        "insert into users (id, tenant_id, email, display_name, role, created_at, updated_at, version)
         values ($1, $2, 'ops@example.com', 'Ops', 'operator', now(), now(), 1)
         on conflict do nothing",
    )
    .bind(actor.user().as_uuid())
    .bind(tenant(HOME).as_uuid())
    .execute(pool)
    .await
    .unwrap();
    actor
}

/// The console's endpoint service over the real repository, its clock at `at`.
fn endpoint_service(pool: &PgPool, at: Timestamp) -> EndpointService {
    EndpointService::new(
        Arc::new(PgEndpointRepository::new(pool.clone())),
        Arc::new(FixedClock::at(at)),
        // Clear of the ids the tests' ingestions give their status changes.
        Arc::new(SequentialIds::starting_after(1_000_000)),
    )
}

fn new_url() -> EndpointChanges {
    EndpointChanges {
        source: Some(EndpointSource::Static {
            url: PlaybackUrl::parse("https://backup.example.com/live/master.m3u8").unwrap(),
        }),
        ..EndpointChanges::default()
    }
}

async fn assignment(pool: &PgPool, endpoint: u128) -> (Option<Uuid>, i64) {
    sqlx::query_as("select agent_id, generation from assignments where endpoint_id = $1")
        .bind(Uuid::from_u128(endpoint))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A down endpoint whose URL is changed reads unknown at once, with a recorded change from the
/// update, never down on the old stream's measurements; a batch of the session still reading
/// the old URL is fenced, and the new session's first read is judged from nothing. A new name
/// or labels keep the measurements and the session, and an endpoint never reported has no
/// memory to set aside, though its old session is fenced all the same.
#[sqlx::test(migrations = "../../migrations")]
async fn a_new_probe_configuration_measures_afresh_and_fences_the_old_session(pool: PgPool) {
    seed_assigned(&pool, 2).await;
    let ids = SequentialIds::default();
    ingest(&pool, AGENT_A, 1, &up_then_down(ENDPOINT), &ids).await;
    let before = changes_of(&pool, ENDPOINT).await;
    assert_eq!(state_row(&pool, ENDPOINT).await.0, "down");
    let actor = operator(&pool).await;
    let service = endpoint_service(&pool, plus(25.0));
    let assigned = (Some(Uuid::from_u128(AGENT_A)), 1);

    let mut version = 1;
    let kept = [
        EndpointChanges {
            name: Some(EndpointName::parse("renamed").unwrap()),
            ..EndpointChanges::default()
        },
        EndpointChanges {
            labels: Some(Labels::parse([("cdn".to_owned(), "b".to_owned())]).unwrap()),
            ..EndpointChanges::default()
        },
    ];
    for changes in kept {
        let updated = service
            .update(
                &actor,
                endpoint_id(ENDPOINT),
                UpdateEndpoint { version, changes },
            )
            .await
            .unwrap();
        assert_eq!(updated.memory_reset, None);
        version = updated.endpoint.version();
    }
    assert_eq!(changes_of(&pool, ENDPOINT).await, before);
    assert_eq!(state_row(&pool, ENDPOINT).await.0, "down");
    assert_eq!(assignment(&pool, ENDPOINT).await, assigned);
    assert_eq!(channel_state(&pool).await.unwrap().0, "down");

    let updated = service
        .update(
            &actor,
            endpoint_id(ENDPOINT),
            UpdateEndpoint {
                version,
                changes: new_url(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        updated.memory_reset,
        Some(MemoryReset {
            endpoint: endpoint_id(ENDPOINT),
            stored_format: i64::from(current_format()),
            cause: MemoryResetCause::ConfigChanged,
        })
    );
    let after = changes_of(&pool, ENDPOINT).await;
    assert_eq!(after.len(), before.len() + 1);
    let (from, to, source, reason, at) = after.last().unwrap();
    assert_eq!(
        (from.as_str(), to.as_str(), source.as_str(), *at),
        ("down", "unknown", "config", plus(25.0))
    );
    assert!(reason.contains("probe configuration changed"), "{reason}");
    // The status reads, and the event stream with them, name what recorded it.
    let read = PgStatusStore::new(pool.clone())
        .changes(
            tenant(HOME),
            endpoint_id(ENDPOINT),
            TimeRange {
                from: plus(-60.0),
                to: plus(60.0),
            },
            None,
            10,
        )
        .await
        .unwrap();
    assert_eq!(
        (read[0].from, read[0].to, read[0].source),
        (Status::Down, Status::Unknown, ChangeSource::Config)
    );
    let (status, reason, format, _) = state_row(&pool, ENDPOINT).await;
    assert_eq!(status, "unknown");
    assert!(reason.contains("probe configuration changed"), "{reason}");
    assert_eq!(format, current_format());
    // The same agent, a new generation; the channel follows its endpoint.
    assert_eq!(
        assignment(&pool, ENDPOINT).await,
        (Some(Uuid::from_u128(AGENT_A)), 2)
    );
    assert_eq!(
        channel_state(&pool).await,
        Some(("unknown".to_owned(), plus(25.0)))
    );

    // A batch the old session sent before it learnt of the change is fenced...
    assert_eq!(
        ingest(
            &pool,
            AGENT_A,
            2,
            &report(ENDPOINT, 1, vec![failed(22.0)]),
            &ids
        )
        .await,
        IngestOutcome::Fenced {
            current_generation: Some(2)
        }
    );
    // ...and the new session's first read is judged from nothing.
    let outcome = ingest(
        &pool,
        AGENT_A,
        3,
        &report(ENDPOINT, 2, vec![ok(27.0, 900)]),
        &ids,
    )
    .await;
    let IngestOutcome::Stored {
        changes: judged,
        memory_reset: None,
    } = outcome
    else {
        panic!("not stored: {outcome:?}");
    };
    assert_eq!(
        judged
            .iter()
            .map(|change| (change.from, change.to))
            .collect::<Vec<_>>(),
        [(Status::Unknown, Status::Up)]
    );

    // Never reported: nothing to set aside, no change, but its session moves on all the same.
    let quiet = service
        .update(
            &actor,
            endpoint_id(ENDPOINT + 1),
            UpdateEndpoint {
                version: 1,
                changes: new_url(),
            },
        )
        .await
        .unwrap();
    assert_eq!(quiet.memory_reset, None);
    assert!(changes_of(&pool, ENDPOINT + 1).await.is_empty());
    assert_eq!(
        assignment(&pool, ENDPOINT + 1).await,
        (Some(Uuid::from_u128(AGENT_A)), 2)
    );
    assert_eq!(count(&pool, "endpoint_state").await, 1);
}

/// A report of the old configuration already past the fence when an operator changes the URL:
/// the update waits for it and starts afresh after it, so nothing of the old configuration is
/// judged into the fresh memory. The report's own status change references the endpoint row
/// the update holds, so the two would deadlock if the update locked that row against key
/// shares.
#[sqlx::test(migrations = "../../migrations")]
async fn a_report_written_while_its_endpoint_is_reconfigured_lands_before_the_restart(
    pool: PgPool,
) {
    seed_assigned(&pool, 1).await;
    let ids = Arc::new(SequentialIds::default());
    // The state row, still unknown: a failed first read changes nothing.
    ingest(
        &pool,
        AGENT_A,
        1,
        &report(ENDPOINT, 1, vec![failed(0.0)]),
        &ids,
    )
    .await;
    let actor = operator(&pool).await;

    let gate = hold_state(&pool, ENDPOINT).await;
    let writer = {
        let pool = pool.clone();
        let ids = ids.clone();
        tokio::spawn(async move {
            ingest(
                &pool,
                AGENT_A,
                2,
                &report(ENDPOINT, 1, vec![ok(1.0, 7)]),
                &ids,
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let updater = {
        let service = endpoint_service(&pool, plus(25.0));
        tokio::spawn(async move {
            service
                .update(
                    &actor,
                    endpoint_id(ENDPOINT),
                    UpdateEndpoint {
                        version: 1,
                        changes: new_url(),
                    },
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !updater.is_finished(),
        "the endpoint was reconfigured under a report being written"
    );
    gate.commit().await.unwrap();
    assert!(matches!(
        writer.await.unwrap(),
        IngestOutcome::Stored { .. }
    ));
    let updated = updater.await.unwrap().unwrap();
    assert!(updated.memory_reset.is_some());
    let transitions: Vec<_> = changes_of(&pool, ENDPOINT)
        .await
        .into_iter()
        .map(|(from, to, source, _, _)| (from, to, source))
        .collect();
    assert_eq!(
        transitions,
        [
            ("unknown".into(), "up".into(), "ingest".into()),
            ("up".into(), "unknown".into(), "config".into()),
        ]
    );
    assert_eq!(state_row(&pool, ENDPOINT).await.0, "unknown");
    assert_eq!(
        assignment(&pool, ENDPOINT).await,
        (Some(Uuid::from_u128(AGENT_A)), 2)
    );
}

// --- a probe profile's check severities (PR 2.0c) ---------------------------------------------

/// A read whose newest segment ends about 10 s ahead of the agent's trusted clock, more than
/// one 6 s segment: `timestamps_ahead` warns.
fn ahead(at: f64, sequence: u64) -> ReadInput {
    read(
        at,
        ReadOutcome::Ok(RenditionSnapshot {
            newest_segment_start: Some(plus(at + 4.0)),
            ..healthy(sequence)
        }),
    )
}

async fn memory_of(pool: &PgPool, endpoint: u128) -> (String, i32) {
    sqlx::query_as("select memory::text, memory_format from endpoint_state where endpoint_id = $1")
        .bind(Uuid::from_u128(endpoint))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The severity the stored `checks` projection gives a kind.
async fn stored_severity(pool: &PgPool, endpoint: u128, kind: &str) -> String {
    sqlx::query_scalar(
        "select c ->> 'severity' from endpoint_state, jsonb_array_elements(checks) c
          where endpoint_id = $1 and c ->> 'kind' = $2",
    )
    .bind(Uuid::from_u128(endpoint))
    .bind(kind)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A tenant's profile that promotes `timestamps_ahead` makes the next report of its endpoint
/// degraded, where the built-in it probes like keeps the same stream up with an advisory.
/// Changing the profile's severities moves no assignment's generation and sets no memory
/// aside: the next report is judged by the new severities, from the same measurements.
#[sqlx::test(migrations = "../../migrations")]
async fn a_profiles_severities_judge_the_next_report_and_move_nothing(pool: PgPool) {
    seed_assigned(&pool, 2).await;
    let profiles = PgProbeProfileRepository::new(pool.clone());
    let clock = NamedProbeProfile::new(NewProbeProfile {
        id: ProbeProfileId::from_uuid(Uuid::from_u128(60)),
        tenant_id: tenant(HOME),
        name: ProbeProfileName::parse("Wall clock").unwrap(),
        description: ProbeProfileDescription::parse("").unwrap(),
        kind: ProfileKind::Standard,
        check_severities: CheckSeverities::new(BTreeMap::from([(
            CheckKind::TimestampsAhead,
            Severity::Degraded,
        )])),
    });
    profiles
        .insert(
            &clock,
            now(),
            &audit(300, tenant(HOME), "probe_profile.created"),
        )
        .await
        .unwrap();
    // The first endpoint on the profile before anything was reported; the second stays on
    // the standard built-in.
    sqlx::query("update endpoints set probe_profile_id = $2 where id = $1")
        .bind(Uuid::from_u128(ENDPOINT))
        .bind(clock.id().as_uuid())
        .execute(&pool)
        .await
        .unwrap();
    let ids = SequentialIds::default();

    for endpoint in [ENDPOINT, ENDPOINT + 1] {
        let first = report(endpoint, 1, vec![ahead(0.0, 10)]);
        assert!(matches!(
            ingest(&pool, AGENT_A, 1, &first, &ids).await,
            IngestOutcome::Stored { .. }
        ));
    }

    let (status, reason, ..) = state_row(&pool, ENDPOINT).await;
    assert_eq!(status, "degraded");
    assert!(reason.starts_with("timestamps_ahead"), "{reason}");
    assert_eq!(
        stored_severity(&pool, ENDPOINT, "timestamps_ahead").await,
        "degraded"
    );
    let (status, reason, ..) = state_row(&pool, ENDPOINT + 1).await;
    assert_eq!(
        (status.as_str(), reason.as_str()),
        ("up", "all checks pass")
    );
    assert_eq!(
        stored_severity(&pool, ENDPOINT + 1, "timestamps_ahead").await,
        "advisory"
    );

    // Back to the defaults: judgement only.
    let before = (
        assignment(&pool, ENDPOINT).await,
        memory_of(&pool, ENDPOINT).await,
    );
    let changes_before = changes_of(&pool, ENDPOINT).await;
    let demoted = clock
        .apply(ProbeProfileChanges {
            check_severities: Some(CheckSeverities::default()),
            ..ProbeProfileChanges::default()
        })
        .unwrap();
    assert_eq!(
        profiles
            .update(
                &demoted,
                1,
                &audit(301, tenant(HOME), "probe_profile.updated")
            )
            .await
            .unwrap(),
        WriteOutcome::Written
    );
    assert_eq!(
        (
            assignment(&pool, ENDPOINT).await,
            memory_of(&pool, ENDPOINT).await
        ),
        before,
        "a change of severities moved the assignment or set the memory aside"
    );
    assert_eq!(changes_of(&pool, ENDPOINT).await, changes_before);
    assert_eq!(state_row(&pool, ENDPOINT).await.0, "degraded");

    // The same session's next report, at the same generation, is judged by the defaults.
    let next = report(ENDPOINT, 1, vec![ahead(6.0, 11)]);
    assert!(matches!(
        ingest(&pool, AGENT_A, 2, &next, &ids).await,
        IngestOutcome::Stored { .. }
    ));
    let (status, reason, ..) = state_row(&pool, ENDPOINT).await;
    assert_eq!(
        (status.as_str(), reason.as_str()),
        ("up", "all checks pass")
    );
    assert_eq!(
        stored_severity(&pool, ENDPOINT, "timestamps_ahead").await,
        "advisory"
    );
    let transitions: Vec<_> = changes_of(&pool, ENDPOINT)
        .await
        .into_iter()
        .map(|(from, to, source, _, _)| (from, to, source))
        .collect();
    assert_eq!(
        transitions,
        [
            ("unknown".into(), "degraded".into(), "ingest".into()),
            ("degraded".into(), "up".into(), "ingest".into()),
        ]
    );
}

/// What agent A is handed when it polls with no version known: the set's version, and each
/// endpoint with its generation and config version, which together decide whether the agent
/// keeps a session (same config version), restarts it (another) or is fenced (another
/// generation).
async fn handed(server: &Server) -> (String, Vec<(EndpointId, i64, String)>) {
    let view = server
        .agents
        .poll(&server.who, agent_id(AGENT_A), None, None)
        .await
        .unwrap();
    let assignments = view
        .assignments
        .unwrap_or_default()
        .into_iter()
        .map(|assignment| {
            (
                assignment.endpoint.id(),
                assignment.generation,
                assignment.config_version,
            )
        })
        .collect();
    (view.version, assignments)
}

/// Changing a profile through the console's service restarts no endpoint's probing: the agent
/// is handed the same set (same generation and config version, so its session goes on and is
/// not fenced), the endpoint's stored memory stays and no status change is recorded. The next
/// report of the same session is judged by the new severities.
#[sqlx::test(migrations = "../../migrations")]
async fn changing_a_profile_restarts_no_endpoints_probing(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let wall = tenant_profile(&pool, 61, ProfileKind::Standard, Severity::Degraded).await;
    let actor = operator(&pool).await;
    move_endpoint(&endpoint_service(&pool, plus(25.0)), &actor, 1, wall).await;
    let ids = SequentialIds::default();
    assert_eq!(
        judged_ahead(&pool, &ids, 1, 1, 0.0, 10).await,
        judged("degraded", "degraded")
    );
    let server = server(&pool, plus(5.0));
    let before = (
        handed(&server).await,
        memory_of(&pool, ENDPOINT).await,
        changes_of(&pool, ENDPOINT).await,
    );
    assert_eq!(before.0.1.len(), 1, "{:?}", before.0);
    let profiles = ProbeProfileService::new(
        Arc::new(PgProbeProfileRepository::new(pool.clone())),
        Arc::new(FixedClock::at(plus(26.0))),
        Arc::new(SequentialIds::starting_after(2_000_000)),
    );

    profiles
        .update(
            &actor,
            wall,
            UpdateProbeProfile {
                version: 1,
                name: Some(ProbeProfileName::parse("Back to the defaults").unwrap()),
                description: None,
                check_severities: Some(CheckSeverities::default()),
            },
        )
        .await
        .unwrap();

    assert_eq!(
        (
            handed(&server).await,
            memory_of(&pool, ENDPOINT).await,
            changes_of(&pool, ENDPOINT).await,
        ),
        before,
        "a change of the profile restarted, fenced or reset the endpoint's probing"
    );
    assert_eq!(
        judged_ahead(&pool, &ids, 2, 1, 6.0, 11).await,
        judged("up", "advisory")
    );
}

/// A stored severity of another shape (a number where a severity's name belongs) is skipped
/// when ingestion reads the profile, as on every read: that kind keeps its default, the rest of
/// the profile judges, and the report is stored instead of failing for every endpoint on it.
#[sqlx::test(migrations = "../../migrations")]
async fn a_stored_severity_of_another_shape_never_fails_a_report(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let wall = tenant_profile(&pool, 61, ProfileKind::Standard, Severity::Degraded).await;
    sqlx::query(
        "update probe_profiles
            set check_severities = '{\"timestamps_ahead\": \"degraded\", \"segment_slow\": 3}'
          where id = $1",
    )
    .bind(wall.as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("update endpoints set probe_profile_id = $2 where id = $1")
        .bind(Uuid::from_u128(ENDPOINT))
        .bind(wall.as_uuid())
        .execute(&pool)
        .await
        .unwrap();
    let ids = SequentialIds::default();

    assert_eq!(
        judged_ahead(&pool, &ids, 1, 1, 0.0, 10).await,
        judged("degraded", "degraded")
    );
    assert_eq!(
        stored_severity(&pool, ENDPOINT, "segment_slow").await,
        "down"
    );
}

/// A stored profile of the home tenant, of `kind`, judging `timestamps_ahead` at `ahead` and
/// every other check kind at its default.
async fn tenant_profile(
    pool: &PgPool,
    n: u128,
    kind: ProfileKind,
    ahead: Severity,
) -> ProbeProfileId {
    let profile = NamedProbeProfile::new(NewProbeProfile {
        id: ProbeProfileId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(HOME),
        name: ProbeProfileName::parse(&format!("Profile {n}")).unwrap(),
        description: ProbeProfileDescription::parse("").unwrap(),
        kind,
        check_severities: CheckSeverities::new(BTreeMap::from([(
            CheckKind::TimestampsAhead,
            ahead,
        )])),
    });
    let outcome = PgProbeProfileRepository::new(pool.clone())
        .insert(
            &profile,
            now(),
            &audit(400 + n, tenant(HOME), "probe_profile.created"),
        )
        .await
        .unwrap();
    assert_eq!(outcome, WriteOutcome::Written);
    profile.id()
}

/// Moves the endpoint to `profile` through the console's service. Returns the update.
async fn move_endpoint(
    service: &EndpointService,
    actor: &Actor,
    version: i64,
    profile: ProbeProfileId,
) -> UpdatedEndpoint {
    let updated = service
        .update(
            actor,
            endpoint_id(ENDPOINT),
            UpdateEndpoint {
                version,
                changes: EndpointChanges {
                    probe_profile_id: Some(profile),
                    ..EndpointChanges::default()
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.endpoint.probe_profile_id(), profile);
    updated
}

/// Moves the endpoint to `profile`, a profile of the kind it is on, and checks the move is
/// judgement only: no memory set aside, no status change recorded, the same agent at the same
/// generation and the same stored memory. Returns the endpoint's version after the move.
async fn move_judging_only(
    pool: &PgPool,
    service: &EndpointService,
    actor: &Actor,
    version: i64,
    profile: ProbeProfileId,
) -> i64 {
    let before = (
        assignment(pool, ENDPOINT).await,
        memory_of(pool, ENDPOINT).await,
        changes_of(pool, ENDPOINT).await,
    );
    let updated = move_endpoint(service, actor, version, profile).await;
    assert_eq!(updated.memory_reset, None, "the move set the memory aside");
    assert_eq!(
        (
            assignment(pool, ENDPOINT).await,
            memory_of(pool, ENDPOINT).await,
            changes_of(pool, ENDPOINT).await,
        ),
        before,
        "a move between profiles of one kind moved the generation, the memory or the status"
    );
    updated.endpoint.version()
}

/// Ingests a read whose timestamps run ahead of the clock (a `timestamps_ahead` warning) at
/// `generation`, from the session the endpoint has at it. Returns the status it reads and the
/// severity stored for the check.
async fn judged_ahead(
    pool: &PgPool,
    ids: &SequentialIds,
    batch: u128,
    generation: i64,
    at: f64,
    sequence: u64,
) -> (String, String) {
    let next = report(ENDPOINT, generation, vec![ahead(at, sequence)]);
    let outcome = ingest(pool, AGENT_A, batch, &next, ids).await;
    assert!(
        matches!(
            outcome,
            IngestOutcome::Stored {
                memory_reset: None,
                ..
            }
        ),
        "{outcome:?}"
    );
    (
        state_row(pool, ENDPOINT).await.0,
        stored_severity(pool, ENDPOINT, "timestamps_ahead").await,
    )
}

fn judged(status: &str, severity: &str) -> (String, String) {
    (status.to_owned(), severity.to_owned())
}

/// From a built-in to a tenant's profile of its kind: the probing is the same, only the
/// severities differ, so the move is judgement only, as a change of the profile's severities
/// is. The same session's next report is judged by the profile it moved to.
#[sqlx::test(migrations = "../../migrations")]
async fn a_move_from_a_builtin_to_a_profile_of_its_kind_only_judges_anew(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let wall = tenant_profile(&pool, 61, ProfileKind::Standard, Severity::Degraded).await;
    let ids = SequentialIds::default();
    let actor = operator(&pool).await;
    let service = endpoint_service(&pool, plus(25.0));
    assert_eq!(
        judged_ahead(&pool, &ids, 1, 1, 0.0, 10).await,
        judged("up", "advisory")
    );

    move_judging_only(&pool, &service, &actor, 1, wall).await;

    assert_eq!(
        judged_ahead(&pool, &ids, 2, 1, 6.0, 11).await,
        judged("degraded", "degraded")
    );
}

/// From a tenant's profile back to the built-in of its kind: judgement only too.
#[sqlx::test(migrations = "../../migrations")]
async fn a_move_from_a_profile_to_the_builtin_of_its_kind_only_judges_anew(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let wall = tenant_profile(&pool, 61, ProfileKind::Standard, Severity::Degraded).await;
    let ids = SequentialIds::default();
    let actor = operator(&pool).await;
    let service = endpoint_service(&pool, plus(25.0));
    let version = move_endpoint(&service, &actor, 1, wall)
        .await
        .endpoint
        .version();
    assert_eq!(
        judged_ahead(&pool, &ids, 1, 1, 0.0, 10).await,
        judged("degraded", "degraded")
    );

    move_judging_only(&pool, &service, &actor, version, ProbeProfileId::STANDARD).await;

    assert_eq!(
        judged_ahead(&pool, &ids, 2, 1, 6.0, 11).await,
        judged("up", "advisory")
    );
}

/// Between two of a tenant's profiles of one kind, either way: judgement only.
#[sqlx::test(migrations = "../../migrations")]
async fn a_move_between_two_profiles_of_one_kind_only_judges_anew(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let wall = tenant_profile(&pool, 61, ProfileKind::Standard, Severity::Degraded).await;
    // Keeps no override: `timestamps_ahead` at its default, advisory.
    let quiet = tenant_profile(&pool, 62, ProfileKind::Standard, Severity::Advisory).await;
    let ids = SequentialIds::default();
    let actor = operator(&pool).await;
    let service = endpoint_service(&pool, plus(25.0));
    let version = move_endpoint(&service, &actor, 1, wall)
        .await
        .endpoint
        .version();
    assert_eq!(
        judged_ahead(&pool, &ids, 1, 1, 0.0, 10).await,
        judged("degraded", "degraded")
    );

    let version = move_judging_only(&pool, &service, &actor, version, quiet).await;
    assert_eq!(
        judged_ahead(&pool, &ids, 2, 1, 6.0, 11).await,
        judged("up", "advisory")
    );

    move_judging_only(&pool, &service, &actor, version, wall).await;
    assert_eq!(
        judged_ahead(&pool, &ids, 3, 1, 12.0, 12).await,
        judged("degraded", "degraded")
    );
}

/// A move to a profile of another kind changes what the agent fetches, so it measures afresh
/// as any new probe configuration does (ADR 0015), between a built-in and a tenant's profile
/// either way and between two of a tenant's: the memory is set aside, the endpoint reads
/// unknown with a recorded change, the generation moves on and the old session is fenced.
#[sqlx::test(migrations = "../../migrations")]
async fn a_move_to_a_profile_of_another_kind_measures_afresh(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let full = tenant_profile(&pool, 63, ProfileKind::Full, Severity::Degraded).await;
    let light = tenant_profile(&pool, 64, ProfileKind::Light, Severity::Degraded).await;
    let ids = SequentialIds::default();
    let actor = operator(&pool).await;
    let service = endpoint_service(&pool, plus(25.0));
    assert_eq!(judged_ahead(&pool, &ids, 1, 1, 0.0, 10).await.0, "up");

    let mut version = 1;
    let mut generation = 1;
    // Standard built-in to a Full profile, to a Light profile, to the Standard built-in.
    for (n, profile) in [(1_u32, full), (2, light), (3, ProbeProfileId::STANDARD)] {
        let updated = move_endpoint(&service, &actor, version, profile).await;
        version = updated.endpoint.version();
        assert_eq!(
            updated.memory_reset,
            Some(MemoryReset {
                endpoint: endpoint_id(ENDPOINT),
                stored_format: i64::from(current_format()),
                cause: MemoryResetCause::ConfigChanged,
            }),
            "move {n}"
        );
        let (status, reason, ..) = state_row(&pool, ENDPOINT).await;
        assert_eq!(status, "unknown", "move {n}");
        assert!(reason.contains("probe configuration changed"), "{reason}");
        let (_, to, source, ..) = changes_of(&pool, ENDPOINT).await.pop().unwrap();
        assert_eq!((to.as_str(), source.as_str()), ("unknown", "config"));
        assert_eq!(
            assignment(&pool, ENDPOINT).await,
            (Some(Uuid::from_u128(AGENT_A)), generation + 1),
            "move {n}"
        );
        // The session of the old kind is fenced; the new one measures from nothing.
        let batch = 10 * u128::from(n);
        let (at, sequence) = (6.0 * f64::from(n), 10 + u64::from(n));
        assert_eq!(
            ingest(
                &pool,
                AGENT_A,
                batch,
                &report(ENDPOINT, generation, vec![ahead(at, sequence)]),
                &ids
            )
            .await,
            IngestOutcome::Fenced {
                current_generation: Some(generation + 1)
            }
        );
        generation += 1;
        judged_ahead(&pool, &ids, batch + 1, generation, at, sequence).await;
    }
}

// --- rollups ----------------------------------------------------------------------------------

async fn minute_rows(pool: &PgPool) -> Vec<(String, i32, i32, i32, i32, i64)> {
    sqlx::query_as(
        "select worst_status, polls_up, polls_down, samples, failed_reads, bytes
           from endpoint_minute order by minute",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn rollups_are_exact_and_idempotent_from_either_engine(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let ids = SequentialIds::default();
    // Minute 0: 2 healthy polls and a sample. Minute 1: failures.
    let mut first = report(ENDPOINT, 1, vec![ok(0.0, 1), ok(6.0, 2)]);
    first.samples.push(sample(7.0, 2));
    ingest(&pool, AGENT_A, 1, &first, &ids).await;
    let failing = report(
        ENDPOINT,
        1,
        (0..10).map(|i| failed(60.0 + f64::from(i) * 2.0)).collect(),
    );
    ingest(&pool, AGENT_A, 2, &failing, &ids).await;

    let settle = SignedDuration::from_mins(2);
    let recompute = SignedDuration::from_mins(5);
    let at = plus(300.0);
    let mut engines = Vec::new();
    for _ in 0..2 {
        let pool = pool.clone();
        engines.push(tokio::spawn(async move {
            PgEngineStore::new(pool)
                .roll_up(at, settle, recompute)
                .await
                .unwrap()
        }));
    }
    for engine in engines {
        engine.await.unwrap();
    }
    let rows = minute_rows(&pool).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    // (worst status, up polls, down polls, samples, failed reads, bytes)
    assert_eq!(rows[0], ("up".to_owned(), 2, 0, 1, 0, 2 * 900 + 250_000));
    let (worst, _, down, samples, failed_reads, bytes) = rows[1].clone();
    assert_eq!(
        (worst.as_str(), samples, failed_reads, bytes),
        ("down", 0, 10, 10 * 900)
    );
    assert!(down > 0);
    // Every poll of minute 1 is counted under some status.
    let counted: i32 = sqlx::query_scalar(
        "select polls_up + polls_degraded + polls_down + polls_unknown from endpoint_minute
          order by minute desc limit 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counted, 10);

    // Again, later, and from scratch: the same rows.
    PgEngineStore::new(pool.clone())
        .roll_up(plus(400.0), settle, recompute)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(minute_rows(&pool).await, rows);
    let hours: Vec<(String, i32, i64)> =
        sqlx::query_as("select worst_status, samples, bytes from endpoint_hour")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(hours, []);
    // An hour later: the passes catch up a quarter hour of minutes each, the last closes the
    // hour.
    for _ in 0..5 {
        PgEngineStore::new(pool.clone())
            .roll_up(plus(3600.0 + 180.0), settle, recompute)
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(minute_rows(&pool).await, rows);
    let hours: Vec<(String, i32, i64)> =
        sqlx::query_as("select worst_status, samples, bytes from endpoint_hour")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(hours, [("down".to_owned(), 1, rows[0].5 + rows[1].5)]);
}

/// After an outage each pass rolls up a bounded span of minutes, the recompute window and a
/// quarter hour more at most, so its statement stays well inside the statement timeout however
/// long the outage was, and each pass moves the rollup on, until it has caught up.
#[sqlx::test(migrations = "../../migrations")]
async fn after_an_outage_each_pass_rolls_up_a_bounded_span_and_moves_on(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    let ids = SequentialIds::default();
    ingest(
        &pool,
        AGENT_A,
        1,
        &report(ENDPOINT, 1, vec![ok(0.0, 1)]),
        &ids,
    )
    .await;
    let settle = SignedDuration::from_mins(2);
    let recompute = SignedDuration::from_mins(5);
    let engine = PgEngineStore::new(pool.clone());
    engine
        .roll_up(plus(300.0), settle, recompute)
        .await
        .unwrap()
        .unwrap();
    let progress = || async {
        let second: i64 = sqlx::query_scalar(
            "select extract(epoch from done_through)::bigint
               from rollup_progress where rollup = 'minute'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        Timestamp::from_second(second).unwrap()
    };
    // Two hours down, then a pass every 30 s.
    let mut at = plus(2.0 * 3600.0 + 300.0);
    let closed = plus(2.0 * 3600.0 + 180.0);
    let mut passes = 0;
    let mut done = progress().await;
    while done < closed {
        let summary = engine
            .roll_up(at, settle, recompute)
            .await
            .unwrap()
            .unwrap();
        let moved = progress().await;
        assert!(moved > done, "pass {passes} did not move on from {done}");
        assert!(
            moved.duration_since(done) <= MAX_PASS_ADVANCE,
            "pass {passes} moved {:?}",
            moved.duration_since(done)
        );
        assert!(
            i64::from(summary.minutes) * 60 <= (recompute + MAX_PASS_ADVANCE).as_secs() + 60,
            "pass {passes} rolled up {} minutes",
            summary.minutes
        );
        done = moved;
        passes += 1;
        at = at.checked_add(SignedDuration::from_secs(30)).unwrap();
        assert!(passes < 20, "the passes never caught up");
    }
    // Two hours in quarter hours, the last one short.
    assert_eq!(passes, 8);
}

// --- partitions -------------------------------------------------------------------------------

async fn partition_names(pool: &PgPool, table: &str) -> Vec<String> {
    sqlx::query_scalar(
        "select c.relname::text from pg_inherits i
           join pg_class c on c.oid = i.inhrelid
           join pg_class p on p.oid = i.inhparent
          where p.relname = $1 order by 1",
    )
    .bind(table)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn partitions_are_created_ahead_and_dropped_past_retention(pool: PgPool) {
    let engine = PgEngineStore::new(pool.clone());
    let plan = RetentionPlan::default();
    let created = engine.maintain(&plan.at(now())).await.unwrap().unwrap();
    assert_eq!(created.created.len(), 6 * 3 + 1);
    assert_eq!(
        partition_names(&pool, "probe_polls").await,
        [
            "probe_polls_p20270113",
            "probe_polls_p20270114",
            "probe_polls_p20270115",
            "probe_polls_p20270116",
            "probe_polls_p20270117",
            "probe_polls_p20270118",
        ]
    );
    assert_eq!(
        partition_names(&pool, "endpoint_hour").await,
        ["endpoint_hour_p202701"]
    );
    // Idempotent.
    let again = engine.maintain(&plan.at(now())).await.unwrap().unwrap();
    assert!(again.created.is_empty() && again.dropped.is_empty());

    // Three days later: three more ahead, the expired raw days dropped, rollups kept.
    let later = now().checked_add(SignedDuration::from_hours(72)).unwrap();
    let moved = engine.maintain(&plan.at(later)).await.unwrap().unwrap();
    assert_eq!(
        partition_names(&pool, "probe_polls").await,
        [
            "probe_polls_p20270116",
            "probe_polls_p20270117",
            "probe_polls_p20270118",
            "probe_polls_p20270119",
            "probe_polls_p20270120",
            "probe_polls_p20270121",
        ]
    );
    assert!(moved.dropped.contains(&"probe_polls_p20270113".to_owned()));
    assert_eq!(partition_names(&pool, "endpoint_minute").await.len(), 9);

    // A row outside every partition fails loudly instead of landing somewhere retention never
    // reaches.
    let orphan = sqlx::query(
        "insert into probe_polls (tenant_id, endpoint_id, observed_at, agent_id, generation,
                                  status, failed_reads, bytes, renditions, received_at)
         values (gen_random_uuid(), gen_random_uuid(), '2020-01-01T00:00:00Z',
                 gen_random_uuid(), 1, 'up', 0, 0, '[]', now())",
    )
    .execute(&pool)
    .await;
    assert!(orphan.is_err());
}

/// The partitioned tables, whose locks ingestion and the console share.
const PARENTS: [&str; 4] = [
    "probe_polls",
    "segment_samples",
    "endpoint_minute",
    "endpoint_hour",
];

/// An open transaction that has read the raw polls, as a slow console query or an export
/// holds it: it keeps a lock on the table and every partition until it ends.
async fn long_reader(pool: &PgPool) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("select count(*) from probe_polls")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

/// A poll written into the parent table, as ingestion writes one.
async fn insert_poll(pool: &PgPool, at: Timestamp) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into probe_polls (tenant_id, endpoint_id, observed_at, agent_id, generation,
                                  status, failed_reads, bytes, renditions, received_at)
         values (gen_random_uuid(), gen_random_uuid(), $1::timestamptz, gen_random_uuid(), 1,
                 'up', 0, 0, '[]', now())",
    )
    .bind(at.to_string())
    .execute(pool)
    .await
    .map(|_| ())
}

/// The lock requests some session is waiting for, once there is one: (lock type, relation).
async fn first_waiters(pool: &PgPool) -> Vec<(String, Option<String>)> {
    for _ in 0..200 {
        let waiting: Vec<(String, Option<String>)> = sqlx::query_as(
            "select locktype, relation::regclass::text from pg_locks where not granted",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        if !waiting.is_empty() {
            return waiting;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("nobody waited for a lock");
}

/// Tables named as one of `table`'s partitions that are not attached to it.
async fn detached(pool: &PgPool, table: &str) -> Vec<String> {
    sqlx::query_scalar(
        "select relname::text from pg_class
          where relkind = 'r' and not relispartition and starts_with(relname, $1 || '_p')
          order by 1",
    )
    .bind(table)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Upkeep never queues a lock request on a partitioned table, where every insert would wait
/// behind it: a partition is created on its own and attached, and one past retention is
/// detached concurrently. What has to wait for a long reader (the detach) gives up within the
/// lock timeout, leaves the rest of the table's drops alone, and is finished by a later pass
/// once the reader has gone; creating partitions goes on meanwhile.
#[sqlx::test(migrations = "../../migrations")]
async fn partition_upkeep_never_holds_ingestion_behind_a_long_reader(pool: PgPool) {
    let engine = PgEngineStore::new(pool.clone());
    let plan = RetentionPlan::default();
    engine.maintain(&plan.at(now())).await.unwrap().unwrap();
    let reader = long_reader(&pool).await;

    // Three days on: three days to create ahead of each daily table, three raw days to drop.
    let later = plus(72.0 * 3600.0);
    let upkeep = tokio::spawn({
        let engine = engine.clone();
        async move { engine.maintain(&RetentionPlan::default().at(later)).await }
    });
    let waiting = first_waiters(&pool).await;
    assert!(
        waiting.iter().all(|(kind, relation)| kind != "relation"
            || !relation
                .as_deref()
                .is_some_and(|name| PARENTS.contains(&name))),
        "upkeep queued a lock on a partitioned table: {waiting:?}"
    );
    tokio::time::timeout(PARTITION_LOCK_TIMEOUT, insert_poll(&pool, later))
        .await
        .expect("an insert waited behind partition upkeep")
        .unwrap();
    let pass = tokio::time::timeout(Duration::from_secs(30), upkeep)
        .await
        .expect("upkeep waited for the reader instead of deferring")
        .unwrap()
        .unwrap()
        .unwrap();
    let days = ["20270119", "20270120", "20270121"];
    for table in ["probe_polls", "segment_samples", "endpoint_minute"] {
        for day in days {
            assert!(
                pass.created.contains(&format!("{table}_p{day}")),
                "{pass:?}"
            );
        }
    }
    let expired =
        |table: &str| ["20270113", "20270114", "20270115"].map(|day| format!("{table}_p{day}"));
    // The reader never read the samples: their drops did not wait.
    assert_eq!(pass.dropped, expired("segment_samples"));
    assert_eq!(pass.deferred, expired("probe_polls"));
    assert!(
        partition_names(&pool, "probe_polls")
            .await
            .contains(&"probe_polls_p20270113".to_owned())
    );

    // A day later, the reader still there: the unfinished detach waits again, and creating
    // the new day does not.
    let day_after = plus(96.0 * 3600.0);
    let meanwhile = engine.maintain(&plan.at(day_after)).await.unwrap().unwrap();
    assert!(
        meanwhile
            .created
            .contains(&"probe_polls_p20270122".to_owned())
    );
    assert!(
        meanwhile
            .deferred
            .contains(&"probe_polls_p20270113".to_owned())
    );

    // The reader goes: the next pass finishes the detach and drops what expired.
    reader.commit().await.unwrap();
    let next = engine.maintain(&plan.at(day_after)).await.unwrap().unwrap();
    assert!(next.deferred.is_empty(), "{next:?}");
    assert!(next.created.is_empty(), "{next:?}");
    for name in expired("probe_polls") {
        assert!(next.dropped.contains(&name), "{next:?}");
    }
    assert_eq!(
        partition_names(&pool, "probe_polls").await,
        [
            "probe_polls_p20270117",
            "probe_polls_p20270118",
            "probe_polls_p20270119",
            "probe_polls_p20270120",
            "probe_polls_p20270121",
            "probe_polls_p20270122",
        ]
    );
    for table in PARENTS {
        assert!(detached(&pool, table).await.is_empty(), "{table}");
    }
    let pending: i64 =
        sqlx::query_scalar("select count(*) from pg_inherits where inhdetachpending")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pending, 0);
}

/// A pass interrupted between detaching a partition and dropping it leaves a table of its
/// own: the next pass drops it once its range is past retention.
#[sqlx::test(migrations = "../../migrations")]
async fn a_partition_left_detached_by_an_interrupted_pass_is_dropped(pool: PgPool) {
    let engine = PgEngineStore::new(pool.clone());
    let plan = RetentionPlan::default();
    engine.maintain(&plan.at(now())).await.unwrap().unwrap();
    for day in ["20270113", "20270116"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "alter table probe_polls detach partition probe_polls_p{day}"
        )))
        .execute(&pool)
        .await
        .unwrap();
    }

    let pass = engine
        .maintain(&plan.at(plus(72.0 * 3600.0)))
        .await
        .unwrap()
        .unwrap();
    assert!(pass.dropped.contains(&"probe_polls_p20270113".to_owned()));
    // One still inside retention is a partition again rather than a table nobody reads.
    assert!(
        partition_names(&pool, "probe_polls")
            .await
            .contains(&"probe_polls_p20270116".to_owned())
    );
    assert!(detached(&pool, "probe_polls").await.is_empty());
}

// --- probe tests ------------------------------------------------------------------------------

/// A limit on open probe tests that the tests above never reach.
const ANY_OPEN: u32 = 100;

fn probe_test(n: u128, auth: Option<AuthProfileId>, url: &str) -> ProbeTest {
    ProbeTest {
        id: Uuid::from_u128(n),
        tenant_id: tenant(HOME),
        requested_by: None,
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse(url).unwrap(),
        },
        auth_profile_id: auth,
        status: ProbeTestStatus::Pending,
        agent_id: None,
        result: None,
        created_at: plus(f64::from(u32::try_from(n % 100).unwrap())),
        claimed_at: None,
        completed_at: None,
        expires_at: plus(30.0),
    }
}

async fn seed_profile(pool: &PgPool) -> AuthProfileId {
    let profile = AuthProfile::new(NewAuthProfile {
        id: AuthProfileId::from_uuid(Uuid::from_u128(60)),
        tenant_id: tenant(HOME),
        name: AuthProfileName::parse("cdn token").unwrap(),
        allowed_hosts: AllowedHosts::parse(&["cdn.example.com"]).unwrap(),
        summary: CredentialSummary::Static {
            header_names: vec!["x-token".to_owned()],
            query_parameter_names: Vec::new(),
            cookie_names: Vec::new(),
            bearer_token_set: false,
        },
        now: now(),
    });
    let outcome = PgAuthProfileRepository::new(pool.clone())
        .insert(
            &profile,
            &stonefly_application::ports::SealedSecret {
                key_id: "local:0011223344556677".to_owned(),
                ciphertext: vec![1; 40],
            },
            &audit(300, tenant(HOME), "auth_profile.created"),
        )
        .await
        .unwrap();
    assert_eq!(outcome, WriteOutcome::Written);
    profile.id()
}

#[sqlx::test(migrations = "../../migrations")]
async fn probe_tests_are_claimed_once_completed_by_their_agent_and_expire(pool: PgPool) {
    seed_tenants(&pool).await;
    seed_token(&pool).await;
    register(&pool, AGENT_A, now()).await;
    register(&pool, AGENT_B, now()).await;
    let profile = seed_profile(&pool).await;
    let tests = PgProbeTestRepository::new(pool.clone());
    let ok_url = "https://cdn.example.com/live/master.m3u8";
    assert_eq!(
        tests
            .insert(
                &probe_test(501, Some(profile), "https://elsewhere.example.net/m.m3u8"),
                &audit(400, tenant(HOME), "probe_test.requested"),
                ANY_OPEN,
            )
            .await
            .unwrap(),
        WriteOutcome::HostNotAllowed {
            endpoint: endpoint_id(501)
        }
    );
    assert_eq!(
        tests
            .insert(
                &probe_test(
                    502,
                    Some(AuthProfileId::from_uuid(Uuid::from_u128(61))),
                    ok_url
                ),
                &audit(401, tenant(HOME), "probe_test.requested"),
                ANY_OPEN,
            )
            .await
            .unwrap(),
        WriteOutcome::MissingReference(stonefly_application::ports::Reference::AuthProfile)
    );
    for (n, auth) in [(503, Some(profile)), (504, None), (505, None)] {
        tests
            .insert(
                &probe_test(n, auth, ok_url),
                &audit(400 + n, tenant(HOME), "x"),
                ANY_OPEN,
            )
            .await
            .unwrap();
    }

    // Two agents claim at once: three tests, none twice.
    let a = tests.claim(tenant(HOME), agent_id(AGENT_A), plus(1.0), 2);
    let b = tests.claim(tenant(HOME), agent_id(AGENT_B), plus(1.0), 2);
    let (a, b) = tokio::join!(a, b);
    let (a, b) = (a.unwrap(), b.unwrap());
    let mut claimed: Vec<Uuid> = a.iter().chain(&b).map(|c| c.test.id).collect();
    claimed.sort();
    assert_eq!(
        claimed,
        [
            Uuid::from_u128(503),
            Uuid::from_u128(504),
            Uuid::from_u128(505)
        ]
    );
    let with_profile = a
        .iter()
        .chain(&b)
        .find(|c| c.test.id == Uuid::from_u128(503))
        .unwrap();
    assert_eq!(with_profile.profile().found().map(|p| p.id), Some(profile));
    assert_eq!(with_profile.test.status, ProbeTestStatus::Running);

    let mine = a[0].test.id;
    let result = json!({ "outcome": "reachable" });
    assert_eq!(
        tests
            .complete(tenant(HOME), mine, agent_id(AGENT_B), &result, plus(2.0))
            .await
            .unwrap(),
        if b.iter().any(|c| c.test.id == mine) {
            CompleteOutcome::Completed
        } else {
            CompleteOutcome::NotFound
        }
    );
    assert_eq!(
        tests
            .complete(tenant(HOME), mine, agent_id(AGENT_A), &result, plus(2.0))
            .await
            .unwrap(),
        CompleteOutcome::Completed
    );
    assert_eq!(
        tests
            .complete(tenant(HOME), mine, agent_id(AGENT_A), &result, plus(3.0))
            .await
            .unwrap(),
        CompleteOutcome::Closed
    );
    let done = tests.get(tenant(HOME), mine).await.unwrap().unwrap();
    assert_eq!(done.status, ProbeTestStatus::Completed);
    assert_eq!(done.result, Some(result));
    assert_eq!(tests.get(tenant(OTHER), mine).await.unwrap(), None);

    // The rest expire at their deadline.
    assert_eq!(tests.expire(plus(29.0)).await.unwrap(), 0);
    assert_eq!(tests.expire(plus(30.0)).await.unwrap(), 2);
    // Lazily: when B claimed two tests, A holds only `mine`, and indexing A's second one
    // eagerly panicked on that claim order (seen once in about 25 runs).
    let late = b.first().map_or_else(|| a[1].test.id, |c| c.test.id);
    assert_eq!(
        tests
            .complete(
                tenant(HOME),
                late,
                b.first().map_or(agent_id(AGENT_A), |_| agent_id(AGENT_B)),
                &json!({}),
                plus(31.0)
            )
            .await
            .unwrap(),
        CompleteOutcome::Closed
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_agent_claims_only_the_tests_it_can_run(pool: PgPool) {
    seed_tenants(&pool).await;
    seed_token(&pool).await;
    let mut limited = registration(AGENT_A, now());
    limited.capabilities.credential_kinds.clear();
    PgAgentRepository::new(pool.clone())
        .register(&limited, roomy())
        .await
        .unwrap();
    let profile = seed_profile(&pool).await;
    let tests = PgProbeTestRepository::new(pool.clone());
    let url = "https://cdn.example.com/live/master.m3u8";
    tests
        .insert(
            &probe_test(503, Some(profile), url),
            &audit(400, tenant(HOME), "x"),
            ANY_OPEN,
        )
        .await
        .unwrap();
    tests
        .insert(
            &probe_test(504, None, url),
            &audit(401, tenant(HOME), "x"),
            ANY_OPEN,
        )
        .await
        .unwrap();
    let claimed = tests
        .claim(tenant(HOME), agent_id(AGENT_A), plus(1.0), 10)
        .await
        .unwrap();
    assert_eq!(
        claimed.iter().map(|c| c.test.id).collect::<Vec<_>>(),
        [Uuid::from_u128(504)]
    );
}

/// An operator queues a test with an auth profile, then deletes the profile before an agent
/// polls: a deletion checks the endpoints that use a profile, not the tests waiting for it.
/// The claim still takes the test, and the poll fails it with the reason instead of handing it
/// to the agent without the credential it asked for, which would report what the URL answers
/// to a request nobody asked for. A test without a profile in the same poll runs as usual.
#[sqlx::test(migrations = "../../migrations")]
async fn a_probe_test_whose_auth_profile_was_deleted_is_failed_not_run_without_it(pool: PgPool) {
    seed_tenants(&pool).await;
    seed_token(&pool).await;
    register(&pool, AGENT_A, now()).await;
    let profile = seed_profile(&pool).await;
    let tests = PgProbeTestRepository::new(pool.clone());
    let url = "https://cdn.example.com/live/master.m3u8";
    for (n, auth) in [(503, Some(profile)), (504, None)] {
        tests
            .insert(
                &probe_test(n, auth, url),
                &audit(400 + n, tenant(HOME), "probe_test.requested"),
                ANY_OPEN,
            )
            .await
            .unwrap();
    }
    assert_eq!(
        PgAuthProfileRepository::new(pool.clone())
            .delete(
                tenant(HOME),
                profile,
                1,
                plus(1.0),
                &audit(450, tenant(HOME), "auth_profile.deleted"),
            )
            .await
            .unwrap(),
        WriteOutcome::Written
    );

    let server = server(&pool, plus(5.0));
    let view = server
        .agents
        .poll(&server.who, agent_id(AGENT_A), None, None)
        .await
        .unwrap();
    assert_eq!(
        view.probe_tests
            .iter()
            .map(|job| job.test.id)
            .collect::<Vec<_>>(),
        [Uuid::from_u128(504)]
    );
    assert_eq!(view.failed_probe_tests.len(), 1, "{view:?}");
    let failed = &view.failed_probe_tests[0];
    assert_eq!(
        (failed.id, failed.auth_profile),
        (Uuid::from_u128(503), Some(profile))
    );
    assert!(
        failed.reason.contains("no longer exists"),
        "{}",
        failed.reason
    );
    let done = tests
        .get(tenant(HOME), Uuid::from_u128(503))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, ProbeTestStatus::Completed);
    let result = done.result.unwrap();
    assert_eq!(result["outcome"]["failed"]["kind"], "blocked");
    let detail = result["outcome"]["failed"]["detail"].as_str().unwrap();
    assert!(detail.starts_with("not run:"), "{detail}");
}

/// A tenant may have only so many tests open; requests arriving together count one after the
/// other, so they cannot pass the limit together, and a test past its deadline stops counting
/// before the engine marks it expired.
#[sqlx::test(migrations = "../../migrations")]
async fn probe_tests_open_at_once_are_limited_per_tenant_even_when_requested_together(
    pool: PgPool,
) {
    seed_tenants(&pool).await;
    let tests = PgProbeTestRepository::new(pool.clone());
    let url = "https://cdn.example.com/live/master.m3u8";
    let limit = 3;
    let requests = (0..8_u128).map(|n| {
        let tests = tests.clone();
        tokio::spawn(async move {
            let mut test = probe_test(600 + n, None, url);
            test.created_at = plus(1.0);
            tests
                .insert(&test, &audit(700 + n, tenant(HOME), "x"), limit)
                .await
                .unwrap()
        })
    });
    let mut outcomes = Vec::new();
    for request in requests.collect::<Vec<_>>() {
        outcomes.push(request.await.unwrap());
    }
    let written = outcomes
        .iter()
        .filter(|outcome| **outcome == WriteOutcome::Written)
        .count();
    assert_eq!(written, 3, "{outcomes:?}");
    assert!(
        outcomes.iter().all(|outcome| matches!(
            outcome,
            WriteOutcome::Written | WriteOutcome::LimitReached { limit: 3 }
        )),
        "{outcomes:?}"
    );
    // Another tenant has a limit of its own.
    let mut elsewhere = probe_test(650, None, url);
    elsewhere.tenant_id = tenant(OTHER);
    assert_eq!(
        tests
            .insert(&elsewhere, &audit(750, tenant(OTHER), "x"), limit)
            .await
            .unwrap(),
        WriteOutcome::Written
    );
    // Once the open ones are past their deadline (30 s), a new test is taken.
    let mut later = probe_test(660, None, url);
    later.created_at = plus(30.0);
    later.expires_at = plus(60.0);
    assert_eq!(
        tests
            .insert(&later, &audit(760, tenant(HOME), "x"), limit)
            .await
            .unwrap(),
        WriteOutcome::Written
    );
}

// --- another tenant's ids on the agent paths --------------------------------------------------

const THEIR_CHANNEL: u128 = 11;
const THEIR_ENDPOINT: u128 = 25;
const THEIR_TOKEN: u128 = TOKEN + 5;
const THEIR_AGENT: u128 = 0x50;
const THEIR_RUNNING_TEST: u128 = 601;
const THEIR_PENDING_TEST: u128 = 602;
const OUR_PENDING_TEST: u128 = 603;
/// An id no row of either tenant has.
const NOBODY: u128 = 0xdead;

/// Every row of the tenant's that an agent path could reach, as text, for a test to compare
/// before and after.
async fn tenant_rows(pool: &PgPool, n: u128) -> Vec<String> {
    let mut rows = Vec::new();
    for table in [
        "agents",
        "assignments",
        "endpoint_state",
        "channel_state",
        "status_changes",
        "probe_polls",
        "segment_samples",
        "probe_tests",
    ] {
        let found: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select t::text from {table} t where tenant_id = $1 order by 1"
        )))
        .bind(tenant(n).as_uuid())
        .fetch_all(pool)
        .await
        .unwrap();
        rows.extend(found.into_iter().map(|row| format!("{table}: {row}")));
    }
    rows
}

/// The other tenant, set up as the home one: a channel whose endpoint is assigned to the
/// tenant's own live agent and judged once, a probe test that agent runs and one waiting.
async fn seed_their_side(pool: &PgPool) {
    let channel = ChannelId::from_uuid(Uuid::from_u128(THEIR_CHANNEL));
    let endpoint = Endpoint::new(NewEndpoint {
        id: endpoint_id(THEIR_ENDPOINT),
        tenant_id: tenant(OTHER),
        channel_id: channel,
        name: EndpointName::parse("theirs").unwrap(),
        labels: Labels::default(),
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn.example.com/theirs/master.m3u8").unwrap(),
        },
        auth_profile_id: None,
        probe_profile_id: ProbeProfileId::STANDARD,
        enabled: true,
        now: now(),
    });
    let inserted = PgChannelRepository::new(pool.clone())
        .insert(
            &Channel::new(NewChannel {
                id: channel,
                tenant_id: tenant(OTHER),
                name: ChannelName::parse("Their channel").unwrap(),
                labels: Labels::default(),
                now: now(),
            }),
            &[endpoint],
            &[audit(700, tenant(OTHER), "channel.created")],
        )
        .await
        .unwrap();
    assert_eq!(inserted, WriteOutcome::Written);
    PgAgentTokenRepository::new(pool.clone())
        .insert(
            &token(THEIR_TOKEN, OTHER, "their agents"),
            &hash(9),
            &audit(701, tenant(OTHER), "agent_token.created"),
        )
        .await
        .unwrap();
    let mut theirs = registration(THEIR_AGENT, now());
    theirs.tenant_id = tenant(OTHER);
    theirs.token_id = AgentTokenId::from_uuid(Uuid::from_u128(THEIR_TOKEN));
    assert_eq!(
        PgAgentRepository::new(pool.clone())
            .register(&theirs, roomy())
            .await
            .unwrap(),
        RegisterOutcome::Registered
    );
    PgEngineStore::new(pool.clone())
        .rebalance(now(), plus(-15.0), &RendezvousPlanner)
        .await
        .unwrap()
        .unwrap();
    let judged = report(THEIR_ENDPOINT, 1, vec![ok(0.0, 100)]);
    let outcome = PgIngestStore::new(pool.clone())
        .ingest(
            IngestUnit {
                tenant: tenant(OTHER),
                agent: agent_id(THEIR_AGENT),
                batch_id: Uuid::from_u128(700),
                report: &judged,
                received_at: plus(30.0),
                heard_at: heard_at(&judged, plus(30.0)).unwrap(),
            },
            &Judge(&judged),
            &SequentialIds::starting_after(10_000),
        )
        .await
        .unwrap();
    assert!(
        matches!(outcome, IngestOutcome::Stored { .. }),
        "{outcome:?}"
    );
    let tests = PgProbeTestRepository::new(pool.clone());
    let url = "https://cdn.example.com/theirs/master.m3u8";
    for n in [THEIR_RUNNING_TEST, THEIR_PENDING_TEST] {
        let test = ProbeTest {
            tenant_id: tenant(OTHER),
            ..probe_test(n, None, url)
        };
        tests
            .insert(
                &test,
                &audit(n, tenant(OTHER), "probe_test.requested"),
                ANY_OPEN,
            )
            .await
            .unwrap();
        if n == THEIR_RUNNING_TEST {
            let claimed = tests
                .claim(tenant(OTHER), agent_id(THEIR_AGENT), plus(1.0), 1)
                .await
                .unwrap();
            assert_eq!(claimed.len(), 1);
        }
    }
}

/// An agent of the home tenant, under its own valid token, presents the other tenant's ids on
/// every agent path: registration, heartbeat, standing, deregistration, assignments, the
/// fence and ingestion, probe-test claims and results. Nothing of theirs is read or written,
/// and every answer is the one an id nobody has gets, so it cannot even learn which exist.
#[sqlx::test(migrations = "../../migrations")]
async fn another_tenants_ids_are_neither_read_nor_written_on_any_agent_path(pool: PgPool) {
    seed_assigned(&pool, 1).await;
    seed_their_side(&pool).await;
    let before = tenant_rows(&pool, OTHER).await;
    for table in [
        "agents",
        "assignments",
        "endpoint_state",
        "channel_state",
        "status_changes",
        "probe_polls",
        "probe_tests",
    ] {
        assert!(
            before.iter().any(|row| row.starts_with(table)),
            "no row of theirs in {table}: the test would prove nothing there"
        );
    }
    let ours = AgentTokenId::from_uuid(Uuid::from_u128(TOKEN));
    let agents = PgAgentRepository::new(pool.clone());
    let tests = PgProbeTestRepository::new(pool.clone());
    let ids = SequentialIds::default();
    let at = plus(5.0);

    // Registration naming their token is refused as one naming no token at all.
    let mut stolen = registration(0x51, at);
    stolen.token_id = AgentTokenId::from_uuid(Uuid::from_u128(THEIR_TOKEN));
    let mut made_up = registration(0x52, at);
    made_up.token_id = AgentTokenId::from_uuid(Uuid::from_u128(NOBODY));
    for registration in [&stolen, &made_up] {
        assert_eq!(
            agents.register(registration, roomy()).await.unwrap(),
            RegisterOutcome::Revoked
        );
    }

    // Their agent, through our token, is nobody: no heartbeat, no standing, no deregistration.
    for agent in [THEIR_AGENT, NOBODY] {
        let agent = agent_id(agent);
        assert!(
            !agents
                .touch(ours, agent, at, Some(SignedDuration::from_secs(3)))
                .await
                .unwrap()
        );
        assert_eq!(
            agents.standing(ours, agent).await.unwrap(),
            Standing::Unknown
        );
        assert_eq!(
            agents.deregister(ours, agent, at).await.unwrap(),
            Standing::Unknown
        );
        assert!(
            agents
                .assignments(tenant(HOME), agent)
                .await
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(
        agents
            .assignments(tenant(HOME), agent_id(AGENT_A))
            .await
            .unwrap()
            .iter()
            .map(|assigned| assigned.endpoint.id())
            .collect::<Vec<_>>(),
        [endpoint_id(ENDPOINT)]
    );
    assert!(
        agents
            .list(
                tenant(HOME),
                AgentSeen::Any,
                PageRequest {
                    after: None,
                    limit: 50,
                },
            )
            .await
            .unwrap()
            .items
            .iter()
            .all(|record| record.tenant_id == tenant(HOME))
    );

    // Their endpoint at its real generation, reported by our agent or under their agent's id,
    // is fenced exactly as an endpoint nobody has.
    for (batch, agent) in [(800, AGENT_A), (801, THEIR_AGENT)] {
        for endpoint in [THEIR_ENDPOINT, NOBODY] {
            assert_eq!(
                ingest(
                    &pool,
                    agent,
                    batch,
                    &report(endpoint, 1, vec![failed(10.0)]),
                    &ids
                )
                .await,
                IngestOutcome::Fenced {
                    current_generation: None
                },
                "agent {agent:x}, endpoint {endpoint:x}"
            );
        }
    }

    // Probe tests: their agent's id claims nothing here, even with a test of ours waiting; ours
    // claims only ours; neither completes theirs, which answers as a test nobody has.
    let ours_waiting = probe_test(
        OUR_PENDING_TEST,
        None,
        "https://cdn.example.com/live/master.m3u8",
    );
    tests
        .insert(&ours_waiting, &audit(802, tenant(HOME), "x"), ANY_OPEN)
        .await
        .unwrap();
    assert!(
        tests
            .claim(tenant(HOME), agent_id(THEIR_AGENT), at, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        tests
            .claim(tenant(HOME), agent_id(AGENT_A), at, 10)
            .await
            .unwrap()
            .iter()
            .map(|claimed| claimed.test.id)
            .collect::<Vec<_>>(),
        [Uuid::from_u128(OUR_PENDING_TEST)]
    );
    let result = json!({ "started_at": at, "outcome": { "ok": { "manifest": "ladder" } } });
    for test in [THEIR_RUNNING_TEST, THEIR_PENDING_TEST, NOBODY] {
        for agent in [AGENT_A, THEIR_AGENT] {
            assert_eq!(
                tests
                    .complete(
                        tenant(HOME),
                        Uuid::from_u128(test),
                        agent_id(agent),
                        &result,
                        at
                    )
                    .await
                    .unwrap(),
                CompleteOutcome::NotFound,
                "test {test:x}, agent {agent:x}"
            );
        }
        assert_eq!(
            tests
                .get(tenant(HOME), Uuid::from_u128(test))
                .await
                .unwrap(),
            None
        );
    }

    assert_eq!(tenant_rows(&pool, OTHER).await, before);
}
