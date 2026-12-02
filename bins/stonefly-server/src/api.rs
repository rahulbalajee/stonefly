//! `stonefly-server api`: the public API, the agent listener and the operations endpoints.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use jiff::SignedDuration;
use secrecy::ExposeSecret;
use stonefly_api::{
    AgentState, AppState, Authenticator, DevAuthenticator, EventHub, EventStreamSettings,
    HttpLimits, LongPoll, OpsState, agent_router, ops_router, router,
};
use stonefly_application::agents::{
    AgentDirectory, AgentService, AgentSettings, AgentTokenService, ProbeTestService,
};
use stonefly_application::alerting::{
    AlertRuleService, MuteService, NotificationChannelService, RouteService, ScheduleService,
};
use stonefly_application::identity::IdentityService;
use stonefly_application::ingest::{IngestService, IngestWindow};
use stonefly_application::monitoring::{
    AuthProfileService, ChannelService, EndpointService, EndpointUrlService, IngestScrubber,
    ProbeProfileService, ProbeSecrets, RecordScrubber,
};
use stonefly_application::ports::{Cipher, Clock, IdGenerator};
use stonefly_application::status::{EventSettings, StatusEvents, StatusService, StatusSettings};
use stonefly_application::system::{SystemClock, UuidV7Generator};
use stonefly_infra_crypto::{RandomSigningSecrets, RandomTokenMinter};
use stonefly_infra_http::Redaction;
use stonefly_infra_postgres::{
    FeedPools, PgAgentRepository, PgAgentTokenRepository, PgAlertRuleRepository,
    PgAuthProfileRepository, PgChannelRepository, PgEndpointRepository, PgIngestStore,
    PgMuteRepository, PgNotificationChannelRepository, PgPool, PgProbeProfileRepository,
    PgProbeTestRepository, PgRouteRepository, PgScheduleRepository, PgStatusFeed, PgStatusStore,
    PgTenantRepository, PgUserRepository, PostgresCheck, connect_feed_lazy, connect_lazy,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::config::{ApiArgs, AuthArg};

pub(crate) async fn run(args: ApiArgs) -> anyhow::Result<()> {
    args.validate().map_err(anyhow::Error::msg)?;
    let cipher = args.secrets.cipher()?;

    let metrics = stonefly_telemetry::install_metrics()?;
    let db_config = args.db.to_config("stonefly-server-api");
    let pool = connect_lazy(args.db.database_url.expose_secret(), &db_config)
        .context("invalid database configuration")?;
    // The event hub's listener and reads stay off the shared pool (ADR 0017).
    let feed_pools = connect_feed_lazy(
        args.db.database_url.expose_secret(),
        &db_config,
        EVENT_HUB_CONNECTIONS,
    )
    .context("invalid database configuration")?;

    let identity = Arc::new(IdentityService::new(
        Arc::new(PgTenantRepository::new(pool.clone())),
        Arc::new(PgUserRepository::new(pool.clone())),
        Arc::new(SystemClock),
        Arc::new(UuidV7Generator),
    ));
    let auth: Arc<dyn Authenticator> = match args.auth {
        AuthArg::Dev => Arc::new(DevAuthenticator::new(
            args.environment.into(),
            identity.clone(),
            args.dev_user.profile()?,
        )?),
    };
    let limits = HttpLimits {
        request_timeout: args.request_timeout,
        body_limit_bytes: usize::try_from(args.body_limit_bytes)
            .context("body limit does not fit this platform")?,
    };
    let shutdown = CancellationToken::new();
    let agent = agent_router(
        agent_state(&pool, cipher.clone(), &args, shutdown.clone())?,
        &HttpLimits {
            // A held poll plus room for the answer.
            request_timeout: args.agent.long_poll_hold() + Duration::from_secs(10),
            body_limit_bytes: usize::try_from(args.agent.agent_body_limit_bytes)
                .context("agent body limit does not fit this platform")?,
        },
    );
    let liveness_timeout = SignedDuration::try_from(args.agent.agent_liveness_timeout)
        .context("liveness timeout out of range")?;
    let state = state(
        &pool,
        feed_pools.clone(),
        identity,
        auth,
        cipher,
        liveness_timeout,
    );
    let events = state.events.clone();
    let api = router(state, &limits);
    let ops_state = OpsState::new(
        vec![Arc::new(PostgresCheck::new(pool.clone()))],
        metrics.clone(),
        args.readiness_timeout,
    );
    let ops = ops_router(ops_state.clone());

    let api_listener = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("cannot listen on {}", args.listen))?;
    let ops_listener = TcpListener::bind(args.ops_listen)
        .await
        .with_context(|| format!("cannot listen on {}", args.ops_listen))?;
    let agent_listener = TcpListener::bind(args.agent.agent_listen)
        .await
        .with_context(|| format!("cannot listen on {}", args.agent.agent_listen))?;
    tracing::info!(
        listen = %args.listen,
        ops_listen = %args.ops_listen,
        agent_listen = %args.agent.agent_listen,
        environment = ?args.environment,
        auth = ?args.auth,
        "serving"
    );

    tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            stonefly_telemetry::shutdown_signal().await;
            ops_state.begin_shutdown();
            shutdown.cancel();
        }
    });
    tokio::spawn(stonefly_telemetry::run_metrics_upkeep(
        metrics,
        shutdown.clone().cancelled_owned(),
    ));
    // The one listening connection of this process; at shutdown it ends every event stream,
    // which the graceful shutdown would otherwise wait on for the whole grace period.
    tokio::spawn(events.run(shutdown.clone().cancelled_owned()));

    let api_server =
        axum::serve(api_listener, api).with_graceful_shutdown(shutdown.clone().cancelled_owned());
    let ops_server =
        axum::serve(ops_listener, ops).with_graceful_shutdown(shutdown.clone().cancelled_owned());
    let agent_server = axum::serve(agent_listener, agent)
        .with_graceful_shutdown(shutdown.clone().cancelled_owned());
    let servers = async {
        tokio::try_join!(
            api_server.into_future(),
            ops_server.into_future(),
            agent_server.into_future()
        )
    };
    let grace = async {
        shutdown.cancelled().await;
        tokio::time::sleep(args.shutdown_grace).await;
    };

    tokio::select! {
        result = servers => { result.context("server stopped with an error")?; }
        () = grace => tracing::warn!(
            grace = ?args.shutdown_grace,
            "shutdown grace period expired with requests still in flight"
        ),
    }

    pool.close().await;
    feed_pools.close().await;
    tracing::info!("stopped");
    Ok(())
}

