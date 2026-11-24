//! `stonefly-server api`: the public API and the operations endpoints.

use std::sync::Arc;

use anyhow::Context;
use secrecy::ExposeSecret;
use stonefly_api::{
    AppState, Authenticator, DevAuthenticator, HttpLimits, OpsState, ops_router, router,
};
use stonefly_application::identity::IdentityService;
use stonefly_application::monitoring::{
    AuthProfileService, ChannelService, EndpointService, ProbeProfileService,
};
use stonefly_application::ports::{Cipher, Clock, IdGenerator};
use stonefly_application::system::{SystemClock, UuidV7Generator};
use stonefly_infra_crypto::UnconfiguredCipher;
use stonefly_infra_postgres::{
    PgAuthProfileRepository, PgChannelRepository, PgEndpointRepository, PgPool,
    PgProbeProfileRepository, PgTenantRepository, PgUserRepository, PostgresCheck, connect_lazy,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::config::{ApiArgs, AuthArg};

pub(crate) async fn run(args: ApiArgs) -> anyhow::Result<()> {
    args.validate().map_err(anyhow::Error::msg)?;

    let metrics = stonefly_telemetry::install_metrics()?;
    let pool = connect_lazy(
        args.db.database_url.expose_secret(),
        &args.db.to_config("stonefly-server-api"),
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
    let cipher: Arc<dyn Cipher> = Arc::new(UnconfiguredCipher);
    let api = router(state(&pool, identity, auth, cipher), &limits);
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
    tracing::info!(
        listen = %args.listen,
        ops_listen = %args.ops_listen,
        environment = ?args.environment,
        auth = ?args.auth,
        "serving"
    );

    let shutdown = CancellationToken::new();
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

    let api_server =
        axum::serve(api_listener, api).with_graceful_shutdown(shutdown.clone().cancelled_owned());
    let ops_server =
        axum::serve(ops_listener, ops).with_graceful_shutdown(shutdown.clone().cancelled_owned());
    let servers = async { tokio::try_join!(api_server.into_future(), ops_server.into_future()) };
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
    tracing::info!("stopped");
    Ok(())
}

/// The public API's services over PostgreSQL.
fn state(
    pool: &PgPool,
    identity: Arc<IdentityService>,
    auth: Arc<dyn Authenticator>,
    cipher: Arc<dyn Cipher>,
) -> AppState {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ids: Arc<dyn IdGenerator> = Arc::new(UuidV7Generator);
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
        auth_profiles: Arc::new(AuthProfileService::new(
            Arc::new(PgAuthProfileRepository::new(pool.clone())),
            cipher,
            clock,
            ids,
        )),
        probe_profiles: Arc::new(ProbeProfileService::new(Arc::new(
            PgProbeProfileRepository::new(pool.clone()),
        ))),
    }
}
