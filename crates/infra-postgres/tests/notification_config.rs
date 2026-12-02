//! Notification channel and route repositories against a real PostgreSQL (PR 2.2b): round
//! trips, sealed secrets kept and erased as auth profiles keep theirs, versions, names, tenant
//! scoping at every write, audit rows written with each change and holding no secret, a
//! ciphertext that does not open once moved, the seeded routes edited like any other, and the
//! lock order between a channel's delete, its edits and the route writes that name it.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "tests: a panic shows whatever other variant came back"
)]

use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use secrecy::{ExposeSecret, SecretString};
use serde_json::json;
use sqlx::PgPool;
use stonefly_application::AppError;
use stonefly_application::alerting::{
    ChannelSettings, CreateNotificationChannel, NotificationChannelService, NotificationSecrets,
    RouteService, UpdateNotificationChannel, UpdateRoute,
};
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::ports::{
    AlertingReference, AlertingWriteOutcome, ChannelSecret, CipherError,
    NotificationChannelRepository, PageRequest, RouteRepository, SealedSecret, TenantRepository,
};
use stonefly_domain::alerting::{
    ChannelToken, IncidentSeverity, NewNotificationChannel, NewRoute, NotificationChannel,
    NotificationChannelChanges, NotificationChannelConfig, NotificationChannelId,
    NotificationChannelName, Route, RouteChanges, RouteId, RouteName, RouteTarget,
    SlackConversation, WebhookUrl,
};
use stonefly_domain::identity::{Actor, Role, Tenant, TenantId, TenantName, TenantSlug, UserId};
use stonefly_domain::monitoring::LabelSelector;
use stonefly_infra_postgres::{
    PgNotificationChannelRepository, PgRouteRepository, PgTenantRepository,
};
use stonefly_testkit::{FakeCipher, FakeSigningSecrets, FixedClock, SequentialIds};
use uuid::Uuid;

fn now() -> Timestamp {
    // Microsecond precision, as PostgreSQL stores it, so round trips compare equal.
    Timestamp::constant(1_800_000_000, 123_456_000)
}

const HOME: u128 = 1;
const OTHER: u128 = 2;

const ROUTING_KEY: &str = "pd-routing-key-example-0000000001";
const OTHER_ROUTING_KEY: &str = "pd-routing-key-example-0000000002";
const WEBHOOK_URL: &str = "https://hooks.example.com/services/T000/B000/secret-path-0001";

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
        details: json!({ "n": n.to_string() }),
    }
}

