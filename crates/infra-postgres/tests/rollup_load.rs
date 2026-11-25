//! What one rollup pass costs at the plan's scale (ADR 0015). A measurement, not a check:
//! ignored by default, it prints its numbers.
//!
//! The plan's scale is about 2,000 endpoints: roughly 1.2 million polls and 0.7 million segment
//! samples an hour. The benchmark seeds that many rows a minute, shaped like the rows ingestion
//! writes (a poll's eight rendition reads with their redacted requests, a sample's request), from
//! the start of the day's partition up to the pass's time, so the partition the pass scans holds
//! more than the hour it rolls up. Then it runs the engine's rollup pass, through the real store,
//! on a pool whose statements end after the engine's 10 s, over the longest a pass recomputes:
//! an hour of minutes, as when it catches up after an outage.
//!
//! It prints each pass's time as the passes catch up an hour, and the plan and buffers of the
//! scans the minute rollup makes over that hour.
//!
//! Run it in a release build against a database of its own, which it empties first (its name must
//! end in `_bench`):
//!
//! ```text
//! sqlx database create --database-url postgres://stonefly:***@localhost:55432/stonefly_rollup_bench
//! STONEFLY_BENCH_DATABASE_URL=postgres://stonefly:***@localhost:55432/stonefly_rollup_bench \
//!   cargo test --release -p stonefly-infra-postgres --test rollup_load -- --ignored --nocapture
//! ```
//!
//! Settings (environment): `STONEFLY_BENCH_ENDPOINTS` (2000), `STONEFLY_BENCH_HOURS_BEFORE` of
//! rows in the day's partition before the hour rolled up (2).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::cast_precision_loss,
    reason = "a measurement: it prints its numbers and panics on a broken setup"
)]

use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use stonefly_application::engine::RetentionPlan;
use stonefly_application::ports::{PartitionStore, RollupStore};
use stonefly_infra_postgres::{DbConfig, PgEngineStore, connect_lazy};

/// The engine's statement timeout.
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(10);

/// The engine's rollup settings.
const SETTLE: SignedDuration = SignedDuration::from_mins(2);
const RECOMPUTE: SignedDuration = SignedDuration::from_mins(5);

/// Polls an endpoint sends a minute: one round every 6 s, 1.2 million an hour at 2,000.
const POLLS_A_MINUTE: u32 = 10;
/// Samples an endpoint sends a minute: about 0.7 million an hour at 2,000.
const SAMPLES_A_MINUTE: u32 = 6;

fn env_or<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(default)
}

fn ts(raw: &str) -> Timestamp {
    raw.parse().unwrap()
}

/// A poll's rendition reads as ingestion stores them: eight renditions, each with its
/// snapshot and its redacted request.
fn renditions() -> Value {
    let names = [
        "video/1080p.m3u8",
        "video/720p.m3u8",
        "video/540p.m3u8",
        "video/360p.m3u8",
        "video/234p.m3u8",
        "audio/en.m3u8",
        "audio/es.m3u8",
        "subtitles/en.m3u8",
    ];
    Value::Array(
        names
            .iter()
            .map(|name| {
                json!({
                    "elapsed": "PT0.03S",
                    "outcome": {"ok": {
                        "gaps": null, "ended": false, "segment_count": 6, "spec_warnings": [],
                        "cadence_spread": "PT0.004S", "newest_sequence": 1_000_009,
                        "target_duration": "PT2S", "timeline_breaks": [],
                        "newest_segment_start": "2027-01-15T08:00:18Z",
                        "mean_segment_duration": "PT2S", "newest_segment_duration": "PT2.002S",
                        "timeline_breaks_known_from": 1_000_004
                    }},
                    "request": {
                        "url": format!("https://cdn.example.com/live/job/us-east-1/{name}?token=REDACTED"),
                        "bytes": 720, "status": 200, "elapsed": "PT0.03S",
                        "headers": [
                            {"name": "age", "value": "1"},
                            {"name": "cache-control", "value": "max-age=1"},
                            {"name": "content-type", "value": "application/vnd.apple.mpegurl"},
                            {"name": "x-cache", "value": "Hit from cloudfront"}
                        ],
                        "redirects": [], "server_ip": "203.0.113.24", "time_to_first_byte": "PT0.015S"
                    },
                    "rendition": name,
                    "started_at": "2027-01-15T08:00:22.02Z"
                })
            })
            .collect(),
    )
}

