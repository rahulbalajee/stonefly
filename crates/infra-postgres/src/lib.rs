//! PostgreSQL adapters: the connection pool, embedded migrations and the repositories that
//! implement the application ports.
//!
//! Queries are checked against the schema at compile time (`sqlx::query!`). The workspace
//! builds offline from the committed `.sqlx` metadata; `just sqlx-prepare` refreshes it after
//! a query or migration changes.

mod agents;
mod alert_rules;
mod audit;
mod auth_profiles;
mod channel_changes;
mod channels;
mod endpoints;
mod engine;
mod error;
mod feed;
mod ingest;
mod mutes;
mod notification_channels;
mod notification_routes;
mod pool;
mod probe_profiles;
mod probe_tests;
mod rows;
mod schedules;
mod state;
mod status;
mod tenants;
mod users;

pub use agents::{PgAgentRepository, PgAgentTokenRepository};
pub use alert_rules::PgAlertRuleRepository;
pub use auth_profiles::PgAuthProfileRepository;
pub use channels::PgChannelRepository;
pub use endpoints::PgEndpointRepository;
pub use engine::{MAX_PASS_ADVANCE, PARTITION_LOCK_TIMEOUT, PgEngineStore};
pub use feed::{FeedPools, PgStatusFeed};
pub use ingest::PgIngestStore;
pub use mutes::PgMuteRepository;
pub use notification_channels::PgNotificationChannelRepository;
pub use notification_routes::PgRouteRepository;
pub use pool::{
    DbConfig, POOL_IDLE_CHECK_AFTER, PostgresCheck, connect_feed_lazy, connect_lazy, feed_pools,
    needs_check, statement_timeout_millis,
};
pub use probe_profiles::PgProbeProfileRepository;
pub use probe_tests::PgProbeTestRepository;
pub use schedules::PgScheduleRepository;
pub use sqlx::PgPool;
pub use sqlx::migrate::MigrateError;
pub use state::{STATUS_CHANNEL, STATUS_TRANSACTION_TIMEOUT};
pub use status::{PgStatusStore, STATUS_SNAPSHOT_TIMEOUT};
pub use tenants::PgTenantRepository;
pub use users::PgUserRepository;

/// Every migration in `migrations/`, embedded at compile time.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// Applies pending migrations. Safe to run from several processes at once: the migrator holds
/// a PostgreSQL advisory lock while it works.
pub async fn migrate(pool: &PgPool) -> Result<(), MigrateError> {
    MIGRATOR.run(pool).await
}
