//! `stonefly-server migrate`: apply pending migrations and exit. Runs as a Kubernetes Job before
//! every rollout, so it waits for the database instead of failing on the first refusal.

use std::time::Duration;

use anyhow::Context;
use secrecy::ExposeSecret;
use stonefly_application::ports::DependencyCheck;
use stonefly_infra_postgres::{MIGRATOR, PostgresCheck, connect_lazy};
use tokio::time::Instant;

use crate::config::MigrateArgs;

const RETRY_EVERY: Duration = Duration::from_secs(2);

pub(crate) async fn run(args: MigrateArgs) -> anyhow::Result<()> {
    let pool = connect_lazy(
        args.db.database_url.expose_secret(),
        &args.db.to_config("stonefly-server-migrate"),
    )
    .context("invalid database configuration")?;

    let check = PostgresCheck::new(pool.clone());
    let deadline = Instant::now() + args.wait;
    loop {
        match check.check().await {
            Ok(()) => break,
            Err(err) if Instant::now() + RETRY_EVERY < deadline => {
                tracing::warn!(error = %err, retry_in = ?RETRY_EVERY, "database not reachable yet");
                tokio::time::sleep(RETRY_EVERY).await;
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("database not reachable within {:?}", args.wait));
            }
        }
    }

    stonefly_infra_postgres::migrate(&pool)
        .await
        .context("migration failed")?;
    let latest = MIGRATOR.iter().map(|m| m.version).max().unwrap_or(0);
    tracing::info!(schema_version = latest, "database schema is up to date");
    pool.close().await;
    Ok(())
}
