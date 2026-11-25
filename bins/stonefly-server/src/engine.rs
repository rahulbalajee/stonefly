//! `stonefly-server engine`: the time-driven work (master plan 4.2, phase plan 4.5).
//!
//! Each loop is a supervised task: it runs its turn on a fixed period, a failed or panicking
//! turn is counted and retried with backoff, and every turn's duration is a metric. Two
//! replicas run side by side without leader election; the stores make each turn safe to run
//! twice (advisory locks for fleet-wide turns, `SKIP LOCKED` for row-by-row ones).

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use jiff::SignedDuration;
use secrecy::ExposeSecret;
use stonefly_api::{OpsState, ops_router};
use stonefly_application::AppError;
use stonefly_application::engine::{EngineService, EngineSettings, EngineStores, RetentionPlan};
use stonefly_application::system::{SystemClock, UuidV7Generator};
use stonefly_infra_postgres::{
    PARTITION_LOCK_TIMEOUT, PgEngineStore, PgProbeTestRepository, PostgresCheck, connect_lazy,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::config::EngineArgs;

/// The loops and their periods (phase plan 4.5).
const REBALANCE_EVERY: Duration = Duration::from_secs(2);
const STALENESS_EVERY: Duration = Duration::from_secs(2);
const ROLLUP_EVERY: Duration = Duration::from_secs(30);
const PARTITIONS_EVERY: Duration = Duration::from_secs(3600);
const PROBE_TESTS_EVERY: Duration = Duration::from_secs(10);

/// The longest a failing loop waits before trying again.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

pub(crate) async fn run(args: EngineArgs) -> anyhow::Result<()> {
    let metrics = stonefly_telemetry::install_metrics()?;
    let pool = connect_lazy(
        args.db.database_url.expose_secret(),
        &args.db.to_config("stonefly-server-engine"),
    )
    .context("invalid database configuration")?;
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
        EngineSettings {
            liveness_timeout: SignedDuration::try_from(args.agent_liveness_timeout)
                .context("liveness timeout out of range")?,
            ..EngineSettings::default()
        },
        RetentionPlan::default(),
    ));

    let ops_state = OpsState::new(
        vec![Arc::new(PostgresCheck::new(pool.clone()))],
        metrics.clone(),
        args.readiness_timeout,
    );
    let ops_listener = TcpListener::bind(args.ops_listen)
        .await
        .with_context(|| format!("cannot listen on {}", args.ops_listen))?;
    tracing::info!(ops_listen = %args.ops_listen, "engine running");

    let shutdown = CancellationToken::new();
    tokio::spawn({
        let shutdown = shutdown.clone();
        let ops_state = ops_state.clone();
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

    let loops = [
        tokio::spawn(supervise(
            "partitions",
            PARTITIONS_EVERY,
            shutdown.clone(),
            {
                let engine = engine.clone();
                move || {
                    let engine = engine.clone();
                    async move {
                        if let Some(done) = engine.maintain_partitions().await? {
                            if !done.created.is_empty() || !done.dropped.is_empty() {
                                tracing::info!(created = ?done.created, dropped = ?done.dropped, "partitions maintained");
                            }
                            // Partitions exist three days ahead, so a create can wait some
                            // passes; one deferred pass after pass means a reader or a lock
                            // that never lets go.
                            if !done.deferred.is_empty() {
                                tracing::warn!(
                                    deferred = ?done.deferred,
                                    lock_timeout = ?PARTITION_LOCK_TIMEOUT,
                                    "partition upkeep left steps for its next pass: a lock was not granted in time"
                                );
                            }
                        }
                        Ok(())
                    }
                }
            },
        )),
        tokio::spawn(supervise("rebalance", REBALANCE_EVERY, shutdown.clone(), {
            let engine = engine.clone();
            move || {
                let engine = engine.clone();
                async move {
                    if let Some(done) = engine.rebalance().await? {
                        if done.moved > 0 {
                            tracing::info!(
                                moved = done.moved,
                                unassigned = done.unassigned,
                                live_agents = done.live_agents,
                                "assignments changed"
                            );
                        }
                        if done.forgotten > 0 {
                            tracing::info!(
                                forgotten = done.forgotten,
                                "agents dead past the retention forgotten"
                            );
                        }
                    }
                    Ok(())
                }
            }
        })),
        tokio::spawn(supervise("staleness", STALENESS_EVERY, shutdown.clone(), {
            let engine = engine.clone();
            move || {
                let engine = engine.clone();
                async move {
                    let done = engine.expire_stale().await?;
                    for reset in &done.memory_resets {
                        stonefly_api::record_memory_reset(reset, "staleness");
                    }
                    if done.changed > 0 {
                        tracing::info!(
                            changed = done.changed,
                            "endpoints turned unknown: reports stopped"
                        );
                    }
                    Ok(())
                }
            }
        })),
        tokio::spawn(supervise("rollups", ROLLUP_EVERY, shutdown.clone(), {
            let engine = engine.clone();
            move || {
                let engine = engine.clone();
                async move {
                    engine.roll_up().await?;
                    Ok(())
                }
            }
        })),
        tokio::spawn(supervise(
            "probe_tests",
            PROBE_TESTS_EVERY,
            shutdown.clone(),
            {
                let engine = engine.clone();
                move || {
                    let engine = engine.clone();
                    async move {
                        engine.expire_probe_tests().await?;
                        Ok(())
                    }
                }
            },
        )),
    ];

    let ops_server = axum::serve(ops_listener, ops_router(ops_state))
        .with_graceful_shutdown(shutdown.clone().cancelled_owned());
    let work = async {
        let served = ops_server.await;
        for task in loops {
            if let Err(err) = task.await {
                tracing::error!(error = %err, "an engine loop ended abnormally");
            }
        }
        served
    };
    let grace = async {
        shutdown.cancelled().await;
        tokio::time::sleep(args.shutdown_grace).await;
    };
    tokio::select! {
        result = work => { result.context("ops server stopped with an error")?; }
        () = grace => tracing::warn!(
            grace = ?args.shutdown_grace,
            "shutdown grace period expired with a loop still running"
        ),
    }
    pool.close().await;
    tracing::info!("stopped");
    Ok(())
}

/// Runs `turn` every `every` until `shutdown`. A turn that fails or panics is counted and
/// retried after a backoff that doubles up to [`MAX_BACKOFF`], then the period resumes. Each
/// turn runs as its own task, so a panic ends the turn, never the loop.
pub(crate) async fn supervise<F, Fut>(
    name: &'static str,
    every: Duration,
    shutdown: CancellationToken,
    turn: F,
) where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), AppError>> + Send + 'static,
{
    let mut backoff = every.min(Duration::from_secs(1));
    loop {
        let started = Instant::now();
        let outcome = tokio::spawn(turn()).await;
        let elapsed = started.elapsed();
        metrics::histogram!("stonefly_engine_loop_duration_seconds", "loop" => name)
            .record(elapsed.as_secs_f64());
        let wait = match outcome {
            Ok(Ok(())) => {
                backoff = every.min(Duration::from_secs(1));
                every.saturating_sub(elapsed)
            }
            Ok(Err(err)) => {
                metrics::counter!("stonefly_engine_loop_failures_total", "loop" => name)
                    .increment(1);
                tracing::warn!(engine_loop = name, error = %err, retry_in = ?backoff, "engine loop turn failed");
                next_backoff(&mut backoff)
            }
            Err(err) => {
                metrics::counter!("stonefly_engine_loop_failures_total", "loop" => name)
                    .increment(1);
                tracing::error!(engine_loop = name, error = %err, retry_in = ?backoff, "engine loop turn panicked");
                next_backoff(&mut backoff)
            }
        };
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = tokio::time::sleep(wait) => {}
        }
    }
}

