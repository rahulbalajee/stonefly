//! End to end in one process (plan task 1.5.6): the agent listener of the API and the engine
//! over a throwaway PostgreSQL, two agents with the real fetcher and control-plane client, and
//! the fake origin serving 1 s segments, all on loopback and on the real clock.
//!
//! One endpoint goes up, a stall of the whole stream turns it down, recovery turns it up again;
//! a graceful stop of the agent holding it (final flush, then deregistration) moves it to the
//! other agent without it ever reading unknown; and a crash of that agent (nothing reaches the
//! server any more) turns it unknown once its reports have stopped for the staleness window
//! (15 s here: the larger of 15 s and three target durations, ADR 0012). The measured timings
//! are printed on lines starting `E2E`.
//!
//! How fast a stall turns down, with 1 s segments: the stall check fails at the first read more
//! than 4 target durations after the read that first listed the newest segment, and that read
//! came up to one target duration after the segment appeared, which is up to one before the
//! fault froze the playlist. Unchanged playlists are read every half target duration, and the
//! uploader sends a batch once its oldest observation has waited 2 s. So down comes 3.5 to 7.5
//! s after the stall; measured over ten runs, 4.9 to 7.0 s. The test allows the 7.5 s the
//! design bounds, plus 0.5 s for ingestion and for this test's own polling.
//!
//! Five runs with each endpoint's 2 s window gathered into one report, against ingestion that
//! scrubs records before storing them (ADR 0015), measured: up 3.1 to 3.3 s after the agents
//! started; down 5.0 to 7.0 s after the stall (5.0 s in four runs); up 2.0 s after the
//! recovery; on a graceful stop, the endpoint moved to the other agent 0.1 to 0.4 s after the
//! stop began and its first report was stored 2.4 to 3.0 s after, never unknown; unknown 13.2
//! to 13.5 s after the crash (under the 15 s window, which counts from the last report stored,
//! up to a flush interval before the crash).

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ipnet::IpNet;
use jiff::{SignedDuration, Timestamp};
use secrecy::ExposeSecret;
use serde_json::json;
use sqlx::PgPool;
use stonefly_agent_core::agent::{Agent, AgentParts, AgentSettings};
use stonefly_agent_core::control::{
    AgentToken, ControlError, ControlPlane, HttpControlPlane, PollQuery,
};
use stonefly_agent_core::registry::Registries;
use stonefly_api::{AgentState, HttpLimits, LongPoll, agent_router};
use stonefly_application::agents::{
    AgentService, AgentSettings as ServerAgentSettings, AgentTokenService,
};
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::engine::{EngineService, EngineSettings, EngineStores, RetentionPlan};
use stonefly_application::ingest::{IngestService, IngestWindow};
use stonefly_application::monitoring::{IngestScrubber, ProbeSecrets};
use stonefly_application::ports::{ChannelRepository, Clock, TenantRepository};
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
use stonefly_protocol::{
    AssignmentsResponse, BatchReceipt, DeregisterRequest, EndpointReport, ObservationBatch, Poll,
    ProbeTestResult, ReadOutcome, RegisterRequest, RegisterResponse, RenditionRead, Sample,
    SampleOutcome, Snapshot,
};
use stonefly_testkit::origin::{Fault, Origin, OriginConfig, RunningOrigin, SyntheticSegments};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

const TENANT: u128 = 0x7e;
const CHANNEL: u128 = 0xc0;
const ENDPOINT: u128 = 0xe0;
const SIX: NonZeroUsize = NonZeroUsize::new(6).unwrap();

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
    seed_endpoints(pool, url, 1).await;
}

/// The tenant and a channel of `count` endpoints at `url`, the first `ENDPOINT`, probed with
/// the Standard profile.
async fn seed_endpoints(pool: &PgPool, url: &str, count: u128) {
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
    let endpoints: Vec<Endpoint> = (0..count)
        .map(|index| {
            Endpoint::new(NewEndpoint {
                id: EndpointId::from_uuid(Uuid::from_u128(ENDPOINT + index)),
                tenant_id: tenant(),
                channel_id,
                name: EndpointName::parse(&format!("origin {index}")).unwrap(),
                labels: Labels::default(),
                format: StreamFormat::Hls,
                source: EndpointSource::Static {
                    url: PlaybackUrl::parse(url).unwrap(),
                },
                auth_profile_id: None,
                probe_profile_id: ProbeProfileId::STANDARD,
                enabled: true,
                now,
            })
        })
        .collect();
    PgChannelRepository::new(pool.clone())
        .insert(&channel, &endpoints, &[audit(2, "channel.created")])
        .await
        .unwrap();
}

