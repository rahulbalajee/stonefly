//! The status reads and the status feed against a real PostgreSQL (PR 1.4.7 and 1.4.8): the
//! overview's channels and counts, endpoints with their checks and assignment, the overview and
//! a channel read as one bounded snapshot whatever commits meanwhile, the newest
//! measurements, minute and hour buckets (rolled up or still provisional), the request log and
//! the changes paged newest first without repeats, the reasons behind a timeline, a deleted
//! endpoint leaving its channel's status, the listener hearing each change as it commits and
//! noticing a lost connection, and every query served by an index on a seeded database. Start
//! the database first: `just deps-up`.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use jiff_sqlx::ToSqlx;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::engine::{RendezvousPlanner, RetentionPlan};
use stonefly_application::ingest::{heard_at, judge_report};
use stonefly_application::ports::{
    AgentCap, AgentRegistration, AgentRepository, AgentSeen, AgentToken, AgentTokenRepository,
    Announcement, AssignmentStore, ChangeCursor, ChannelChangeCause, ChannelRepository,
    EndpointRepository, FeedEvent, FeedScope, IngestOutcome, IngestStore, IngestUnit, Judgement,
    OverviewFilter, PageRequest, PartitionStore, PollCursor, PollInput, ReadInput, RepoError,
    ReportInput, ReportJudge, Resolution, RollupStore, SampleCursor, SampleInput, StatusEvent,
    StatusFeed, StatusStore, TenantRepository, TimeRange, TokenHash, WriteOutcome,
};
use stonefly_domain::agents::{AgentId, AgentName, AgentTokenId, Capabilities, Region};
use stonefly_domain::identity::{Tenant, TenantId, TenantName, TenantSlug};
use stonefly_domain::monitoring::{
    AuthProfileId, Channel, ChannelId, ChannelName, Endpoint, EndpointId, EndpointName,
    EndpointSource, LabelSelector, Labels, NewChannel, NewEndpoint, PlaybackUrl, ProbeProfileId,
    StreamFormat,
};
use stonefly_domain::probe::{
    CheckKind, CheckResult, EndpointState, FailureKind, FetchFailure, ProfileKind, ReadOutcome,
    RenditionKey, RenditionRead, RenditionSnapshot, SampleOutcome, SegmentSample, Severity,
    SpecWarning, Status,
};
use stonefly_infra_postgres::{
    DbConfig, PgAgentRepository, PgAgentTokenRepository, PgChannelRepository, PgEndpointRepository,
    PgEngineStore, PgIngestStore, PgStatusFeed, PgStatusStore, PgTenantRepository,
    STATUS_TRANSACTION_TIMEOUT, feed_pools,
};
use uuid::Uuid;

/// 2027-01-15T08:00:00Z.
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
const PREMIUM: u128 = 11;
const FOREIGN: u128 = 12;
const ENDPOINT: u128 = 20;
const TOKEN: u128 = 30;
const AGENT: u128 = 40;

/// Both tenants of these tests, as a catch-up following both reads them.
fn both() -> [TenantId; 2] {
    [tenant(HOME), tenant(OTHER)]
}

fn tenant(n: u128) -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(n))
}

fn endpoint_id(n: u128) -> EndpointId {
    EndpointId::from_uuid(Uuid::from_u128(n))
}

fn channel_id(n: u128) -> ChannelId {
    ChannelId::from_uuid(Uuid::from_u128(n))
}

fn audit(n: u128, tenant: TenantId) -> AuditEntry {
    AuditEntry {
        id: Uuid::from_u128(n),
        tenant_id: tenant,
        occurred_at: now(),
        actor: AuditActor::System("test"),
        action: "test",
        target_kind: "test",
        target_id: None,
        details: json!({}),
    }
}

fn page(limit: u32) -> PageRequest {
    PageRequest { after: None, limit }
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
        repo.insert(&t, &audit(9000 + n, tenant(n))).await.unwrap();
    }
}

fn endpoint(n: u128, tenant_n: u128, channel: u128) -> Endpoint {
    Endpoint::new(NewEndpoint {
        id: endpoint_id(n),
        tenant_id: tenant(tenant_n),
        channel_id: channel_id(channel),
        name: EndpointName::parse(&format!("cdn {n}")).unwrap(),
        labels: Labels::default(),
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn.example.com/live/master.m3u8").unwrap(),
        },
        auth_profile_id: None,
        probe_profile_id: ProbeProfileId::STANDARD,
        enabled: true,
        now: now(),
    })
}

async fn seed_channel(
    pool: &PgPool,
    tenant_n: u128,
    channel: u128,
    name: &str,
    labels: &[(&str, &str)],
    endpoints: &[u128],
) {
    let labels = Labels::parse(
        labels
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let channel_row = Channel::new(NewChannel {
        id: channel_id(channel),
        tenant_id: tenant(tenant_n),
        name: ChannelName::parse(name).unwrap(),
        labels,
        now: now(),
    });
    let endpoints: Vec<_> = endpoints
        .iter()
        .map(|n| endpoint(*n, tenant_n, channel))
        .collect();
    let outcome = PgChannelRepository::new(pool.clone())
        .insert(
            &channel_row,
            &endpoints,
            &[audit(100 + channel, tenant(tenant_n))],
        )
        .await
        .unwrap();
    assert_eq!(outcome, WriteOutcome::Written);
}

async fn seed_agent(pool: &PgPool, tenant_n: u128, token: u128, agent: u128) {
    PgAgentTokenRepository::new(pool.clone())
        .insert(
            &AgentToken {
                id: AgentTokenId::from_uuid(Uuid::from_u128(token)),
                tenant_id: tenant(tenant_n),
                name: AgentName::parse(&format!("agents {token}")).unwrap(),
                region: Region::parse("home").unwrap(),
                created_at: now(),
                revoked_at: None,
            },
            &TokenHash([u8::try_from(token).unwrap(); 32]),
            &audit(200 + token, tenant(tenant_n)),
        )
        .await
        .unwrap();
    PgAgentRepository::new(pool.clone())
        .register(
            &AgentRegistration {
                id: AgentId::from_uuid(Uuid::from_u128(agent)),
                tenant_id: tenant(tenant_n),
                token_id: AgentTokenId::from_uuid(Uuid::from_u128(token)),
                region: Region::parse("home").unwrap(),
                name: AgentName::parse(&format!("agent {agent}")).unwrap(),
                agent_version: "0.1.0".to_owned(),
                protocol_version: 1,
                capabilities: Capabilities::all(),
                at: now(),
            },
            AgentCap {
                live_since: plus(-15.0),
                max: 16,
            },
        )
        .await
        .unwrap();
}

/// Two channels of the home tenant (one with two endpoints, one premium with one), one of the
/// other tenant, an agent each, partitions, and every endpoint assigned.
async fn seed(pool: &PgPool) {
    seed_tenants(pool).await;
    seed_channel(
        pool,
        HOME,
        CHANNEL,
        "Sports 1",
        &[],
        &[ENDPOINT, ENDPOINT + 1],
    )
    .await;
    seed_channel(
        pool,
        HOME,
        PREMIUM,
        "Sports 2",
        &[("tier", "premium")],
        &[ENDPOINT + 2],
    )
    .await;
    seed_channel(pool, OTHER, FOREIGN, "Elsewhere", &[], &[ENDPOINT + 3]).await;
    seed_agent(pool, HOME, TOKEN, AGENT).await;
    seed_agent(pool, OTHER, TOKEN + 1, AGENT + 1).await;
    PgEngineStore::new(pool.clone())
        .maintain(&RetentionPlan::default().at(now()))
        .await
        .unwrap()
        .unwrap();
    PgEngineStore::new(pool.clone())
        .rebalance(now(), plus(-15.0), &RendezvousPlanner)
        .await
        .unwrap()
        .unwrap();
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
        // The segment ends 9 s after `at`: the read completes 80 ms after `at`, so a lag.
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

fn sample(at: f64, sequence: u64, total_ms: i64) -> SampleInput {
    SampleInput {
        sample: SegmentSample {
            rendition: key(),
            sequence,
            started_at: plus(at),
            segment_duration: SignedDuration::from_secs(6),
            outcome: SampleOutcome::Downloaded {
                time_to_first_byte: SignedDuration::from_millis(40),
                total: SignedDuration::from_millis(total_ms),
                bytes: 250_000,
            },
        },
        request: Some(json!({ "url": "https://cdn.example.com/live/seg.ts" })),
        bytes: 250_000,
    }
}

fn report(endpoint: u128, polls: Vec<ReadInput>, samples: Vec<SampleInput>) -> ReportInput {
    ReportInput {
        endpoint_id: endpoint_id(endpoint),
        generation: 1,
        clock_offset: Some(SignedDuration::ZERO),
        polls: polls
            .into_iter()
            .map(|read| PollInput {
                ladder: None,
                renditions: vec![read],
            })
            .collect(),
        samples,
    }
}

struct Judge<'a>(&'a ReportInput);

impl ReportJudge for Judge<'_> {
    fn judge(
        &self,
        state: &mut EndpointState,
        profile: ProfileKind,
        severities: &stonefly_domain::probe::CheckSeverities,
    ) -> Judgement {
        judge_report(state, self.0, profile, severities)
    }
}

