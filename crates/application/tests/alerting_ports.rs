//! The alerting ports (PR 2.1) against the testkit fakes: every port is object safe and has a
//! fake that behaves as its contract says, the notifier registry picks one adapter per kind,
//! evidence stays under its cap, and no public type prints a secret.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use serde_json::json;
use stonefly_application::audit::{AuditActor, AuditEntry};
use stonefly_application::ports::{
    AlertDecision, AlertRuleRepository, AlertStore, AlertingReference, AlertingWriteOutcome,
    AttemptOutcome, ChannelSecret, DecideOutcome, DeliveryAnchor, DeliveryError, DeliveryRow,
    Evidence, EvidenceTooLarge, ExpectationSource, IncidentEvent, IncidentFilter, IncidentStore,
    MuteRepository, Notification, NotificationChannelRepository, Notifier, NotifierRegistry,
    OpenedChannel, OpenedIncident, Outbox, OutboxEntry, PageRequest, RecordOutcome, RepoError,
    RouteRepository, ScheduleRepository, SealedSecret, StoredAlertState,
};
use stonefly_domain::alerting::{
    AlertRuleId, AlertState, DeliveryState, EVIDENCE_MAX_BYTES, Expectation, ExpectationKind,
    Incident, IncidentEventKind, IncidentId, IncidentSeverity, NewNotificationChannel, NewRoute,
    NotificationAction, NotificationChannel, NotificationChannelConfig, NotificationChannelId,
    NotificationChannelKind, NotificationChannelName, Recipients, Resolution, RouteId, RouteName,
    RouteTarget, SlackConversation, default_rules,
};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{ChannelId, LabelSelector};
use stonefly_testkit::{FakeNotifier, FixedExpectations, InMemoryAlertingStore};
use uuid::Uuid;

fn now() -> Timestamp {
    "2026-11-28T20:00:00Z".parse().unwrap()
}

fn tenant(n: u128) -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(n))
}

fn audit(tenant_id: TenantId) -> AuditEntry {
    AuditEntry {
        id: Uuid::from_u128(999),
        tenant_id,
        occurred_at: now(),
        actor: AuditActor::System("test"),
        action: "test",
        target_kind: "test",
        target_id: None,
        details: json!({}),
    }
}

fn sealed() -> SealedSecret {
    SealedSecret {
        key_id: "k1".to_owned(),
        ciphertext: vec![1, 2, 3],
    }
}

fn slack(tenant_id: TenantId, id: u128, name: &str) -> NotificationChannel {
    NotificationChannel::new(NewNotificationChannel {
        id: NotificationChannelId::from_uuid(Uuid::from_u128(id)),
        tenant_id,
        name: NotificationChannelName::parse(name).unwrap(),
        config: NotificationChannelConfig::Slack {
            slack_channel: SlackConversation::parse("C0123456").unwrap(),
        },
        secret_summary: concat!("xoxb", "-…abcd").to_owned(),
        now: now(),
    })
}

fn route_to(
    tenant_id: TenantId,
    id: u128,
    channels: &[NotificationChannelId],
) -> stonefly_domain::alerting::Route {
    stonefly_domain::alerting::Route::new(NewRoute {
        id: RouteId::from_uuid(Uuid::from_u128(id)),
        tenant_id,
        name: RouteName::parse(&format!("route {id}")).unwrap(),
        target: RouteTarget::new(
            [IncidentSeverity::Critical],
            LabelSelector::default(),
            channels.iter().copied(),
        )
        .unwrap(),
        now: now(),
    })
}

fn page() -> PageRequest {
    PageRequest {
        after: None,
        limit: 50,
    }
}

// --- every port has a fake --------------------------------------------------------------------

#[test]
fn every_alerting_port_is_object_safe_and_faked() {
    let store = Arc::new(InMemoryAlertingStore::default());
    let _: Arc<dyn AlertRuleRepository> = store.clone();
    let _: Arc<dyn NotificationChannelRepository> = store.clone();
    let _: Arc<dyn RouteRepository> = store.clone();
    let _: Arc<dyn MuteRepository> = store.clone();
    let _: Arc<dyn ScheduleRepository> = store.clone();
    let _: Arc<dyn AlertStore> = store.clone();
    let _: Arc<dyn IncidentStore> = store.clone();
    let _: Arc<dyn Outbox> = store;
    let _: Arc<dyn Notifier> = Arc::new(FakeNotifier::new(NotificationChannelKind::Webhook));
    let _: Arc<dyn ExpectationSource> = Arc::new(FixedExpectations::default());
}

// --- configuration stores ---------------------------------------------------------------------

