//! The notification configuration services (PR 2.2b): permissions checked before anything is
//! read or written, secrets sealed for their channel and generation and opened only for
//! delivery, a webhook's signing secret shown on create and on rotation only, settings of
//! another kind refused by field, audit entries that hold no secret, versions, no-op edits that
//! write nothing, and routes checked with the stored parts an update leaves out.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "tests: a panic shows whatever other variant came back"
)]

use std::sync::Arc;

use secrecy::{ExposeSecret, SecretString};
use stonefly_application::AppError;
use stonefly_application::alerting::{
    ChannelSettings, CreateNotificationChannel, CreateRoute, NotificationChannelService,
    NotificationSecrets, RouteService, UpdateNotificationChannel, UpdateRoute,
};
use stonefly_application::ports::{
    ChannelSecret, Cipher, CipherError, NotificationChannelRepository, PageRequest, SecretContext,
    SecretPurpose,
};
use stonefly_domain::alerting::{
    ChannelToken, IncidentSeverity, NotificationChannel, NotificationChannelConfig,
    NotificationChannelId, NotificationChannelName, RouteName, RouteTarget, SlackConversation,
    WebhookUrl,
};
use stonefly_domain::identity::{Actor, Role, TenantId, UserId};
use stonefly_domain::monitoring::LabelSelector;
use stonefly_testkit::{
    FakeCipher, FakeSigningSecrets, FixedClock, InMemoryAlertingStore, SequentialIds,
};
use uuid::Uuid;

const ROUTING_KEY: &str = "pd-routing-key-example-0000000001";
const OTHER_ROUTING_KEY: &str = "pd-routing-key-example-0000000002";
// Split so no scanner sees a Slack token shape whole.
const BOT_TOKEN: &str = concat!("xox", "b-", "1234-5678-example-token-0001");
const OTHER_BOT_TOKEN: &str = concat!("xox", "b-", "1234-5678-example-token-0002");
const WEBHOOK_URL: &str = "https://hooks.example.com/services/T000/B000/secret-path-0001";
const OTHER_WEBHOOK_URL: &str = "https://hooks.example.com/services/T000/B000/secret-path-0002";

fn actor_in(tenant: u128, role: Role) -> Actor {
    Actor::new(
        TenantId::from_uuid(Uuid::from_u128(tenant)),
        UserId::from_uuid(Uuid::from_u128(2)),
        role,
    )
}

fn operator() -> Actor {
    actor_in(1, Role::Operator)
}

struct Services {
    store: Arc<InMemoryAlertingStore>,
    cipher: Arc<FakeCipher>,
    channels: NotificationChannelService,
    routes: RouteService,
    secrets: NotificationSecrets,
}

fn services() -> Services {
    let store = Arc::new(InMemoryAlertingStore::default());
    let cipher = Arc::new(FakeCipher::default());
    let clock = Arc::new(FixedClock::default_start());
    let ids = Arc::new(SequentialIds::default());
    Services {
        channels: NotificationChannelService::new(
            store.clone(),
            cipher.clone(),
            Arc::new(FakeSigningSecrets::default()),
            clock.clone(),
            ids.clone(),
        ),
        routes: RouteService::new(store.clone(), clock, ids),
        secrets: NotificationSecrets::new(store.clone(), cipher.clone()),
        store,
        cipher,
    }
}

fn token(field: &'static str, raw: &str) -> ChannelToken {
    ChannelToken::parse(field, SecretString::from(raw)).unwrap()
}

fn url(raw: &str) -> WebhookUrl {
    WebhookUrl::parse(&SecretString::from(raw)).unwrap()
}

fn name(raw: &str) -> NotificationChannelName {
    NotificationChannelName::parse(raw).unwrap()
}

fn pagerduty(channel: &str) -> CreateNotificationChannel {
    CreateNotificationChannel {
        name: name(channel),
        settings: ChannelSettings::PagerDuty {
            routing_key: token("routing_key", ROUTING_KEY),
        },
    }
}

