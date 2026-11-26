//! `stonefly-agent`: the probe agent binary. This file is the composition root: it parses
//! configuration, installs telemetry and wires the real adapters (the hardened fetcher, the
//! control-plane client) into the agent of `stonefly-agent-core`. No probing logic.

mod config;
mod ops;

use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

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

/// How much longer than the shutdown grace the binary waits for the agent to stop. The agent
/// ends every stage of its stop by the grace itself, its deregistration in the last 3 s of it
/// (`AgentSettings::shutdown_grace`), so this only catches an overrun: a stage that does not
/// end when aborted, a starved runtime. It must be longer than the grace, not equal to it: the
/// agent's grace starts when its stop begins, after a bound started here, so a bound of exactly
/// the grace ends first and drops a deregistration that is still retrying, unlogged and
/// uncounted. Two seconds cover any scheduling delay and leave the pod room: the chart gives
/// it 20 s (`agent.terminationGracePeriodSeconds`) for a 10 s grace
/// (`agent.shutdownGraceSeconds`), and 10 s + 2 s = 12 s leaves 8 s for the operations server
/// to close and the process to exit before the kubelet kills it. A chart must keep the
/// termination grace above the shutdown grace plus these 2 s.
const STOP_OVERRUN: Duration = Duration::from_secs(2);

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
    // operations port stays up while the agent stops.
    let stopped = stop_within(agent.stop(), cli.shutdown_grace).await;
    shutdown.cancel();
    match ops.await {
        Ok(result) => result.context("the operations server stopped with an error")?,
        Err(error) => anyhow::bail!("the operations server failed: {error}"),
    }
    if let Some(why) = failed {
        anyhow::bail!("the agent failed: {why}");
    }
    match stopped {
        Ok(None) => {}
        Ok(Some(why)) => anyhow::bail!("the agent failed: {why}"),
        Err(cut_short) => anyhow::bail!(cut_short),
    }
    tracing::info!("stopped");
    Ok(())
}

/// Waits for the agent's `stop` for its shutdown `grace` and [`STOP_OVERRUN`] more. `Ok` with
/// why the agent failed, if it did; `Err` when the stop was cut short, which is logged, counted
/// as a deregistration cut short (it had not ended, or the stop would have) and fails the
/// process, so the orchestrator sees an unclean stop instead of an exit 0.
async fn stop_within(
    stop: impl Future<Output = Option<String>>,
    grace: Duration,
) -> Result<Option<String>, String> {
    let bound = grace.saturating_add(STOP_OVERRUN);
    if let Ok(failure) = tokio::time::timeout(bound, stop).await {
        return Ok(failure);
    }
    tracing::error!(
        grace = ?grace,
        bound = ?bound,
        "the agent did not stop within its shutdown grace: it may not have deregistered, and \
         then its endpoints move one liveness timeout after its last request"
    );
    metrics::counter!("stonefly_agent_deregistrations_total", "outcome" => "cut_short")
        .increment(1);
    Err(format!(
        "the agent did not stop within {bound:?}, its shutdown grace and {STOP_OVERRUN:?} more"
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic, reason = "tests")]

    use metrics_exporter_prometheus::PrometheusBuilder;

    use super::*;

    const GRACE: Duration = Duration::from_secs(10);

    /// A stop that ends `after` it was asked for, with `failure`.
    async fn stop_after(after: Duration, failure: Option<String>) -> Option<String> {
        tokio::time::sleep(after).await;
        failure
    }

    /// The agent's grace starts when its stop begins, a moment after the bound here: a stop
    /// that uses the whole of it (a deregistration retried to its deadline) ends that moment
    /// after the grace, and must not be cut.
    #[tokio::test(start_paused = true)]
    async fn a_stop_that_uses_its_whole_grace_is_not_cut_short() {
        let started = tokio::time::Instant::now();
        let late = GRACE + Duration::from_millis(5);
        assert_eq!(stop_within(stop_after(late, None), GRACE).await, Ok(None));
        let failed = stop_within(
            stop_after(late, Some("the uploader ended".to_owned())),
            GRACE,
        );
        assert_eq!(failed.await, Ok(Some("the uploader ended".to_owned())));
        assert_eq!(started.elapsed(), late * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_that_overruns_is_cut_short_logged_counted_and_failed() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _local = metrics::set_default_local_recorder(&recorder);
        let started = tokio::time::Instant::now();
        let stopped = stop_within(std::future::pending::<Option<String>>(), GRACE).await;
        assert_eq!(started.elapsed(), GRACE + STOP_OVERRUN);
        let Err(why) = stopped else {
            panic!("a stop that never ends was not cut short");
        };
        assert!(why.contains("did not stop within 12s"), "{why}");
        let rendered = handle.render();
        assert!(
            rendered.contains("stonefly_agent_deregistrations_total{outcome=\"cut_short\"} 1"),
            "{rendered}"
        );
    }
}