/// The agent listener's services over PostgreSQL. The only place `ProbeSecrets` is built for a
/// service to use: opened credentials go to agents and nowhere else (the public reads'
/// `RecordScrubber` opens them only to replace them).
fn agent_state(
    pool: &PgPool,
    cipher: Arc<dyn Cipher>,
    api: &ApiArgs,
    shutdown: CancellationToken,
) -> anyhow::Result<AgentState> {
    let args = &api.agent;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ids: Arc<dyn IdGenerator> = Arc::new(UuidV7Generator);
    let agents_repo = Arc::new(PgAgentRepository::new(pool.clone()));
    let secrets = Arc::new(ProbeSecrets::new(
        Arc::new(PgAuthProfileRepository::new(pool.clone())),
        cipher,
    ));
    // Ingestion scrubs what agents report of the same credentials it hands them out with.
    let scrubber = Arc::new(IngestScrubber::new(secrets.clone(), clock.clone()));
    let agents = Arc::new(AgentService::new(
        agents_repo,
        Arc::new(PgProbeTestRepository::new(pool.clone())),
        secrets,
        clock.clone(),
        ids.clone(),
        AgentSettings {
            liveness_timeout: SignedDuration::try_from(args.agent_liveness_timeout)
                .context("liveness timeout out of range")?,
            max_agents_per_token: args.agent_max_per_token,
            ..AgentSettings::default()
        },
    ));
    Ok(AgentState {
        tokens: Arc::new(AgentTokenService::new(
            Arc::new(PgAgentTokenRepository::new(pool.clone())),
            Arc::new(RandomTokenMinter),
            clock.clone(),
            ids.clone(),
        )),
        ingest: Arc::new(
            IngestService::new(
                Arc::new(PgIngestStore::new(pool.clone()).with_connections(
                    nonzero(api.ingest.ingest_connections)?,
                    api.db.db_acquire_timeout,
                )),
                agents.clone(),
                scrubber,
                clock,
                ids,
                IngestWindow::default(),
            )
            .with_batch_concurrency(nonzero(api.ingest.ingest_batch_concurrency)?),
        ),
        agents,
        long_poll: LongPoll {
            hold: args.long_poll_hold(),
            ..LongPoll::default()
        },
        shutdown,
    })
}

