//! The overview at the plan's scale (Phase 1 plan, section 4.4): 2,000 endpoints, each with an
//! hour of reload rounds every 6 s and segment downloads every 10 s (1.2 million and 720,000
//! rows), read as one page of 200 channels of ten endpoints, the most one page can hold. Timed
//! with the minute rollup caught up, behind by half an hour, and never run.
//!
//! Ignored by default: seeding takes about a minute. Run it by hand, with the database up:
//! `cargo nextest run -p stonefly-infra-postgres --run-ignored ignored-only --no-capture
//! overview_at_scale`.

#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "a measurement")]

use std::sync::Arc;
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use jiff_sqlx::ToSqlx;
use serde_json::json;
use sqlx::PgPool;
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::engine::RetentionPlan;
use stonefly_application::monitoring::RecordScrubber;
use stonefly_application::ports::{OverviewFilter, PageRequest, PartitionStore, TenantRepository};
use stonefly_application::status::{StatusService, StatusSettings};
use stonefly_domain::identity::{Actor, Role, Tenant, TenantId, TenantName, TenantSlug, UserId};
use stonefly_infra_postgres::{
    PgAuthProfileRepository, PgEngineStore, PgStatusStore, PgTenantRepository,
};
use stonefly_testkit::{FakeCipher, FixedClock};
use uuid::Uuid;

const HOME: u128 = 1;
const CHANNELS: i64 = 200;
const PER_CHANNEL: i64 = 10;

/// 2027-01-15T08:00:30Z: half a minute into the current minute.
fn now() -> Timestamp {
    Timestamp::constant(1_800_000_030, 0)
}

fn floor_minute(at: Timestamp) -> Timestamp {
    let seconds = at.as_second();
    Timestamp::from_second(seconds - seconds.rem_euclid(60)).unwrap()
}

