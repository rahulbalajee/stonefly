//! `stonefly-agent`: the probe agent binary. This file is the composition root: it parses
//! configuration, installs telemetry and wires the real adapters (the hardened fetcher, the
//! control-plane client) into the agent of `stonefly-agent-core`. No probing logic.

mod config;
mod ops;

use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use stonefly_agent_core::agent::{Agent, AgentParts, AgentSettings};
use stonefly_agent_core::control::HttpControlPlane;
use stonefly_agent_core::registry::Registries;
use stonefly_agent_core::session::SessionSettings;
use stonefly_agent_core::uploader::UploaderSettings;
use stonefly_application::system::SystemClock;
use stonefly_infra_http::Fetcher;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::config::{Cli, plain_http_warning};
use crate::ops::{OpsState, ops_router};

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Source revision the binary was built from. The container build sets it; local builds say
/// `dev`.
const REVISION: &str = match option_env!("STONEFLY_BUILD_REVISION") {
    Some(revision) => revision,
    None => "dev",
};

fn main() -> ExitCode {
    let cli = Cli::parse();

    if let Err(err) = stonefly_telemetry::init_logging(&cli.log.to_config()) {
        // Logging is not up yet, so stderr is the only channel left.
        let _ = writeln!(std::io::stderr(), "stonefly-agent: {err}");
        return ExitCode::from(2);
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(error = %err, "cannot start the async runtime");
            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = format!("{err:#}"), "exiting with an error");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    cli.validate().map_err(anyhow::Error::msg)?;
    let token = cli.agent_token()?;
    let policy = cli.address_policy()?;
    let name = cli.agent_name();
    // No agent id yet: the server mints it at registration, which logs it.
    tracing::info!(
        service = "stonefly-agent",
        version = VERSION,
        revision = REVISION,
        name,
        control_plane = %cli.control_plane_url,
        "starting"
    );
    if let Some(warning) = plain_http_warning(&cli.control_plane_url) {
        tracing::warn!("{warning}");
    }
    // ADR 0016: the lists that widen or narrow the fetch policy are logged at start.
    tracing::info!(
        allowed = ?policy.allowed(),
        denied = ?policy.denied(),
        nat64_prefixes = ?policy.nat64_prefixes().iter().map(|prefix| prefix.network()).collect::<Vec<_>>(),
        "outbound fetch policy"
    );

    let metrics = stonefly_telemetry::install_metrics()?;
    let clock = Arc::new(SystemClock);
    let fetcher = Fetcher::builder(policy)
        .clock(clock.clone())
        .build()
        .context("cannot build the stream fetcher")?;
    let plane = HttpControlPlane::new(cli.control_plane_url.clone(), token, cli.request_timeout)
        .context("cannot build the control-plane client")?;
    let settings = AgentSettings {
        sessions: SessionSettings {
            max_renditions: usize::try_from(cli.max_renditions)
                .context("max renditions too large")?,
            ..SessionSettings::default()
        },
        uploader: UploaderSettings {
            max_buffered: usize::try_from(cli.upload_buffer).context("upload buffer too large")?,
            max_buffered_bytes: usize::try_from(cli.upload_buffer_bytes)
                .context("upload buffer bytes too large")?,
            ..UploaderSettings::default()
        },
        probe_tests_at_once: usize::try_from(cli.probe_tests_at_once)
            .context("probe tests at once too large")?,
        playlist_fetches_at_once: usize::try_from(cli.playlist_fetches_at_once)
            .context("playlist fetches at once too large")?,
        poll_timeout: cli.poll_timeout,
        shutdown_grace: cli.shutdown_grace,
        ..AgentSettings::default()
    };

    let ops_listener = TcpListener::bind(cli.ops_listen)
        .await
        .with_context(|| format!("cannot listen on {}", cli.ops_listen))?;
    let agent = Agent::start(AgentParts {
        name,
        plane: Arc::new(plane),
        http: Arc::new(fetcher),
        clock,
        registries: Arc::new(Registries::builtin()),
        settings,
    });
    tracing::info!(ops_listen = %cli.ops_listen, "serving operations endpoints");

    let shutdown = CancellationToken::new();
    tokio::spawn(stonefly_telemetry::run_metrics_upkeep(
        metrics.clone(),
        shutdown.clone().cancelled_owned(),
    ));
    let ops = axum::serve(
        ops_listener,
        ops_router(OpsState {
            health: agent.health(),
            metrics: Some(metrics),
        }),
    )
    .with_graceful_shutdown(shutdown.clone().cancelled_owned());
    let ops = tokio::spawn(ops.into_future());

    // A part of the agent ending on its own leaves a process that looks healthy and does
    // nothing: it stops as on a signal, and exits as failed so that it is restarted.
    let failed = tokio::select! {
        () = stonefly_telemetry::shutdown_signal() => {
            tracing::info!("shutdown signal: stopping the agent");
            None
        }
        why = agent.failed() => {
            tracing::error!(reason = %why, "the agent failed: stopping it");
            Some(why)
        }
    };
    // `/readyz` turns not ready at once (and `/livez` fails when the agent failed); the
    // operations port stays up while the agent stops. The agent fits every stage of its stop,
    // deregistration included, within the grace itself; this bounds the whole stop should one
    // overrun.
    let stopped = match tokio::time::timeout(cli.shutdown_grace, agent.stop()).await {
        Ok(failure) => failure,
        Err(_) => {
            tracing::warn!(
                grace = ?cli.shutdown_grace,
                "the agent did not stop within the shutdown grace period"
            );
            None
        }
    };
    shutdown.cancel();
    match ops.await {
        Ok(result) => result.context("the operations server stopped with an error")?,
        Err(error) => anyhow::bail!("the operations server failed: {error}"),
    }
    if let Some(why) = failed.or(stopped) {
        anyhow::bail!("the agent failed: {why}");
    }
    tracing::info!("stopped");
    Ok(())
}
