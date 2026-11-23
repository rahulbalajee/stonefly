//! The pool's session settings, checked against a real PostgreSQL. Start it with
//! `just deps-up`; the tests read `DATABASE_URL`, as `#[sqlx::test]` does.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::time::Duration;

use sqlx::PgPool;
use stonefly_infra_postgres::{DbConfig, connect_lazy, statement_timeout_millis};

fn pool(statement_timeout: Duration) -> PgPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must point at PostgreSQL");
    let config = DbConfig {
        max_connections: 1,
        acquire_timeout: Duration::from_secs(5),
        statement_timeout,
        application_name: "stonefly-pool-test".to_owned(),
    };
    connect_lazy(&url, &config).unwrap()
}

#[tokio::test]
async fn sessions_get_the_configured_statement_timeout() {
    let pool = pool(Duration::from_secs(10));

    let value: String = sqlx::query_scalar("show statement_timeout")
        .fetch_one(&pool)
        .await
        .unwrap();

    pool.close().await;
    assert_eq!(value, "10s");
}

/// A sub-millisecond setting must still bound statements. Truncated to 0, PostgreSQL would
/// switch the limit off and the sleep would finish. The test checks behaviour rather than
/// `SHOW`: under a 1 ms limit even reading the setting can be cancelled on a slow machine.
#[tokio::test]
async fn a_sub_millisecond_timeout_still_cancels_slow_statements() {
    let pool = pool(Duration::from_micros(500));

    let result = sqlx::query("select pg_sleep(0.2)").execute(&pool).await;

    pool.close().await;
    let err = result.expect_err("a 200 ms statement must not outlive a sub-millisecond limit");
    let code = err
        .as_database_error()
        .and_then(|db| db.code().map(|code| code.into_owned()));
    // 57014 is query_canceled, how PostgreSQL reports a statement timeout.
    assert_eq!(code.as_deref(), Some("57014"), "{err}");
}

#[test]
fn durations_round_up_to_whole_milliseconds() {
    assert_eq!(
        statement_timeout_millis(Duration::from_nanos(1)).unwrap(),
        1
    );
    assert_eq!(
        statement_timeout_millis(Duration::from_micros(500)).unwrap(),
        1
    );
    assert_eq!(
        statement_timeout_millis(Duration::from_millis(1)).unwrap(),
        1
    );
    assert_eq!(
        statement_timeout_millis(Duration::from_micros(1_500)).unwrap(),
        2
    );
    assert_eq!(
        statement_timeout_millis(Duration::from_secs(10)).unwrap(),
        10_000
    );
}

#[test]
fn values_postgres_cannot_take_are_refused_up_front() {
    assert!(statement_timeout_millis(Duration::ZERO).is_err());
    assert_eq!(
        statement_timeout_millis(Duration::from_millis(2_147_483_647)).unwrap(),
        2_147_483_647
    );
    assert!(statement_timeout_millis(Duration::from_millis(2_147_483_648)).is_err());
    assert!(statement_timeout_millis(Duration::from_secs(100_000 * 3600)).is_err());
}
