//! End to end in one process (plan task 1.5.6): the agent listener of the API and the engine
//! over a throwaway PostgreSQL, the agent with the real fetcher and control-plane client, and
//! the fake origin serving 1 s segments, all on loopback and on the real clock.
//!
//! One endpoint goes up, a stall of the whole stream turns it down, recovery turns it up again,
//! and stopping the agent turns it unknown once its reports have stopped for the staleness
//! window (15 s here: the larger of 15 s and three target durations, ADR 0012). The measured
//! timings are printed.
//!
//! How fast a stall turns down, with 1 s segments: the stall check fails at the first read more
//! than 4 target durations after the read that first listed the newest segment, and that read
//! came up to one target duration after the segment appeared, which is up to one before the
//! fault froze the playlist. Unchanged playlists are read every half target duration, and the
//! uploader sends a batch once its oldest observation has waited 2 s. So down comes 3.5 to 7.5
//! s after the stall; measured over ten runs, 4.9 to 7.0 s. The test allows the 7.5 s the design bounds, plus
//! 0.5 s for ingestion and for this test's own polling.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::sync::Arc;
use std::time::{Duration, Instant};

use ipnet::IpNet;
use jiff::Timestamp;
use secrecy::ExposeSecret;
use serde_json::json;
use sqlx::PgPool;
use stonefly_agent_core::agent::{Agent, AgentParts, AgentSettings, new_agent_id};
use stonefly_agent_core::control::{AgentToken, HttpControlPlane};
use stonefly_agent_core::registry::Registries;
use stonefly_api::{AgentState, HttpLimits, LongPoll, agent_router};
use stonefly_application::agents::{
    AgentService, AgentSettings as ServerAgentSettings, AgentTokenService,
};
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::engine::{EngineService, EngineSettings, EngineStores, RetentionPlan};
use stonefly_application::ingest::{IngestService, IngestWindow};
use stonefly_application::monitoring::ProbeSecrets;
use stonefly_application::ports::{ChannelRepository, TenantRepository};
use stonefly_application::system::{SystemClock, UuidV7Generator};
use stonefly_domain::agents::{AgentName, Region};
use stonefly_domain::identity::{Tenant, TenantId, TenantName, TenantSlug};
use stonefly_domain::monitoring::{
    Channel, ChannelId, ChannelName, Endpoint, EndpointId, EndpointName, EndpointSource, Labels,
    NewChannel, NewEndpoint, PlaybackUrl, ProbeProfileId, StreamFormat,
};
use stonefly_infra_crypto::{RandomTokenMinter, UnconfiguredCipher};
use stonefly_infra_http::{AddressPolicy, Fetcher};
use stonefly_infra_postgres::{
    PgAgentRepository, PgAgentTokenRepository, PgAuthProfileRepository, PgChannelRepository,
    PgEngineStore, PgIngestStore, PgProbeTestRepository, PgTenantRepository,
};
use stonefly_testkit::origin::{Fault, Origin, OriginConfig, RunningOrigin, SyntheticSegments};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

const TENANT: u128 = 0x7e;
const CHANNEL: u128 = 0xc0;
const ENDPOINT: u128 = 0xe0;

fn tenant() -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(TENANT))
}

fn audit(n: u128, action: &'static str) -> AuditEntry {
    AuditEntry {
        id: Uuid::from_u128(n),
        tenant_id: tenant(),
        occurred_at: Timestamp::now(),
        actor: AuditActor::System("end-to-end test"),
        action,
        target_kind: "test",
        target_id: None,
        details: json!({}),
    }
}

