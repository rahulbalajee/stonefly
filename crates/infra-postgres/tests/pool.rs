//! The pool's session settings, checked against a real PostgreSQL. Start it with
//! `just deps-up`; the tests read `DATABASE_URL`, as `#[sqlx::test]` does.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::time::Duration;

use stonefly_infra_postgres::{DbConfig, connect_lazy, statement_timeout_millis};

fn config(statement_timeout: Duration) -> DbConfig {
    DbConfig {
        max_connections: 1,
        acquire_timeout: Duration::from_secs(5),
        statement_timeout,
        application_name: "stonefly-pool-test".to_owned(),
    }
}

async fn session_statement_timeout(statement_timeout: Duration) -> String {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must point at PostgreSQL");
    let pool = connect_lazy(&url, &config(statement_timeout)).unwrap();
    let value: String = sqlx::query_scalar("show statement_timeout")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    value
}

#[tokio::test]
async fn sessions_get_the_configured_statement_timeout() {
    assert_eq!(
        session_statement_timeout(Duration::from_secs(10)).await,
        "10s"
    );
}

#[tokio::test]
async fn a_sub_millisecond_timeout_rounds_up_instead_of_disabling_the_limit() {
    assert_eq!(
        session_statement_timeout(Duration::from_micros(500)).await,
        "1ms"
    );
    assert_eq!(
        session_statement_timeout(Duration::from_nanos(1)).await,
        "1ms"
    );
    assert_eq!(
        session_statement_timeout(Duration::from_micros(1_500)).await,
        "2ms"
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
