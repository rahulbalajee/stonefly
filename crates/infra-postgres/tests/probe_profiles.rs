//! Tenant-owned probe profiles against a real PostgreSQL: what the database itself refuses
//! (migration 0010), the repository's versions, names, tenant scoping and in-use refusals, and
//! ingestion judging by a profile's check severities. Start the database first: `just deps-up`.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use jiff::Timestamp;
use serde_json::json;
use sqlx::PgPool;
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::ports::{ChannelRepository, TenantRepository, WriteOutcome};
use stonefly_domain::identity::{Tenant, TenantId, TenantName, TenantSlug};
use stonefly_domain::monitoring::{
    Channel, ChannelId, ChannelName, Labels, NewChannel, ProbeProfileId,
};
use stonefly_infra_postgres::{PgChannelRepository, PgTenantRepository};
use uuid::Uuid;

fn now() -> Timestamp {
    // Microsecond precision, as PostgreSQL stores it, so round trips compare equal.
    Timestamp::constant(1_800_000_000, 123_456_000)
}

const HOME: u128 = 1;
const OTHER: u128 = 2;
const HOME_CHANNEL: u128 = 10;
const OTHER_CHANNEL: u128 = 11;

fn tenant(n: u128) -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(n))
}

fn audit(n: u128, tenant: TenantId, action: &'static str) -> AuditEntry {
    AuditEntry {
        id: Uuid::from_u128(n),
        tenant_id: tenant,
        occurred_at: now(),
        actor: AuditActor::System("test"),
        action,
        target_kind: "test",
        target_id: None,
        details: json!({}),
    }
}

/// Two tenants with a channel each.
async fn seed(pool: &PgPool) {
    let tenants = PgTenantRepository::new(pool.clone());
    let channels = PgChannelRepository::new(pool.clone());
    for (n, slug, channel) in [
        (HOME, "home", HOME_CHANNEL),
        (OTHER, "other", OTHER_CHANNEL),
    ] {
        let t = Tenant::new(
            tenant(n),
            TenantSlug::parse(slug).unwrap(),
            TenantName::parse(slug).unwrap(),
            now(),
        );
        tenants
            .insert(&t, &audit(9000 + n, tenant(n), "tenant.created"))
            .await
            .unwrap();
        let channel = Channel::new(NewChannel {
            id: ChannelId::from_uuid(Uuid::from_u128(channel)),
            tenant_id: tenant(n),
            name: ChannelName::parse("Sports 1").unwrap(),
            labels: Labels::default(),
            now: now(),
        });
        let outcome = channels
            .insert(
                &channel,
                &[],
                &[audit(9100 + n, tenant(n), "channel.created")],
            )
            .await
            .unwrap();
        assert_eq!(outcome, WriteOutcome::Written);
    }
}

/// A tenant's own profile, written straight into the table as any writer could.
async fn insert_profile_raw(
    pool: &PgPool,
    id: u128,
    tenant_n: u128,
    name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into probe_profiles (id, tenant_id, name, description, kind, builtin, created_at)
         values ($1, $2, $3, '', 'standard', false, now())",
    )
    .bind(Uuid::from_u128(id))
    .bind(tenant(tenant_n).as_uuid())
    .bind(name)
    .execute(pool)
    .await
    .map(|_| ())
}

/// An endpoint of the tenant's channel, written straight into the table.
async fn insert_endpoint_raw(
    pool: &PgPool,
    id: u128,
    tenant_n: u128,
    probe_profile: Uuid,
) -> Result<(), sqlx::Error> {
    let channel = if tenant_n == HOME {
        HOME_CHANNEL
    } else {
        OTHER_CHANNEL
    };
    sqlx::query(
        "insert into endpoints (id, tenant_id, channel_id, name, format, source_kind,
            source_config, probe_profile_id, enabled, created_at, updated_at, version)
         values ($1, $2, $3, $4, 'hls', 'static',
            '{\"url\": \"https://cdn.example.com/live.m3u8\"}', $5, true, now(), now(), 1)",
    )
    .bind(Uuid::from_u128(id))
    .bind(tenant(tenant_n).as_uuid())
    .bind(Uuid::from_u128(channel))
    .bind(format!("endpoint {id}"))
    .bind(probe_profile)
    .execute(pool)
    .await
    .map(|_| ())
}

fn constraint(result: Result<(), sqlx::Error>) -> String {
    match result {
        Ok(()) => "<written>".to_owned(),
        Err(err) => err
            .as_database_error()
            .and_then(|db| db.constraint().map(str::to_owned))
            .unwrap_or_else(|| format!("<no constraint: {err}>")),
    }
}