/// The agent listener of `stonefly-server api`, over the pool, on a loopback port.
async fn serve_agent_listener(pool: &PgPool) -> AgentListener {
    let stop = CancellationToken::new();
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
    let secrets = Arc::new(ProbeSecrets::new(
        Arc::new(PgAuthProfileRepository::new(pool.clone())),
        Arc::new(UnconfiguredCipher),
    ));
    // As the server builds it: ingestion scrubs what agents report of the same credentials the
    // agents are handed (this test's endpoint has none, so nothing is opened).
    let scrubber = Arc::new(IngestScrubber::new(secrets.clone(), clock.clone()));
    let agents = Arc::new(AgentService::new(
        Arc::new(PgAgentRepository::new(pool.clone())),
        Arc::new(PgProbeTestRepository::new(pool.clone())),
        secrets,
        clock.clone(),
        ids.clone(),
        ServerAgentSettings::default(),
    ));
    let router = agent_router(
        AgentState {
            tokens,
            // As `stonefly-server api` builds it: six ingestion connections, a batch's reports
            // six at a time.
            ingest: Arc::new(
                IngestService::new(
                    Arc::new(
                        PgIngestStore::new(pool.clone())
                            .with_connections(SIX, Duration::from_secs(5)),
                    ),
                    agents.clone(),
                    scrubber,
                    clock,
                    ids,
                    IngestWindow::default(),
                )
                .with_batch_concurrency(SIX),
            ),
            agents,
            long_poll: LongPoll::default(),
            shutdown: stop.clone(),
        },
        &HttpLimits {
            request_timeout: Duration::from_secs(35),
            body_limit_bytes: 8 * 1024 * 1024,
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let running = Arc::new(AtomicBool::new(true));
    let task = tokio::spawn({
        let stop = stop.clone();
        let running = Running(running.clone());
        async move {
            let _running = running;
            axum::serve(listener, router)
                .with_graceful_shutdown(stop.cancelled_owned())
                .await
        }
    });
    AgentListener {
        url,
        token: created.secret.expose_secret().to_owned(),
        stop,
        task: Some(task),
        running,
    }
}

/// The agent listener's task and the switch that shuts it down gracefully. A test ends it with
/// [`AgentListener::stop`] before it returns, as it ends the engine loops: a request still in
/// flight (a held poll answers at shutdown) would otherwise reach the pool after `sqlx::test`
/// has closed it. Dropped without that, because the test failed first or left it out, it
/// shuts down and its task is aborted, so it never serves past the test.
struct AgentListener {
    url: Url,
    token: String,
    stop: CancellationToken,
    task: Option<JoinHandle<std::io::Result<()>>>,
    /// Up while the task runs: the teardown test reads it.
    running: Arc<AtomicBool>,
}

impl AgentListener {
    /// Shuts the listener down and waits until the requests in flight have been answered and
    /// its task has ended, for at most 10 s. A panic or an error of the task fails the test.
    async fn stop(mut self) {
        self.stop.cancel();
        if let Some(task) = self.task.as_mut() {
            let ended = tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .unwrap_or_else(|_| panic!("the agent listener did not shut down within 10 s"));
            self.task = None;
            match ended {
                Ok(served) => served.unwrap(),
                Err(error) => match error.try_into_panic() {
                    Ok(panic) => std::panic::resume_unwind(panic),
                    Err(error) => panic!("the agent listener did not finish: {error}"),
                },
            }
        }
    }
}

impl Drop for AgentListener {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// The engine's assignment and staleness loops, every 500 ms, as one task. A test ends them
/// with [`EngineLoops::stop`] before it returns, since `sqlx::test` then closes the pool.
/// Dropped without that, because the test failed first or left it out, they are cancelled and
/// their task aborted, the pass in flight with it, so no pass meets the closed pool.
struct EngineLoops {
    engine: Arc<EngineService>,
    stop: CancellationToken,
    task: Option<JoinHandle<()>>,
    /// Up while the task runs: the teardown test reads it.
    running: Arc<AtomicBool>,
}

/// Lowers `running` when the loops' task ends, however it ends.
struct Running(Arc<AtomicBool>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl EngineLoops {
    fn start(pool: &PgPool) -> Self {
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
        let stop = CancellationToken::new();
        let running = Arc::new(AtomicBool::new(true));
        let task = tokio::spawn({
            let engine = engine.clone();
            let stop = stop.clone();
            let running = Running(running.clone());
            async move {
                let _running = running;
                while !stop.is_cancelled() {
                    engine.rebalance().await.unwrap();
                    engine.expire_stale().await.unwrap();
                    tokio::select! {
                        () = stop.cancelled() => {}
                        () = tokio::time::sleep(Duration::from_millis(500)) => {}
                    }
                }
            }
        });
        Self {
            engine,
            stop,
            task: Some(task),
            running,
        }
    }

    async fn maintain_partitions(&self) {
        self.engine.maintain_partitions().await.unwrap();
    }

    /// Stops the loops and waits for the pass in flight to finish, as the engine does before it
    /// closes its pool at shutdown, so the test's pool closes only after. A panic in the loops
    /// fails the test here instead of going unseen in a detached task.
    async fn stop(mut self) {
        self.stop.cancel();
        if let Some(task) = self.task.as_mut() {
            let ended = task.await;
            self.task = None;
            if let Err(error) = ended {
                match error.try_into_panic() {
                    Ok(panic) => std::panic::resume_unwind(panic),
                    Err(error) => panic!("the engine loops did not finish: {error}"),
                }
            }
        }
    }
}

impl Drop for EngineLoops {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(task) = &self.task {
            task.abort();
        }
    }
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

/// A stream `demo` of two renditions and 1 s segments, on the system clock.
fn demo_origin() -> Origin {
    origin_with("1s", 6)
}

/// A stream `demo` of two renditions, segments of `segment` and a window of `window` of them,
/// on the system clock.
fn origin_with(segment: &str, window: u32) -> Origin {
    let config = OriginConfig::from_json(&format!(
        r#"{{"streams": [{{
            "name": "demo", "segment_duration": "{segment}", "window": {window},
            "renditions": [
                {{"name": "720p", "bandwidth": 2800000, "resolution": "1280x720", "codecs": "avc1.64001f,mp4a.40.2"}},
                {{"name": "360p", "bandwidth": 800000, "resolution": "640x360", "codecs": "avc1.4d401e,mp4a.40.2"}}
            ]
        }}]}}"#
    ))
    .unwrap();
    Origin::new(config, Arc::new(SystemClock), Arc::new(SyntheticSegments)).unwrap()
}