/// The tenant, a channel and its one endpoint, probed with the Standard profile.
async fn seed(pool: &PgPool, url: &str) {
    let now = Timestamp::now();
    PgTenantRepository::new(pool.clone())
        .insert(
            &Tenant::new(
                tenant(),
                TenantSlug::parse("e2e").unwrap(),
                TenantName::parse("e2e").unwrap(),
                now,
            ),
            &audit(1, "tenant.created"),
        )
        .await
        .unwrap();
    let channel_id = ChannelId::from_uuid(Uuid::from_u128(CHANNEL));
    let channel = Channel::new(NewChannel {
        id: channel_id,
        tenant_id: tenant(),
        name: ChannelName::parse("Synthetic 1").unwrap(),
        labels: Labels::default(),
        now,
    });
    let endpoint = Endpoint::new(NewEndpoint {
        id: EndpointId::from_uuid(Uuid::from_u128(ENDPOINT)),
        tenant_id: tenant(),
        channel_id,
        name: EndpointName::parse("origin").unwrap(),
        labels: Labels::default(),
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse(url).unwrap(),
        },
        auth_profile_id: None,
        probe_profile_id: ProbeProfileId::STANDARD,
        enabled: true,
        now,
    });
    PgChannelRepository::new(pool.clone())
        .insert(&channel, &[endpoint], &[audit(2, "channel.created")])
        .await
        .unwrap();
}

/// The agent listener of `stonefly-server api`, over the pool, on a loopback port.
async fn serve_agent_listener(pool: &PgPool, stop: CancellationToken) -> (Url, String) {
    let clock = Arc::new(SystemClock);
    let ids = Arc::new(UuidV7Generator);
    let tokens = Arc::new(AgentTokenService::new(
        Arc::new(PgAgentTokenRepository::new(pool.clone())),
        Arc::new(RandomTokenMinter),
        clock.clone(),
        ids.clone(),
    ));
    let created = tokens
        .create(
            tenant(),
            AgentName::parse("e2e agents").unwrap(),
            Region::parse("home").unwrap(),
        )
        .await
        .unwrap();
    let agents = Arc::new(AgentService::new(
        Arc::new(PgAgentRepository::new(pool.clone())),
        Arc::new(PgProbeTestRepository::new(pool.clone())),
        Arc::new(ProbeSecrets::new(
            Arc::new(PgAuthProfileRepository::new(pool.clone())),
            Arc::new(UnconfiguredCipher),
        )),
        clock.clone(),
        ServerAgentSettings::default(),
    ));
    let router = agent_router(
        AgentState {
            tokens,
            ingest: Arc::new(IngestService::new(
                Arc::new(PgIngestStore::new(pool.clone())),
                agents.clone(),
                clock,
                ids,
                IngestWindow::default(),
            )),
            agents,
            long_poll: LongPoll::default(),
        },
        &HttpLimits {
            request_timeout: Duration::from_secs(35),
            body_limit_bytes: 8 * 1024 * 1024,
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await
    });
    (url, created.secret.expose_secret().to_owned())
}

