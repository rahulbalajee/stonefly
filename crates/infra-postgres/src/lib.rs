//! PostgreSQL adapters: the connection pool, embedded migrations and the repositories that
//! implement the application ports.
//!
//! Queries are checked against the schema at compile time (`sqlx::query!`). The workspace
//! builds offline from the committed `.sqlx` metadata; `just sqlx-prepare` refreshes it after
//! a query or migration changes.

mod audit;
mod error;
mod pool;
mod tenants;
mod users;

pub use pool::{DbConfig, PostgresCheck, connect_lazy, statement_timeout_millis};
pub use sqlx::PgPool;
pub use sqlx::migrate::MigrateError;
pub use tenants::PgTenantRepository;
pub use users::PgUserRepository;

/// Every migration in `migrations/`, embedded at compile time.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// Applies pending migrations. Safe to run from several processes at once: the migrator holds
/// a PostgreSQL advisory lock while it works.
pub async fn migrate(pool: &PgPool) -> Result<(), MigrateError> {
    MIGRATOR.run(pool).await
}
