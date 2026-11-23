use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use stonefly_application::ports::{DependencyCheck, RepoError};

use crate::error::map_sqlx;

/// Connection pool settings. Every limit has a timeout so a slow database degrades requests
/// instead of hanging them.
#[derive(Debug, Clone)]
pub struct DbConfig {
    pub max_connections: u32,
    /// How long a request waits for a free connection before failing.
    pub acquire_timeout: Duration,
    /// Server-side cap on any single statement.
    pub statement_timeout: Duration,
    /// Shown in `pg_stat_activity`, so a DBA can tell which process holds a connection.
    pub application_name: String,
}

/// PostgreSQL's largest `statement_timeout`, in milliseconds (an `int` setting).
const MAX_STATEMENT_TIMEOUT_MS: u128 = i32::MAX as u128;

/// The `statement_timeout` value to send, in whole milliseconds.
///
/// PostgreSQL reads 0 as "no limit", so a positive duration must never become 0: anything
/// with a fractional millisecond rounds up. Values above PostgreSQL's maximum are refused
/// here, at startup, instead of failing every connection later.
pub fn statement_timeout_millis(timeout: Duration) -> Result<u128, sqlx::Error> {
    if timeout.is_zero() {
        return Err(sqlx::Error::Configuration(
            "statement timeout must be greater than zero; PostgreSQL reads 0 as no limit".into(),
        ));
    }
    let millis = timeout.as_nanos().div_ceil(1_000_000);
    if millis > MAX_STATEMENT_TIMEOUT_MS {
        return Err(sqlx::Error::Configuration(
            format!(
                "statement timeout {timeout:?} exceeds PostgreSQL's maximum of \
                 {MAX_STATEMENT_TIMEOUT_MS} ms (about 24.8 days)"
            )
            .into(),
        ));
    }
    Ok(millis)
}

/// Builds the pool without connecting. The process starts (and reports itself not ready)
/// even while the database is down; connections are opened on first use.
pub fn connect_lazy(url: &str, config: &DbConfig) -> Result<PgPool, sqlx::Error> {
    let statement_timeout_ms = statement_timeout_millis(config.statement_timeout)?.to_string();
    let options = PgConnectOptions::from_str(url)?
        .application_name(&config.application_name)
        .options([("statement_timeout", statement_timeout_ms.as_str())]);
    Ok(PgPoolOptions::new()
        .max_connections(config.max_connections)
        .min_connections(0)
        .acquire_timeout(config.acquire_timeout)
        .idle_timeout(Some(Duration::from_secs(600)))
        .max_lifetime(Some(Duration::from_secs(1800)))
        .connect_lazy_with(options))
}

/// Readiness check: the pool can hand out a connection and run a trivial query.
#[derive(Debug, Clone)]
pub struct PostgresCheck {
    pool: PgPool,
}

impl PostgresCheck {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl DependencyCheck for PostgresCheck {
    fn name(&self) -> &'static str {
        "postgres"
    }

    async fn check(&self) -> Result<(), RepoError> {
        sqlx::query("select 1")
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(map_sqlx)
    }
}