async fn ingest(pool: &PgPool, tenant_n: u128, agent: u128, batch: u128, report: &ReportInput) {
    let outcome = PgIngestStore::new(pool.clone())
        .ingest(
            IngestUnit {
                tenant: tenant(tenant_n),
                agent: AgentId::from_uuid(Uuid::from_u128(agent)),
                batch_id: Uuid::from_u128(batch),
                report,
                received_at: plus(60.0),
                heard_at: heard_at(report, plus(60.0)).unwrap(),
            },
            &Judge(report),
            &V7Ids,
        )
        .await
        .unwrap();
    assert!(
        matches!(outcome, IngestOutcome::Stored { .. }),
        "{outcome:?}"
    );
}

/// Status change ids as production takes them, so they sort by time.
struct V7Ids;

impl stonefly_application::ports::IdGenerator for V7Ids {
    fn new_id(&self) -> Uuid {
        Uuid::now_v7()
    }
}

/// Up at 0 s, then failed reads every 2 s from 2 s: degraded at 4 s, down at 18 s.
fn up_then_down(endpoint: u128) -> ReportInput {
    let mut reads = vec![ok(0.0, 100)];
    reads.extend((1..=10).map(|i| failed(f64::from(i) * 2.0)));
    report(endpoint, reads, Vec::new())
}

// --- current status ---------------------------------------------------------------------------

/// The results of one endpoint of the overview's page.
fn listed_checks(rows: &stonefly_application::ports::OverviewRows, n: u128) -> Vec<CheckResult> {
    rows.endpoints
        .iter()
        .find(|endpoint| endpoint.status.id == endpoint_id(n))
        .unwrap()
        .checks
        .clone()
}

#[sqlx::test(migrations = "../../migrations")]
async fn checks_are_stored_with_their_severity_and_an_older_row_reads_with_the_defaults(
    pool: PgPool,
) {
    seed(&pool).await;
    // A breach players tolerate: a spec_breach advisory beside checks that pass.
    let mut breached = healthy(100);
    breached.spec_warnings.push(SpecWarning {
        line: Some(4),
        message: "EXT-X-VERSION appears again; the first one counts".to_owned(),
        code: Some("duplicate_tag".to_owned()),
    });
    ingest(
        &pool,
        HOME,
        AGENT,
        1,
        &report(
            ENDPOINT,
            vec![read(0.0, ReadOutcome::Ok(breached))],
            Vec::new(),
        ),
    )
    .await;
    let stored: Value =
        sqlx::query_scalar("select checks from endpoint_state where endpoint_id = $1")
            .bind(Uuid::from_u128(ENDPOINT))
            .fetch_one(&pool)
            .await
            .unwrap();
    let severities: Vec<(&str, &str)> = stored
        .as_array()
        .unwrap()
        .iter()
        .map(|check| {
            (
                check["kind"].as_str().unwrap(),
                check["severity"].as_str().unwrap(),
            )
        })
        .collect();
    let defaults: Vec<(&str, &str)> = CheckKind::ALL
        .iter()
        .map(|kind| (kind.as_str(), kind.default_severity().as_str()))
        .collect();
    assert_eq!(
        severities, defaults,
        "every result keeps the severity it was judged at"
    );

    let store = PgStatusStore::new(pool.clone());
    let all = OverviewFilter::default();
    let advisories = |checks: &[CheckResult]| -> Vec<CheckKind> {
        checks
            .iter()
            .filter(|check| check.is_advisory())
            .map(|check| check.kind)
            .collect()
    };
    let listed = store.overview(tenant(HOME), &all, page(10)).await.unwrap();
    let active = listed_checks(&listed, ENDPOINT);
    assert_eq!(advisories(&active), [CheckKind::SpecBreach]);
    assert_eq!(active.len(), 1, "only what warns or fails: {active:?}");

    // A row written before severities existed: no result carries one. Reads decode its
    // structure and give each result its kind's default.
    sqlx::query(
        "update endpoint_state
            set checks = (select jsonb_agg(c - 'severity' order by n)
                            from jsonb_array_elements(checks) with ordinality as e (c, n))
          where endpoint_id = $1",
    )
    .bind(Uuid::from_u128(ENDPOINT))
    .execute(&pool)
    .await
    .unwrap();
    let detail = store
        .endpoint(tenant(HOME), endpoint_id(ENDPOINT))
        .await
        .unwrap()
        .unwrap();
    let read: Vec<(CheckKind, Severity)> = detail
        .checks
        .iter()
        .map(|check| (check.kind, check.severity))
        .collect();
    let expected: Vec<(CheckKind, Severity)> = CheckKind::ALL
        .into_iter()
        .map(|kind| (kind, kind.default_severity()))
        .collect();
    assert_eq!(read, expected);
    let listed = store.overview(tenant(HOME), &all, page(10)).await.unwrap();
    assert_eq!(
        advisories(&listed_checks(&listed, ENDPOINT)),
        [CheckKind::SpecBreach]
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_overview_reads_channels_with_their_status_and_counts_across_pages(pool: PgPool) {
    seed(&pool).await;
    ingest(
        &pool,
        HOME,
        AGENT,
        1,
        &report(ENDPOINT, vec![ok(0.0, 100)], Vec::new()),
    )
    .await;
    ingest(&pool, HOME, AGENT, 2, &up_then_down(ENDPOINT + 1)).await;
    ingest(&pool, OTHER, AGENT + 1, 3, &up_then_down(ENDPOINT + 3)).await;
    let store = PgStatusStore::new(pool.clone());
    let all = OverviewFilter::default();

    let first = store
        .overview(tenant(HOME), &all, page(1))
        .await
        .unwrap()
        .channels;
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].id, channel_id(CHANNEL));
    assert_eq!(first.items[0].status, Status::Down);
    assert_eq!(first.items[0].since, Some(plus(18.08)));
    let second = store
        .overview(
            tenant(HOME),
            &all,
            PageRequest {
                after: first.next_after,
                limit: 1,
            },
        )
        .await
        .unwrap()
        .channels;
    // Never reported: unknown, with no time.
    assert_eq!(second.items[0].id, channel_id(PREMIUM));
    assert_eq!(
        (second.items[0].status, second.items[0].since),
        (Status::Unknown, None)
    );
    assert_eq!(second.next_after, None);

    let counts = store
        .overview(tenant(HOME), &all, page(1))
        .await
        .unwrap()
        .counts;
    assert_eq!(
        (counts.up, counts.degraded, counts.down, counts.unknown),
        (0, 0, 1, 1)
    );
    let down = OverviewFilter {
        statuses: vec![Status::Down],
        ..OverviewFilter::default()
    };
    let only_down = store.overview(tenant(HOME), &down, page(10)).await.unwrap();
    assert_eq!(only_down.channels.items.len(), 1);
    // The status filter narrows the page, not the counts.
    assert_eq!(only_down.counts, counts);
    let premium = OverviewFilter {
        labels: LabelSelector::parse("tier=premium").unwrap(),
        ..OverviewFilter::default()
    };
    let only_premium = store
        .overview(tenant(HOME), &premium, page(10))
        .await
        .unwrap();
    assert_eq!(only_premium.channels.items[0].id, channel_id(PREMIUM));
    let premium_counts = only_premium.counts;
    assert_eq!(premium_counts.unknown, 1);
    assert_eq!(premium_counts.down, 0);

    // The endpoints of a page with only their results that warn or fail; then one with all.
    let endpoints = store
        .overview(tenant(HOME), &all, page(10))
        .await
        .unwrap()
        .endpoints;
    let seen: Vec<_> = endpoints
        .iter()
        .map(|e| (e.status.id, e.status.status, e.checks.len()))
        .collect();
    assert_eq!(
        seen,
        [
            (endpoint_id(ENDPOINT), Status::Up, 0),
            (endpoint_id(ENDPOINT + 1), Status::Down, 1),
            (endpoint_id(ENDPOINT + 2), Status::Unknown, 0),
        ]
    );
    let fresh = &endpoints[2].status;
    assert_eq!(fresh.reason, "no successful read yet");
    assert_eq!(
        fresh.agent,
        Some(AgentId::from_uuid(Uuid::from_u128(AGENT)))
    );
    let detail = store
        .endpoint(tenant(HOME), endpoint_id(ENDPOINT + 1))
        .await
        .unwrap()
        .unwrap();
    assert!(
        detail.status.reason.starts_with("manifest_unreachable"),
        "{}",
        detail.status.reason
    );
    assert_eq!(detail.checks[0].kind, CheckKind::ManifestUnreachable);
    assert_eq!(detail.generation, Some(1));
    assert!(detail.stale_after.is_some());
    assert_eq!(detail.auth_profile_id, None);
    // An endpoint's auth profile comes with it: its secret values are scrubbed from the
    // endpoint's records.
    let profile = Uuid::from_u128(50);
    sqlx::query(
        "insert into auth_profiles
            (id, tenant_id, name, allowed_hosts, credential_kind, credential_summary,
             secret_key_id, secret_ciphertext, secret_generation, created_at, updated_at,
             version)
         values ($1, $2, 'CDN token', '{cdn.example.com}', 'static', '{}', 'test:1', '\\x00',
                 1, $3, $3, 1)",
    )
    .bind(profile)
    .bind(Uuid::from_u128(HOME))
    .bind(now().to_sqlx())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("update endpoints set auth_profile_id = $1 where id = $2")
        .bind(profile)
        .bind(Uuid::from_u128(ENDPOINT + 1))
        .execute(&pool)
        .await
        .unwrap();
    let secured = Some(AuthProfileId::from_uuid(profile));
    let detail = store
        .endpoint(tenant(HOME), endpoint_id(ENDPOINT + 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.auth_profile_id, secured);
    let listed = store
        .overview(tenant(HOME), &all, page(1))
        .await
        .unwrap()
        .endpoints;
    assert_eq!(listed[1].auth_profile_id, secured);
    let detailed = store
        .channel(tenant(HOME), channel_id(CHANNEL))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detailed.endpoints[1].auth_profile_id, secured);
    assert!(
        !detailed.endpoints[1].checks.is_empty(),
        "a channel's with checks"
    );
    // Another tenant's channel and endpoint are not found.
    assert!(
        store
            .channel(tenant(HOME), channel_id(FOREIGN))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .endpoint(tenant(HOME), endpoint_id(ENDPOINT + 3))
            .await
            .unwrap()
            .is_none()
    );
}