fn slack(channel: &str) -> CreateNotificationChannel {
    CreateNotificationChannel {
        name: name(channel),
        settings: ChannelSettings::Slack {
            slack_channel: SlackConversation::parse("#noc-alerts").unwrap(),
            bot_token: token("bot_token", BOT_TOKEN),
        },
    }
}

fn webhook(channel: &str) -> CreateNotificationChannel {
    CreateNotificationChannel {
        name: name(channel),
        settings: ChannelSettings::Webhook {
            url: url(WEBHOOK_URL),
        },
    }
}

fn no_channel_changes(version: i64) -> UpdateNotificationChannel {
    UpdateNotificationChannel {
        version,
        name: None,
        slack_channel: None,
        routing_key: None,
        bot_token: None,
        url: None,
        rotate_signing_secret: false,
    }
}

fn route(route_name: &str, channels: &[NotificationChannelId]) -> CreateRoute {
    CreateRoute {
        name: RouteName::parse(route_name).unwrap(),
        target: RouteTarget::new(
            [IncidentSeverity::Critical],
            LabelSelector::default(),
            channels.iter().copied(),
        )
        .unwrap(),
    }
}

fn no_route_changes(version: i64) -> UpdateRoute {
    UpdateRoute {
        version,
        name: None,
        severities: None,
        selector: None,
        channel_ids: None,
    }
}

fn page() -> PageRequest {
    PageRequest {
        after: None,
        limit: 50,
    }
}

fn fields(error: &AppError) -> Vec<String> {
    match error {
        AppError::Validation(errors) => errors
            .as_slice()
            .iter()
            .map(|e| e.field.to_string())
            .collect(),
        other => panic!("not a validation error: {other:?}"),
    }
}

async fn opened(s: &Services, channel: &NotificationChannel) -> ChannelSecret {
    s.secrets
        .open(channel.tenant_id(), channel.id())
        .await
        .unwrap()
        .unwrap()
        .secret
}

#[tokio::test]
async fn writes_need_alerting_write_and_reads_alerting_read() {
    let s = services();
    let viewer = actor_in(1, Role::Viewer);
    let saved = s
        .channels
        .create(&operator(), pagerduty("Pager"))
        .await
        .unwrap();
    let id = saved.channel.id();
    let audited = s.store.audit_entries().len();

    for result in [
        s.channels
            .create(&viewer, pagerduty("Other"))
            .await
            .map(|_| ()),
        s.channels
            .update(&viewer, id, no_channel_changes(1))
            .await
            .map(|_| ()),
        s.channels.delete(&viewer, id, 1).await,
        s.routes
            .create(&viewer, route("Night", &[]))
            .await
            .map(|_| ()),
    ] {
        assert!(matches!(result, Err(AppError::Forbidden(_))), "{result:?}");
    }
    assert_eq!(s.store.audit_entries().len(), audited);
    assert_eq!(
        s.channels.list(&viewer, page()).await.unwrap().items.len(),
        1
    );
    assert_eq!(s.channels.get(&viewer, id).await.unwrap(), saved.channel);
    assert!(
        s.routes
            .list(&viewer, page())
            .await
            .unwrap()
            .items
            .is_empty()
    );
}

