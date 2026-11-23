#![allow(clippy::unwrap_used, reason = "tests")]

use std::sync::Arc;

use stonefly_application::AppError;
use stonefly_application::audit::AuditActor;
use stonefly_application::identity::{IdentityService, ProvisionUser};
use stonefly_domain::identity::{DisplayName, Email, Role, TenantName, TenantSlug};
use stonefly_testkit::{FixedClock, InMemoryIdentityStore, SequentialIds};

struct Harness {
    store: Arc<InMemoryIdentityStore>,
    service: IdentityService,
}

fn harness() -> Harness {
    let store = Arc::new(InMemoryIdentityStore::default());
    let service = IdentityService::new(
        store.clone(),
        store.clone(),
        Arc::new(FixedClock::default_start()),
        Arc::new(SequentialIds::default()),
    );
    Harness { store, service }
}

fn provision(email: &str, role: Role) -> ProvisionUser {
    ProvisionUser {
        tenant_slug: TenantSlug::parse("default").unwrap(),
        tenant_name: TenantName::parse("Default").unwrap(),
        email: Email::parse(email).unwrap(),
        display_name: DisplayName::parse("Ops").unwrap(),
        role,
    }
}

#[tokio::test]
async fn first_provision_creates_tenant_and_user_with_audit_entries() {
    let h = harness();

    let actor = h
        .service
        .provision(
            provision("ops@example.com", Role::Admin),
            AuditActor::System("test"),
        )
        .await
        .unwrap();

    assert_eq!(actor.role(), Role::Admin);
    assert_eq!((h.store.tenant_count(), h.store.user_count()), (1, 1));
    let actions: Vec<_> = h.store.audit_entries().iter().map(|e| e.action).collect();
    assert_eq!(actions, ["tenant.created", "user.created"]);
}

#[tokio::test]
async fn provisioning_again_is_idempotent_and_keeps_the_stored_role() {
    let h = harness();
    let by = AuditActor::System("test");
    let first = h
        .service
        .provision(provision("ops@example.com", Role::Viewer), by.clone())
        .await
        .unwrap();

    let second = h
        .service
        .provision(provision("OPS@example.com", Role::Admin), by)
        .await
        .unwrap();

    assert_eq!(first, second);
    assert_eq!(second.role(), Role::Viewer);
    assert_eq!(h.store.audit_entries().len(), 2);
}

#[tokio::test]
async fn me_returns_the_actors_user() {
    let h = harness();
    let actor = h
        .service
        .provision(
            provision("ops@example.com", Role::Operator),
            AuditActor::System("test"),
        )
        .await
        .unwrap();

    let me = h.service.me(&actor).await.unwrap();

    assert_eq!(me.id(), actor.user());
    assert_eq!(me.email().as_str(), "ops@example.com");
}

#[tokio::test]
async fn me_reports_an_outage_as_unavailable() {
    let h = harness();
    let actor = h
        .service
        .provision(
            provision("ops@example.com", Role::Operator),
            AuditActor::System("test"),
        )
        .await
        .unwrap();
    h.store.set_available(false);

    let err = h.service.me(&actor).await.unwrap_err();

    assert!(matches!(err, AppError::Unavailable(_)), "{err:?}");
}