// --- one snapshot -------------------------------------------------------------------------------

/// Takes `assignments` ACCESS EXCLUSIVE in a transaction of its own and keeps it until the gate
/// commits: a read of the endpoints, which joins their assignments, waits there, after the
/// reads of channels and counts before it have run. Nothing the test's writer touches is held.
async fn gate_at_assignments(pool: &PgPool) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut gate = pool.begin().await.unwrap();
    sqlx::query("lock table assignments in access exclusive mode")
        .execute(&mut *gate)
        .await
        .unwrap();
    gate
}

/// Waits until a session of this test's database waits for a lock: the read, stopped at the
/// gate with its first statements done.
async fn until_a_read_waits_at_the_gate(pool: &PgPool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                  where datname = current_database() and wait_event_type = 'Lock'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

/// A change committed as ingestion would leave it: the endpoint and its channel down.
async fn commit_a_change_to_down(pool: &PgPool) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "update endpoint_state set status = 'down', version = version + 1
          where endpoint_id = $1",
    )
    .bind(Uuid::from_u128(ENDPOINT))
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "update channel_state set status = 'down', version = version + 1
          where channel_id = $1",
    )
    .bind(Uuid::from_u128(CHANNEL))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// The overview's page, counts and endpoints are one snapshot: a change committed after the
/// page and counts were read, while the endpoints' read waits, is in none of them. Read by
/// separate statements, the endpoint showed down under a channel and counts still up.
#[sqlx::test(migrations = "../../migrations")]
async fn the_overview_reads_its_rows_and_counts_as_one_snapshot(pool: PgPool) {
    seed(&pool).await;
    ingest(
        &pool,
        HOME,
        AGENT,
        1,
        &report(ENDPOINT, vec![ok(0.0, 100)], Vec::new()),
    )
    .await;
    ingest(
        &pool,
        HOME,
        AGENT,
        2,
        &report(ENDPOINT + 1, vec![ok(0.0, 100)], Vec::new()),
    )
    .await;
    let store = PgStatusStore::new(pool.clone());
    let all = OverviewFilter::default();
    let before = store.overview(tenant(HOME), &all, page(10)).await.unwrap();
    assert_eq!(before.channels.items[0].status, Status::Up);
    assert_eq!(before.endpoints[0].status.status, Status::Up);

    let gate = gate_at_assignments(&pool).await;
    let reading = tokio::spawn({
        let store = store.clone();
        async move {
            store
                .overview(tenant(HOME), &OverviewFilter::default(), page(10))
                .await
        }
    });
    until_a_read_waits_at_the_gate(&pool).await;
    commit_a_change_to_down(&pool).await;
    gate.commit().await.unwrap();
    let read = reading.await.unwrap().unwrap();
    assert_eq!(read, before, "the snapshot taken before the change");

    let after = store.overview(tenant(HOME), &all, page(10)).await.unwrap();
    assert_eq!(after.channels.items[0].status, Status::Down);
    assert_eq!(after.counts.down, before.counts.down + 1);
    assert_eq!(after.endpoints[0].status.status, Status::Down);
}

/// A channel's status and its endpoints' are one snapshot too.
#[sqlx::test(migrations = "../../migrations")]
async fn a_channel_reads_its_status_and_endpoints_as_one_snapshot(pool: PgPool) {
    seed(&pool).await;
    ingest(
        &pool,
        HOME,
        AGENT,
        1,
        &report(ENDPOINT, vec![ok(0.0, 100)], Vec::new()),
    )
    .await;
    let store = PgStatusStore::new(pool.clone());
    let before = store
        .channel(tenant(HOME), channel_id(CHANNEL))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(before.endpoints[0].status.status, Status::Up);

    let gate = gate_at_assignments(&pool).await;
    let reading = tokio::spawn({
        let store = store.clone();
        async move { store.channel(tenant(HOME), channel_id(CHANNEL)).await }
    });
    until_a_read_waits_at_the_gate(&pool).await;
    commit_a_change_to_down(&pool).await;
    gate.commit().await.unwrap();
    assert_eq!(reading.await.unwrap().unwrap(), Some(before));
}