#[tokio::test]
async fn a_secret_is_sealed_for_its_tenant_channel_and_generation_and_opens_for_delivery() {
    let s = services();
    let saved = s
        .channels
        .create(&operator(), pagerduty("Pager"))
        .await
        .unwrap();
    let channel = saved.channel;
    assert!(saved.signing_secret.is_none());
    assert_eq!(channel.secret_summary(), "routing key ending in 0001");
    assert_eq!(channel.secret_generation(), 1);
    let context = s.cipher.last_context().unwrap();
    assert_eq!(
        context,
        SecretContext::notification_channel(channel.tenant_id(), channel.id(), 1)
    );
    assert_eq!(context.purpose(), SecretPurpose::NotificationChannel);
    assert_eq!(context.purpose().as_str(), "notification_channel");
    match opened(&s, &channel).await {
        ChannelSecret::PagerDuty { routing_key } => {
            assert_eq!(routing_key.expose_secret(), ROUTING_KEY);
        }
        other => panic!("{other:?}"),
    }
    // Another tenant cannot open it, nor see the channel.
    assert!(
        s.secrets
            .open(TenantId::from_uuid(Uuid::from_u128(9)), channel.id())
            .await
            .unwrap()
            .is_none()
    );

    // A replaced key moves the generation and is sealed for the new one.
    let changed = s
        .channels
        .update(
            &operator(),
            channel.id(),
            UpdateNotificationChannel {
                routing_key: Some(token("routing_key", OTHER_ROUTING_KEY)),
                ..no_channel_changes(1)
            },
        )
        .await
        .unwrap()
        .channel;
    assert_eq!(changed.secret_generation(), 2);
    assert_eq!(changed.secret_summary(), "routing key ending in 0002");
    assert_eq!(s.cipher.last_context().unwrap().generation(), 2);
    match opened(&s, &changed).await {
        ChannelSecret::PagerDuty { routing_key } => {
            assert_eq!(routing_key.expose_secret(), OTHER_ROUTING_KEY);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_webhook_signing_secret_is_shown_on_create_and_on_rotation_only() {
    let s = services();
    let saved = s
        .channels
        .create(&operator(), webhook("Hook"))
        .await
        .unwrap();
    let first = saved.signing_secret.unwrap();
    assert_eq!(first.expose_secret(), FakeSigningSecrets::nth(1));
    // The fake's are of the real form, so tests see what a receiver is given.
    assert!(first.expose_secret().starts_with("sfws_"));
    assert_eq!(first.expose_secret().len(), 69);
    let channel = saved.channel;
    assert_eq!(channel.secret_summary(), "https://hooks.example.com");

    let renamed = s
        .channels
        .update(
            &operator(),
            channel.id(),
            UpdateNotificationChannel {
                name: Some(name("Hook renamed")),
                ..no_channel_changes(1)
            },
        )
        .await
        .unwrap();
    assert!(renamed.signing_secret.is_none());
    assert_eq!(renamed.channel.secret_generation(), 1);

    let rotated = s
        .channels
        .update(
            &operator(),
            channel.id(),
            UpdateNotificationChannel {
                url: Some(url(OTHER_WEBHOOK_URL)),
                ..no_channel_changes(2)
            },
        )
        .await
        .unwrap();
    assert_eq!(
        rotated.signing_secret.unwrap().expose_secret(),
        FakeSigningSecrets::nth(2)
    );
    assert_eq!(rotated.channel.secret_generation(), 2);
    match opened(&s, &rotated.channel).await {
        ChannelSecret::Webhook {
            url,
            signing_secret,
        } => {
            assert_eq!(url.expose_secret(), OTHER_WEBHOOK_URL);
            assert_eq!(signing_secret.expose_secret(), FakeSigningSecrets::nth(2));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_webhook_signing_secret_rotates_on_request_under_its_url_and_shows_once() {
    let s = services();
    let saved = s
        .channels
        .create(&operator(), webhook("Hook"))
        .await
        .unwrap();
    let first = saved.signing_secret.unwrap();
    let channel = saved.channel;
    let old = s
        .store
        .sealed_secret(channel.tenant_id(), channel.id())
        .await
        .unwrap()
        .unwrap();

    let saved = s
        .channels
        .update(
            &operator(),
            channel.id(),
            UpdateNotificationChannel {
                rotate_signing_secret: true,
                ..no_channel_changes(1)
            },
        )
        .await
        .unwrap();
    let second = saved.signing_secret.unwrap();
    assert_ne!(second.expose_secret(), first.expose_secret());
    assert_eq!(second.expose_secret(), FakeSigningSecrets::nth(2));
    let rotated = saved.channel;
    assert_eq!((rotated.version(), rotated.secret_generation()), (2, 2));
    assert_eq!(rotated.secret_summary(), "https://hooks.example.com");
    match opened(&s, &rotated).await {
        ChannelSecret::Webhook {
            url,
            signing_secret,
        } => {
            assert_eq!(url.expose_secret(), WEBHOOK_URL);
            assert_eq!(signing_secret.expose_secret(), FakeSigningSecrets::nth(2));
        }
        other => panic!("{other:?}"),
    }
    // The old ciphertext no longer opens in the channel's place.
    let context = SecretContext::notification_channel(
        rotated.tenant_id(),
        rotated.id(),
        rotated.secret_generation(),
    );
    assert!(matches!(
        s.cipher.open(&old.sealed, &context).await,
        Err(CipherError::Open)
    ));

    // Shown once: a later change that replaces nothing shows none.
    let renamed = s
        .channels
        .update(
            &operator(),
            channel.id(),
            UpdateNotificationChannel {
                name: Some(name("Hook 2")),
                ..no_channel_changes(2)
            },
        )
        .await
        .unwrap();
    assert!(renamed.signing_secret.is_none());
    assert_eq!(renamed.channel.secret_generation(), 2);
    // A new URL with it makes one new secret, not two.
    let both = s
        .channels
        .update(
            &operator(),
            channel.id(),
            UpdateNotificationChannel {
                url: Some(url(OTHER_WEBHOOK_URL)),
                rotate_signing_secret: true,
                ..no_channel_changes(3)
            },
        )
        .await
        .unwrap();
    assert_eq!(
        both.signing_secret.unwrap().expose_secret(),
        FakeSigningSecrets::nth(3)
    );
    assert_eq!(both.channel.secret_generation(), 3);

    let entries = s.store.audit_entries();
    let replaced: Vec<_> = entries[1..]
        .iter()
        .map(|e| e.details["secret_replaced"].clone())
        .collect();
    assert_eq!(
        replaced,
        [
            serde_json::json!({ "url": false, "signing_secret": true }),
            serde_json::json!({ "url": false, "signing_secret": false }),
            serde_json::json!({ "url": true, "signing_secret": true }),
        ]
    );
    let raw =
        serde_json::to_string(&entries.iter().map(|e| &e.details).collect::<Vec<_>>()).unwrap();
    for secret in [
        WEBHOOK_URL,
        OTHER_WEBHOOK_URL,
        "secret-path",
        &FakeSigningSecrets::nth(1),
        &FakeSigningSecrets::nth(2),
        &FakeSigningSecrets::nth(3),
    ] {
        assert!(!raw.contains(secret), "an audit entry holds a secret");
    }
}

#[tokio::test]
async fn rotating_a_signing_secret_is_refused_on_the_kinds_without_one() {
    let s = services();
    let pager = s
        .channels
        .create(&operator(), pagerduty("Pager"))
        .await
        .unwrap()
        .channel;
    let chat = s
        .channels
        .create(&operator(), slack("Chat"))
        .await
        .unwrap()
        .channel;
    let audited = s.store.audit_entries().len();
    for (channel, kind) in [(&pager, "pagerduty"), (&chat, "slack")] {
        let error = s
            .channels
            .update(
                &operator(),
                channel.id(),
                UpdateNotificationChannel {
                    rotate_signing_secret: true,
                    ..no_channel_changes(1)
                },
            )
            .await
            .unwrap_err();
        match error {
            AppError::Validation(errors) => {
                let got: Vec<_> = errors
                    .as_slice()
                    .iter()
                    .map(|e| (e.field.to_string(), e.reason.to_string()))
                    .collect();
                assert_eq!(
                    got,
                    [(
                        "rotate_signing_secret".to_owned(),
                        format!("is not a setting of a {kind} channel")
                    )]
                );
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(s.store.audit_entries().len(), audited);
    // False asks for nothing, on any kind.
    let same = s
        .channels
        .update(&operator(), pager.id(), no_channel_changes(1))
        .await
        .unwrap();
    assert_eq!(same.channel, pager);
    assert!(same.signing_secret.is_none());
}

#[tokio::test]
async fn a_setting_of_another_kind_is_refused_by_its_field_and_nothing_is_written() {
    let s = services();
    let pager = s
        .channels
        .create(&operator(), pagerduty("Pager"))
        .await
        .unwrap()
        .channel;
    let chat = s
        .channels
        .create(&operator(), slack("Chat"))
        .await
        .unwrap()
        .channel;
    let audited = s.store.audit_entries().len();
    let error = s
        .channels
        .update(
            &operator(),
            pager.id(),
            UpdateNotificationChannel {
                bot_token: Some(token("bot_token", BOT_TOKEN)),
                slack_channel: Some(SlackConversation::parse("#x").unwrap()),
                url: Some(url(WEBHOOK_URL)),
                ..no_channel_changes(1)
            },
        )
        .await
        .unwrap_err();
    assert_eq!(fields(&error), ["bot_token", "slack_channel", "url"]);
    let error = s
        .channels
        .update(
            &operator(),
            chat.id(),
            UpdateNotificationChannel {
                routing_key: Some(token("routing_key", ROUTING_KEY)),
                ..no_channel_changes(1)
            },
        )
        .await
        .unwrap_err();
    assert_eq!(fields(&error), ["routing_key"]);
    assert_eq!(s.store.audit_entries().len(), audited);

    // A Slack channel takes its own settings, the conversation without a new secret.
    let moved = s
        .channels
        .update(
            &operator(),
            chat.id(),
            UpdateNotificationChannel {
                slack_channel: Some(SlackConversation::parse("#noc-2").unwrap()),
                ..no_channel_changes(1)
            },
        )
        .await
        .unwrap()
        .channel;
    assert_eq!(
        moved.config(),
        &NotificationChannelConfig::Slack {
            slack_channel: SlackConversation::parse("#noc-2").unwrap()
        }
    );
    assert_eq!(moved.secret_generation(), 1);
}

#[tokio::test]
async fn audit_entries_record_which_secret_parts_changed_and_hold_no_secret() {
    let s = services();
    let chat = s
        .channels
        .create(&operator(), slack("Chat"))
        .await
        .unwrap()
        .channel;
    let hook = s
        .channels
        .create(&operator(), webhook("Hook"))
        .await
        .unwrap()
        .channel;
    s.channels
        .update(
            &operator(),
            chat.id(),
            UpdateNotificationChannel {
                bot_token: Some(token("bot_token", OTHER_BOT_TOKEN)),
                ..no_channel_changes(1)
            },
        )
        .await
        .unwrap();
    s.channels
        .update(
            &operator(),
            chat.id(),
            UpdateNotificationChannel {
                name: Some(name("Chat 2")),
                ..no_channel_changes(2)
            },
        )
        .await
        .unwrap();
    s.channels
        .update(
            &operator(),
            hook.id(),
            UpdateNotificationChannel {
                url: Some(url(OTHER_WEBHOOK_URL)),
                ..no_channel_changes(1)
            },
        )
        .await
        .unwrap();
    s.channels.delete(&operator(), hook.id(), 2).await.unwrap();

    let entries = s.store.audit_entries();
    let actions: Vec<_> = entries.iter().map(|e| e.action).collect();
    assert_eq!(
        actions,
        [
            "notification_channel.created",
            "notification_channel.created",
            "notification_channel.updated",
            "notification_channel.updated",
            "notification_channel.updated",
            "notification_channel.deleted",
        ]
    );
    let raw =
        serde_json::to_string(&entries.iter().map(|e| &e.details).collect::<Vec<_>>()).unwrap();
    for secret in [
        BOT_TOKEN,
        OTHER_BOT_TOKEN,
        WEBHOOK_URL,
        OTHER_WEBHOOK_URL,
        "secret-path",
        "token-000",
        &FakeSigningSecrets::nth(1),
        &FakeSigningSecrets::nth(2),
    ] {
        assert!(!raw.contains(secret), "an audit entry holds a secret");
    }
    assert_eq!(
        entries[2].details["secret_replaced"],
        serde_json::json!({ "bot_token": true })
    );
    assert_eq!(
        entries[3].details["secret_replaced"],
        serde_json::json!({ "bot_token": false })
    );
    assert_eq!(
        entries[4].details["secret_replaced"],
        serde_json::json!({ "url": true, "signing_secret": true })
    );
    assert_eq!(entries[2].details["after"]["slack_channel"], "#noc-alerts");
}

#[tokio::test]
async fn a_stale_version_conflicts_and_a_no_op_writes_nothing() {
    let s = services();
    let pager = s
        .channels
        .create(&operator(), pagerduty("Pager"))
        .await
        .unwrap()
        .channel;
    let pages = s
        .routes
        .create(&operator(), route("Night", &[]))
        .await
        .unwrap();
    let audited = s.store.audit_entries().len();

    let unchanged = s
        .channels
        .update(
            &operator(),
            pager.id(),
            UpdateNotificationChannel {
                name: Some(name("Pager")),
                ..no_channel_changes(1)
            },
        )
        .await
        .unwrap();
    assert_eq!(unchanged.channel, pager);
    let same = s
        .routes
        .update(
            &operator(),
            pages.id(),
            UpdateRoute {
                severities: Some(vec![IncidentSeverity::Critical]),
                ..no_route_changes(1)
            },
        )
        .await
        .unwrap();
    assert_eq!(same, pages);
    assert_eq!(s.store.audit_entries().len(), audited);

    for result in [
        s.channels
            .update(&operator(), pager.id(), no_channel_changes(7))
            .await
            .map(|_| ()),
        s.channels.delete(&operator(), pager.id(), 7).await,
        s.routes
            .update(&operator(), pages.id(), no_route_changes(7))
            .await
            .map(|_| ()),
        s.routes.delete(&operator(), pages.id(), 7).await,
    ] {
        assert!(
            matches!(result, Err(AppError::VersionConflict { current: 1, .. })),
            "{result:?}"
        );
    }
}

#[tokio::test]
async fn a_channel_a_route_sends_to_is_not_deleted_and_a_deleted_one_never_opens() {
    let s = services();
    let pager = s
        .channels
        .create(&operator(), pagerduty("Pager"))
        .await
        .unwrap()
        .channel;
    let night = s
        .routes
        .create(&operator(), route("Night", &[pager.id()]))
        .await
        .unwrap();
    let error = s
        .channels
        .delete(&operator(), pager.id(), 1)
        .await
        .unwrap_err();
    match error {
        AppError::Conflict(message) => {
            assert!(message.contains("1 notification route"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    s.routes
        .update(
            &operator(),
            night.id(),
            UpdateRoute {
                channel_ids: Some(Vec::new()),
                ..no_route_changes(1)
            },
        )
        .await
        .unwrap();
    s.channels.delete(&operator(), pager.id(), 1).await.unwrap();
    assert!(
        s.secrets
            .open(pager.tenant_id(), pager.id())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_route_naming_a_missing_or_foreign_channel_is_refused_on_channel_ids() {
    let s = services();
    let foreign = s
        .channels
        .create(&actor_in(9, Role::Operator), pagerduty("Theirs"))
        .await
        .unwrap()
        .channel;
    for id in [
        foreign.id(),
        NotificationChannelId::from_uuid(Uuid::from_u128(0xdead)),
    ] {
        let error = s
            .routes
            .create(&operator(), route("Night", &[id]))
            .await
            .unwrap_err();
        assert_eq!(fields(&error), ["channel_ids"]);
    }
    assert!(
        s.routes
            .list(&operator(), page())
            .await
            .unwrap()
            .items
            .is_empty()
    );
}

#[tokio::test]
async fn a_route_update_is_checked_with_the_stored_parts_it_leaves_out() {
    let s = services();
    let pager = s
        .channels
        .create(&operator(), pagerduty("Pager"))
        .await
        .unwrap()
        .channel;
    let night = s
        .routes
        .create(&operator(), route("Night", &[pager.id()]))
        .await
        .unwrap();
    let wider = s
        .routes
        .update(
            &operator(),
            night.id(),
            UpdateRoute {
                severities: Some(vec![IncidentSeverity::Critical, IncidentSeverity::Warning]),
                ..no_route_changes(1)
            },
        )
        .await
        .unwrap();
    assert_eq!(wider.target().channels().collect::<Vec<_>>(), [pager.id()]);
    assert_eq!(wider.target().severities().count(), 2);
    assert_eq!(wider.version(), 2);
    let error = s
        .routes
        .update(
            &operator(),
            night.id(),
            UpdateRoute {
                severities: Some(Vec::new()),
                ..no_route_changes(2)
            },
        )
        .await
        .unwrap_err();
    assert_eq!(fields(&error), ["severities"]);
    let entries = s.store.audit_entries();
    let last = entries.last().unwrap();
    assert_eq!(last.action, "notification_route.updated");
    assert_eq!(
        last.details["after"]["channel_ids"],
        serde_json::json!([pager.id().as_uuid().to_string()])
    );
}

#[tokio::test]
async fn another_tenants_channel_or_route_is_not_found_for_every_call() {
    let s = services();
    let pager = s
        .channels
        .create(&operator(), pagerduty("Pager"))
        .await
        .unwrap()
        .channel;
    let night = s
        .routes
        .create(&operator(), route("Night", &[]))
        .await
        .unwrap();
    let stranger = actor_in(9, Role::Operator);
    for result in [
        s.channels.get(&stranger, pager.id()).await.map(|_| ()),
        s.channels
            .update(&stranger, pager.id(), no_channel_changes(1))
            .await
            .map(|_| ()),
        s.channels.delete(&stranger, pager.id(), 1).await,
        s.routes.get(&stranger, night.id()).await.map(|_| ()),
        s.routes
            .update(&stranger, night.id(), no_route_changes(1))
            .await
            .map(|_| ()),
        s.routes.delete(&stranger, night.id(), 1).await,
    ] {
        assert!(
            matches!(result, Err(AppError::NotFound { .. })),
            "{result:?}"
        );
    }
    assert_eq!(
        s.channels
            .get(&operator(), pager.id())
            .await
            .unwrap()
            .version(),
        1
    );
}

#[tokio::test]
async fn no_command_result_or_opened_channel_prints_a_secret() {
    let s = services();
    let printed = [
        format!("{:?}", pagerduty("Pager")),
        format!("{:?}", slack("Chat")),
        format!("{:?}", webhook("Hook")),
        format!(
            "{:?}",
            UpdateNotificationChannel {
                bot_token: Some(token("bot_token", BOT_TOKEN)),
                url: Some(url(WEBHOOK_URL)),
                ..no_channel_changes(1)
            }
        ),
    ];
    let saved = s
        .channels
        .create(&operator(), webhook("Hook"))
        .await
        .unwrap();
    let opened = s
        .secrets
        .open(saved.channel.tenant_id(), saved.channel.id())
        .await
        .unwrap()
        .unwrap();
    for text in printed
        .iter()
        .cloned()
        .chain([format!("{saved:?}"), format!("{opened:?}")])
    {
        for secret in [
            ROUTING_KEY,
            BOT_TOKEN,
            "secret-path",
            FakeSigningSecrets::nth(1).as_str(),
        ] {
            assert!(!text.contains(secret), "a Debug output shows a secret");
        }
    }
}

#[tokio::test]
async fn a_slack_secret_opens_whole_and_an_unknown_channel_opens_nothing() {
    let s = services();
    let chat = s
        .channels
        .create(&operator(), slack("Chat"))
        .await
        .unwrap()
        .channel;
    match opened(&s, &chat).await {
        ChannelSecret::Slack { bot_token } => assert_eq!(bot_token.expose_secret(), BOT_TOKEN),
        other => panic!("{other:?}"),
    }
    let unknown = NotificationChannelId::from_uuid(Uuid::from_u128(0xdead));
    assert!(
        s.secrets
            .open(chat.tenant_id(), unknown)
            .await
            .unwrap()
            .is_none()
    );
    // Names are unique ignoring case; the refusal names the channel, never its secret.
    match s.channels.create(&operator(), slack("CHAT")).await {
        Err(AppError::Conflict(message)) => assert!(!message.contains("token"), "{message}"),
        other => panic!("{other:?}"),
    }
}
