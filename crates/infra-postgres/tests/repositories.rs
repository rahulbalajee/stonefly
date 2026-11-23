//! Repository tests against a real PostgreSQL. `#[sqlx::test]` creates a fresh database per
//! test from `DATABASE_URL` and applies the migrations, so tests never share state.
//! Start the database first: `just deps-up`.

#![allow(clippy::unwrap_used, reason = "tests")]

use std::sync::Arc;

use jiff::Timestamp;
use serde_json::json;
use sqlx::PgPool;
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::identity::{IdentityService, ProvisionUser};
use stonefly_application::ports::{
    DependencyCheck, InsertOutcome, RepoError, TenantRepository, UserRepository,
};
use stonefly_domain::identity::{
    DisplayName, Email, NewUser, Role, Tenant, TenantId, TenantName, TenantSlug, User, UserId,
};
use stonefly_infra_postgres::{PgTenantRepository, PgUserRepository, PostgresCheck};
use stonefly_testkit::{FixedClock, SequentialIds};
use uuid::Uuid;

fn now() -> Timestamp {
    // Microsecond precision, as PostgreSQL stores it, so round trips compare equal.
    Timestamp::constant(1_800_000_000, 123_456_000)
}

fn tenant(n: u128, slug: &str) -> Tenant {
    Tenant::new(
        TenantId::from_uuid(Uuid::from_u128(n)),
        TenantSlug::parse(slug).unwrap(),
        TenantName::parse("NOC").unwrap(),
        now(),
    )
}

fn user(n: u128, tenant: TenantId, email: &str) -> User {
    User::new(NewUser {
        id: UserId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant,
        email: Email::parse(email).unwrap(),
        display_name: DisplayName::parse("Ops").unwrap(),
        role: Role::Operator,
        now: now(),
    })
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
        details: json!({ "n": n.to_string() }),
    }
}

async fn audit_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from audit_log")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn tenant_insert_is_idempotent_on_slug_and_audited_once(pool: PgPool) {
    let repo = PgTenantRepository::new(pool.clone());
    let first = tenant(1, "noc");

    let outcome = repo
        .insert(&first, &audit(100, first.id(), "tenant.created"))
        .await;
    assert_eq!(outcome.unwrap(), InsertOutcome::Inserted);

    let same_slug = tenant(2, "noc");
    let outcome = repo
        .insert(&same_slug, &audit(101, same_slug.id(), "tenant.created"))
        .await;
    assert_eq!(outcome.unwrap(), InsertOutcome::AlreadyExists);

    let found = repo.find_by_slug(first.slug()).await.unwrap().unwrap();
    assert_eq!(found, first);
    assert_eq!(audit_count(&pool).await, 1);
}

#[sqlx::test(migrations = "../../migrations")]
async fn user_round_trip_is_scoped_to_its_tenant(pool: PgPool) {
    let tenants = PgTenantRepository::new(pool.clone());
    let users = PgUserRepository::new(pool.clone());
    let home = tenant(1, "home");
    let other = tenant(2, "other");
    tenants
        .insert(&home, &audit(100, home.id(), "t"))
        .await
        .unwrap();
    tenants
        .insert(&other, &audit(101, other.id(), "t"))
        .await
        .unwrap();
    let stored = user(10, home.id(), "ops@example.com");

    let outcome = users
        .insert(&stored, &audit(102, home.id(), "user.created"))
        .await
        .unwrap();

    assert_eq!(outcome, InsertOutcome::Inserted);
    assert_eq!(
        users.get(home.id(), stored.id()).await.unwrap(),
        Some(stored.clone())
    );
    assert_eq!(users.get(other.id(), stored.id()).await.unwrap(), None);
    assert_eq!(
        users
            .find_by_email(home.id(), stored.email())
            .await
            .unwrap(),
        Some(stored.clone())
    );
    let duplicate = user(11, home.id(), "ops@example.com");
    let outcome = users
        .insert(&duplicate, &audit(103, home.id(), "user.created"))
        .await
        .unwrap();
    assert_eq!(outcome, InsertOutcome::AlreadyExists);
    assert_eq!(audit_count(&pool).await, 3);
}

#[sqlx::test(migrations = "../../migrations")]
async fn provisioning_through_the_service_stores_one_tenant_one_user_and_two_audit_rows(
    pool: PgPool,
) {
    let service = IdentityService::new(
        Arc::new(PgTenantRepository::new(pool.clone())),
        Arc::new(PgUserRepository::new(pool.clone())),
        Arc::new(FixedClock::default_start()),
        Arc::new(SequentialIds::default()),
    );
    let cmd = ProvisionUser {
        tenant_slug: TenantSlug::parse("default").unwrap(),
        tenant_name: TenantName::parse("Default").unwrap(),
        email: Email::parse("dev@stonefly.local").unwrap(),
        display_name: DisplayName::parse("Developer").unwrap(),
        role: Role::Admin,
    };

    let first = service
        .provision(cmd.clone(), AuditActor::System("test"))
        .await
        .unwrap();
    let second = service
        .provision(cmd, AuditActor::System("test"))
        .await
        .unwrap();

    assert_eq!(first, second);
    let me = service.me(&first).await.unwrap();
    assert_eq!(me.email().as_str(), "dev@stonefly.local");
    assert_eq!(audit_count(&pool).await, 2);
}

#[sqlx::test(migrations = "../../migrations")]
async fn readiness_check_passes_on_a_live_pool_and_reports_a_closed_pool_as_unavailable(
    pool: PgPool,
) {
    let check = PostgresCheck::new(pool.clone());
    check.check().await.unwrap();

    pool.close().await;

    let err = check.check().await.unwrap_err();
    assert!(matches!(err, RepoError::Unavailable(_)), "{err:?}");
}