/// The agent's control-plane client with a switch that cuts it off, as a crash or a lost
/// network would: from then on no request of the agent reaches the server, a deregistration
/// included.
struct Severable {
    inner: HttpControlPlane,
    severed: AtomicBool,
}

impl Severable {
    fn cut(&self) -> Result<(), ControlError> {
        if self.severed.load(Ordering::SeqCst) {
            Err(ControlError::Unavailable("severed by the test".to_owned()))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl ControlPlane for Severable {
    async fn register(&self, request: &RegisterRequest) -> Result<RegisterResponse, ControlError> {
        self.cut()?;
        self.inner.register(request).await
    }

    async fn assignments(&self, query: &PollQuery) -> Result<AssignmentsResponse, ControlError> {
        self.cut()?;
        self.inner.assignments(query).await
    }

    async fn observations(&self, batch: &ObservationBatch) -> Result<BatchReceipt, ControlError> {
        self.cut()?;
        self.inner.observations(batch).await
    }

    async fn probe_test_result(
        &self,
        agent_id: Uuid,
        test: Uuid,
        result: &ProbeTestResult,
    ) -> Result<(), ControlError> {
        self.cut()?;
        self.inner.probe_test_result(agent_id, test, result).await
    }

    async fn deregister(&self, request: &DeregisterRequest) -> Result<(), ControlError> {
        self.cut()?;
        self.inner.deregister(request).await
    }
}

/// An agent on the listener with the real fetcher (loopback allowed for the fake origin),
/// its plane severable, and its clock `clock`.
fn start_agent(
    listener: &AgentListener,
    name: &str,
    clock: Arc<dyn Clock>,
) -> (Agent, Arc<Severable>) {
    let fetcher =
        Fetcher::builder(AddressPolicy::new().allow(["127.0.0.1/32".parse::<IpNet>().unwrap()]))
            .clock(clock.clone())
            .build()
            .unwrap();
    let plane = Arc::new(Severable {
        inner: HttpControlPlane::new(
            listener.url.clone(),
            AgentToken::parse(&listener.token.clone().into()).unwrap(),
            Duration::from_secs(10),
        )
        .unwrap(),
        severed: AtomicBool::new(false),
    });
    let agent = Agent::start(AgentParts {
        name: name.to_owned(),
        plane: plane.clone(),
        http: Arc::new(fetcher),
        clock,
        registries: Arc::new(Registries::builtin()),
        settings: AgentSettings::default(),
    });
    (agent, plane)
}

/// The agent holding the endpoint now, if any.
async fn owner(pool: &PgPool) -> Option<Uuid> {
    sqlx::query_scalar::<_, Option<Uuid>>("select agent_id from assignments where endpoint_id = $1")
        .bind(Uuid::from_u128(ENDPOINT))
        .fetch_optional(pool)
        .await
        .unwrap()
        .flatten()
}

/// Waits until `check` holds, up to `limit`; returns how long it took.
async fn wait_until<F, Fut>(limit: Duration, what: &str, mut check: F) -> Duration
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let start = Instant::now();
    while !check().await {
        assert!(start.elapsed() < limit, "{what} not within {limit:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    start.elapsed()
}

/// Status changes of the endpoint recorded at or after `since`, oldest first: (from, to).
async fn changes_since(pool: &PgPool, since: Timestamp) -> Vec<(String, String)> {
    sqlx::query_as(
        "select from_status, to_status from status_changes
          where endpoint_id = $1 and recorded_at >= $2::text::timestamptz
          order by at, recorded_at",
    )
    .bind(Uuid::from_u128(ENDPOINT))
    .bind(since.to_string())
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_goes_up_down_up_moves_on_a_graceful_stop_and_turns_unknown_after_a_crash(
    pool: PgPool,
) {
    let origin = demo_origin();
    let running = RunningOrigin::start(origin.clone()).await.unwrap();
    seed(&pool, &running.media_url("/live/demo/master.m3u8")).await;
    let engine = EngineLoops::start(&pool);
    engine.maintain_partitions().await;
    let listener = serve_agent_listener(&pool).await;

    // Two agents of one token: the endpoint goes to one of them by rendezvous.
    let started = Instant::now();
    let (first, first_plane) = start_agent(&listener, "e2e-agent-1", Arc::new(SystemClock));
    let (second, second_plane) = start_agent(&listener, "e2e-agent-2", Arc::new(SystemClock));

    let up = wait_for(&pool, "up", Duration::from_secs(30)).await;
    eprintln!("E2E up {:.1} s after the agents started", up.as_secs_f64());
    // Let it settle, then freeze every playlist.
    tokio::time::sleep(Duration::from_secs(3)).await;
    origin
        .apply_fault("demo", Fault::Stall { rendition: None })
        .unwrap();
    let down = wait_for(&pool, "down", Duration::from_secs(20)).await;
    eprintln!("E2E down {:.1} s after the stall", down.as_secs_f64());

    origin.clear_faults("demo").unwrap();
    let recovered = wait_for(&pool, "up", Duration::from_secs(20)).await;
    eprintln!("E2E up {:.1} s after the recovery", recovered.as_secs_f64());

    // A graceful stop of the owner: it sends what it holds, deregisters, and the endpoint
    // moves to the other agent at the engine's next pass, inside the staleness window.
    let holder = owner(&pool).await.unwrap();
    let (owner_agent, other, other_plane) = if Some(holder) == first.agent_id() {
        (first, second, second_plane)
    } else {
        assert_eq!(Some(holder), second.agent_id(), "held by neither agent");
        (second, first, first_plane)
    };
    let other_id = other.agent_id().unwrap();
    let owner_stats = owner_agent.upload_stats();
    let stopped_at = Timestamp::now();
    let stopping = Instant::now();
    assert_eq!(owner_agent.stop().await, None);
    let stop_took = stopping.elapsed();
    let moved = wait_until(Duration::from_secs(10), "the move", || async {
        owner(&pool).await == Some(other_id)
    })
    .await
        + stop_took;
    let reported = wait_until(
        Duration::from_secs(15),
        "a report of the new owner",
        || async {
            sqlx::query_scalar::<_, i64>(
                "select count(*) from probe_polls where endpoint_id = $1 and agent_id = $2",
            )
            .bind(Uuid::from_u128(ENDPOINT))
            .bind(other_id)
            .fetch_one(&pool)
            .await
            .unwrap()
                > 0
        },
    )
    .await
        + stop_took;
    eprintln!(
        "E2E graceful stop took {:.1} s; the endpoint moved {:.1} s and the new owner's first \
         report was stored {:.1} s after it began",
        stop_took.as_secs_f64(),
        moved.as_secs_f64(),
        reported.as_secs_f64()
    );
    // Past the staleness window (15 s) from the stop: the endpoint never went unknown.
    tokio::time::sleep(Duration::from_secs(16).saturating_sub(stopping.elapsed())).await;
    let since_stop = changes_since(&pool, stopped_at).await;
    assert!(
        since_stop.iter().all(|(_, to)| to != "unknown"),
        "unknown after a graceful stop: {since_stop:?}"
    );
    assert_eq!(status(&pool).await.as_deref(), Some("up"));

    // A crash of the new owner: nothing reaches the server any more, no deregistration
    // either, so the endpoint turns unknown once its reports have stopped for the staleness
    // window.
    let other_stats = other.upload_stats();
    let crashed = Instant::now();
    other_plane.severed.store(true, Ordering::SeqCst);
    let unknown = wait_for(&pool, "unknown", Duration::from_secs(40)).await;
    let unknown = crashed.elapsed().max(unknown);
    eprintln!(
        "E2E unknown {:.1} s after the crash ({} + {} observations delivered, {} + {} dropped)",
        unknown.as_secs_f64(),
        owner_stats.delivered,
        other_stats.delivered,
        owner_stats.dropped,
        other_stats.dropped
    );
    other.stop().await;

    assert!(down <= Duration::from_secs(8), "down took {down:?}");
    assert!(
        recovered <= Duration::from_secs(10),
        "recovery took {recovered:?}"
    );
    assert!(
        unknown <= Duration::from_secs(15 + 5),
        "unknown took {unknown:?}"
    );
    assert!(moved <= Duration::from_secs(5), "the move took {moved:?}");
    assert_eq!(owner_stats.dropped, 0);
    assert_eq!(other_stats.dropped, 0);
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
    eprintln!("E2E total {:.1} s", started.elapsed().as_secs_f64());
    engine.stop().await;
    listener.stop().await;
    running.stop().await.unwrap();
}

/// E8's shape (plan task 2.0b.3): a stream that declares a target duration of 8 s over 4 s
/// segments, five of them listed. It reads up, with the inflated target and the short window
/// as advisories only, until a stall takes it down at the stall unit's timing: the longest
/// segment, 4 s, so the stall check fails past 16 s without a new segment.
///
/// The worst case from the stall, stage by stage: the newest segment is first listed up to
/// one reload of a changed playlist (8 s, the declared target) after the stall froze it;
/// then 16 s; then the unchanged reread (every 4 s) that first finds the time strictly past
/// the line, up to one more; the uploader's 2 s; and 0.5 s for ingestion and this test's
/// polling: 30.5 s. Counted in the target duration it would have been 32 s for the rule alone.
#[sqlx::test(migrations = "../../migrations")]
async fn an_inflated_target_goes_down_on_the_observed_segments(pool: PgPool) {
    const WORST: f64 = 8.0 + 16.0 + 4.0 + 2.0 + 0.5;
    let origin = origin_with("4s", 5);
    origin
        .apply_fault("demo", Fault::InflatedTarget { target_duration: 8 })
        .unwrap();
    let running = RunningOrigin::start(origin.clone()).await.unwrap();
    seed(&pool, &running.media_url("/live/demo/master.m3u8")).await;
    let engine = EngineLoops::start(&pool);
    engine.maintain_partitions().await;
    let listener = serve_agent_listener(&pool).await;
    let (agent, _plane) = start_agent(&listener, "e2e-agent-1", Arc::new(SystemClock));

    let up = wait_for(&pool, "up", Duration::from_secs(40)).await;
    // A few reloads at the declared 8 s: the advisories never change the status. The stall
    // then lands somewhere in the 8 s read cycle, taken from the clock, so runs sample it.
    let offset = Duration::from_millis(
        u64::from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_millis(),
        ) * 8,
    );
    tokio::time::sleep(Duration::from_secs(20) + offset).await;
    assert_eq!(status(&pool).await.as_deref(), Some("up"));
    let stalled_at = Timestamp::now();
    origin
        .apply_fault("demo", Fault::Stall { rendition: None })
        .unwrap();
    let down = wait_for(&pool, "down", Duration::from_secs(40)).await;
    eprintln!(
        "E2E inflated target: up {:.1} s after the agent started; stalled {:.1} s after the \
         20 s that follow; down {:.1} s after the stall, worst case {WORST:.1} s",
        up.as_secs_f64(),
        offset.as_secs_f64(),
        down.as_secs_f64()
    );
    assert!(down.as_secs_f64() <= WORST, "down took {down:?}");
    // Nothing but the stall changed the status: up, perhaps degraded on the way, then down.
    let path: Vec<String> = changes_since(&pool, stalled_at)
        .await
        .into_iter()
        .map(|(_, to)| to)
        .filter(|status| status != "degraded")
        .collect();
    assert_eq!(path, ["down"], "{path:?}");

    agent.stop().await;
    engine.stop().await;
    listener.stop().await;
    running.stop().await.unwrap();
}

/// The harness's own teardown. `sqlx::test` closes the test's pool once the test returns, and
/// an engine pass still running then failed with PoolClosed (in about 1 run of 6 in PR 1.5): a
/// panic in a detached task, which no test saw. The engine itself ends its loops before it
/// closes its pool, and so must the harness. A gate transaction holds the agents table, so a
/// pass is certainly in flight when the loops are told to stop.
#[sqlx::test(migrations = "../../migrations")]
async fn the_engine_loops_end_before_the_test_closes_the_pool(pool: PgPool) {
    let engine = EngineLoops::start(&pool);
    let running = engine.running.clone();
    let gate = hold_a_pass(&pool).await;
    // The gate opens while the stop waits, as a pass in flight finishes on its own.
    let opened = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        gate.commit().await.unwrap();
    });
    tokio::time::timeout(Duration::from_secs(10), engine.stop())
        .await
        .expect("the loops did not stop within 10 s of the gate opening");
    assert!(
        !running.load(Ordering::SeqCst),
        "the engine loops still run after stop: their pass would meet a closed pool"
    );
    opened.await.unwrap();
}

/// Locks the agents table in a transaction and returns once an engine pass waits for it, so
/// a pass is certainly in flight; it goes on when the transaction ends.
async fn hold_a_pass(pool: &PgPool) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut gate = pool.begin().await.unwrap();
    sqlx::query("lock table agents in access exclusive mode")
        .execute(&mut *gate)
        .await
        .unwrap();
    wait_until(
        Duration::from_secs(10),
        "a pass waiting at the gate",
        || async {
            sqlx::query_scalar::<_, i64>(
                "select count(*) from pg_stat_activity
              where datname = current_database() and wait_event_type = 'Lock'",
            )
            .fetch_one(pool)
            .await
            .unwrap()
                > 0
        },
    )
    .await;
    gate
}

/// A test that never reaches [`EngineLoops::stop`], because it failed first or left it out,
/// must not leave the loops running into the pool `sqlx::test` closes once it returns. Dropping
/// them ends them: the gate holds a pass in flight and stays closed, so only cancelling and
/// aborting the task can end it.
#[sqlx::test(migrations = "../../migrations")]
async fn the_engine_loops_end_when_dropped_without_stop(pool: PgPool) {
    let engine = EngineLoops::start(&pool);
    let running = engine.running.clone();
    let gate = hold_a_pass(&pool).await;
    drop(engine);
    wait_until(
        Duration::from_secs(5),
        "the engine loops ending once dropped",
        || async { !running.load(Ordering::SeqCst) },
    )
    .await;
    gate.rollback().await.unwrap();
}

/// The agent listener's own teardown. A held assignments poll is in flight when the listener
/// is told to stop, and the server answers it at shutdown, which reads the pool; when
/// [`AgentListener::stop`] returns, the listener's task, that answer included, has ended.
#[sqlx::test(migrations = "../../migrations")]
async fn the_agent_listener_ends_before_the_test_closes_the_pool(pool: PgPool) {
    seed(&pool, "https://cdn.example.com/live/master.m3u8").await;
    let listener = serve_agent_listener(&pool).await;
    let running = listener.running.clone();
    let plane = HttpControlPlane::new(
        listener.url.clone(),
        AgentToken::parse(&listener.token.clone().into()).unwrap(),
        Duration::from_secs(10),
    )
    .unwrap();
    let agent_id = plane
        .register(&RegisterRequest {
            name: "teardown-agent".to_owned(),
            agent_version: "0.1.0".to_owned(),
            protocol_version: 1,
            capabilities: Registries::builtin().capabilities(),
        })
        .await
        .unwrap()
        .agent_id;
    let first = plane
        .assignments(&PollQuery {
            agent_id,
            version: None,
            clock_offset_ms: Some(0),
            timeout: Duration::from_secs(40),
        })
        .await
        .unwrap();
    // No engine runs, so the set cannot change and the server holds the next poll.
    let held = tokio::spawn(async move {
        plane
            .assignments(&PollQuery {
                agent_id,
                version: Some(first.version),
                clock_offset_ms: Some(0),
                timeout: Duration::from_secs(40),
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!held.is_finished(), "the second poll was not held");
    tokio::time::timeout(Duration::from_secs(10), listener.stop())
        .await
        .unwrap_or_else(|_| panic!("the listener did not stop within 10 s"));
    assert!(
        !running.load(Ordering::SeqCst),
        "the agent listener still runs after stop: a request it serves would meet a closed pool"
    );
    let answer = held.await.unwrap();
    assert!(
        answer.is_ok(),
        "the held poll was not answered at shutdown: {answer:?}"
    );
}

/// The system clock running `ahead` of the server's, as on a host whose clock is wrong.
#[derive(Debug)]
struct SkewedClock {
    ahead: SignedDuration,
}

impl Clock for SkewedClock {
    fn now(&self) -> Timestamp {
        SystemClock.now().checked_add(self.ahead).unwrap()
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_agent_whose_clock_runs_ahead_is_judged_on_the_servers_clock(pool: PgPool) {
    // The clock offset is the agent's clock minus the server's (ADR 0013) and ingestion
    // subtracts it. An agent 40 s ahead stamps its observations 40 s in the future, past the
    // 30 s ingestion takes: only the right sign, end to end, gets them stored, and at the
    // server's time.
    let origin = demo_origin();
    let running = RunningOrigin::start(origin).await.unwrap();
    seed(&pool, &running.media_url("/live/demo/master.m3u8")).await;
    let engine = EngineLoops::start(&pool);
    engine.maintain_partitions().await;
    let listener = serve_agent_listener(&pool).await;
    let (agent, _plane) = start_agent(
        &listener,
        "e2e-agent-ahead",
        Arc::new(SkewedClock {
            ahead: SignedDuration::from_secs(40),
        }),
    );
    wait_until(Duration::from_secs(20), "a stored report", || async {
        sqlx::query_scalar::<_, i64>("select count(*) from probe_polls where endpoint_id = $1")
            .bind(Uuid::from_u128(ENDPOINT))
            .fetch_one(&pool)
            .await
            .unwrap()
            > 0
    })
    .await;
    let agent_id = agent.agent_id().unwrap();
    let offset: Option<i64> =
        sqlx::query_scalar("select clock_offset_ms from agents where id = $1")
            .bind(agent_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let behind: f64 = sqlx::query_scalar(
        "select extract(epoch from now() - last_heard_at)::float8 from endpoint_state
          where endpoint_id = $1",
    )
    .bind(Uuid::from_u128(ENDPOINT))
    .fetch_one(&pool)
    .await
    .unwrap();
    let stats = agent.upload_stats();
    agent.stop().await;
    eprintln!(
        "E2E an agent 40 s ahead: offset reported {offset:?} ms; last heard {behind:.1} s \
         before the server's clock"
    );
    assert!(
        offset.is_some_and(|offset| (39_000..=41_000).contains(&offset)),
        "{offset:?}"
    );
    assert!((-1.0..=5.0).contains(&behind), "last heard {behind} s ago");
    assert_eq!(stats.dropped, 0, "{stats:?}");
    engine.stop().await;
    listener.stop().await;
    running.stop().await.unwrap();
}

/// One observation of endpoint `endpoint`'s `index`th: three reload rounds of one rendition
/// read (how per-playlist rounds come) to each segment sample.
fn observation(report: &mut EndpointReport, index: u64, at: Timestamp) {
    let sequence = 1_000 + index;
    if index % 4 == 3 {
        report.samples.push(Sample {
            rendition: "360p/index.m3u8".to_owned(),
            sequence,
            started_at: at,
            segment_duration: SignedDuration::from_secs(2),
            outcome: SampleOutcome::Downloaded {
                time_to_first_byte: SignedDuration::from_millis(40),
                total: SignedDuration::from_millis(300),
                bytes: 500_000,
            },
            request: None,
        });
        return;
    }
    report.polls.push(Poll {
        ladder: None,
        renditions: vec![RenditionRead {
            rendition: "360p/index.m3u8".to_owned(),
            started_at: at,
            elapsed: SignedDuration::from_millis(20),
            outcome: ReadOutcome::Ok(Snapshot {
                target_duration: SignedDuration::from_secs(2),
                newest_sequence: sequence,
                segment_count: 6,
                newest_segment_duration: SignedDuration::from_secs(2),
                newest_segment_start: None,
                mean_segment_duration: SignedDuration::from_secs(2),
                cadence_spread: None,
                ended: false,
                gaps: None,
                timeline_breaks: Vec::new(),
                timeline_breaks_known_from: sequence - 5,
                spec_warnings: Vec::new(),
                longest_segment_duration: None,
                skipped_segments: None,
            }),
            request: None,
        }],
    });
}

/// What one batch costs the real ingestion over PostgreSQL, by its size and by how many
/// endpoints it reports: the cost model of the uploader's drain test (`tests/uploader.rs` in
/// the agent core). A measurement, not a check: run it with `--run-ignored only` and read
/// what it prints.
#[sqlx::test(migrations = "../../migrations")]
#[ignore = "a measurement: prints what batches cost, asserts nothing about it"]
async fn what_a_batch_costs_ingestion(pool: PgPool) {
    let endpoints: u128 = 50;
    seed_endpoints(&pool, "https://cdn.example.com/live/master.m3u8", endpoints).await;
    let engine = EngineLoops::start(&pool);
    engine.maintain_partitions().await;
    let listener = serve_agent_listener(&pool).await;
    let plane = HttpControlPlane::new(
        listener.url.clone(),
        AgentToken::parse(&listener.token.clone().into()).unwrap(),
        Duration::from_secs(10),
    )
    .unwrap();
    let agent_id = plane
        .register(&RegisterRequest {
            name: "cost-agent".to_owned(),
            agent_version: "0.1.0".to_owned(),
            protocol_version: 1,
            capabilities: Registries::builtin().capabilities(),
        })
        .await
        .unwrap()
        .agent_id;
    let mut assignments = Vec::new();
    for _ in 0..40 {
        let answer = plane
            .assignments(&PollQuery {
                agent_id,
                version: None,
                clock_offset_ms: Some(0),
                timeout: Duration::from_secs(20),
            })
            .await
            .unwrap();
        assignments = answer.assignments.unwrap_or_default();
        if assignments.len() == usize::try_from(endpoints).unwrap() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(assignments.len(), 50, "every endpoint assigned");

    let mut next: u64 = 0;
    for (size, spread) in [
        (200, 50),
        (500, 50),
        (200, 1),
        (500, 1),
        (200, 50),
        (500, 50),
    ] {
        let mut took = Vec::new();
        for _ in 0..12 {
            let at = Timestamp::now();
            let mut reports: Vec<EndpointReport> = assignments
                .iter()
                .take(spread)
                .map(|assignment| EndpointReport {
                    endpoint_id: assignment.endpoint_id,
                    generation: assignment.generation,
                    clock_offset: Some(SignedDuration::ZERO),
                    polls: Vec::new(),
                    samples: Vec::new(),
                })
                .collect();
            for index in 0..size {
                let report = index % spread;
                observation(&mut reports[report], next + (index / spread) as u64, at);
            }
            next += (size / spread) as u64 + 1;
            let batch = ObservationBatch {
                agent_id,
                batch_id: Uuid::now_v7(),
                reports,
            };
            let started = Instant::now();
            let receipt = plane.observations(&batch).await.unwrap();
            took.push(started.elapsed());
            assert_eq!(receipt.stored.len(), spread);
        }
        // The first two warm the pool and the plans.
        let mut kept: Vec<Duration> = took[2..].to_vec();
        kept.sort_unstable();
        eprintln!(
            "{size} observations over {spread} endpoints: median {:.1} ms, slowest {:.1} ms",
            kept[kept.len() / 2].as_secs_f64() * 1_000.0,
            kept[kept.len() - 1].as_secs_f64() * 1_000.0,
        );
    }
    engine.stop().await;
    drop(plane);
    listener.stop().await;
}