#[tokio::test]
async fn rules_are_tenant_scoped_and_versioned() {
    let store = InMemoryAlertingStore::default();
    let (a, b) = (tenant(1), tenant(2));
    let rule = default_rules()[0].for_tenant(AlertRuleId::from_uuid(Uuid::from_u128(10)), a, now());
    assert_eq!(
        AlertRuleRepository::insert(&store, &rule, &audit(a))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    let same_name =
        default_rules()[0].for_tenant(AlertRuleId::from_uuid(Uuid::from_u128(11)), a, now());
    assert_eq!(
        AlertRuleRepository::insert(&store, &same_name, &audit(a))
            .await
            .unwrap(),
        AlertingWriteOutcome::NameTaken,
        "a second rule of the same name in the tenant"
    );
    let other_tenant =
        default_rules()[0].for_tenant(AlertRuleId::from_uuid(Uuid::from_u128(12)), b, now());
    assert_eq!(
        AlertRuleRepository::insert(&store, &other_tenant, &audit(b))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written,
        "names are unique within a tenant only"
    );
    assert!(
        AlertRuleRepository::get(&store, b, rule.id())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(store.enabled(a).await.unwrap(), vec![rule.clone()]);
    assert_eq!(store.enabled(b).await.unwrap(), vec![other_tenant]);

    let changed = rule
        .apply(
            stonefly_domain::alerting::AlertRuleChanges {
                enabled: Some(false),
                ..Default::default()
            },
            now(),
        )
        .unwrap();
    assert_eq!(
        AlertRuleRepository::update(&store, &changed, 7, &audit(a))
            .await
            .unwrap(),
        AlertingWriteOutcome::VersionConflict { current: 1 }
    );
    assert_eq!(
        AlertRuleRepository::update(&store, &changed, 1, &audit(a))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert!(store.enabled(a).await.unwrap().is_empty(), "disabled");
    assert_eq!(
        store.audit_entries().len(),
        3,
        "one per write, none for a refusal"
    );
}

#[tokio::test]
async fn a_notification_channel_named_by_a_route_cannot_be_deleted() {
    let store = InMemoryAlertingStore::default();
    let a = tenant(1);
    let channel = slack(a, 20, "Ops chat");
    let missing = NotificationChannelId::from_uuid(Uuid::from_u128(21));
    assert_eq!(
        NotificationChannelRepository::insert(&store, &channel, &sealed(), &audit(a))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(
        RouteRepository::insert(&store, &route_to(a, 30, &[missing]), &audit(a))
            .await
            .unwrap(),
        AlertingWriteOutcome::MissingReference(AlertingReference::NotificationChannel)
    );
    assert_eq!(
        RouteRepository::insert(
            &store,
            &route_to(tenant(2), 31, &[channel.id()]),
            &audit(tenant(2))
        )
        .await
        .unwrap(),
        AlertingWriteOutcome::MissingReference(AlertingReference::NotificationChannel),
        "another tenant's channel"
    );
    let route = route_to(a, 32, &[channel.id()]);
    assert_eq!(
        RouteRepository::insert(&store, &route, &audit(a))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(
        NotificationChannelRepository::delete(&store, a, channel.id(), 1, now(), &audit(a))
            .await
            .unwrap(),
        AlertingWriteOutcome::InUse {
            by: AlertingReference::Route,
            count: 1
        }
    );
    assert_eq!(
        RouteRepository::delete(&store, a, route.id(), 1, now(), &audit(a))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(
        NotificationChannelRepository::delete(&store, a, channel.id(), 1, now(), &audit(a))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert!(
        store
            .sealed_secret(a, channel.id())
            .await
            .unwrap()
            .is_none(),
        "erased"
    );
}

#[tokio::test]
async fn a_notification_channel_an_incident_still_needs_cannot_be_deleted() {
    // Rotating the PagerDuty service: the route moves to a new channel while an incident
    // opened through the old one is still open. Deleting the old one would erase the secret
    // its resolve needs.
    let a = tenant(1);
    let old = pagerduty(a, 20, "Old pages");
    let store = InMemoryAlertingStore::default();
    NotificationChannelRepository::insert(&store, &old, &sealed(), &audit(a))
        .await
        .unwrap();
    let opened = incident(a, 50);
    let decision = AlertDecision {
        state: state(a, 1, None),
        expected_version: 0,
        opened: Some(OpenedIncident {
            incident: opened.clone(),
            evidence: Evidence::new(json!({"status": "down"})).unwrap(),
            recipients: Recipients::open([(old.id(), NotificationChannelKind::PagerDuty)], false).0,
        }),
        events: Vec::new(),
        recipients: None,
        outbox: vec![row(&opened, old.id(), 60, NotificationAction::Trigger)],
    };
    assert_eq!(
        store.decide(&decision).await.unwrap(),
        DecideOutcome::Written
    );
    let in_use = |by| AlertingWriteOutcome::InUse { by, count: 1 };
    let entry = audit(a);
    let delete = || NotificationChannelRepository::delete(&store, a, old.id(), 1, now(), &entry);
    assert_eq!(delete().await.unwrap(), in_use(AlertingReference::Incident));
    assert_eq!(attempt(&store, now(), &delivered(now())).await.len(), 1);
    assert_eq!(
        delete().await.unwrap(),
        in_use(AlertingReference::Incident),
        "open, with nothing to send"
    );

    // The incident resolves; its resolve still has to reach the old service.
    write(
        &store,
        2,
        vec![resolved(&opened, 70, now())],
        vec![row(&opened, old.id(), 61, NotificationAction::Resolve)],
    )
    .await;
    assert_eq!(delete().await.unwrap(), in_use(AlertingReference::Delivery));
    assert_eq!(
        attempt(&store, now(), &retrying(now(), false)).await.len(),
        1
    );
    assert_eq!(
        delete().await.unwrap(),
        in_use(AlertingReference::Delivery),
        "retrying"
    );
    let later = now() + SignedDuration::from_secs(10);
    assert_eq!(attempt(&store, later, &delivered(later)).await.len(), 1);
    assert_eq!(delete().await.unwrap(), AlertingWriteOutcome::Written);
    assert!(store.sealed_secret(a, old.id()).await.unwrap().is_none());
    assert_eq!(
        store.audit_entries().len(),
        2,
        "the insert and the delete; no refusal"
    );
}

#[tokio::test]
async fn a_channel_test_waiting_to_be_sent_does_not_hold_the_delete() {
    let a = tenant(1);
    let chat = slack(a, 20, "Ops chat");
    let store = InMemoryAlertingStore::default();
    NotificationChannelRepository::insert(&store, &chat, &sealed(), &audit(a))
        .await
        .unwrap();
    let test = OutboxEntry {
        incident: None,
        channel: chat.id(),
        state: DeliveryState::Pending,
        notification: notification(&incident(a, 50), 60, NotificationAction::Test),
    };
    write(&store, 1, Vec::new(), vec![test]).await;
    assert_eq!(
        NotificationChannelRepository::delete(&store, a, chat.id(), 1, now(), &audit(a))
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
}

// --- alert states, incidents, outbox ----------------------------------------------------------

fn incident(tenant_id: TenantId, id: u128) -> Incident {
    Incident {
        id: IncidentId::from_uuid(Uuid::from_u128(id)),
        tenant_id,
        rule_id: AlertRuleId::from_uuid(Uuid::from_u128(10)),
        channel_id: ChannelId::from_uuid(Uuid::from_u128(40)),
        severity: IncidentSeverity::Critical,
        summary: "Stream down".to_owned(),
        opened_at: now(),
        resolved_at: None,
        resolution: None,
        muted: false,
    }
}

fn notification(incident: &Incident, id: u128, action: NotificationAction) -> Notification {
    Notification {
        id: Uuid::from_u128(id),
        tenant_id: incident.tenant_id,
        action,
        incident: None,
        decided_at: now(),
    }
}

fn state(tenant_id: TenantId, version: i64, due_at: Option<Timestamp>) -> StoredAlertState {
    StoredAlertState {
        tenant_id,
        rule_id: AlertRuleId::from_uuid(Uuid::from_u128(10)),
        channel_id: ChannelId::from_uuid(Uuid::from_u128(40)),
        state: AlertState::new(),
        due_at,
        version,
    }
}

#[tokio::test]
async fn two_deciders_on_one_state_write_one_decision() {
    let store = InMemoryAlertingStore::default();
    let a = tenant(1);
    let opened = incident(a, 50);
    let chat = slack(a, 20, "Ops chat");
    let channel = chat.id();
    NotificationChannelRepository::insert(&store, &chat, &sealed(), &audit(a))
        .await
        .unwrap();
    let decision = AlertDecision {
        state: state(a, 1, Some(now() + SignedDuration::from_secs(60))),
        expected_version: 0,
        opened: Some(OpenedIncident {
            incident: opened.clone(),
            evidence: Evidence::new(json!({"status": "down"})).unwrap(),
            recipients: Recipients::open([(channel, NotificationChannelKind::Slack)], false).0,
        }),
        events: Vec::new(),
        recipients: None,
        outbox: vec![OutboxEntry {
            incident: Some(opened.id),
            channel,
            state: DeliveryState::Pending,
            notification: notification(&opened, 60, NotificationAction::Trigger),
        }],
    };
    assert_eq!(
        store.decide(&decision).await.unwrap(),
        DecideOutcome::Written
    );
    assert_eq!(
        store.decide(&decision).await.unwrap(),
        DecideOutcome::VersionConflict { current: 1 }
    );
    assert_eq!(
        IncidentStore::list(&store, a, IncidentFilter::default(), page())
            .await
            .unwrap()
            .items,
        vec![opened.clone()]
    );
    assert!(
        IncidentStore::get(&store, tenant(2), opened.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(store.deliveries(a, opened.id).await.unwrap().len(), 1);
    assert!(
        store.due(now(), 10).await.unwrap().is_empty(),
        "not due yet"
    );
    assert_eq!(
        store
            .due(now() + SignedDuration::from_secs(60), 10)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn the_store_owns_the_state_version() {
    // An engine that forgets to bump the version must not let a second decider through.
    let store = InMemoryAlertingStore::default();
    let a = tenant(1);
    let decide = |stated: i64, expected_version: i64| AlertDecision {
        state: state(a, stated, None),
        expected_version,
        opened: None,
        events: Vec::new(),
        recipients: None,
        outbox: Vec::new(),
    };
    let rule = AlertRuleId::from_uuid(Uuid::from_u128(10));
    let channel = ChannelId::from_uuid(Uuid::from_u128(40));
    let stored = || async {
        store
            .state(a, rule, channel)
            .await
            .unwrap()
            .unwrap()
            .version
    };
    assert_eq!(
        store.decide(&decide(0, 0)).await.unwrap(),
        DecideOutcome::Written
    );
    assert_eq!(
        stored().await,
        1,
        "expected_version + 1, not the decision's 0"
    );
    assert_eq!(
        store.decide(&decide(0, 0)).await.unwrap(),
        DecideOutcome::VersionConflict { current: 1 }
    );
    assert_eq!(
        store.decide(&decide(7, 1)).await.unwrap(),
        DecideOutcome::Written
    );
    assert_eq!(stored().await, 2);
}

/// Whether `decision` was refused as a conflict with nothing written: no state stored, no
/// incident opened, no notification queued.
async fn refused_whole(store: &InMemoryAlertingStore, decision: &AlertDecision) -> bool {
    let refused = matches!(store.decide(decision).await, Err(RepoError::Conflict(_)));
    let tenant_id = decision.state.tenant_id;
    let nothing = store
        .state(tenant_id, decision.state.rule_id, decision.state.channel_id)
        .await
        .unwrap()
        .is_none()
        && IncidentStore::list(store, tenant_id, IncidentFilter::default(), page())
            .await
            .unwrap()
            .items
            .iter()
            .all(|incident| incident.id != IncidentId::from_uuid(Uuid::from_u128(51)))
        && store.claim(now(), LEASE, 16).await.unwrap().is_empty();
    refused && nothing
}

fn decision_with(outbox: Vec<OutboxEntry>) -> AlertDecision {
    AlertDecision {
        state: state(tenant(1), 1, None),
        expected_version: 0,
        opened: None,
        events: Vec::new(),
        recipients: None,
        outbox,
    }
}

#[tokio::test]
async fn a_decision_whose_ids_disagree_on_the_tenant_is_refused() {
    // An engine bug must not send tenant 1's incident to tenant 2's webhook.
    let chat = slack(tenant(1), 20, "Ops chat");
    let (store, opened) = store_with(std::slice::from_ref(&chat)).await;
    let mut entry = row(&opened, chat.id(), 60, NotificationAction::Trigger);
    entry.notification.tenant_id = tenant(2);
    assert!(refused_whole(&store, &decision_with(vec![entry])).await);

    let mut theirs = incident(tenant(2), 51);
    theirs.channel_id = ChannelId::from_uuid(Uuid::from_u128(41));
    let mut decision = decision_with(Vec::new());
    decision.opened = Some(OpenedIncident {
        incident: theirs,
        evidence: Evidence::new(json!({})).unwrap(),
        recipients: Recipients::default(),
    });
    assert!(refused_whole(&store, &decision).await, "opened elsewhere");
}

#[tokio::test]
async fn a_notification_to_a_channel_the_tenant_does_not_have_is_refused() {
    let ours = slack(tenant(1), 20, "Ops chat");
    let theirs = slack(tenant(2), 21, "Their chat");
    let (store, opened) = store_with(std::slice::from_ref(&ours)).await;
    NotificationChannelRepository::insert(&store, &theirs, &sealed(), &audit(tenant(2)))
        .await
        .unwrap();
    for channel in [
        theirs.id(),
        NotificationChannelId::from_uuid(Uuid::from_u128(22)),
    ] {
        let entry = row(&opened, channel, 60, NotificationAction::Trigger);
        assert!(
            refused_whole(&store, &decision_with(vec![entry])).await,
            "{channel:?}"
        );
    }
    NotificationChannelRepository::delete(
        &store,
        tenant(1),
        ours.id(),
        1,
        now(),
        &audit(tenant(1)),
    )
    .await
    .unwrap();
    let entry = row(&opened, ours.id(), 60, NotificationAction::Trigger);
    assert!(
        refused_whole(&store, &decision_with(vec![entry])).await,
        "deleted"
    );
}

#[tokio::test]
async fn an_event_or_notification_for_a_missing_incident_is_refused() {
    let chat = slack(tenant(1), 20, "Ops chat");
    let (store, _) = store_with(std::slice::from_ref(&chat)).await;
    let missing = incident(tenant(1), 52);
    let mut decision = decision_with(Vec::new());
    decision.events = vec![resolved(&missing, 70, now())];
    assert!(refused_whole(&store, &decision).await, "event");
    let entry = row(&missing, chat.id(), 60, NotificationAction::Trigger);
    assert!(
        refused_whole(&store, &decision_with(vec![entry])).await,
        "notification"
    );
    let mut decision = decision_with(Vec::new());
    decision.recipients = Some((missing.id, Recipients::default()));
    assert!(refused_whole(&store, &decision).await, "recipients");
    // Another tenant's incident is as missing as one that never was.
    let theirs = incident(tenant(2), 53);
    store.seed_incident(theirs.clone());
    let mut decision = decision_with(Vec::new());
    decision.events = vec![resolved(&theirs, 71, now())];
    assert!(refused_whole(&store, &decision).await, "another tenant's");
    assert_eq!(
        IncidentStore::get(&store, tenant(2), theirs.id)
            .await
            .unwrap()
            .unwrap()
            .resolved_at,
        None
    );
}

#[tokio::test]
async fn a_row_under_an_id_already_used_is_refused() {
    let store = InMemoryAlertingStore::default();
    let (a, b) = (tenant(1), tenant(2));
    let id = AlertRuleId::from_uuid(Uuid::from_u128(10));
    let ours = default_rules()[0].for_tenant(id, a, now());
    let theirs = default_rules()[1].for_tenant(id, b, now());
    AlertRuleRepository::insert(&store, &ours, &audit(a))
        .await
        .unwrap();
    assert!(matches!(
        AlertRuleRepository::insert(&store, &theirs, &audit(b)).await,
        Err(RepoError::Conflict(_))
    ));
    assert_eq!(
        AlertRuleRepository::get(&store, a, id).await.unwrap(),
        Some(ours),
        "left as it was"
    );
    assert_eq!(store.audit_entries().len(), 1);
    // An incident opening under an id another tenant's incident has.
    let seeded = incident(b, 50);
    store.seed_incident(seeded.clone());
    let mut decision = decision_with(Vec::new());
    let mut clash = incident(a, 50);
    clash.channel_id = ChannelId::from_uuid(Uuid::from_u128(41));
    decision.opened = Some(OpenedIncident {
        incident: clash,
        evidence: Evidence::new(json!({})).unwrap(),
        recipients: Recipients::default(),
    });
    assert!(matches!(
        store.decide(&decision).await,
        Err(RepoError::Conflict(_))
    ));
    assert_eq!(
        IncidentStore::get(&store, b, seeded.id).await.unwrap(),
        Some(seeded)
    );
}

#[tokio::test]
async fn the_outbox_hands_out_one_notification_per_pair_in_order_and_fences_lost_leases() {
    let chat = slack(tenant(1), 20, "Ops chat");
    let (store, opened) = store_with(std::slice::from_ref(&chat)).await;
    let a = tenant(1);
    let channel = chat.id();
    let entry = |id, action| OutboxEntry {
        incident: Some(opened.id),
        channel,
        state: DeliveryState::Pending,
        notification: notification(&opened, id, action),
    };
    let decision = AlertDecision {
        state: state(a, 1, None),
        expected_version: 0,
        opened: None,
        events: Vec::new(),
        recipients: None,
        outbox: vec![
            entry(60, NotificationAction::Trigger),
            entry(61, NotificationAction::Resolve),
        ],
    };
    assert_eq!(
        store.decide(&decision).await.unwrap(),
        DecideOutcome::Written
    );

    let lease = SignedDuration::from_secs(30);
    let first = store.claim(now(), lease, 16).await.unwrap();
    assert_eq!(first.len(), 1, "the resolve waits for its trigger");
    assert_eq!(first[0].notification.action, NotificationAction::Trigger);
    assert!(
        store.claim(now(), lease, 16).await.unwrap().is_empty(),
        "leased"
    );

    // The lease runs out and another deliverer takes the trigger.
    let later = now() + SignedDuration::from_secs(31);
    let second = store.claim(later, lease, 16).await.unwrap();
    assert_eq!(second.len(), 1);
    let delivered = AttemptOutcome::Delivered {
        at: later,
        anchor: Some(DeliveryAnchor("1700000000.000100".to_owned())),
    };
    assert_eq!(
        store.record(first[0].lease, &delivered).await.unwrap(),
        RecordOutcome::LeaseLost
    );
    assert_eq!(
        store.record(second[0].lease, &delivered).await.unwrap(),
        RecordOutcome::Recorded
    );
    let resolve = store.claim(later, lease, 16).await.unwrap();
    assert_eq!(resolve.len(), 1);
    assert_eq!(resolve[0].notification.action, NotificationAction::Resolve);
    assert_eq!(
        resolve[0].anchor,
        Some(DeliveryAnchor("1700000000.000100".to_owned())),
        "the resolve finds what the trigger left"
    );
}

#[tokio::test]
async fn a_suppressed_notification_is_never_claimed() {
    let chat = slack(tenant(1), 20, "Ops chat");
    let (store, opened) = store_with(std::slice::from_ref(&chat)).await;
    let a = tenant(1);
    let decision = AlertDecision {
        state: state(a, 1, None),
        expected_version: 0,
        opened: None,
        events: Vec::new(),
        recipients: None,
        outbox: vec![OutboxEntry {
            incident: Some(opened.id),
            channel: chat.id(),
            state: DeliveryState::Suppressed,
            notification: notification(&opened, 60, NotificationAction::Trigger),
        }],
    };
    assert_eq!(
        store.decide(&decision).await.unwrap(),
        DecideOutcome::Written
    );
    assert!(
        store
            .claim(now(), SignedDuration::from_secs(30), 16)
            .await
            .unwrap()
            .is_empty()
    );
}

// --- the outbox over an incident's life ---------------------------------------------------------

fn pagerduty(tenant_id: TenantId, id: u128, name: &str) -> NotificationChannel {
    NotificationChannel::new(NewNotificationChannel {
        id: NotificationChannelId::from_uuid(Uuid::from_u128(id)),
        tenant_id,
        name: NotificationChannelName::parse(name).unwrap(),
        config: NotificationChannelConfig::PagerDuty,
        secret_summary: "…2345".to_owned(),
        now: now(),
    })
}

/// A store holding one open incident of tenant 1 and the notification channels given.
async fn store_with(channels: &[NotificationChannel]) -> (InMemoryAlertingStore, Incident) {
    let store = InMemoryAlertingStore::default();
    let opened = incident(tenant(1), 50);
    store.seed_incident(opened.clone());
    for channel in channels {
        assert_eq!(
            NotificationChannelRepository::insert(&store, channel, &sealed(), &audit(tenant(1)))
                .await
                .unwrap(),
            AlertingWriteOutcome::Written
        );
    }
    (store, opened)
}

fn row(
    incident: &Incident,
    channel: NotificationChannelId,
    id: u128,
    action: NotificationAction,
) -> OutboxEntry {
    OutboxEntry {
        incident: Some(incident.id),
        channel,
        state: DeliveryState::Pending,
        notification: notification(incident, id, action),
    }
}

fn resolved(incident: &Incident, id: u128, at: Timestamp) -> IncidentEvent {
    IncidentEvent {
        id: Uuid::from_u128(id),
        incident_id: incident.id,
        kind: IncidentEventKind::Resolved,
        at,
        resolution: Some(Resolution::Recovered),
        evidence: None,
    }
}

/// Writes the `n`th decision on tenant 1's one alert state: these events and outbox rows.
async fn write(
    store: &InMemoryAlertingStore,
    n: i64,
    events: Vec<IncidentEvent>,
    outbox: Vec<OutboxEntry>,
) {
    let decision = AlertDecision {
        state: state(tenant(1), n, None),
        expected_version: n - 1,
        opened: None,
        events,
        recipients: None,
        outbox,
    };
    assert_eq!(
        store.decide(&decision).await.unwrap(),
        DecideOutcome::Written
    );
}

const LEASE: SignedDuration = SignedDuration::from_secs(30);

/// Claims at `at` and records `outcome` for every notification claimed; returns them.
async fn attempt(
    store: &InMemoryAlertingStore,
    at: Timestamp,
    outcome: &AttemptOutcome,
) -> Vec<Uuid> {
    let mut sent = Vec::new();
    for claimed in store.claim(at, LEASE, 16).await.unwrap() {
        assert_eq!(
            store.record(claimed.lease, outcome).await.unwrap(),
            RecordOutcome::Recorded
        );
        sent.push(claimed.notification.id);
    }
    sent
}

fn delivered(at: Timestamp) -> AttemptOutcome {
    AttemptOutcome::Delivered { at, anchor: None }
}

fn failed(at: Timestamp) -> AttemptOutcome {
    AttemptOutcome::Failed {
        at,
        error: "HTTP 400".to_owned(),
        may_have_arrived: false,
    }
}

/// An attempt the receiver answered without taking it (`may_have_arrived` false), or one that
/// timed out (true), to retry after 5 s.
fn retrying(at: Timestamp, may_have_arrived: bool) -> AttemptOutcome {
    AttemptOutcome::Retrying {
        at,
        next_attempt_at: at + SignedDuration::from_secs(5),
        error: if may_have_arrived {
            "timed out".to_owned()
        } else {
            "HTTP 503".to_owned()
        },
        may_have_arrived,
    }
}

fn state_of(rows: &[DeliveryRow], id: u128) -> DeliveryState {
    rows.iter()
        .find(|row| row.id == Uuid::from_u128(id))
        .map(|row| row.state)
        .unwrap()
}

#[tokio::test]
async fn a_failed_trigger_cannot_be_retried_once_its_incident_resolved() {
    // A bad routing key fails the trigger; the stream recovers and the resolve is delivered.
    // Retrying the trigger now would open a PagerDuty incident that nothing closes.
    let pd = pagerduty(tenant(1), 20, "Pages");
    let (store, opened) = store_with(std::slice::from_ref(&pd)).await;
    write(
        &store,
        1,
        Vec::new(),
        vec![row(&opened, pd.id(), 60, NotificationAction::Trigger)],
    )
    .await;
    assert_eq!(
        attempt(&store, now(), &failed(now())).await,
        [Uuid::from_u128(60)]
    );
    let later = now() + SignedDuration::from_secs(120);
    write(
        &store,
        2,
        vec![resolved(&opened, 70, later)],
        vec![row(&opened, pd.id(), 61, NotificationAction::Resolve)],
    )
    .await;
    assert_eq!(
        attempt(&store, later, &delivered(later)).await,
        [Uuid::from_u128(61)],
        "a failed trigger does not hold its resolve back"
    );
    assert_eq!(
        store
            .retry_now(tenant(1), opened.id, Uuid::from_u128(60), later)
            .await
            .unwrap(),
        AlertingWriteOutcome::Outdated
    );
    assert!(store.claim(later, LEASE, 16).await.unwrap().is_empty());
    let rows = store.deliveries(tenant(1), opened.id).await.unwrap();
    assert_eq!(state_of(&rows, 60), DeliveryState::Failed, "left as it was");
}

#[tokio::test]
async fn a_failed_trigger_cannot_be_retried_while_its_resolve_waits() {
    // The resolve has not gone out either (PagerDuty answers 503): a retried trigger would
    // still page on-call after the stream recovered.
    let pd = pagerduty(tenant(1), 20, "Pages");
    let (store, opened) = store_with(std::slice::from_ref(&pd)).await;
    write(
        &store,
        1,
        Vec::new(),
        vec![row(&opened, pd.id(), 60, NotificationAction::Trigger)],
    )
    .await;
    attempt(&store, now(), &failed(now())).await;
    write(
        &store,
        2,
        vec![resolved(&opened, 70, now())],
        vec![row(&opened, pd.id(), 61, NotificationAction::Resolve)],
    )
    .await;
    assert_eq!(
        attempt(&store, now(), &retrying(now(), false)).await,
        [Uuid::from_u128(61)]
    );
    assert_eq!(
        store
            .retry_now(tenant(1), opened.id, Uuid::from_u128(60), now())
            .await
            .unwrap(),
        AlertingWriteOutcome::Outdated
    );
}

#[tokio::test]
async fn a_failed_update_cannot_be_retried_after_a_later_one_was_delivered() {
    let chat = slack(tenant(1), 20, "Ops chat");
    let (store, opened) = store_with(std::slice::from_ref(&chat)).await;
    write(
        &store,
        1,
        Vec::new(),
        vec![
            row(&opened, chat.id(), 60, NotificationAction::Trigger),
            row(&opened, chat.id(), 61, NotificationAction::Update),
            row(&opened, chat.id(), 62, NotificationAction::Update),
        ],
    )
    .await;
    assert_eq!(attempt(&store, now(), &delivered(now())).await.len(), 1);
    assert_eq!(
        attempt(&store, now(), &failed(now())).await,
        [Uuid::from_u128(61)]
    );
    assert_eq!(
        attempt(&store, now(), &delivered(now())).await,
        [Uuid::from_u128(62)]
    );
    assert_eq!(
        store
            .retry_now(tenant(1), opened.id, Uuid::from_u128(61), now())
            .await
            .unwrap(),
        AlertingWriteOutcome::Outdated,
        "it would land after newer news"
    );
}

#[tokio::test]
async fn a_failed_trigger_of_an_open_incident_and_a_failed_resolve_can_be_retried() {
    let pd = pagerduty(tenant(1), 20, "Pages");
    let other = pagerduty(tenant(1), 21, "Other pages");
    let (store, opened) = store_with(&[pd.clone(), other.clone()]).await;
    write(
        &store,
        1,
        Vec::new(),
        vec![
            row(&opened, pd.id(), 60, NotificationAction::Trigger),
            row(&opened, other.id(), 62, NotificationAction::Trigger),
        ],
    )
    .await;
    assert_eq!(attempt(&store, now(), &failed(now())).await.len(), 2);
    // The key is fixed while the incident is still open: the trigger goes again.
    assert_eq!(
        store
            .retry_now(tenant(1), opened.id, Uuid::from_u128(60), now())
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(
        attempt(&store, now(), &delivered(now())).await,
        [Uuid::from_u128(60)]
    );
    // A resolve that failed can always go again: closing what is not open is harmless.
    write(
        &store,
        2,
        vec![resolved(&opened, 70, now())],
        vec![row(&opened, other.id(), 63, NotificationAction::Resolve)],
    )
    .await;
    assert_eq!(
        attempt(&store, now(), &failed(now())).await,
        [Uuid::from_u128(63)]
    );
    assert_eq!(
        store
            .retry_now(tenant(1), opened.id, Uuid::from_u128(63), now())
            .await
            .unwrap(),
        AlertingWriteOutcome::Written
    );
    assert_eq!(
        store
            .retry_now(tenant(1), opened.id, Uuid::from_u128(60), now())
            .await
            .unwrap(),
        AlertingWriteOutcome::NotFound,
        "delivered"
    );
}

// --- the outbox's order, limit and anchors (ADR 0018) -----------------------------------------

#[tokio::test]
async fn a_failed_trigger_does_not_hold_its_resolve_back() {
    // A PagerDuty resolve of a key it never saw is harmless; one held forever behind a failed
    // trigger would leave the pair stuck.
    let chat = slack(tenant(1), 20, "Ops chat");
    let (store, opened) = store_with(std::slice::from_ref(&chat)).await;
    write(
        &store,
        1,
        Vec::new(),
        vec![
            row(&opened, chat.id(), 60, NotificationAction::Trigger),
            row(&opened, chat.id(), 61, NotificationAction::Resolve),
        ],
    )
    .await;
    assert_eq!(
        attempt(&store, now(), &failed(now())).await,
        [Uuid::from_u128(60)]
    );
    assert_eq!(
        attempt(&store, now(), &delivered(now())).await,
        [Uuid::from_u128(61)]
    );
}

#[tokio::test]
async fn a_retrying_trigger_holds_its_pair_until_its_next_attempt() {
    let chat = slack(tenant(1), 20, "Ops chat");
    let (store, opened) = store_with(std::slice::from_ref(&chat)).await;
    write(
        &store,
        1,
        Vec::new(),
        vec![
            row(&opened, chat.id(), 60, NotificationAction::Trigger),
            row(&opened, chat.id(), 61, NotificationAction::Resolve),
        ],
    )
    .await;
    // Retried 5 s later; until then neither it nor the resolve behind it goes.
    attempt(&store, now(), &retrying(now(), false)).await;
    let before = now() + SignedDuration::from_millis(4_999);
    assert!(store.claim(before, LEASE, 16).await.unwrap().is_empty());
    let due = now() + SignedDuration::from_secs(5);
    let claimed = store.claim(due, LEASE, 16).await.unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].notification.id, Uuid::from_u128(60));
    assert_eq!(claimed[0].attempts, 1);
}

#[tokio::test]
async fn a_claim_takes_at_most_its_limit_across_pairs() {
    let a = slack(tenant(1), 20, "Ops chat");
    let b = slack(tenant(1), 21, "Other chat");
    let (store, opened) = store_with(&[a.clone(), b.clone()]).await;
    write(
        &store,
        1,
        Vec::new(),
        vec![
            row(&opened, a.id(), 60, NotificationAction::Trigger),
            row(&opened, b.id(), 61, NotificationAction::Trigger),
        ],
    )
    .await;
    let first = store.claim(now(), LEASE, 1).await.unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(
        first[0].notification.id,
        Uuid::from_u128(60),
        "oldest first"
    );
    let second = store.claim(now(), LEASE, 1).await.unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].notification.id, Uuid::from_u128(61));
    assert!(store.claim(now(), LEASE, 1).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_anchor_reaches_only_its_own_incident_and_channel() {
    // Slack's message ts addresses the thread replies of one incident in one conversation; a
    // reply sent under another's ts would land in the wrong thread.
    let a = slack(tenant(1), 20, "Ops chat");
    let b = slack(tenant(1), 21, "Other chat");
    let (store, opened) = store_with(&[a.clone(), b.clone()]).await;
    let mut other = incident(tenant(1), 51);
    other.channel_id = ChannelId::from_uuid(Uuid::from_u128(41));
    store.seed_incident(other.clone());
    write(
        &store,
        1,
        Vec::new(),
        vec![
            row(&opened, a.id(), 60, NotificationAction::Trigger),
            row(&opened, b.id(), 61, NotificationAction::Trigger),
            row(&other, a.id(), 62, NotificationAction::Trigger),
            row(&opened, a.id(), 63, NotificationAction::Update),
            row(&opened, b.id(), 64, NotificationAction::Update),
            row(&other, a.id(), 65, NotificationAction::Update),
        ],
    )
    .await;
    let ts = DeliveryAnchor("1700000000.000100".to_owned());
    for claimed in store.claim(now(), LEASE, 16).await.unwrap() {
        let anchor = (claimed.notification.id == Uuid::from_u128(60)).then(|| ts.clone());
        let outcome = AttemptOutcome::Delivered { at: now(), anchor };
        store.record(claimed.lease, &outcome).await.unwrap();
    }
    let updates: Vec<(Uuid, Option<DeliveryAnchor>)> = store
        .claim(now(), LEASE, 16)
        .await
        .unwrap()
        .into_iter()
        .map(|claimed| (claimed.notification.id, claimed.anchor))
        .collect();
    assert_eq!(
        updates,
        [
            (Uuid::from_u128(63), Some(ts)),
            (Uuid::from_u128(64), None),
            (Uuid::from_u128(65), None),
        ]
    );
}

// --- a resolve behind a trigger that never arrived (ADR 0018) -----------------------------------

/// A trigger to `channel` whose attempts are all retried, each with its `may_have_arrived`,
/// then the incident resolves and its resolve is written behind the trigger. Returns the
/// store, the incident, and what the claims of the next minute hand out, each delivered.
async fn resolve_after_retries(
    channel: &NotificationChannel,
    attempts: &[bool],
) -> (InMemoryAlertingStore, Incident, Vec<NotificationAction>) {
    let (store, opened) = store_with(std::slice::from_ref(channel)).await;
    write(
        &store,
        1,
        Vec::new(),
        vec![row(&opened, channel.id(), 60, NotificationAction::Trigger)],
    )
    .await;
    let mut at = now();
    for may_have_arrived in attempts {
        assert_eq!(
            attempt(&store, at, &retrying(at, *may_have_arrived)).await,
            [Uuid::from_u128(60)]
        );
        at += SignedDuration::from_secs(10);
    }
    write(
        &store,
        2,
        vec![resolved(&opened, 70, at)],
        vec![row(&opened, channel.id(), 61, NotificationAction::Resolve)],
    )
    .await;
    let sent = delivered_over_a_minute(&store, at).await;
    (store, opened, sent)
}

/// What the claims every 10 s of the minute after `at` hand out, each delivered.
async fn delivered_over_a_minute(
    store: &InMemoryAlertingStore,
    mut at: Timestamp,
) -> Vec<NotificationAction> {
    let mut sent = Vec::new();
    for _ in 0..6 {
        at += SignedDuration::from_secs(10);
        for claimed in store.claim(at, LEASE, 16).await.unwrap() {
            store.record(claimed.lease, &delivered(at)).await.unwrap();
            sent.push(claimed.notification.action);
        }
    }
    sent
}

#[tokio::test]
async fn a_pagerduty_trigger_that_never_arrived_is_superseded_by_its_resolve() {
    // PagerDuty answered 503 while the stream was down; it recovered before PagerDuty did.
    // Sending the trigger now would page on-call for a stream that is fine.
    let pd = pagerduty(tenant(1), 20, "Pages");
    for attempts in [&[][..], &[false, false][..]] {
        let (store, opened, sent) = resolve_after_retries(&pd, attempts).await;
        assert!(
            sent.is_empty(),
            "after {} attempts: {sent:?}",
            attempts.len()
        );
        let rows = store.deliveries(tenant(1), opened.id).await.unwrap();
        assert_eq!(state_of(&rows, 60), DeliveryState::Superseded);
        assert_eq!(state_of(&rows, 61), DeliveryState::Superseded);
        assert_eq!(
            store
                .retry_now(tenant(1), opened.id, Uuid::from_u128(60), now())
                .await
                .unwrap(),
            AlertingWriteOutcome::NotFound,
            "a superseded trigger is not retried"
        );
    }
}

#[tokio::test]
async fn a_pagerduty_trigger_that_may_have_arrived_is_sent_and_resolved() {
    // A timeout: PagerDuty may have opened the incident, so only the resolve can close it. A
    // 503 after it says nothing about the attempt that timed out: the store keeps whether any
    // attempt may have arrived, not what the last one said.
    let pd = pagerduty(tenant(1), 20, "Pages");
    for attempts in [&[false, true][..], &[true, false][..]] {
        let (_, _, sent) = resolve_after_retries(&pd, attempts).await;
        assert_eq!(
            sent,
            [NotificationAction::Trigger, NotificationAction::Resolve],
            "{attempts:?}"
        );
    }
}

#[tokio::test]
async fn a_retried_trigger_whose_earlier_attempts_may_have_arrived_is_sent() {
    // A day of timeouts failed the trigger, or a timeout and then a refusal did; an operator
    // retried it while the incident was open, and the stream recovered before the retry went
    // out.
    let timed_out = |at| AttemptOutcome::Failed {
        at,
        error: "timed out".to_owned(),
        may_have_arrived: true,
    };
    let refused = |at| AttemptOutcome::Failed {
        at,
        error: "HTTP 400".to_owned(),
        may_have_arrived: false,
    };
    let start = now();
    let later = start + SignedDuration::from_secs(5);
    for earlier in [
        vec![timed_out(start)],
        vec![retrying(start, true), refused(later)],
    ] {
        let pd = pagerduty(tenant(1), 20, "Pages");
        let (store, opened) = store_with(std::slice::from_ref(&pd)).await;
        write(
            &store,
            1,
            Vec::new(),
            vec![row(&opened, pd.id(), 60, NotificationAction::Trigger)],
        )
        .await;
        for (at, outcome) in [start, later].into_iter().zip(&earlier) {
            assert_eq!(attempt(&store, at, outcome).await, [Uuid::from_u128(60)]);
        }
        assert_eq!(
            store
                .retry_now(tenant(1), opened.id, Uuid::from_u128(60), later)
                .await
                .unwrap(),
            AlertingWriteOutcome::Written
        );
        write(
            &store,
            2,
            vec![resolved(&opened, 70, later)],
            vec![row(&opened, pd.id(), 61, NotificationAction::Resolve)],
        )
        .await;
        assert_eq!(
            attempt(&store, later, &delivered(later)).await,
            [Uuid::from_u128(60)],
            "{earlier:?}"
        );
        assert_eq!(
            attempt(&store, later, &delivered(later)).await,
            [Uuid::from_u128(61)]
        );
    }
}

#[tokio::test]
async fn slack_gets_a_late_trigger_and_its_resolve() {
    let chat = slack(tenant(1), 20, "Ops chat");
    let (_, _, sent) = resolve_after_retries(&chat, &[false]).await;
    assert_eq!(
        sent,
        [NotificationAction::Trigger, NotificationAction::Resolve]
    );
}

#[tokio::test]
async fn a_resolve_written_while_its_trigger_is_in_flight_waits_for_the_attempt() {
    // Delivered, the trigger is followed by its resolve; refused, both are superseded.
    for arrived in [true, false] {
        let pd = pagerduty(tenant(1), 20, "Pages");
        let (store, opened) = store_with(std::slice::from_ref(&pd)).await;
        write(
            &store,
            1,
            Vec::new(),
            vec![row(&opened, pd.id(), 60, NotificationAction::Trigger)],
        )
        .await;
        let in_flight = store.claim(now(), LEASE, 16).await.unwrap();
        write(
            &store,
            2,
            vec![resolved(&opened, 70, now())],
            vec![row(&opened, pd.id(), 61, NotificationAction::Resolve)],
        )
        .await;
        assert!(
            store.claim(now(), LEASE, 16).await.unwrap().is_empty(),
            "the trigger may arrive: the resolve waits"
        );
        let outcome = if arrived {
            delivered(now())
        } else {
            retrying(now(), false)
        };
        store.record(in_flight[0].lease, &outcome).await.unwrap();
        let later = now() + SignedDuration::from_secs(10);
        let next: Vec<Uuid> = attempt(&store, later, &delivered(later)).await;
        let rows = store.deliveries(tenant(1), opened.id).await.unwrap();
        if arrived {
            assert_eq!(next, [Uuid::from_u128(61)]);
        } else {
            assert!(next.is_empty(), "{next:?}");
            assert_eq!(state_of(&rows, 60), DeliveryState::Superseded);
            assert_eq!(state_of(&rows, 61), DeliveryState::Superseded);
        }
    }
}

#[tokio::test]
async fn a_trigger_whose_deliverer_died_may_have_arrived_and_is_resolved() {
    // The first deliverer posted the trigger and died before recording it, so PagerDuty may
    // hold the incident. A 503 on the next attempt does not undo that: superseded, the
    // incident would stay open with nothing to close it.
    let pd = pagerduty(tenant(1), 20, "Pages");
    let (store, opened) = store_with(std::slice::from_ref(&pd)).await;
    write(
        &store,
        1,
        Vec::new(),
        vec![row(&opened, pd.id(), 60, NotificationAction::Trigger)],
    )
    .await;
    assert_eq!(store.claim(now(), LEASE, 16).await.unwrap().len(), 1);
    let expired = now() + LEASE;
    assert_eq!(
        attempt(&store, expired, &retrying(expired, false)).await,
        [Uuid::from_u128(60)],
        "the lease ran out: the next deliverer takes the row"
    );
    write(
        &store,
        2,
        vec![resolved(&opened, 70, expired)],
        vec![row(&opened, pd.id(), 61, NotificationAction::Resolve)],
    )
    .await;
    assert_eq!(
        delivered_over_a_minute(&store, expired).await,
        [NotificationAction::Trigger, NotificationAction::Resolve]
    );
}

// --- expected state ---------------------------------------------------------------------------

#[tokio::test]
async fn an_expectation_source_answers_only_for_the_channels_it_governs() {
    let governed = ChannelId::from_uuid(Uuid::from_u128(40));
    let other = ChannelId::from_uuid(Uuid::from_u128(41));
    let source = FixedExpectations::default();
    let off = Expectation::off(None, Some(now() + SignedDuration::from_hours(1)));
    source.set(governed, off);
    assert_eq!(source.kind(), ExpectationKind::Schedule);
    assert_eq!(
        source
            .expectations(tenant(1), &[governed, other], now())
            .await
            .unwrap(),
        vec![(governed, off)]
    );
}

// --- notifiers --------------------------------------------------------------------------------

fn opened_webhook() -> OpenedChannel {
    OpenedChannel {
        id: NotificationChannelId::from_uuid(Uuid::from_u128(20)),
        tenant_id: tenant(1),
        config: NotificationChannelConfig::Webhook,
        secret: ChannelSecret::Webhook {
            url: SecretString::from("https://hooks.example.com/T0/very-secret-path"),
            signing_secret: SecretString::from("whsec_signing-secret-value"),
        },
    }
}

#[test]
fn the_registry_picks_the_notifier_of_each_kind_and_refuses_two_of_one() {
    let slack: Arc<dyn Notifier> = Arc::new(FakeNotifier::new(NotificationChannelKind::Slack));
    let webhook: Arc<dyn Notifier> = Arc::new(FakeNotifier::new(NotificationChannelKind::Webhook));
    let registry = NotifierRegistry::new([slack.clone(), webhook.clone()]).unwrap();
    assert_eq!(
        registry
            .get(NotificationChannelKind::Slack)
            .map(|n| n.kind()),
        Some(NotificationChannelKind::Slack)
    );
    assert!(registry.get(NotificationChannelKind::PagerDuty).is_none());
    assert_eq!(registry.missing(), vec![NotificationChannelKind::PagerDuty]);
    assert_eq!(format!("{registry:?}"), "[Slack, Webhook]");

    let twice = NotifierRegistry::new([slack.clone(), webhook, slack]).unwrap_err();
    assert_eq!(twice.0, NotificationChannelKind::Slack);
}

#[tokio::test]
async fn a_fake_notifier_answers_as_scripted_and_records_what_it_was_sent() {
    let notifier = FakeNotifier::new(NotificationChannelKind::Webhook);
    notifier.answer(Err(DeliveryError::Retryable {
        after: Some(SignedDuration::from_secs(5)),
        detail: "HTTP 503".to_owned(),
        may_have_arrived: false,
    }));
    let channel = opened_webhook();
    let sent = notification(&incident(tenant(1), 50), 60, NotificationAction::Trigger);
    assert!(matches!(
        notifier.deliver(&channel, &sent, None).await,
        Err(DeliveryError::Retryable { .. })
    ));
    // With nothing scripted it delivers and keeps no anchor.
    assert_eq!(notifier.deliver(&channel, &sent, None).await, Ok(None));
    assert_eq!(
        notifier.attempts(),
        vec![(channel.id, sent.id), (channel.id, sent.id)]
    );
}

#[test]
fn only_a_429_or_503_answer_says_a_notification_never_arrived() {
    // A 500, 502 or 504 can come from a proxy that gave up after PagerDuty took the event, the
    // same case as a timeout: superseding that trigger would leave its incident open.
    let arrived = |status: u16| match DeliveryError::retryable_answer(status, None, String::new()) {
        DeliveryError::Retryable {
            may_have_arrived, ..
        } => may_have_arrived,
        DeliveryError::Permanent { .. } => panic!("{status} is retryable"),
    };
    assert_eq!([429, 503].map(arrived), [false; 2]);
    assert_eq!([500, 502, 504, 507].map(arrived), [true; 4]);
    assert_eq!(
        DeliveryError::retryable_answer(
            429,
            Some(SignedDuration::from_secs(5)),
            "HTTP 429".to_owned()
        ),
        DeliveryError::Retryable {
            after: Some(SignedDuration::from_secs(5)),
            detail: "HTTP 429".to_owned(),
            may_have_arrived: false,
        }
    );
}

#[test]
fn no_public_delivery_type_prints_a_secret() {
    let channel = opened_webhook();
    let shown = format!(
        "{channel:?} {:?} {:?} {:?}",
        channel.secret,
        ChannelSecret::PagerDuty {
            routing_key: SecretString::from("R0UTINGKEY0123456789abcdef012345")
        },
        ChannelSecret::Slack {
            bot_token: SecretString::from(concat!("xoxb", "-1-2-bot-token-value"))
        },
    );
    for secret in [
        "very-secret-path",
        "hooks.example.com",
        "whsec_signing-secret-value",
        "R0UTINGKEY0123456789abcdef012345",
        concat!("xoxb", "-1-2-bot-token-value"),
    ] {
        assert!(!shown.contains(secret), "{secret} in {shown}");
    }
    assert!(shown.contains("Webhook"), "the kind is shown: {shown}");
}

// --- evidence ---------------------------------------------------------------------------------

#[test]
fn evidence_over_its_cap_is_refused() {
    // Compared without printing the value: a failure must not dump 64 KiB into the log.
    let fits = "x".repeat(EVIDENCE_MAX_BYTES - 2);
    assert!(
        Evidence::new(json!(fits)).is_ok(),
        "exactly the cap, quotes included"
    );
    let over = "x".repeat(EVIDENCE_MAX_BYTES - 1);
    let refused = Evidence::new(json!(over)).err();
    assert!(
        refused
            == Some(EvidenceTooLarge {
                bytes: EVIDENCE_MAX_BYTES + 1
            }),
        "{refused:?}"
    );
}