fn sample_request() -> Value {
    json!({
        "url": "https://cdn.example.com/live/job/us-east-1/video/720p/segment_1000123.ts?token=REDACTED",
        "bytes": 250_000, "status": 200, "elapsed": "PT0.25S",
        "headers": [
            {"name": "age", "value": "3"},
            {"name": "content-type", "value": "video/mp2t"},
            {"name": "x-cache", "value": "Hit from cloudfront"}
        ],
        "redirects": [], "server_ip": "203.0.113.24", "time_to_first_byte": "PT0.03S"
    })
}

async fn fresh_schema(url: &str) {
    let name = url.rsplit('/').next().unwrap_or_default();
    let name = name.split('?').next().unwrap_or_default();
    assert!(
        name.ends_with("_bench"),
        "STONEFLY_BENCH_DATABASE_URL must name a database ending in _bench (it is emptied)"
    );
    let mut conn = PgConnection::connect(url).await.unwrap();
    sqlx::raw_sql("drop schema if exists public cascade; create schema public")
        .execute(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
}

/// Seeds `[from, to)`, an hour per statement, at the plan's rate for `endpoints` endpoints.
async fn seed(pool: &PgPool, endpoints: i32, from: Timestamp, to: Timestamp) -> (i64, i64) {
    let renditions = renditions();
    let request = sample_request();
    let mut start = from;
    while start < to {
        let end = to.min(start.checked_add(SignedDuration::from_hours(1)).unwrap());
        let poll_every = 60.0 / f64::from(POLLS_A_MINUTE);
        let sample_every = 60.0 / f64::from(SAMPLES_A_MINUTE);
        // Endpoints spread their rounds over the interval; one in 50 rounds is degraded and
        // one in 400 down, so every status branch of the rollup does work.
        sqlx::query(
            "insert into probe_polls
                (tenant_id, endpoint_id, observed_at, agent_id, generation, status, max_lag_ms,
                 failed_reads, bytes, ladder, renditions, received_at)
             select '00000000-0000-0000-0000-000000000001',
                    ('00000000-0000-0000-0001-' || lpad(to_hex(e), 12, '0'))::uuid,
                    t + make_interval(secs => (e % 60) * $4 / 60.0),
                    '00000000-0000-0000-0000-0000000000a1', 1,
                    case when (e + k) % 400 = 0 then 'down'
                         when (e + k) % 50 = 0 then 'degraded' else 'up' end,
                    1350 + (e + k) % 700, case when (e + k) % 400 = 0 then 8 else 0 end,
                    5760, null, $5,
                    t + make_interval(secs => (e % 60) * $4 / 60.0 + 1)
               from generate_series($1::timestamptz, $2::timestamptz - make_interval(secs => $4),
                                    make_interval(secs => $4))
                    with ordinality as g(t, k)
              cross join generate_series(1, $3) as e",
        )
        .bind(start.to_string())
        .bind(end.to_string())
        .bind(endpoints)
        .bind(poll_every)
        .bind(&renditions)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into segment_samples
                (tenant_id, endpoint_id, observed_at, agent_id, generation, rendition, sequence,
                 segment_duration_ms, outcome, failure, time_to_first_byte_ms, total_ms, bytes,
                 speed_ratio, request, received_at)
             select '00000000-0000-0000-0000-000000000001',
                    ('00000000-0000-0000-0001-' || lpad(to_hex(e), 12, '0'))::uuid,
                    t + make_interval(secs => (e % 60) * $4 / 60.0),
                    '00000000-0000-0000-0000-0000000000a1', 1,
                    'video/720p.m3u8', 1000000 + k, 2000.0,
                    case when (e + k) % 500 = 0 then 'failed' else 'downloaded' end,
                    case when (e + k) % 500 = 0
                         then '{\"kind\": \"http_status\", \"status\": 503, \"detail\": \"503\"}'::jsonb
                    end,
                    30.0, 250.0, 250000, 0.125, $5,
                    t + make_interval(secs => (e % 60) * $4 / 60.0 + 1)
               from generate_series($1::timestamptz, $2::timestamptz - make_interval(secs => $4),
                                    make_interval(secs => $4))
                    with ordinality as g(t, k)
              cross join generate_series(1, $3) as e",
        )
        .bind(start.to_string())
        .bind(end.to_string())
        .bind(endpoints)
        .bind(sample_every)
        .bind(&request)
        .execute(pool)
        .await
        .unwrap();
        start = end;
    }
    // What autovacuum keeps up with in production: statistics, and every filled block range
    // summarised (the BRIN indexes ask for it as each range fills; this waits for it).
    sqlx::raw_sql("vacuum (analyze) probe_polls, segment_samples")
        .execute(pool)
        .await
        .unwrap();
    let polls: i64 = sqlx::query_scalar("select count(*) from probe_polls")
        .fetch_one(pool)
        .await
        .unwrap();
    let samples: i64 = sqlx::query_scalar("select count(*) from segment_samples")
        .fetch_one(pool)
        .await
        .unwrap();
    (polls, samples)
}