/// A snapshot is held open for at most its bound: a read held up past it (here behind the
/// gate) is ended and answered as unavailable, never left holding its snapshot, and the next
/// read is served.
#[sqlx::test(migrations = "../../migrations")]
async fn a_snapshot_read_held_past_its_bound_is_ended(pool: PgPool) {
    seed(&pool).await;
    let store = PgStatusStore::new(pool.clone()).with_snapshot_timeout(Duration::from_millis(300));
    let gate = gate_at_assignments(&pool).await;
    let held = tokio::time::timeout(
        Duration::from_secs(5),
        store.overview(tenant(HOME), &OverviewFilter::default(), page(10)),
    )
    .await
    .expect("ended at its bound, not left waiting");
    assert!(matches!(held, Err(RepoError::Unavailable(_))), "{held:?}");
    let held = tokio::time::timeout(
        Duration::from_secs(5),
        store.channel(tenant(HOME), channel_id(CHANNEL)),
    )
    .await
    .expect("ended at its bound, not left waiting");
    assert!(matches!(held, Err(RepoError::Unavailable(_))), "{held:?}");
    gate.commit().await.unwrap();
    store
        .overview(tenant(HOME), &OverviewFilter::default(), page(10))
        .await
        .unwrap();
}

/// A channel's status is the worst of its live endpoints': deleting the endpoint that made it
/// down must bring it back to the others', at once, not when one of them next changes.
#[sqlx::test(migrations = "../../migrations")]
async fn deleting_an_endpoint_brings_its_channel_status_in_step(pool: PgPool) {
    seed(&pool).await;
    ingest(
        &pool,
        HOME,
        AGENT,
        1,
        &report(ENDPOINT, vec![ok(0.0, 100)], Vec::new()),
    )
    .await;
    ingest(&pool, HOME, AGENT, 2, &up_then_down(ENDPOINT + 1)).await;
    let store = PgStatusStore::new(pool.clone());
    let before = store
        .channel(tenant(HOME), channel_id(CHANNEL))
        .await
        .unwrap()
        .unwrap()
        .channel;
    assert_eq!(before.status, Status::Down);
    let feed = PgStatusFeed::new(pool.clone(), Duration::from_millis(500));
    let mut listener = feed.listen().await.unwrap();
    let change = Uuid::now_v7();
    let outcome = PgEndpointRepository::new(pool.clone())
        .delete(
            tenant(HOME),
            endpoint_id(ENDPOINT + 1),
            1,
            plus(90.0),
            change,
            &audit(300, tenant(HOME)),
        )
        .await
        .unwrap();
    assert_eq!(outcome, WriteOutcome::Written);
    let after = store
        .channel(tenant(HOME), channel_id(CHANNEL))
        .await
        .unwrap()
        .unwrap()
        .channel;
    assert_eq!((after.status, after.since), (Status::Up, Some(plus(90.0))));

    // Announced like a status change, so every console hears of it; then read back as a
    // channel event, which a resume replays as well.
    let heard = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let heard = listener.next().await.unwrap();
            if let Some(id) = heard.iter().find_map(|a| match a {
                Announcement::Change { id, tenant: from } if *from == tenant(HOME) => Some(*id),
                Announcement::Change { .. } | Announcement::Alive | Announcement::Missed => None,
            }) {
                return id;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(heard, change);
    let read = feed.events(&[change]).await.unwrap();
    let [FeedEvent::Channel(event)] = &read[..] else {
        panic!("{read:?}");
    };
    assert_eq!(event.tenant_id, tenant(HOME));
    let moved = &event.change;
    assert_eq!(
        (moved.channel_id, moved.from, moved.to, moved.at),
        (channel_id(CHANNEL), Status::Down, Status::Up, plus(90.0))
    );
    assert_eq!(
        (moved.cause, moved.endpoint_id),
        (
            ChannelChangeCause::EndpointDeleted,
            Some(endpoint_id(ENDPOINT + 1))
        )
    );
    assert_eq!(
        (event.channel.status, event.channel.version),
        (Status::Up, after.version)
    );
    let replayed = feed
        .events_since(FeedScope::Tenant(tenant(HOME)), Uuid::nil(), 10)
        .await
        .unwrap();
    assert_eq!(replayed.last().map(FeedEvent::id), Some(change));
    let everyone = feed
        .events_since(FeedScope::Tenants(&both()), change, 10)
        .await
        .unwrap();
    assert_eq!(everyone, read);
    assert!(
        feed.events_since(FeedScope::Tenant(tenant(OTHER)), Uuid::nil(), 10)
            .await
            .unwrap()
            .is_empty()
    );

    // Deleting an endpoint of a channel nothing judged yet leaves it without a state, and
    // announces nothing: no status moved.
    PgEndpointRepository::new(pool.clone())
        .delete(
            tenant(HOME),
            endpoint_id(ENDPOINT + 2),
            1,
            plus(91.0),
            Uuid::now_v7(),
            &audit(301, tenant(HOME)),
        )
        .await
        .unwrap();
    let premium = store
        .channel(tenant(HOME), channel_id(PREMIUM))
        .await
        .unwrap()
        .unwrap()
        .channel;
    assert_eq!((premium.status, premium.since), (Status::Unknown, None));
    assert_eq!(
        feed.events_since(FeedScope::Tenants(&both()), change, 10)
            .await
            .unwrap(),
        read
    );
}

// --- measurements and buckets ------------------------------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn newest_measures_and_buckets_rolled_up_or_provisional(pool: PgPool) {
    seed(&pool).await;
    // Minute 08:00: healthy reads and two samples (the newer one slower); minute 08:04 (after
    // the rollup below): one more read.
    ingest(
        &pool,
        HOME,
        AGENT,
        1,
        &report(
            ENDPOINT,
            vec![ok(0.0, 100), ok(6.0, 101)],
            vec![sample(1.0, 100, 600), sample(7.0, 101, 3_000)],
        ),
    )
    .await;
    let store = PgStatusStore::new(pool.clone());
    let range = TimeRange {
        from: now(),
        to: plus(600.0),
    };
    // Before the rollup's first pass a strip has cells only from `raw_from` on, however much
    // older the rounds not rolled up are.
    let unrolled = store
        .strips(tenant(HOME), &[endpoint_id(ENDPOINT)], range, plus(60.0))
        .await
        .unwrap();
    assert_eq!(unrolled.rolled_up_to, None);
    assert!(unrolled.cells.is_empty(), "{unrolled:?}");
    PgEngineStore::new(pool.clone())
        .roll_up(
            plus(300.0),
            SignedDuration::from_mins(2),
            SignedDuration::from_mins(5),
        )
        .await
        .unwrap()
        .unwrap();
    ingest(
        &pool,
        HOME,
        AGENT,
        2,
        &report(ENDPOINT, vec![ok(245.0, 140)], Vec::new()),
    )
    .await;

    let measures = store
        .latest_measures(
            tenant(HOME),
            &[endpoint_id(ENDPOINT), endpoint_id(ENDPOINT + 1)],
            plus(-60.0),
        )
        .await
        .unwrap();
    // Only the endpoint with observations; no lag without timestamps in the playlist.
    assert_eq!(measures.len(), 1);
    assert_eq!(measures[0].0, endpoint_id(ENDPOINT));
    assert_eq!(measures[0].1.lag, None);
    assert_eq!(measures[0].1.speed_ratio, Some(0.5));
    // Nothing that recent: nothing.
    assert!(
        store
            .latest_measures(tenant(HOME), &[endpoint_id(ENDPOINT)], plus(600.0))
            .await
            .unwrap()
            .is_empty()
    );
    // Another tenant's endpoint is never read.
    assert!(
        store
            .latest_measures(tenant(OTHER), &[endpoint_id(ENDPOINT)], plus(-60.0))
            .await
            .unwrap()
            .is_empty()
    );

    let minutes = store
        .buckets(
            tenant(HOME),
            &[endpoint_id(ENDPOINT)],
            Resolution::Minute,
            range,
        )
        .await
        .unwrap();
    let shape: Vec<_> = minutes
        .iter()
        .map(|b| (b.start, b.worst, b.polls_up, b.samples, b.provisional))
        .collect();
    assert_eq!(
        shape,
        [
            (now(), Some(Status::Up), 2, 2, false),
            (plus(240.0), Some(Status::Up), 1, 0, true),
        ]
    );
    assert_eq!(minutes[0].max_speed_ratio, Some(0.5));
    assert_eq!(minutes[0].bytes, 2 * 900 + 2 * 250_000);
    // The strips: the minute rolled up (through 08:03), and the one after it counted from the
    // rounds while it is at or after `raw_from`.
    let cells = |strips: &stonefly_application::ports::Strips| {
        strips
            .cells
            .iter()
            .map(|cell| (cell.endpoint, cell.minute, cell.worst))
            .collect::<Vec<_>>()
    };
    let strips = store
        .strips(tenant(HOME), &[endpoint_id(ENDPOINT)], range, plus(240.0))
        .await
        .unwrap();
    assert_eq!(strips.rolled_up_to, Some(plus(180.0)));
    assert_eq!(
        cells(&strips),
        [
            (endpoint_id(ENDPOINT), now(), Status::Up),
            (endpoint_id(ENDPOINT), plus(240.0), Status::Up)
        ]
    );
    // Not rolled up and older than `raw_from`: left out.
    let narrower = store
        .strips(tenant(HOME), &[endpoint_id(ENDPOINT)], range, plus(300.0))
        .await
        .unwrap();
    assert_eq!(
        cells(&narrower),
        [(endpoint_id(ENDPOINT), now(), Status::Up)]
    );
    // A page without endpoints still learns the rollup's progress; another tenant reads none.
    let empty = store
        .strips(tenant(HOME), &[], range, plus(240.0))
        .await
        .unwrap();
    assert_eq!(
        (empty.cells.len(), empty.rolled_up_to),
        (0, Some(plus(180.0)))
    );
    let foreign = store
        .strips(tenant(OTHER), &[endpoint_id(ENDPOINT)], range, plus(240.0))
        .await
        .unwrap();
    assert!(foreign.cells.is_empty());
    // The hour is not closed: provisional, from the minutes rolled up so far.
    let hours = store
        .buckets(
            tenant(HOME),
            &[endpoint_id(ENDPOINT)],
            Resolution::Hour,
            TimeRange {
                from: now(),
                to: plus(3_600.0),
            },
        )
        .await
        .unwrap();
    assert_eq!(hours.len(), 1);
    assert_eq!(
        (hours[0].start, hours[0].polls_up, hours[0].provisional),
        (now(), 2, true)
    );
    assert!(
        store
            .buckets(
                tenant(OTHER),
                &[endpoint_id(ENDPOINT)],
                Resolution::Minute,
                range
            )
            .await
            .unwrap()
            .is_empty()
    );
}