/// A count clap already held to at least 1.
fn nonzero(count: u32) -> anyhow::Result<NonZeroUsize> {
    usize::try_from(count)
        .ok()
        .and_then(NonZeroUsize::new)
        .context("a count that must be at least 1 is not")
}

/// How often a quiet listening connection is checked: a connection that died without a word
/// is found within about twice this.
const LISTENER_HEARTBEAT: Duration = Duration::from_secs(10);

/// Connections kept for the event hub's own reads, besides its listener's: one for the
/// changes it hears of and one for a catch-up, which can overlap.
const EVENT_HUB_CONNECTIONS: u32 = 2;

/// The public API's services over PostgreSQL.
fn state(
    pool: &PgPool,
    feed_pools: FeedPools,
    identity: Arc<IdentityService>,
    auth: Arc<dyn Authenticator>,
    cipher: Arc<dyn Cipher>,
    liveness_timeout: SignedDuration,
) -> AppState {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ids: Arc<dyn IdGenerator> = Arc::new(UuidV7Generator);
    let scrubber = Arc::new(RecordScrubber::new(
        Arc::new(PgAuthProfileRepository::new(pool.clone())),
        cipher.clone(),
    ));
    let events = Arc::new(StatusEvents::new(
        Arc::new(PgStatusFeed::with_pools(
            pool.clone(),
            feed_pools,
            LISTENER_HEARTBEAT,
        )),
        clock.clone(),
        EventSettings::default(),
    ));
    AppState {
        identity,
        auth,
        channels: Arc::new(ChannelService::new(
            Arc::new(PgChannelRepository::new(pool.clone())),
            clock.clone(),
            ids.clone(),
        )),
        endpoints: Arc::new(EndpointService::new(
            Arc::new(PgEndpointRepository::new(pool.clone())),
            clock.clone(),
            ids.clone(),
        )),
        // The agents' record redaction (every query value hidden, which also covers any name a
        // credential sets): a fill must redact back to what they recorded.
        endpoint_urls: Arc::new(EndpointUrlService::new(
            Arc::new(PgEndpointRepository::new(pool.clone())),
            Arc::new(PgAuthProfileRepository::new(pool.clone())),
            Arc::new(Redaction::new()),
        )),
        auth_profiles: Arc::new(AuthProfileService::new(
            Arc::new(PgAuthProfileRepository::new(pool.clone())),
            cipher.clone(),
            clock.clone(),
            ids.clone(),
        )),
        probe_profiles: Arc::new(ProbeProfileService::new(Arc::new(
            PgProbeProfileRepository::new(pool.clone()),
        ))),
        status: Arc::new(StatusService::new(
            Arc::new(PgStatusStore::new(pool.clone())),
            scrubber.clone(),
            clock.clone(),
            StatusSettings::default(),
        )),
        events: EventHub::new(events, EventStreamSettings::default()),
        agents: Arc::new(AgentDirectory::new(
            Arc::new(PgAgentRepository::new(pool.clone())),
            clock.clone(),
            liveness_timeout,
        )),
        alert_rules: Arc::new(AlertRuleService::new(
            Arc::new(PgAlertRuleRepository::new(pool.clone())),
            clock.clone(),
            ids.clone(),
        )),
        mutes: Arc::new(MuteService::new(
            Arc::new(PgMuteRepository::new(pool.clone())),
            clock.clone(),
            ids.clone(),
        )),
        schedules: Arc::new(ScheduleService::new(
            Arc::new(PgScheduleRepository::new(pool.clone())),
            clock.clone(),
            ids.clone(),
        )),
        notification_channels: Arc::new(NotificationChannelService::new(
            Arc::new(PgNotificationChannelRepository::new(pool.clone())),
            cipher,
            Arc::new(RandomSigningSecrets),
            clock.clone(),
            ids.clone(),
        )),
        notification_routes: Arc::new(RouteService::new(
            Arc::new(PgRouteRepository::new(pool.clone())),
            clock.clone(),
            ids.clone(),
        )),
        probe_tests: Arc::new(ProbeTestService::new(
            Arc::new(PgProbeTestRepository::new(pool.clone())),
            scrubber,
            clock,
            ids,
            ProbeTestService::DEFAULT_TTL,
        )),
    }
}