// --- what the database refuses (migration 0010) -----------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_may_use_a_built_in_or_its_own_tenants_profile_only(pool: PgPool) {
    seed(&pool).await;
    insert_profile_raw(&pool, 30, HOME, "Wall clock")
        .await
        .unwrap();
    insert_profile_raw(&pool, 31, OTHER, "Theirs")
        .await
        .unwrap();

    insert_endpoint_raw(&pool, 20, HOME, ProbeProfileId::STANDARD.as_uuid())
        .await
        .unwrap();
    insert_endpoint_raw(&pool, 21, HOME, Uuid::from_u128(30))
        .await
        .unwrap();
    // Another tenant's profile, on insert and on update, whoever writes the row.
    assert_eq!(
        constraint(insert_endpoint_raw(&pool, 22, HOME, Uuid::from_u128(31)).await),
        "endpoints_probe_profile_tenant"
    );
    let moved = sqlx::query("update endpoints set probe_profile_id = $2 where id = $1")
        .bind(Uuid::from_u128(20))
        .bind(Uuid::from_u128(31))
        .execute(&pool)
        .await
        .map(|_| ());
    assert_eq!(constraint(moved), "endpoints_probe_profile_tenant");
    // An endpoint moved to another tenant would take the profile with it.
    let rehomed = sqlx::query("update endpoints set tenant_id = $2, channel_id = $3 where id = $1")
        .bind(Uuid::from_u128(21))
        .bind(tenant(OTHER).as_uuid())
        .bind(Uuid::from_u128(OTHER_CHANNEL))
        .execute(&pool)
        .await
        .map(|_| ());
    assert_eq!(constraint(rehomed), "endpoints_probe_profile_tenant");
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_profiles_kind_owner_and_built_in_flag_never_change(pool: PgPool) {
    seed(&pool).await;
    insert_profile_raw(&pool, 30, HOME, "Wall clock")
        .await
        .unwrap();

    for change in [
        "update probe_profiles set kind = 'full' where id = $1",
        "update probe_profiles set tenant_id = '00000000-0000-0000-0000-000000000002' where id = $1",
        "update probe_profiles set id = '00000000-0000-0000-0000-000000000099' where id = $1",
    ] {
        let changed = sqlx::query(change)
            .bind(Uuid::from_u128(30))
            .execute(&pool)
            .await
            .map(|_| ());
        assert_eq!(constraint(changed), "probe_profiles_fixed", "{change}");
    }
    // What a tenant's profile may change: its name, description and severities.
    sqlx::query(
        "update probe_profiles
            set name = 'Wall clock 2', description = 'promoted',
                check_severities = '{\"timestamps_ahead\": \"degraded\"}', version = 2
          where id = $1",
    )
    .bind(Uuid::from_u128(30))
    .execute(&pool)
    .await
    .unwrap();
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_built_ins_judge_by_the_defaults_and_are_never_deleted(pool: PgPool) {
    seed(&pool).await;

    for change in [
        "update probe_profiles set check_severities = '{\"timestamps_ahead\": \"degraded\"}'
          where id = $1",
        "update probe_profiles set deleted_at = now() where id = $1",
        "update probe_profiles set version = 2 where id = $1",
    ] {
        let changed = sqlx::query(change)
            .bind(ProbeProfileId::STANDARD.as_uuid())
            .execute(&pool)
            .await
            .map(|_| ());
        assert_eq!(
            constraint(changed),
            "probe_profiles_builtin_fixed",
            "{change}"
        );
    }
    // A tenant's overrides are an object of kinds to severities.
    insert_profile_raw(&pool, 30, HOME, "Wall clock")
        .await
        .unwrap();
    let overrides = sqlx::query("update probe_profiles set check_severities = '[]' where id = $1")
        .bind(Uuid::from_u128(30))
        .execute(&pool)
        .await
        .map(|_| ());
    assert_eq!(constraint(overrides), "probe_profiles_check_severities");
}

#[sqlx::test(migrations = "../../migrations")]
async fn names_are_unique_among_a_tenants_live_profiles_ignoring_case(pool: PgPool) {
    seed(&pool).await;
    insert_profile_raw(&pool, 30, HOME, "Wall clock")
        .await
        .unwrap();

    assert_eq!(
        constraint(insert_profile_raw(&pool, 31, HOME, "WALL CLOCK").await),
        "probe_profiles_live_name"
    );
    // Another tenant may use the name, and a deleted profile frees it.
    insert_profile_raw(&pool, 32, OTHER, "wall clock")
        .await
        .unwrap();
    sqlx::query("update probe_profiles set deleted_at = now(), version = 2 where id = $1")
        .bind(Uuid::from_u128(30))
        .execute(&pool)
        .await
        .unwrap();
    insert_profile_raw(&pool, 33, HOME, "Wall clock")
        .await
        .unwrap();
}