async fn seed_tenants(pool: &PgPool) {
    let repo = PgTenantRepository::new(pool.clone());
    for (n, slug) in [(HOME, "home"), (OTHER, "other")] {
        let t = Tenant::new(
            tenant(n),
            TenantSlug::parse(slug).unwrap(),
            TenantName::parse(slug).unwrap(),
            now(),
        );
        repo.insert(&t, &audit(9000 + n, tenant(n), "tenant.created"))
            .await
            .unwrap();
        // The operator the services act as, whom the audit log names.
        sqlx::query(
            "insert into users (id, tenant_id, email, display_name, role, created_at, updated_at, version)
             values ($1, $2, $3, 'Operator', 'operator', now(), now(), 1)",
        )
        .bind(Uuid::from_u128(70 + n))
        .bind(tenant(n).as_uuid())
        .bind(format!("operator@{slug}.example.com"))
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn audit_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>("select count(*) from audit_log")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn page() -> PageRequest {
    PageRequest {
        after: None,
        limit: 50,
    }
}

fn sealed(tag: u8) -> SealedSecret {
    SealedSecret {
        key_id: format!("key-{tag}"),
        ciphertext: vec![tag; 24],
    }
}

fn pager(n: u128, tenant_n: u128, name: &str) -> NotificationChannel {
    NotificationChannel::new(NewNotificationChannel {
        id: NotificationChannelId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(tenant_n),
        name: NotificationChannelName::parse(name).unwrap(),
        config: NotificationChannelConfig::PagerDuty,
        secret_summary: "routing key ending in 0001".to_owned(),
        now: now(),
    })
}

fn slack(n: u128, tenant_n: u128, name: &str) -> NotificationChannel {
    NotificationChannel::new(NewNotificationChannel {
        id: NotificationChannelId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(tenant_n),
        name: NotificationChannelName::parse(name).unwrap(),
        config: NotificationChannelConfig::Slack {
            slack_channel: SlackConversation::parse("#noc-alerts").unwrap(),
        },
        secret_summary: "bot token set".to_owned(),
        now: now(),
    })
}

fn route(n: u128, tenant_n: u128, name: &str, channels: &[NotificationChannelId]) -> Route {
    Route::new(NewRoute {
        id: RouteId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(tenant_n),
        name: RouteName::parse(name).unwrap(),
        target: RouteTarget::new(
            [IncidentSeverity::Critical],
            LabelSelector::parse("tier=premium").unwrap(),
            channels.iter().copied(),
        )
        .unwrap(),
        now: now(),
    })
}

async fn secret_columns(
    pool: &PgPool,
    id: NotificationChannelId,
) -> (Option<String>, Option<Vec<u8>>, Option<i64>) {
    sqlx::query_as(
        "select secret_key_id, secret_ciphertext, secret_generation
           from notification_channels where id = $1",
    )
    .bind(id.as_uuid())
    .fetch_one(pool)
    .await
    .unwrap()
}

// --- notification channels -------------------------------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn a_notification_channel_round_trips_with_its_secret_versions_and_names(pool: PgPool) {
    seed_tenants(&pool).await;
    let repo = PgNotificationChannelRepository::new(pool.clone());
    let pd = pager(100, HOME, "Pager");
    let chat = slack(101, HOME, "Chat");
    let before = audit_count(&pool).await;
    for (channel, secret) in [(&pd, sealed(1)), (&chat, sealed(2))] {
        assert_eq!(
            repo.insert(
                channel,
                &secret,
                &audit(1 + u128::from(secret.ciphertext[0]), tenant(HOME), "x")
            )
            .await
            .unwrap(),
            AlertingWriteOutcome::Written
        );
    }
    assert_eq!(audit_count(&pool).await, before + 2);
    assert_eq!(
        repo.get(tenant(HOME), pd.id()).await.unwrap(),
        Some(pd.clone())
    );
    assert_eq!(
        repo.get(tenant(HOME), chat.id()).await.unwrap(),
        Some(chat.clone())
    );
    assert_eq!(repo.get(tenant(OTHER), pd.id()).await.unwrap(), None);
    let listed = repo.list(tenant(HOME), page()).await.unwrap().items;
    assert_eq!(listed, [pd.clone(), chat.clone()]);
    let stored = repo
        .sealed_secret(tenant(HOME), pd.id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((stored.sealed, stored.generation), (sealed(1), 1));
    assert_eq!(
        repo.sealed_secret(tenant(OTHER), pd.id()).await.unwrap(),
        None
    );

    // Names are unique among the tenant's live channels, ignoring case.
    assert_eq!(
        repo.insert(
            &pager(102, HOME, "PAGER"),
            &sealed(3),
            &audit(10, tenant(HOME), "x")
        )
        .await
        .unwrap(),
        AlertingWriteOutcome::NameTaken
    );
    assert_eq!(
        repo.insert(
            &pager(103, OTHER, "Pager"),
            &sealed(3),
            &audit(11, tenant(OTHER), "x")
        )
        .await
        .unwrap(),
        AlertingWriteOutcome::Written
    );

    // A rename keeps the secret and its generation.
    let renamed = pd
        .apply(
            NotificationChannelChanges {
                name: Some(NotificationChannelName::parse("Pager 2").unwrap()),
                ..NotificationChannelChanges::default()
            },
            now(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        repo.update(&renamed, None, 1, &audit(12, tenant(HOME), "x"))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(secret_columns(&pool, pd.id()).await.2, Some(1));
    assert_eq!(
        repo.get(tenant(HOME), pd.id())
            .await
            .unwrap()
            .unwrap()
            .secret_summary(),
        "routing key ending in 0001"
    );
    // A replaced secret moves its generation with it.
    let replaced = renamed
        .apply(
            NotificationChannelChanges {
                secret_summary: Some("routing key ending in 0002".to_owned()),
                ..NotificationChannelChanges::default()
            },
            now(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        repo.update(
            &replaced,
            Some(&sealed(4)),
            2,
            &audit(13, tenant(HOME), "x")
        )
        .await
        .unwrap(),
        AlertingWriteOutcome::Written
    );
    let stored = repo
        .sealed_secret(tenant(HOME), pd.id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((stored.sealed, stored.generation), (sealed(4), 2));
    assert_eq!(
        repo.get(tenant(HOME), pd.id()).await.unwrap(),
        Some(replaced.clone())
    );

    // Stale versions and name clashes on update.
    assert_eq!(
        repo.update(&replaced, None, 2, &audit(14, tenant(HOME), "x"))
            .await
            .unwrap(),
        AlertingWriteOutcome::VersionConflict { current: 3 }
    );
    let clash = chat
        .apply(
            NotificationChannelChanges {
                name: Some(NotificationChannelName::parse("pager 2").unwrap()),
                ..NotificationChannelChanges::default()
            },
            now(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        repo.update(&clash, None, 1, &audit(15, tenant(HOME), "x"))
            .await
            .unwrap(),
        AlertingWriteOutcome::NameTaken
    );
    assert_eq!(
        repo.delete(
            tenant(HOME),
            pd.id(),
            1,
            now(),
            &audit(16, tenant(HOME), "x")
        )
        .await
        .unwrap(),
        AlertingWriteOutcome::VersionConflict { current: 3 }
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_stored_slack_channel_without_its_conversation_is_corrupt_not_a_default(pool: PgPool) {
    seed_tenants(&pool).await;
    let repo = PgNotificationChannelRepository::new(pool.clone());
    let chat = slack(101, HOME, "Chat");
    repo.insert(&chat, &sealed(1), &audit(1, tenant(HOME), "x"))
        .await
        .unwrap();
    sqlx::query("update notification_channels set config = '{\"slack_channel\": 7}' where id = $1")
        .bind(chat.id().as_uuid())
        .execute(&pool)
        .await
        .unwrap();
    assert!(repo.get(tenant(HOME), chat.id()).await.is_err());
}

#[sqlx::test(migrations = "../../migrations")]
async fn another_tenants_channel_or_route_is_never_written(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgNotificationChannelRepository::new(pool.clone());
    let routes = PgRouteRepository::new(pool.clone());
    let theirs = pager(100, OTHER, "Theirs");
    channels
        .insert(&theirs, &sealed(1), &audit(1, tenant(OTHER), "x"))
        .await
        .unwrap();
    let their_route = route(200, OTHER, "Night", &[theirs.id()]);
    routes
        .insert(&their_route, &audit(2, tenant(OTHER), "x"))
        .await
        .unwrap();
    let before = audit_count(&pool).await;

    // The same ids, written as the home tenant's.
    let mine = pager(100, HOME, "Mine")
        .apply(
            NotificationChannelChanges {
                name: Some(NotificationChannelName::parse("Mine 2").unwrap()),
                ..NotificationChannelChanges::default()
            },
            now(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        channels
            .update(&mine, Some(&sealed(9)), 1, &audit(3, tenant(HOME), "x"))
            .await
            .unwrap(),
        AlertingWriteOutcome::NotFound
    );
    assert_eq!(
        channels
            .delete(
                tenant(HOME),
                theirs.id(),
                1,
                now(),
                &audit(4, tenant(HOME), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::NotFound
    );
    let my_route = route(200, HOME, "Night 2", &[]);
    let my_route = my_route
        .apply(
            RouteChanges {
                name: Some(RouteName::parse("Night 3").unwrap()),
                ..RouteChanges::default()
            },
            now(),
        )
        .unwrap();
    assert_eq!(
        routes
            .update(&my_route, 1, &audit(5, tenant(HOME), "x"))
            .await
            .unwrap(),
        AlertingWriteOutcome::NotFound
    );
    assert_eq!(
        routes
            .delete(
                tenant(HOME),
                their_route.id(),
                1,
                now(),
                &audit(6, tenant(HOME), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::NotFound
    );
    // A home route naming their channel.
    assert_eq!(
        routes
            .insert(
                &route(201, HOME, "Theirs too", &[theirs.id()]),
                &audit(7, tenant(HOME), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::MissingReference(AlertingReference::NotificationChannel)
    );
    assert_eq!(audit_count(&pool).await, before);
    assert_eq!(
        channels.get(tenant(OTHER), theirs.id()).await.unwrap(),
        Some(theirs.clone())
    );
    assert_eq!(
        channels
            .sealed_secret(tenant(OTHER), theirs.id())
            .await
            .unwrap()
            .unwrap()
            .sealed,
        sealed(1)
    );
    assert_eq!(
        routes.get(tenant(OTHER), their_route.id()).await.unwrap(),
        Some(their_route)
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_channel_a_live_route_sends_to_is_kept_and_a_deleted_one_loses_its_secret(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgNotificationChannelRepository::new(pool.clone());
    let routes = PgRouteRepository::new(pool.clone());
    let pd = pager(100, HOME, "Pager");
    let chat = slack(101, HOME, "Chat");
    for (channel, n) in [(&pd, 1), (&chat, 2)] {
        channels
            .insert(
                channel,
                &sealed(n),
                &audit(u128::from(n), tenant(HOME), "x"),
            )
            .await
            .unwrap();
    }
    let night = route(200, HOME, "Night", &[pd.id(), chat.id()]);
    let day = route(201, HOME, "Day", &[pd.id()]);
    for (r, n) in [(&night, 3), (&day, 4)] {
        assert_eq!(
            routes
                .insert(r, &audit(n, tenant(HOME), "x"))
                .await
                .unwrap(),
            AlertingWriteOutcome::Written
        );
    }
    assert_eq!(
        routes.get(tenant(HOME), night.id()).await.unwrap(),
        Some(night.clone())
    );
    assert_eq!(
        channels
            .delete(
                tenant(HOME),
                pd.id(),
                1,
                now(),
                &audit(5, tenant(HOME), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::InUse {
            by: AlertingReference::Route,
            count: 2
        }
    );
    // Taken out of one route, deleted with the other: neither holds it any more.
    let narrowed = night
        .apply(
            RouteChanges {
                target: Some(
                    RouteTarget::new(
                        [IncidentSeverity::Critical],
                        LabelSelector::default(),
                        [chat.id()],
                    )
                    .unwrap(),
                ),
                ..RouteChanges::default()
            },
            now(),
        )
        .unwrap();
    assert_eq!(
        routes
            .update(&narrowed, 1, &audit(6, tenant(HOME), "x"))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(
        routes.get(tenant(HOME), night.id()).await.unwrap(),
        Some(narrowed)
    );
    assert_eq!(
        routes
            .delete(
                tenant(HOME),
                day.id(),
                1,
                now(),
                &audit(7, tenant(HOME), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(routes.get(tenant(HOME), day.id()).await.unwrap(), None);
    assert_eq!(
        routes.all(tenant(HOME)).await.unwrap().len(),
        3,
        "Pages, Chat, Night"
    );
    assert_eq!(
        channels
            .delete(
                tenant(HOME),
                pd.id(),
                1,
                now(),
                &audit(8, tenant(HOME), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(secret_columns(&pool, pd.id()).await, (None, None, None));
    assert_eq!(channels.get(tenant(HOME), pd.id()).await.unwrap(), None);
    assert_eq!(
        channels.sealed_secret(tenant(HOME), pd.id()).await.unwrap(),
        None
    );
    // A route can no longer name it, and a new channel may take its name.
    assert_eq!(
        routes
            .insert(
                &route(202, HOME, "Late", &[pd.id()]),
                &audit(9, tenant(HOME), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::MissingReference(AlertingReference::NotificationChannel)
    );
    assert_eq!(
        channels
            .insert(
                &pager(103, HOME, "Pager"),
                &sealed(5),
                &audit(10, tenant(HOME), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_route_round_trips_with_versions_and_names(pool: PgPool) {
    seed_tenants(&pool).await;
    let routes = PgRouteRepository::new(pool.clone());
    let night = route(200, HOME, "Night", &[]);
    let before = audit_count(&pool).await;
    routes
        .insert(&night, &audit(1, tenant(HOME), "x"))
        .await
        .unwrap();
    assert_eq!(audit_count(&pool).await, before + 1);
    assert_eq!(
        routes.get(tenant(HOME), night.id()).await.unwrap(),
        Some(night.clone())
    );
    assert_eq!(routes.get(tenant(OTHER), night.id()).await.unwrap(), None);
    assert_eq!(
        routes
            .insert(
                &route(201, HOME, "pages", &[]),
                &audit(2, tenant(HOME), "x")
            )
            .await
            .unwrap(),
        AlertingWriteOutcome::NameTaken,
        "the seeded Pages holds the name"
    );
    assert_eq!(
        routes
            .update(&night, 7, &audit(3, tenant(HOME), "x"))
            .await
            .unwrap(),
        AlertingWriteOutcome::VersionConflict { current: 1 }
    );
    let paged = routes
        .list(
            tenant(HOME),
            PageRequest {
                after: None,
                limit: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(paged.items.len(), 2);
    let rest = routes
        .list(
            tenant(HOME),
            PageRequest {
                after: paged.next_after,
                limit: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(rest.items.len(), 1);
    assert_eq!(rest.next_after, None);
}

// --- sealing through the services --------------------------------------------------------------

fn operator(tenant_n: u128) -> Actor {
    Actor::new(
        tenant(tenant_n),
        UserId::from_uuid(Uuid::from_u128(70 + tenant_n)),
        Role::Operator,
    )
}

struct Sealing {
    channels: NotificationChannelService,
    secrets: NotificationSecrets,
    ids: Arc<SequentialIds>,
}

fn sealing(pool: &PgPool) -> Sealing {
    let repo = Arc::new(PgNotificationChannelRepository::new(pool.clone()));
    let cipher = Arc::new(FakeCipher::default());
    let ids = Arc::new(SequentialIds::default());
    Sealing {
        channels: NotificationChannelService::new(
            repo.clone(),
            cipher.clone(),
            Arc::new(FakeSigningSecrets::default()),
            Arc::new(FixedClock::default_start()),
            ids.clone(),
        ),
        secrets: NotificationSecrets::new(repo, cipher),
        ids,
    }
}

fn create_pager(name: &str, key: &str) -> CreateNotificationChannel {
    CreateNotificationChannel {
        name: NotificationChannelName::parse(name).unwrap(),
        settings: ChannelSettings::PagerDuty {
            routing_key: ChannelToken::parse("routing_key", SecretString::from(key)).unwrap(),
        },
    }
}

/// Copies one channel's stored secret columns over another's, as someone with write access
/// to the database might.
async fn copy_secret(pool: &PgPool, from: NotificationChannelId, to: NotificationChannelId) {
    sqlx::query(
        "update notification_channels target
            set secret_key_id = source.secret_key_id,
                secret_ciphertext = source.secret_ciphertext
           from notification_channels source
          where source.id = $1 and target.id = $2",
    )
    .bind(from.as_uuid())
    .bind(to.as_uuid())
    .execute(pool)
    .await
    .unwrap();
}

fn refused(result: &Result<Option<stonefly_application::ports::OpenedChannel>, AppError>) {
    assert!(
        matches!(result, Err(AppError::Secrets(CipherError::Open))),
        "{result:?}"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_ciphertext_moved_to_another_channel_tenant_or_generation_does_not_open(pool: PgPool) {
    seed_tenants(&pool).await;
    let s = sealing(&pool);
    let mine = s
        .channels
        .create(&operator(HOME), create_pager("Mine", ROUTING_KEY))
        .await
        .unwrap()
        .channel;
    let sibling = s
        .channels
        .create(&operator(HOME), create_pager("Sibling", OTHER_ROUTING_KEY))
        .await
        .unwrap()
        .channel;
    let theirs = s
        .channels
        .create(&operator(OTHER), create_pager("Theirs", OTHER_ROUTING_KEY))
        .await
        .unwrap()
        .channel;
    match s
        .secrets
        .open(tenant(HOME), mine.id())
        .await
        .unwrap()
        .unwrap()
        .secret
    {
        ChannelSecret::PagerDuty { routing_key } => {
            assert_eq!(routing_key.expose_secret(), ROUTING_KEY);
        }
        other => panic!("{other:?}"),
    }
    // Nothing secret is stored in clear, nor in the audit log.
    let clear: i64 = sqlx::query_scalar(
        "select count(*) from notification_channels
          where position($1::bytea in secret_ciphertext) > 0 or secret_summary like '%' || $2 || '%'",
    )
    .bind(ROUTING_KEY.as_bytes())
    .bind(ROUTING_KEY)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(clear, 0);
    let audited: Vec<serde_json::Value> =
        sqlx::query_scalar("select details from audit_log where action like 'notification_%'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(audited.len(), 3);
    for details in audited {
        let raw = details.to_string();
        assert!(!raw.contains(ROUTING_KEY) && !raw.contains(OTHER_ROUTING_KEY));
        assert!(!raw.contains("ending in"), "no summary either: {raw}");
    }

    // Another channel's ciphertext, of the same tenant and generation.
    copy_secret(&pool, mine.id(), sibling.id()).await;
    refused(&s.secrets.open(tenant(HOME), sibling.id()).await);
    // Another tenant's.
    copy_secret(&pool, mine.id(), theirs.id()).await;
    refused(&s.secrets.open(tenant(OTHER), theirs.id()).await);

    // An older generation's: the replaced key's ciphertext put back over the new one.
    let old: Vec<u8> =
        sqlx::query_scalar("select secret_ciphertext from notification_channels where id = $1")
            .bind(mine.id().as_uuid())
            .fetch_one(&pool)
            .await
            .unwrap();
    s.channels
        .update(
            &operator(HOME),
            mine.id(),
            UpdateNotificationChannel {
                version: 1,
                name: None,
                slack_channel: None,
                routing_key: Some(
                    ChannelToken::parse("routing_key", SecretString::from(OTHER_ROUTING_KEY))
                        .unwrap(),
                ),
                bot_token: None,
                url: None,
                rotate_signing_secret: false,
            },
        )
        .await
        .unwrap();
    assert!(s.secrets.open(tenant(HOME), mine.id()).await.is_ok());
    sqlx::query("update notification_channels set secret_ciphertext = $2 where id = $1")
        .bind(mine.id().as_uuid())
        .bind(old)
        .execute(&pool)
        .await
        .unwrap();
    refused(&s.secrets.open(tenant(HOME), mine.id()).await);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_webhook_keeps_its_url_and_signing_secret_sealed_and_its_host_shown(pool: PgPool) {
    seed_tenants(&pool).await;
    let s = sealing(&pool);
    let saved = s
        .channels
        .create(
            &operator(HOME),
            CreateNotificationChannel {
                name: NotificationChannelName::parse("Hook").unwrap(),
                settings: ChannelSettings::Webhook {
                    url: WebhookUrl::parse(&SecretString::from(WEBHOOK_URL)).unwrap(),
                },
            },
        )
        .await
        .unwrap();
    let shown = saved.signing_secret.unwrap();
    let repo = PgNotificationChannelRepository::new(pool.clone());
    let stored = repo
        .get(tenant(HOME), saved.channel.id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.secret_summary(), "https://hooks.example.com");
    match s
        .secrets
        .open(tenant(HOME), stored.id())
        .await
        .unwrap()
        .unwrap()
        .secret
    {
        ChannelSecret::Webhook {
            url,
            signing_secret,
        } => {
            assert_eq!(url.expose_secret(), WEBHOOK_URL);
            assert_eq!(signing_secret.expose_secret(), shown.expose_secret());
        }
        other => panic!("{other:?}"),
    }

    // A rotation opens the stored URL and seals it again with a new signing secret under the
    // next generation, so the old ciphertext put back does not open.
    let old: Vec<u8> =
        sqlx::query_scalar("select secret_ciphertext from notification_channels where id = $1")
            .bind(stored.id().as_uuid())
            .fetch_one(&pool)
            .await
            .unwrap();
    let rotated = s
        .channels
        .update(
            &operator(HOME),
            stored.id(),
            UpdateNotificationChannel {
                version: 1,
                name: None,
                slack_channel: None,
                routing_key: None,
                bot_token: None,
                url: None,
                rotate_signing_secret: true,
            },
        )
        .await
        .unwrap();
    let new = rotated.signing_secret.unwrap();
    assert_ne!(new.expose_secret(), shown.expose_secret());
    assert_eq!(
        (
            rotated.channel.version(),
            rotated.channel.secret_generation()
        ),
        (2, 2)
    );
    match s
        .secrets
        .open(tenant(HOME), stored.id())
        .await
        .unwrap()
        .unwrap()
        .secret
    {
        ChannelSecret::Webhook {
            url,
            signing_secret,
        } => {
            assert_eq!(url.expose_secret(), WEBHOOK_URL);
            assert_eq!(signing_secret.expose_secret(), new.expose_secret());
        }
        other => panic!("{other:?}"),
    }
    let audited: serde_json::Value = sqlx::query_scalar(
        "select details from audit_log where action = 'notification_channel.updated'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        audited["secret_replaced"],
        serde_json::json!({ "url": false, "signing_secret": true })
    );
    let raw = audited.to_string();
    assert!(!raw.contains(new.expose_secret()) && !raw.contains("hooks.example.com"));
    sqlx::query("update notification_channels set secret_ciphertext = $2 where id = $1")
        .bind(stored.id().as_uuid())
        .bind(old)
        .execute(&pool)
        .await
        .unwrap();
    refused(&s.secrets.open(tenant(HOME), stored.id()).await);
}

// --- the seeded routes ---------------------------------------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn the_seeded_routes_are_edited_and_deleted_like_any_route(pool: PgPool) {
    seed_tenants(&pool).await;
    let s = sealing(&pool);
    let pd = s
        .channels
        .create(&operator(HOME), create_pager("Pager", ROUTING_KEY))
        .await
        .unwrap()
        .channel;
    let routes = RouteService::new(
        Arc::new(PgRouteRepository::new(pool.clone())),
        Arc::new(FixedClock::default_start()),
        s.ids.clone(),
    );
    let seeded = routes.list(&operator(HOME), page()).await.unwrap().items;
    let find = |name: &str| {
        seeded
            .iter()
            .find(|r| r.name().as_str() == name)
            .cloned()
            .unwrap()
    };
    let (pages, chat) = (find("Pages"), find("Chat"));
    let edited = routes
        .update(
            &operator(HOME),
            pages.id(),
            UpdateRoute {
                version: 1,
                name: Some(RouteName::parse("Pages (night)").unwrap()),
                severities: None,
                selector: None,
                channel_ids: Some(vec![pd.id()]),
            },
        )
        .await
        .unwrap();
    assert_eq!(edited.version(), 2);
    assert_eq!(
        routes.get(&operator(HOME), pages.id()).await.unwrap(),
        edited
    );
    assert_eq!(edited.target().channels().collect::<Vec<_>>(), [pd.id()]);
    routes.delete(&operator(HOME), chat.id(), 1).await.unwrap();
    let left: Vec<_> = routes
        .list(&operator(HOME), page())
        .await
        .unwrap()
        .items
        .iter()
        .map(|r| r.name().as_str().to_owned())
        .collect();
    assert_eq!(left, ["Pages (night)"]);
    // The other tenant's seeded routes are untouched.
    assert_eq!(
        routes
            .list(&operator(OTHER), page())
            .await
            .unwrap()
            .items
            .len(),
        2
    );
    // Pages now holds the channel.
    assert!(matches!(
        s.channels.delete(&operator(HOME), pd.id(), 1).await,
        Err(AppError::Conflict(_))
    ));
}

// --- lock order between a channel and the route writes naming it ---------------------------------

/// Whether `task` is still waiting after a moment.
async fn still_waiting<T>(task: &tokio::task::JoinHandle<T>) -> bool {
    tokio::time::sleep(Duration::from_millis(300)).await;
    !task.is_finished()
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_channel_delete_waits_for_a_route_write_naming_it_and_then_counts_it(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgNotificationChannelRepository::new(pool.clone());
    let pd = pager(100, HOME, "Pager");
    channels
        .insert(&pd, &sealed(1), &audit(1, tenant(HOME), "x"))
        .await
        .unwrap();
    // A route write in flight: it holds the channel as the route repository does.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("select id from notification_channels where id = $1 for key share")
        .bind(pd.id().as_uuid())
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "insert into notification_routes (id, tenant_id, name, severities, selector, created_at, updated_at, version)
         values ($1, $2, 'Night', array['critical'], '{}', now(), now(), 1)",
    )
    .bind(Uuid::from_u128(200))
    .bind(tenant(HOME).as_uuid())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "insert into notification_route_channels (tenant_id, route_id, channel_id) values ($1, $2, $3)",
    )
    .bind(tenant(HOME).as_uuid())
    .bind(Uuid::from_u128(200))
    .bind(pd.id().as_uuid())
    .execute(&mut *tx)
    .await
    .unwrap();
    let delete = {
        let channels = channels.clone();
        let id = pd.id();
        tokio::spawn(async move {
            channels
                .delete(tenant(HOME), id, 1, now(), &audit(2, tenant(HOME), "x"))
                .await
        })
    };
    assert!(
        still_waiting(&delete).await,
        "the delete waits for the route write"
    );
    tx.commit().await.unwrap();
    assert_eq!(
        delete.await.unwrap().unwrap(),
        AlertingWriteOutcome::InUse {
            by: AlertingReference::Route,
            count: 1
        }
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_channel_edit_never_waits_for_a_route_write_naming_it(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgNotificationChannelRepository::new(pool.clone());
    let pd = pager(100, HOME, "Pager");
    channels
        .insert(&pd, &sealed(1), &audit(1, tenant(HOME), "x"))
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("select id from notification_channels where id = $1 for key share")
        .bind(pd.id().as_uuid())
        .execute(&mut *tx)
        .await
        .unwrap();
    let edited = pd
        .apply(
            NotificationChannelChanges {
                secret_summary: Some("routing key set".to_owned()),
                ..NotificationChannelChanges::default()
            },
            now(),
        )
        .unwrap()
        .unwrap();
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        channels.update(&edited, Some(&sealed(2)), 1, &audit(2, tenant(HOME), "x")),
    )
    .await
    .expect("an edit does not wait for a route write")
    .unwrap();
    assert_eq!(outcome, AlertingWriteOutcome::Written);
    tx.commit().await.unwrap();
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_route_write_naming_a_channel_being_deleted_waits_and_is_refused(pool: PgPool) {
    seed_tenants(&pool).await;
    let channels = PgNotificationChannelRepository::new(pool.clone());
    let pd = pager(100, HOME, "Pager");
    channels
        .insert(&pd, &sealed(1), &audit(1, tenant(HOME), "x"))
        .await
        .unwrap();
    // A delete in flight, holding the row as the channel repository does.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("select id from notification_channels where id = $1 for update")
        .bind(pd.id().as_uuid())
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "update notification_channels
            set deleted_at = now(), version = version + 1,
                secret_key_id = null, secret_ciphertext = null, secret_generation = null
          where id = $1",
    )
    .bind(pd.id().as_uuid())
    .execute(&mut *tx)
    .await
    .unwrap();
    let insert = {
        let routes = PgRouteRepository::new(pool.clone());
        let night = route(200, HOME, "Night", &[pd.id()]);
        tokio::spawn(async move { routes.insert(&night, &audit(2, tenant(HOME), "x")).await })
    };
    assert!(
        still_waiting(&insert).await,
        "the route write waits for the delete"
    );
    tx.commit().await.unwrap();
    assert_eq!(
        insert.await.unwrap().unwrap(),
        AlertingWriteOutcome::MissingReference(AlertingReference::NotificationChannel)
    );
}
