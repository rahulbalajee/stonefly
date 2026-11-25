//! The pool's session settings, checked against a real PostgreSQL. Start it with
//! `just deps-up`; the tests read `DATABASE_URL`, as `#[sqlx::test]` does.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::time::Duration;

use sqlx::{Connection, PgConnection, PgPool};
use stonefly_infra_postgres::{
    DbConfig, POOL_IDLE_CHECK_AFTER, connect_feed_lazy, connect_lazy, needs_check,
    statement_timeout_millis,
};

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

/// The pool no longer checks every connection it hands out, but one left idle is still checked:
/// a connection whose server end went away while it sat in the pool (a restart, a failover, an
/// idle link dropped) is replaced, never handed to a caller to fail on.
#[tokio::test]
async fn a_connection_that_died_while_idle_is_replaced_not_handed_out() {
    let pool = pool(Duration::from_secs(10));
    let first: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .unwrap();
    let url = std::env::var("DATABASE_URL").unwrap();
    let mut other = PgConnection::connect(&url).await.unwrap();
    let ended: bool = sqlx::query_scalar("select pg_terminate_backend($1)")
        .bind(first)
        .fetch_one(&mut other)
        .await
        .unwrap();
    assert!(ended);
    other.close().await.unwrap();
    tokio::time::sleep(POOL_IDLE_CHECK_AFTER + Duration::from_millis(300)).await;

    let next: Result<i32, _> = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&pool)
        .await;

    pool.close().await;
    let next = next.expect("a dead idle connection was handed out");
    assert_ne!(next, first);
}

/// Only a connection idle for at least `POOL_IDLE_CHECK_AFTER` costs a check; one handed back
/// a moment ago, as a busy ingestion's are, goes straight out.
#[test]
fn only_a_connection_left_idle_is_checked() {
    assert!(!needs_check(Duration::ZERO));
    assert!(!needs_check(
        POOL_IDLE_CHECK_AFTER - Duration::from_millis(1)
    ));
    assert!(needs_check(POOL_IDLE_CHECK_AFTER));
    assert!(needs_check(Duration::from_secs(600)));
}

/// The event hub's connections are its own: one for the listener and the few asked for its
/// reads, each named so a DBA can tell them apart, with the same statement timeout.
#[tokio::test]
async fn the_event_hub_gets_connections_of_its_own() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must point at PostgreSQL");
    let config = DbConfig {
        max_connections: 10,
        acquire_timeout: Duration::from_secs(5),
        statement_timeout: Duration::from_secs(7),
        application_name: "stonefly-pool-test".to_owned(),
    };
    let feed = connect_feed_lazy(&url, &config, 2).unwrap();
    assert_eq!(feed.listener.options().get_max_connections(), 1);
    assert_eq!(feed.hub.options().get_max_connections(), 2);
    for (pool, name) in [
        (&feed.listener, "stonefly-pool-test-listener"),
        (&feed.hub, "stonefly-pool-test-events"),
    ] {
        let (timeout, application): (String, String) = sqlx::query_as(
            "select current_setting('statement_timeout'), current_setting('application_name')",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!((timeout.as_str(), application.as_str()), ("7s", name));
    }
    feed.close().await;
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