// --- the request log and the changes -----------------------------------------------------------

/// A poll row written directly, to make rounds that start at the same instant.
async fn raw_poll(pool: &PgPool, at: Timestamp, agent: u128, generation: i64) {
    sqlx::query(
        "insert into probe_polls
            (tenant_id, endpoint_id, observed_at, agent_id, generation, status, failed_reads,
             bytes, renditions, received_at)
         values ($1, $2, $3, $4, $5, 'up', 0, 1, '[]', $3)",
    )
    .bind(Uuid::from_u128(HOME))
    .bind(Uuid::from_u128(ENDPOINT))
    .bind(at.to_sqlx())
    .bind(Uuid::from_u128(agent))
    .bind(generation)
    .execute(pool)
    .await
    .unwrap();
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_request_log_and_the_changes_page_newest_first_without_repeats(pool: PgPool) {
    seed(&pool).await;
    // Three rounds at the same instant (two generations, two agents) and one later.
    for (agent, generation) in [(AGENT, 1), (AGENT, 2), (AGENT + 7, 1)] {
        raw_poll(&pool, plus(10.0), agent, generation).await;
    }
    raw_poll(&pool, plus(20.0), AGENT, 2).await;
    let store = PgStatusStore::new(pool.clone());
    let range = TimeRange {
        from: now(),
        to: plus(60.0),
    };
    let mut seen = Vec::new();
    let mut after: Option<PollCursor> = None;
    loop {
        let rows = store
            .polls(tenant(HOME), endpoint_id(ENDPOINT), range, after, 1)
            .await
            .unwrap();
        let Some(row) = rows.into_iter().next() else {
            break;
        };
        seen.push((row.observed_at, row.agent.as_uuid(), row.generation));
        after = Some(PollCursor {
            observed_at: row.observed_at,
            agent: row.agent.as_uuid(),
            generation: row.generation,
        });
    }
    assert_eq!(
        seen,
        [
            (plus(20.0), Uuid::from_u128(AGENT), 2),
            (plus(10.0), Uuid::from_u128(AGENT + 7), 1),
            (plus(10.0), Uuid::from_u128(AGENT), 2),
            (plus(10.0), Uuid::from_u128(AGENT), 1),
        ]
    );
    assert!(
        store
            .polls(tenant(OTHER), endpoint_id(ENDPOINT), range, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    // A timeline's rounds: the same rounds in the same order, without their reads.
    let full = store
        .polls(tenant(HOME), endpoint_id(ENDPOINT), range, None, 3)
        .await
        .unwrap();
    let summaries = store
        .poll_summaries(tenant(HOME), endpoint_id(ENDPOINT), range, 3)
        .await
        .unwrap();
    assert_eq!(
        summaries
            .iter()
            .map(|s| (s.observed_at, s.status, s.max_lag, s.failed_reads, s.bytes))
            .collect::<Vec<_>>(),
        full.iter()
            .map(|p| (p.observed_at, p.status, p.max_lag, p.failed_reads, p.bytes))
            .collect::<Vec<_>>()
    );
    assert!(
        store
            .poll_summaries(tenant(OTHER), endpoint_id(ENDPOINT), range, 10)
            .await
            .unwrap()
            .is_empty()
    );

    // Samples of two renditions at one instant, paged one at a time.
    let mut samples = report(
        ENDPOINT,
        Vec::new(),
        vec![sample(30.0, 5, 600), sample(30.0, 6, 600)],
    );
    samples.samples[1].sample.rendition = RenditionKey::parse("video/1080p.m3u8").unwrap();
    ingest(&pool, HOME, AGENT, 1, &samples).await;
    let mut cursor: Option<SampleCursor> = None;
    let mut sampled = Vec::new();
    loop {
        let rows = store
            .samples(
                tenant(HOME),
                endpoint_id(ENDPOINT),
                range,
                cursor.clone(),
                1,
            )
            .await
            .unwrap();
        let Some(row) = rows.into_iter().next() else {
            break;
        };
        sampled.push((row.rendition.clone(), row.sequence));
        cursor = Some(SampleCursor {
            observed_at: row.observed_at,
            agent: row.agent.as_uuid(),
            rendition: row.rendition,
            sequence: row.sequence,
        });
    }
    assert_eq!(
        sampled,
        [
            ("video/720p.m3u8".to_owned(), 5),
            ("video/1080p.m3u8".to_owned(), 6)
        ]
    );

    // Changes: up, degraded, down, newest first, a page at a time; the reasons before a time.
    ingest(&pool, HOME, AGENT, 2, &up_then_down(ENDPOINT + 1)).await;
    let mut changes = Vec::new();
    let mut after: Option<ChangeCursor> = None;
    loop {
        let rows = store
            .changes(tenant(HOME), endpoint_id(ENDPOINT + 1), range, after, 2)
            .await
            .unwrap();
        if rows.is_empty() {
            break;
        }
        let last = rows.last().unwrap();
        after = Some(ChangeCursor {
            at: last.at,
            id: last.id,
        });
        changes.extend(rows.into_iter().map(|row| row.to));
    }
    assert_eq!(changes, [Status::Down, Status::Degraded, Status::Up]);
    let reasons = store
        .reasons_before(tenant(HOME), endpoint_id(ENDPOINT + 1), plus(10.0))
        .await
        .unwrap();
    let statuses: Vec<_> = reasons.iter().map(|(status, _)| *status).collect();
    assert_eq!(statuses, [Status::Up, Status::Degraded]);
    assert_eq!(reasons[0].1, "all checks pass");
    assert!(
        store
            .changes(tenant(OTHER), endpoint_id(ENDPOINT + 1), range, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

// --- versions ---------------------------------------------------------------------------------

/// The endpoint status change an event carries; a channel's own change fails the test.
fn status_of(event: &FeedEvent) -> &StatusEvent {
    match event {
        FeedEvent::Status(event) => event,
        FeedEvent::Channel(event) => panic!("a channel change: {event:?}"),
    }
}

/// The versions of the endpoint and of its channel, as the status reads give them.
async fn versions(store: &PgStatusStore) -> (i64, i64) {
    let endpoint = store
        .endpoint(tenant(HOME), endpoint_id(ENDPOINT))
        .await
        .unwrap()
        .unwrap();
    let channel = store
        .channel(tenant(HOME), channel_id(CHANNEL))
        .await
        .unwrap()
        .unwrap()
        .channel;
    (endpoint.status.version, channel.version)
}

#[sqlx::test(migrations = "../../migrations")]
async fn versions_move_whenever_what_a_console_shows_moves_and_only_then(pool: PgPool) {
    seed(&pool).await;
    let store = PgStatusStore::new(pool.clone());
    let feed = PgStatusFeed::new(pool.clone(), Duration::from_secs(30));
    assert_eq!(versions(&store).await, (0, 0), "nothing judged yet");

    ingest(
        &pool,
        HOME,
        AGENT,
        1,
        &report(ENDPOINT, vec![ok(0.0, 100)], Vec::new()),
    )
    .await;
    let up = versions(&store).await;
    assert!(up.0 > 0 && up.1 > 0, "{up:?}");

    // Another healthy report: nothing a console shows moves, so neither does the version.
    ingest(
        &pool,
        HOME,
        AGENT,
        2,
        &report(ENDPOINT, vec![ok(1.0, 100)], Vec::new()),
    )
    .await;
    assert_eq!(versions(&store).await, up);

    let failing: Vec<_> = (1..=10).map(|i| failed(1.0 + f64::from(i) * 2.0)).collect();
    ingest(
        &pool,
        HOME,
        AGENT,
        3,
        &report(ENDPOINT, failing, Vec::new()),
    )
    .await;
    let down = versions(&store).await;
    assert!(down.0 > up.0 && down.1 > up.1, "{up:?} then {down:?}");

    // Events, the overview's reads and the detail reads give the same numbers, so a console
    // can compare a view from any of them with one from any other.
    let events = feed
        .events_since(FeedScope::Tenant(tenant(HOME)), Uuid::nil(), 10)
        .await
        .unwrap();
    let newest = status_of(events.last().unwrap());
    assert_eq!(newest.endpoint.status, Status::Down);
    assert_eq!((newest.endpoint.version, newest.channel.version), down);
    let overview = store
        .overview(tenant(HOME), &OverviewFilter::default(), page(10))
        .await
        .unwrap();
    assert_eq!(overview.channels.items[0].version, down.1);
    assert_eq!(overview.endpoints[0].status.version, down.0);
}

// --- the feed ---------------------------------------------------------------------------------

/// Kills the backend that listens, as a failover or a network cut would.
async fn kill_listener(pool: &PgPool) -> u64 {
    let killed: Vec<bool> = sqlx::query_scalar(
        "select pg_terminate_backend(pid) from pg_stat_activity
          where datname = current_database() and pid <> pg_backend_pid()
            and (query ilike 'listen%' or query = 'select 1')",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    u64::try_from(killed.len()).unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_listener_hears_each_change_as_it_commits_and_notices_a_lost_connection(pool: PgPool) {
    seed(&pool).await;
    let feed = PgStatusFeed::new(pool.clone(), Duration::from_millis(500));
    let mut listener = feed.listen().await.unwrap();

    ingest(
        &pool,
        HOME,
        AGENT,
        1,
        &report(ENDPOINT, vec![ok(0.0, 100)], Vec::new()),
    )
    .await;
    let heard = tokio::time::timeout(Duration::from_secs(5), listener.next())
        .await
        .unwrap()
        .unwrap();
    let [Announcement::Change { id, tenant: from }] = heard[..] else {
        panic!("{heard:?}");
    };
    assert_eq!(from, tenant(HOME));
    let events = feed.events(&[id, Uuid::from_u128(999)]).await.unwrap();
    assert_eq!(events.len(), 1);
    let event = status_of(&events[0]);
    assert_eq!(
        (event.change.from, event.change.to),
        (Status::Unknown, Status::Up)
    );
    assert_eq!(event.endpoint.status, Status::Up);
    assert_eq!(event.endpoint_reason, "all checks pass");
    assert_eq!(event.channel.status, Status::Up);

    // Quiet: the heartbeat says the connection is alive.
    let quiet = tokio::time::timeout(Duration::from_secs(5), listener.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(quiet, [Announcement::Alive]);

    // The newest change of each endpoint since a point, of one tenant or of all, in id
    // order: an incident's flapping replays as one event per endpoint, each with the status
    // now. The other tenant's endpoint went up, degraded and down: only the last is read.
    ingest(&pool, OTHER, AGENT + 1, 2, &up_then_down(ENDPOINT + 3)).await;
    let home = feed
        .events_since(FeedScope::Tenant(tenant(HOME)), Uuid::nil(), 10)
        .await
        .unwrap();
    assert_eq!(home.len(), 1);
    let everyone = feed
        .events_since(FeedScope::Tenants(&both()), Uuid::nil(), 10)
        .await
        .unwrap();
    assert_eq!(everyone.len(), 2);
    assert!(everyone.windows(2).all(|pair| pair[0].id() < pair[1].id()));
    let flapped = status_of(&everyone[1]);
    assert_eq!(
        (
            flapped.change.endpoint_id,
            flapped.change.from,
            flapped.change.to
        ),
        (endpoint_id(ENDPOINT + 3), Status::Degraded, Status::Down)
    );
    // Only the tenants named: the hub's catch-up reads those it has followers of.
    let followed = feed
        .events_since(FeedScope::Tenants(&[tenant(OTHER)]), Uuid::nil(), 10)
        .await
        .unwrap();
    assert_eq!(followed, everyone[1..]);
    assert!(
        feed.events_since(FeedScope::Tenants(&[]), Uuid::nil(), 10)
            .await
            .unwrap()
            .is_empty()
    );
    let from_second = feed
        .events_since(FeedScope::Tenants(&both()), everyone[1].id(), 2)
        .await
        .unwrap();
    assert_eq!(from_second, everyone[1..]);
    assert_eq!(
        feed.events_since(FeedScope::Tenants(&both()), Uuid::nil(), 1)
            .await
            .unwrap(),
        everyone[..1]
    );

    // The other tenant's three changes were announced too; then the connection is cut.
    let mut announced = 0;
    while announced < 3 {
        let heard = tokio::time::timeout(Duration::from_secs(5), listener.next())
            .await
            .unwrap()
            .unwrap();
        announced += heard
            .iter()
            .filter(|a| matches!(a, Announcement::Change { .. }))
            .count();
    }
    assert_eq!(kill_listener(&pool).await, 1);
    // A lost connection is an error, never a silent reconnection: the caller must know to
    // listen anew and read back what committed in between.
    let lost = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match listener.next().await {
                Ok(heard) if heard == [Announcement::Alive] => {}
                Ok(heard) => panic!("{heard:?}"),
                Err(err) => return err,
            }
        }
    })
    .await
    .unwrap();
    assert!(matches!(lost, RepoError::Unavailable(_)), "{lost:?}");
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_hub_listens_and_reads_on_connections_requests_cannot_take(pool: PgPool) {
    seed(&pool).await;
    ingest(
        &pool,
        HOME,
        AGENT,
        1,
        &report(ENDPOINT, vec![ok(0.0, 100)], Vec::new()),
    )
    .await;
    let options = pool.connect_options().as_ref().clone();
    // Generous timeouts to connect: a loaded machine can take longer than any short bound,
    // and the test is about who waits, not how long a connection takes to open.
    let patience = Duration::from_secs(5);
    let config = DbConfig {
        max_connections: 1,
        acquire_timeout: patience,
        statement_timeout: Duration::from_secs(5),
        application_name: "stonefly-test".to_owned(),
    };
    let shared = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(config.acquire_timeout)
        .connect_with(options.clone())
        .await
        .unwrap();
    let pools = feed_pools(&options, &config, 1);
    assert_eq!(pools.listener.options().get_max_connections(), 1);
    let feed = PgStatusFeed::with_pools(shared.clone(), pools, Duration::from_millis(500));
    // Every connection of the shared pool is busy, as under a flood of requests.
    let _held = shared.acquire().await.unwrap();

    let mut listener = tokio::time::timeout(patience, feed.listen())
        .await
        .unwrap()
        .unwrap();
    let everyone = tokio::time::timeout(
        patience,
        feed.events_since(FeedScope::Tenants(&both()), Uuid::nil(), 10),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(everyone.len(), 1);
    let ids = [everyone[0].id()];
    assert_eq!(feed.events(&ids).await.unwrap().len(), 1);
    assert_eq!(
        tokio::time::timeout(patience, listener.next())
            .await
            .unwrap()
            .unwrap(),
        [Announcement::Alive]
    );
    // A follower's resume is a request like any other: it waits for the shared pool, held
    // above, while the hub's own reads went through.
    assert!(
        tokio::time::timeout(
            Duration::from_millis(500),
            feed.events_since(FeedScope::Tenant(tenant(HOME)), Uuid::nil(), 10),
        )
        .await
        .is_err(),
        "a resume read did not wait for the shared pool"
    );
}

// --- indexes ----------------------------------------------------------------------------------

/// A tenant at a realistic size: 1,000 channels of two endpoints; for 100 of the endpoints
/// 10 minutes of polls every 2 s and samples every 4 s and an hour of minute rollups; 40
/// changes for every endpoint.
async fn seed_volume(pool: &PgPool) {
    sqlx::query(
        "insert into channels (id, tenant_id, name, labels, created_at, updated_at, version)
         select ('00000000-0000-0000-0001-' || lpad(to_hex(n), 12, '0'))::uuid, $1,
                'volume ' || n, '{}', $2, $2, 1
           from generate_series(1, 1000) n",
    )
    .bind(Uuid::from_u128(HOME))
    .bind(now().to_sqlx())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into endpoints
            (id, tenant_id, channel_id, name, labels, format, source_kind, source_config,
             probe_profile_id, enabled, created_at, updated_at, version)
         select ('00000000-0000-0000-0002-' || lpad(to_hex(n), 12, '0'))::uuid, $1,
                ('00000000-0000-0000-0001-' || lpad(to_hex((n + 1) / 2), 12, '0'))::uuid,
                'cdn ' || n, '{}', 'hls', 'static', '{\"url\": \"https://cdn.example.com/a.m3u8\"}',
                '00000000-0000-0000-0000-000000000b02', true, $2, $2, 1
           from generate_series(1, 2000) n",
    )
    .bind(Uuid::from_u128(HOME))
    .bind(now().to_sqlx())
    .execute(pool)
    .await
    .unwrap();
    for (table, every, extra_columns, extra_values) in [
        (
            "probe_polls",
            2,
            "status, failed_reads, bytes, renditions",
            "'up', 0, 900, '[]'",
        ),
        (
            "segment_samples",
            4,
            "rendition, sequence, segment_duration_ms, outcome, bytes, speed_ratio",
            "'v.m3u8', s, 6000, 'downloaded', 250000, 0.1",
        ),
    ] {
        let sql = format!(
            "insert into {table}
                (tenant_id, endpoint_id, observed_at, agent_id, generation, {extra_columns},
                 received_at)
             select $1, ('00000000-0000-0000-0002-' || lpad(to_hex(n), 12, '0'))::uuid,
                    $2::timestamptz - make_interval(secs => s * {every}), $3, 1,
                    {extra_values}, $2
               from generate_series(1, 100) n, generate_series(0, 600 / {every} - 1) s"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(Uuid::from_u128(HOME))
            .bind(now().to_sqlx())
            .bind(Uuid::from_u128(AGENT))
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query(
        "insert into endpoint_minute
            (tenant_id, endpoint_id, minute, worst_status, polls_up, polls_degraded, polls_down,
             polls_unknown, failed_reads, samples, failed_samples, bytes, computed_at)
         select $1, ('00000000-0000-0000-0002-' || lpad(to_hex(n), 12, '0'))::uuid,
                $2::timestamptz - make_interval(mins => m), 'up', 30, 0, 0, 0, 0, 15, 0, 1, $2
           from generate_series(1, 100) n, generate_series(1, 60) m",
    )
    .bind(Uuid::from_u128(HOME))
    .bind(now().to_sqlx())
    .execute(pool)
    .await
    .unwrap();
    // Changes are refused outside a transaction bounded as the live events' resume needs
    // (0009).
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "set local transaction_timeout = {}",
        STATUS_TRANSACTION_TIMEOUT.as_millis()
    )))
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "insert into status_changes
            (id, tenant_id, endpoint_id, channel_id, from_status, to_status, at, reason, source,
             recorded_at)
         select gen_random_uuid(), $1, e.id, e.channel_id,
                case when c % 2 = 0 then 'up' else 'down' end,
                case when c % 2 = 0 then 'down' else 'up' end,
                $2::timestamptz - make_interval(mins => c), 'reason', 'ingest', $2
           from endpoints e, generate_series(1, 40) c
          where e.tenant_id = $1",
    )
    .bind(Uuid::from_u128(HOME))
    .bind(now().to_sqlx())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "insert into channel_changes
            (id, tenant_id, channel_id, from_status, to_status, at, cause, endpoint_id,
             recorded_at)
         select gen_random_uuid(), $1, e.channel_id, 'down', 'up', $2, 'endpoint_deleted', e.id,
                $2
           from endpoints e
          where e.tenant_id = $1",
    )
    .bind(Uuid::from_u128(HOME))
    .bind(now().to_sqlx())
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("analyze").execute(pool).await.unwrap();
}

/// The tables whose statements are checked, and of those the ones that grow with time.
const WATCHED: [&str; 9] = [
    "agents",
    "probe_polls",
    "segment_samples",
    "endpoint_minute",
    "endpoint_hour",
    "status_changes",
    "channel_changes",
    "channels",
    "endpoints",
];
/// `channel_changes` is watched but not large: only endpoint deletions write it, a few a day,
/// so reading a small one whole is the planner's right call.
const LARGE: [&str; 5] = [
    "probe_polls",
    "segment_samples",
    "endpoint_minute",
    "endpoint_hour",
    "status_changes",
];

/// The non-empty relations of `tables` (or their partitions) that the generic plan of
/// `statement` reads whole. Explained over the simple query protocol: the extended one would
/// expect values for `$1`.
async fn full_scans(
    conn: &mut sqlx::PgConnection,
    statement: &str,
    tables: &[&str],
) -> Vec<String> {
    let row = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "explain (generic_plan, format json) {statement}"
    )))
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    let plan: Value = sqlx::Row::try_get(&row, 0).unwrap();
    let mut found = Vec::new();
    scans(&plan[0]["Plan"], &mut found);
    let mut full = Vec::new();
    for (node, relation) in found {
        if node != "Seq Scan" || !tables.iter().any(|table| relation.starts_with(table)) {
            continue;
        }
        // Reading an empty relation whole is reading nothing: the planner rightly prefers it
        // for the partitions of days to come.
        let pages: i32 = sqlx::query_scalar("select relpages from pg_class where relname = $1")
            .bind(&relation)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        if pages > 0 {
            full.push(relation);
        }
    }
    full
}

