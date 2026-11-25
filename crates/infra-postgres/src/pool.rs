use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::pool::PoolConnectionMetadata;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection, PgConnection, PgPool};
use stonefly_application::ports::{DependencyCheck, RepoError};

use crate::error::map_sqlx;
use crate::feed::FeedPools;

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

/// A pooled connection idle at least this long is checked with a round trip before it is handed
/// out; one used more recently is handed out as it is.
///
/// sqlx checks every connection it hands out by default, which costs a round trip each time:
/// one of every five an ingestion report needs. A connection that was in use a moment ago is
/// alive unless the server went away in that moment, and then the statement fails as it would
/// have a moment later, and its caller retries (an agent sends its batch again, an operator's
/// request answers 503). The check stays for the connections it is for: those left idle long
/// enough for a server restart, a failover or a dropped idle link to have closed them.
pub const POOL_IDLE_CHECK_AFTER: Duration = Duration::from_secs(1);

/// Whether a connection idle for `idle_for` must be checked before it is handed out
/// ([`POOL_IDLE_CHECK_AFTER`]).
pub fn needs_check(idle_for: Duration) -> bool {
    idle_for >= POOL_IDLE_CHECK_AFTER
}

/// Checks a connection that sat idle with a round trip, as sqlx's `test_before_acquire` would;
/// a connection that fails it is closed, and the pool opens or picks another.
#[allow(
    clippy::needless_pass_by_value,
    reason = "sqlx's before_acquire callback hands the metadata over by value"
)]
fn check_if_idle(
    conn: &mut PgConnection,
    metadata: PoolConnectionMetadata,
) -> Pin<Box<dyn Future<Output = Result<bool, sqlx::Error>> + Send + '_>> {
    Box::pin(async move {
        if needs_check(metadata.idle_for) {
            conn.ping().await?;
        }
        Ok(true)
    })
}

/// How every connection of the process connects: where, under which name, and with the
/// statement timeout.
fn connect_options(url: &str, config: &DbConfig) -> Result<PgConnectOptions, sqlx::Error> {
    let statement_timeout_ms = statement_timeout_millis(config.statement_timeout)?.to_string();
    Ok(PgConnectOptions::from_str(url)?
        .application_name(&config.application_name)
        .options([("statement_timeout", statement_timeout_ms.as_str())]))
}

/// Builds the pool without connecting. The process starts (and reports itself not ready)
/// even while the database is down; connections are opened on first use.
pub fn connect_lazy(url: &str, config: &DbConfig) -> Result<PgPool, sqlx::Error> {
    Ok(PgPoolOptions::new()
        .max_connections(config.max_connections)
        .min_connections(0)
        .acquire_timeout(config.acquire_timeout)
        .idle_timeout(Some(Duration::from_secs(600)))
        .max_lifetime(Some(Duration::from_secs(1800)))
        .test_before_acquire(false)
        .before_acquire(check_if_idle)
        .connect_lazy_with(connect_options(url, config)?))
}

/// The event hub's own connections, outside the pool of `config` (ADR 0017): one for the
/// listener and `hub_connections` for the hub's reads, so the process opens up to
/// `max_connections + 1 + hub_connections`. Built without connecting, like [`connect_lazy`].
pub fn connect_feed_lazy(
    url: &str,
    config: &DbConfig,
    hub_connections: u32,
) -> Result<FeedPools, sqlx::Error> {
    Ok(feed_pools(
        &connect_options(url, config)?,
        config,
        hub_connections,
    ))
}

/// [`connect_feed_lazy`] from connection options.
pub fn feed_pools(
    options: &PgConnectOptions,
    config: &DbConfig,
    hub_connections: u32,
) -> FeedPools {
    let named = |suffix: &str| {
        options
            .clone()
            .application_name(&format!("{}-{suffix}", config.application_name))
    };
    FeedPools {
        // Held for as long as the listener listens, so neither an idle timeout nor a lifetime
        // applies; a listener that fails gives it back and the next one opens a fresh one.
        listener: PgPoolOptions::new()
            .max_connections(1)
            .min_connections(0)
            .acquire_timeout(config.acquire_timeout)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_lazy_with(named("listener")),
        hub: PgPoolOptions::new()
            .max_connections(hub_connections.max(1))
            .min_connections(0)
            .acquire_timeout(config.acquire_timeout)
            .idle_timeout(Some(Duration::from_secs(600)))
            .max_lifetime(Some(Duration::from_secs(1800)))
            .connect_lazy_with(named("events")),
    }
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