/// The engine's assignment and staleness loops, every 500 ms.
fn run_engine(pool: &PgPool, stop: CancellationToken) -> Arc<EngineService> {
    let store = Arc::new(PgEngineStore::new(pool.clone()));
    let engine = Arc::new(EngineService::new(
        EngineStores {
            assignments: store.clone(),
            staleness: store.clone(),
            rollups: store.clone(),
            partitions: store,
            probe_tests: Arc::new(PgProbeTestRepository::new(pool.clone())),
        },
        Arc::new(SystemClock),
        Arc::new(UuidV7Generator),
        EngineSettings::default(),
        RetentionPlan::default(),
    ));
    tokio::spawn({
        let engine = engine.clone();
        async move {
            while !stop.is_cancelled() {
                engine.rebalance().await.unwrap();
                engine.expire_stale().await.unwrap();
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    });
    engine
}

async fn status(pool: &PgPool) -> Option<String> {
    sqlx::query_scalar::<_, String>("select status from endpoint_state where endpoint_id = $1")
        .bind(Uuid::from_u128(ENDPOINT))
        .fetch_optional(pool)
        .await
        .unwrap()
}

/// Waits for the endpoint's status, up to `limit`; returns how long it took.
async fn wait_for(pool: &PgPool, wanted: &str, limit: Duration) -> Duration {
    let start = Instant::now();
    loop {
        if status(pool).await.as_deref() == Some(wanted) {
            return start.elapsed();
        }
        assert!(
            start.elapsed() < limit,
            "not {wanted} within {limit:?}: {:?}",
            status(pool).await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_goes_up_down_up_and_unknown_end_to_end(pool: PgPool) {
    let stop = CancellationToken::new();
    let config = OriginConfig::from_json(
        r#"{"streams": [{
            "name": "demo", "segment_duration": "1s", "window": 6,
            "renditions": [
                {"name": "720p", "bandwidth": 2800000, "resolution": "1280x720", "codecs": "avc1.64001f,mp4a.40.2"},
                {"name": "360p", "bandwidth": 800000, "resolution": "640x360", "codecs": "avc1.4d401e,mp4a.40.2"}
            ]
        }]}"#,
    )
    .unwrap();
    let origin = Origin::new(config, Arc::new(SystemClock), Arc::new(SyntheticSegments)).unwrap();
    let running = RunningOrigin::start(origin.clone()).await.unwrap();
    seed(&pool, &running.media_url("/live/demo/master.m3u8")).await;
    let engine = run_engine(&pool, stop.clone());
    engine.maintain_partitions().await.unwrap();
    let (listener, token) = serve_agent_listener(&pool, stop.clone()).await;

    let fetcher =
        Fetcher::builder(AddressPolicy::new().allow(["127.0.0.1/32".parse::<IpNet>().unwrap()]))
            .clock(Arc::new(SystemClock))
            .build()
            .unwrap();
    let plane = HttpControlPlane::new(
        listener,
        AgentToken::parse(&token.into()).unwrap(),
        Duration::from_secs(10),
        Duration::from_secs(40),
    )
    .unwrap();
    let started = Instant::now();
    let agent = Agent::start(AgentParts {
        agent_id: new_agent_id(),
        name: "e2e-agent".to_owned(),
        plane: Arc::new(plane),
        http: Arc::new(fetcher),
        clock: Arc::new(SystemClock),
        registries: Arc::new(Registries::builtin()),
        settings: AgentSettings::default(),
    });

    let up = wait_for(&pool, "up", Duration::from_secs(30)).await;
    eprintln!("up {:.1} s after the agent started", up.as_secs_f64());
    // Let it settle, then freeze every playlist.
    tokio::time::sleep(Duration::from_secs(3)).await;
    origin
        .apply_fault("demo", Fault::Stall { rendition: None })
        .unwrap();
    let down = wait_for(&pool, "down", Duration::from_secs(20)).await;
    eprintln!("down {:.1} s after the stall", down.as_secs_f64());

    origin.clear_faults("demo").unwrap();
    let recovered = wait_for(&pool, "up", Duration::from_secs(20)).await;
    eprintln!("up {:.1} s after the recovery", recovered.as_secs_f64());

    let stats = agent.upload_stats();
    agent.stop().await;
    let unknown = wait_for(&pool, "unknown", Duration::from_secs(40)).await;
    eprintln!(
        "unknown {:.1} s after the agent stopped ({} observations delivered, {} dropped)",
        unknown.as_secs_f64(),
        stats.delivered,
        stats.dropped
    );

    assert!(down <= Duration::from_secs(8), "down took {down:?}");
    assert!(
        recovered <= Duration::from_secs(10),
        "recovery took {recovered:?}"
    );
    assert!(
        unknown <= Duration::from_secs(15 + 5),
        "unknown took {unknown:?}"
    );
    assert_eq!(stats.dropped, 0);
    let changes: Vec<(String, String)> = sqlx::query_as(
        "select from_status, to_status from status_changes where endpoint_id = $1 order by at, recorded_at",
    )
    .bind(Uuid::from_u128(ENDPOINT))
    .fetch_all(&pool)
    .await
    .unwrap();
    // The stall warns (degraded) at 2.5 target durations on its way to down at 4.
    let path: Vec<&str> = changes
        .iter()
        .map(|(_, to)| to.as_str())
        .filter(|status| *status != "degraded")
        .collect();
    assert_eq!(path, ["up", "down", "up", "unknown"], "{changes:?}");
    eprintln!("total {:.1} s", started.elapsed().as_secs_f64());
    stop.cancel();
    running.stop().await.unwrap();
}