/// The indexes the generic plan of `statement` uses.
async fn indexes(conn: &mut sqlx::PgConnection, statement: &str) -> Vec<String> {
    let row = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "explain (generic_plan, format json) {statement}"
    )))
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    let plan: Value = sqlx::Row::try_get(&row, 0).unwrap();
    let mut found = Vec::new();
    index_names(&plan[0]["Plan"], &mut found);
    found
}

fn index_names(plan: &Value, into: &mut Vec<String>) {
    if let Some(name) = plan.get("Index Name").and_then(Value::as_str) {
        into.push(name.to_owned());
    }
    if let Some(children) = plan.get("Plans").and_then(Value::as_array) {
        for child in children {
            index_names(child, into);
        }
    }
}

/// Scans in a plan: (node type, relation).
fn scans(plan: &Value, into: &mut Vec<(String, String)>) {
    if let Some(node) = plan.get("Node Type").and_then(Value::as_str)
        && let Some(relation) = plan.get("Relation Name").and_then(Value::as_str)
    {
        into.push((node.to_owned(), relation.to_owned()));
    }
    if let Some(children) = plan.get("Plans").and_then(Value::as_array) {
        for child in children {
            scans(child, into);
        }
    }
}

/// Every statement the status store and the feed run, explained as PostgreSQL would plan it
/// for any parameters (a generic plan) on a seeded database: none reads a whole table of
/// observations, rollups or changes, and an index serves each on channels and endpoints too.
/// The statements are the ones the store prepared, read back from the session, so this test
/// cannot drift from the code.
#[sqlx::test(migrations = "../../migrations")]
async fn every_status_query_is_served_by_an_index(pool: PgPool) {
    seed(&pool).await;
    seed_volume(&pool).await;
    // One connection, so every statement is prepared on it and can be read back.
    let options = pool.connect_options().as_ref().clone();
    let single = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let store = PgStatusStore::new(single.clone());
    let feed = PgStatusFeed::new(single.clone(), Duration::from_secs(30));
    let endpoint = endpoint_id(ENDPOINT);
    let range = TimeRange {
        from: plus(-3_600.0),
        to: now(),
    };
    store
        .overview(tenant(HOME), &OverviewFilter::default(), page(50))
        .await
        .unwrap();
    store
        .channel(tenant(HOME), channel_id(CHANNEL))
        .await
        .unwrap();
    store.endpoint(tenant(HOME), endpoint).await.unwrap();
    store
        .latest_measures(tenant(HOME), &[endpoint], range.from)
        .await
        .unwrap();
    PgEngineStore::new(pool.clone())
        .roll_up(
            plus(-600.0),
            SignedDuration::from_mins(2),
            SignedDuration::from_mins(5),
        )
        .await
        .unwrap();
    for resolution in [Resolution::Minute, Resolution::Hour] {
        store
            .buckets(tenant(HOME), &[endpoint], resolution, range)
            .await
            .unwrap();
    }
    store
        .strips(tenant(HOME), &[endpoint], range, range.from)
        .await
        .unwrap();
    let cursor = PollCursor {
        observed_at: now(),
        agent: Uuid::nil(),
        generation: 0,
    };
    store
        .polls(tenant(HOME), endpoint, range, Some(cursor), 50)
        .await
        .unwrap();
    store
        .newest_polls(tenant(HOME), endpoint, range.from)
        .await
        .unwrap();
    store
        .poll_summaries(tenant(HOME), endpoint, range, 50)
        .await
        .unwrap();
    let cursor = SampleCursor {
        observed_at: now(),
        agent: Uuid::nil(),
        rendition: String::new(),
        sequence: 0,
    };
    store
        .samples(tenant(HOME), endpoint, range, Some(cursor), 50)
        .await
        .unwrap();
    let cursor = ChangeCursor {
        at: now(),
        id: Uuid::nil(),
    };
    store
        .changes(tenant(HOME), endpoint, range, Some(cursor), 50)
        .await
        .unwrap();
    store
        .reasons_before(tenant(HOME), endpoint, now())
        .await
        .unwrap();
    feed.events(&[Uuid::nil()]).await.unwrap();
    feed.events_since(FeedScope::Tenant(tenant(HOME)), Uuid::nil(), 10)
        .await
        .unwrap();
    feed.events_since(FeedScope::Tenants(&both()), Uuid::nil(), 10)
        .await
        .unwrap();
    PgAgentRepository::new(single.clone())
        .list(tenant(HOME), AgentSeen::Live(now()), page(50))
        .await
        .unwrap();

    let mut conn = single.acquire().await.unwrap();
    let statements: Vec<String> =
        sqlx::query_scalar("select statement from pg_prepared_statements where not from_sql")
            .fetch_all(&mut *conn)
            .await
            .unwrap();
    let mut explained = 0;
    let mut reasons_checked = false;
    for statement in statements
        .iter()
        .filter(|s| WATCHED.iter().any(|table| s.contains(table)))
    {
        // The planner's own choice: no observation, rollup or change table is read whole.
        let chosen = full_scans(&mut conn, statement, &LARGE).await;
        assert!(chosen.is_empty(), "{statement}\nread whole: {chosen:?}");
        // With whole reads priced out, a table still read whole has no index that serves the
        // statement. (A table of a thousand channels may rightly be read whole at today's
        // size; it must not have to be at ten times that.)
        sqlx::raw_sql("set enable_seqscan = off")
            .execute(&mut *conn)
            .await
            .unwrap();
        let unserved = full_scans(&mut conn, statement, &WATCHED).await;
        sqlx::raw_sql("reset enable_seqscan")
            .execute(&mut *conn)
            .await
            .unwrap();
        assert!(
            unserved.is_empty(),
            "{statement}\nno index for: {unserved:?}"
        );
        // A replay skips every change a later one of its endpoint supersedes, with one probe
        // each: never by walking the endpoint's whole history.
        if statement.contains("not exists (select 1 from status_changes n") {
            let used = indexes(&mut conn, statement).await;
            assert!(
                used.iter().any(|name| name == "status_changes_newest"),
                "{statement}\nindexes: {used:?}"
            );
        }
        // A timeline's reasons find the newest change into each status with one probe, also
        // for a status the endpoint never entered.
        if statement.contains("cross join lateral") && statement.contains("to_status = s.status") {
            let used = indexes(&mut conn, statement).await;
            assert!(
                used.iter().any(|name| name == "status_changes_reason"),
                "{statement}\nindexes: {used:?}"
            );
            reasons_checked = true;
        }
        explained += 1;
    }

    assert!(reasons_checked, "{statements:#?}");
    // Every store, feed and agent list statement above.
    assert!(
        explained >= 22,
        "{explained} statements explained: {statements:#?}"
    );
}