async fn seed(pool: &PgPool) {
    let tenant = Tenant::new(
        TenantId::from_uuid(Uuid::from_u128(HOME)),
        TenantSlug::parse("home").unwrap(),
        TenantName::parse("home").unwrap(),
        now(),
    );
    PgTenantRepository::new(pool.clone())
        .insert(
            &tenant,
            &AuditEntry {
                id: Uuid::from_u128(9_000),
                tenant_id: tenant.id(),
                occurred_at: now(),
                actor: AuditActor::System("test"),
                action: "test",
                target_kind: "test",
                target_id: None,
                details: json!({}),
            },
        )
        .await
        .unwrap();
    PgEngineStore::new(pool.clone())
        .maintain(&RetentionPlan::default().at(now()))
        .await
        .unwrap()
        .unwrap();
    let home = Uuid::from_u128(HOME);
    let at = now().to_sqlx();
    sqlx::query(
        "insert into channels (id, tenant_id, name, labels, created_at, updated_at, version)
         select ('00000000-0000-0000-0001-' || lpad(to_hex(n), 12, '0'))::uuid, $1,
                'scale ' || n, '{}', $2, $2, 1
           from generate_series(1, $3) n",
    )
    .bind(home)
    .bind(at)
    .bind(CHANNELS)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into endpoints
            (id, tenant_id, channel_id, name, labels, format, source_kind, source_config,
             probe_profile_id, enabled, created_at, updated_at, version)
         select ('00000000-0000-0000-0002-' || lpad(to_hex(n), 12, '0'))::uuid, $1,
                ('00000000-0000-0000-0001-' || lpad(to_hex((n - 1) / $3 + 1), 12, '0'))::uuid,
                'cdn ' || n, '{}', 'hls', 'static', '{\"url\": \"https://cdn.example.com/a.m3u8\"}',
                '00000000-0000-0000-0000-000000000b02', true, $2, $2, 1
           from generate_series(1, $4) n",
    )
    .bind(home)
    .bind(at)
    .bind(PER_CHANNEL)
    .bind(CHANNELS * PER_CHANNEL)
    .execute(pool)
    .await
    .unwrap();
    // An hour back from now: a round every 6 s, a download every 10 s, a few down.
    for (table, every, columns, values) in [
        (
            "probe_polls",
            6,
            "status, failed_reads, bytes, max_lag_ms, renditions",
            "case when s % 97 = 0 then 'down' else 'up' end, 0, 900, 9000, '[]'",
        ),
        (
            "segment_samples",
            10,
            "rendition, sequence, segment_duration_ms, outcome, bytes, speed_ratio",
            "'v.m3u8', s, 6000, 'downloaded', 250000, 0.1",
        ),
    ] {
        let sql = format!(
            "insert into {table}
                (tenant_id, endpoint_id, observed_at, agent_id, generation, {columns},
                 received_at)
             select $1, ('00000000-0000-0000-0002-' || lpad(to_hex(n), 12, '0'))::uuid,
                    $2::timestamptz - make_interval(secs => s * {every}), $3, 1, {values}, $2
               from generate_series(1, $4) n, generate_series(1, 3600 / {every}) s"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(home)
            .bind(at)
            .bind(Uuid::from_u128(40))
            .bind(CHANNELS * PER_CHANNEL)
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query("analyze").execute(pool).await.unwrap();
}

/// Sets how far the minute rollup has got, rolling up the minutes before it as the engine
/// would; `None` removes its progress, as before its first pass.
async fn rollup_through(pool: &PgPool, done: Option<Timestamp>) {
    sqlx::query("delete from endpoint_minute")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("delete from rollup_progress")
        .execute(pool)
        .await
        .unwrap();
    let Some(done) = done else {
        return;
    };
    sqlx::query(
        "insert into endpoint_minute
            (tenant_id, endpoint_id, minute, worst_status, polls_up, polls_degraded,
             polls_down, polls_unknown, failed_reads, samples, failed_samples, max_lag_ms,
             max_speed_ratio, bytes, computed_at)
         select tenant_id, endpoint_id, date_trunc('minute', observed_at, 'UTC'), 'up',
                count(*), 0, 0, 0, 0, 0, 0, max(max_lag_ms), null, sum(bytes), $2
           from probe_polls
          where observed_at < $1
          group by 1, 2, 3",
    )
    .bind(done.to_sqlx())
    .bind(now().to_sqlx())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("insert into rollup_progress (rollup, done_through) values ('minute', $1)")
        .bind(done.to_sqlx())
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("analyze endpoint_minute")
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "seeds 2 million rows; run by hand to measure"]
async fn overview_at_scale(pool: PgPool) {
    let started = Instant::now();
    seed(&pool).await;
    println!("seeded in {:?}", started.elapsed());
    let service = StatusService::new(
        Arc::new(PgStatusStore::new(pool.clone())),
        Arc::new(RecordScrubber::new(
            Arc::new(PgAuthProfileRepository::new(pool.clone())),
            Arc::new(FakeCipher::default()),
        )),
        Arc::new(FixedClock::at(now())),
        StatusSettings::default(),
    );
    let actor = Actor::new(
        TenantId::from_uuid(Uuid::from_u128(HOME)),
        UserId::from_uuid(Uuid::from_u128(2)),
        Role::Viewer,
    );
    let caught_up = floor_minute(now()) - SignedDuration::from_mins(2);
    for (case, done) in [
        ("caught up (2 min settle)", Some(caught_up)),
        (
            "behind by 30 min",
            Some(caught_up - SignedDuration::from_mins(30)),
        ),
        ("never ran", None),
    ] {
        rollup_through(&pool, done).await;
        let mut times: Vec<Duration> = Vec::new();
        let mut endpoints = 0;
        for _ in 0..5 {
            let started = Instant::now();
            let overview = service
                .overview(
                    &actor,
                    &OverviewFilter::default(),
                    PageRequest {
                        after: None,
                        limit: 200,
                    },
                )
                .await
                .unwrap();
            times.push(started.elapsed());
            endpoints = overview.channels.iter().map(|c| c.endpoints.len()).sum();
        }
        times.sort();
        println!(
            "overview, {endpoints} endpoints, rollup {case}: min {:?}, median {:?}, max {:?}",
            times[0], times[2], times[4]
        );
    }
}