/// The scans the minute rollup makes over `[from, to)`, as the planner runs them.
async fn explain_scans(pool: &PgPool, from: Timestamp, to: Timestamp) {
    for table in ["probe_polls", "segment_samples"] {
        // The table name is one of the two above, never input.
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "explain (analyze, buffers, costs off, timing on, summary on)
             select endpoint_id, date_trunc('minute', observed_at, 'UTC'), count(*), sum(bytes)
               from {table} where observed_at >= $1::timestamptz and observed_at < $2::timestamptz
              group by 1, 2"
        )))
        .bind(from.to_string())
        .bind(to.to_string())
        .fetch_all(pool)
        .await
        .unwrap();
        println!("EXPLAIN {table} over the pass:");
        for line in plan {
            println!("    {line}");
        }
    }
}

/// Sets both rollups' progress so the next pass at `now` recomputes the most it ever does.
async fn behind_by_the_most(pool: &PgPool, now: Timestamp) -> (Timestamp, Timestamp) {
    let closed = now.checked_sub(SETTLE).unwrap();
    let minute = closed.as_second() - closed.as_second().rem_euclid(60);
    let to = Timestamp::from_second(minute).unwrap();
    let done = to.checked_sub(SignedDuration::from_hours(1)).unwrap();
    let from = done.checked_sub(RECOMPUTE).unwrap();
    let hour = done.as_second() - done.as_second().rem_euclid(3600);
    sqlx::query("delete from rollup_progress")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into rollup_progress (rollup, done_through)
         values ('minute', $1::timestamptz), ('hour', $2::timestamptz)",
    )
    .bind(done.to_string())
    .bind(Timestamp::from_second(hour).unwrap().to_string())
    .execute(pool)
    .await
    .unwrap();
    sqlx::raw_sql("truncate endpoint_minute, endpoint_hour")
        .execute(pool)
        .await
        .unwrap();
    // A pass recomputes an hour at most, the recompute window included.
    (
        from,
        from.checked_add(SignedDuration::from_hours(1)).unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a measurement: run it in a release build against a database of its own"]
async fn what_a_rollup_pass_costs_at_the_plans_scale() {
    let url = std::env::var("STONEFLY_BENCH_DATABASE_URL").unwrap_or_else(|_| {
        "postgres://stonefly:stonefly@localhost:55432/stonefly_rollup_bench".to_owned()
    });
    let endpoints: i32 = env_or("STONEFLY_BENCH_ENDPOINTS", 2000);
    let hours_before: i64 = env_or("STONEFLY_BENCH_HOURS_BEFORE", 2);
    fresh_schema(&url).await;
    let pool = connect_lazy(
        &url,
        &DbConfig {
            max_connections: 4,
            acquire_timeout: Duration::from_secs(30),
            statement_timeout: STATEMENT_TIMEOUT,
            application_name: "stonefly-rollup-bench".to_owned(),
        },
    )
    .unwrap();
    stonefly_infra_postgres::migrate(&pool).await.unwrap();
    // The pass runs at `now`; the day's partition holds `hours_before` hours before the hour it
    // rolls up, the recompute window, the hour, and the settle time after it.
    let day = ts("2027-01-15T00:00:00Z");
    let now = day
        .checked_add(SignedDuration::from_hours(hours_before + 1))
        .unwrap()
        .checked_add(RECOMPUTE + SETTLE + SignedDuration::from_mins(1))
        .unwrap();
    let engine = PgEngineStore::new(pool.clone());
    engine
        .maintain(&RetentionPlan::default().at(now))
        .await
        .unwrap()
        .unwrap();
    // Seeding takes longer than the statement timeout, on a pool of its own without one.
    let seeding = connect_lazy(
        &url,
        &DbConfig {
            max_connections: 1,
            acquire_timeout: Duration::from_secs(30),
            statement_timeout: Duration::from_secs(3600),
            application_name: "stonefly-rollup-bench-seed".to_owned(),
        },
    )
    .unwrap();
    let started = Instant::now();
    let (polls, samples) = seed(&seeding, endpoints, day, now).await;
    let hours = now.duration_since(day).as_secs_f64() / 3600.0;
    println!(
        "== a rollup pass at {endpoints} endpoints: {polls} polls and {samples} samples over \
         {hours:.2} h of the day's partition ({:.2}M polls and {:.2}M samples an hour), seeded \
         in {:.0} s; statement timeout {} s",
        polls as f64 / hours / 1e6,
        samples as f64 / hours / 1e6,
        started.elapsed().as_secs_f64(),
        STATEMENT_TIMEOUT.as_secs()
    );
    let size: String = sqlx::query_scalar(
        "select pg_size_pretty(sum(pg_total_relation_size(c.oid)))
           from pg_inherits i join pg_class c on c.oid = i.inhrelid
           join pg_class p on p.oid = i.inhparent
          where p.relname in ('probe_polls', 'segment_samples')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    println!("partitions on disk: {size}");

    // An hour behind, as after an outage, twice: the passes catch it up in turn.
    for round in 1..=2 {
        let (from, _) = behind_by_the_most(&pool, now).await;
        if round == 1 {
            let hour = from.checked_add(SignedDuration::from_hours(1)).unwrap();
            explain_scans(&pool, from, hour).await;
        }
        let mut longest = Duration::ZERO;
        for pass in 1..=10 {
            let started = Instant::now();
            let outcome = engine.roll_up(now, SETTLE, RECOMPUTE).await.unwrap();
            let elapsed = started.elapsed();
            longest = longest.max(elapsed);
            let summary = outcome.unwrap();
            println!(
                "round {round} pass {pass}: {:.2} s, {} minutes and {} hours rolled up",
                elapsed.as_secs_f64(),
                summary.minutes,
                summary.hours
            );
            if summary.minutes == 0 {
                break;
            }
        }
        let minutes: i64 = sqlx::query_scalar("select count(*) from endpoint_minute")
            .fetch_one(&pool)
            .await
            .unwrap();
        println!(
            "round {round}: caught up an hour from {from}, longest pass {:.2} s, {minutes} \
             minute rows",
            longest.as_secs_f64()
        );
    }
}