/// The current backoff, doubling the next one up to the cap.
fn next_backoff(backoff: &mut Duration) -> Duration {
    let current = *backoff;
    *backoff = (*backoff * 2).min(MAX_BACKOFF);
    current
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

    use std::sync::atomic::{AtomicU32, Ordering};

    use stonefly_application::ports::RepoError;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_failing_or_panicking_turn_is_retried_with_backoff_and_the_loop_survives() {
        let turns = Arc::new(AtomicU32::new(0));
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(supervise(
            "test",
            Duration::from_secs(10),
            shutdown.clone(),
            {
                let turns = turns.clone();
                move || {
                    let n = turns.fetch_add(1, Ordering::SeqCst);
                    async move {
                        match n {
                            0 => Err(AppError::Unavailable(RepoError::Unavailable("down".into()))),
                            1 => panic!("a bug in one turn"),
                            _ => Ok(()),
                        }
                    }
                }
            },
        ));
        // Turn 1 fails at 0 s, turn 2 panics after a 1 s backoff, turn 3 runs after 2 s more,
        // then the 10 s period resumes.
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert_eq!(turns.load(Ordering::SeqCst), 3);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(turns.load(Ordering::SeqCst), 4);
        shutdown.cancel();
        task.await.unwrap();
    }

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let mut backoff = Duration::from_secs(1);
        let waits: Vec<_> = (0..7).map(|_| next_backoff(&mut backoff)).collect();
        assert_eq!(
            waits.iter().map(Duration::as_secs).collect::<Vec<_>>(),
            [1, 2, 4, 8, 16, 30, 30]
        );
    }
}
