//! Table tests for the alerting model: conditions, rules and their defaults, mutes, routes,
//! notification channels, notification intents and dedup keys.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use stonefly_domain::alerting::{
    AlertRule, AlertRuleChanges, AlertRuleId, ChannelFacts, ChannelToken, Condition, ConditionKind,
    DedupKey, DeliveryState, ExpectedState, Hold, Incident, IncidentEventKind, IncidentId,
    IncidentSeverity, IncidentStatus, Mute, MuteChanges, MuteId, MuteReason, MuteSpan,
    NewAlertRule, NewMute, NewNotificationChannel, NewRoute, NotificationAction,
    NotificationChannel, NotificationChannelChanges, NotificationChannelConfig,
    NotificationChannelId, NotificationChannelKind, NotificationChannelName, NotificationIntent,
    Recipient, Recipients, Resolution, Route, RouteChanges, RouteId, RouteName, RouteTarget,
    RuleName, SlackConversation, StatusCondition, StoredAlertRule, StoredMute,
    StoredNotificationChannel, StoredRoute, TriggerState, Truth, WebhookUrl, default_routes,
    default_rules, muted, next_mute_change, recipients,
};
use stonefly_domain::identity::{TenantId, UserId};
use stonefly_domain::monitoring::{ChannelId, LabelSelector, Labels, PlaybackUrl};
use stonefly_domain::probe::Status;
use uuid::Uuid;

fn t(seconds: i64) -> Timestamp {
    Timestamp::constant(1_800_000_000 + seconds, 0)
}

fn tenant() -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(0x7e))
}

fn labels(raw: &[(&str, &str)]) -> Labels {
    Labels::parse(raw.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))).unwrap()
}

fn selector(raw: &str) -> LabelSelector {
    LabelSelector::parse(raw).unwrap()
}

fn channel(n: u128) -> NotificationChannelId {
    NotificationChannelId::from_uuid(Uuid::from_u128(n))
}

// --- conditions --------------------------------------------------------------------------------

#[test]
fn a_status_condition_is_true_at_its_statuses_and_unknown_when_the_channel_is() {
    let down = Condition::status([Status::Down]).unwrap();
    let either = Condition::status([Status::Degraded, Status::Down, Status::Down]).unwrap();
    assert_eq!(down.kind(), ConditionKind::Status);
    let judge = |condition: &Condition, status| condition.judge(&ChannelFacts { status });
    assert_eq!(judge(&down, Status::Down), Truth::True);
    assert_eq!(judge(&down, Status::Degraded), Truth::False);
    assert_eq!(judge(&down, Status::Up), Truth::False);
    assert_eq!(judge(&down, Status::Unknown), Truth::Unknown);
    assert_eq!(judge(&either, Status::Degraded), Truth::True);
    assert_eq!(judge(&either, Status::Down), Truth::True);
    assert_eq!(judge(&either, Status::Unknown), Truth::Unknown);
    let Condition::Status(statuses) = &either;
    assert_eq!(statuses.statuses(), [Status::Degraded, Status::Down]);
    assert_eq!(StatusCondition::down().statuses(), [Status::Down]);
    assert_eq!(StatusCondition::degraded().statuses(), [Status::Degraded]);
}

#[test]
fn a_stored_status_condition_is_restored_by_its_structure_only() {
    // Repositories rebuild with `restore`, never `new` (CONTRIBUTING, Database): a status the
    // validator refuses today, or a later one, reads back as stored instead of failing the
    // tenant's rules.
    let restored = StatusCondition::restore([Status::Down, Status::Degraded, Status::Down]);
    assert_eq!(restored.statuses(), [Status::Degraded, Status::Down]);
    assert_eq!(
        Some(restored),
        StatusCondition::new([Status::Degraded, Status::Down]).ok()
    );
    let refused_now = StatusCondition::restore([Status::Up]);
    assert_eq!(refused_now.statuses(), [Status::Up]);
    assert!(StatusCondition::restore([]).statuses().is_empty());
    assert_eq!(
        Condition::restore_status([Status::Down, Status::Degraded]),
        Condition::status([Status::Degraded, Status::Down]).unwrap()
    );
    assert_eq!(
        Condition::restore_status([Status::Up]).kind(),
        ConditionKind::Status
    );
}

#[test]
fn a_status_condition_refuses_up_unknown_and_nothing() {
    for (statuses, words) in [
        (vec![Status::Up], "cannot include up"),
        (
            vec![Status::Down, Status::Unknown],
            "cannot include unknown",
        ),
        (vec![], "at least one status"),
    ] {
        let error = Condition::status(statuses).unwrap_err();
        assert_eq!(error.field, "condition.statuses");
        assert!(error.reason.contains(words), "{}", error.reason);
    }
}

#[test]
fn condition_kinds_have_stable_names() {
    assert_eq!(
        ConditionKind::parse(" status ").unwrap(),
        ConditionKind::Status
    );
    assert_eq!(ConditionKind::Status.to_string(), "status");
    assert_eq!(
        ConditionKind::parse("check").unwrap_err().field,
        "condition.kind"
    );
}

// --- rules -------------------------------------------------------------------------------------

#[test]
fn holds_are_whole_seconds_from_zero_to_a_day() {
    let hold = Hold::from_seconds(0, 86_400).unwrap();
    assert_eq!(hold.open_after(), SignedDuration::ZERO);
    assert_eq!(hold.resolve_after(), SignedDuration::from_hours(24));
    let errors = Hold::from_seconds(-1, 86_401).unwrap_err();
    let fields: Vec<_> = errors.as_slice().iter().map(|e| e.field.as_ref()).collect();
    assert_eq!(fields, ["open_after_seconds", "resolve_after_seconds"]);
    assert_eq!(Hold::restore(10, 60), Hold::from_seconds(10, 60).unwrap());
}

#[test]
fn severities_and_names_parse() {
    assert_eq!(
        IncidentSeverity::parse("critical").unwrap(),
        IncidentSeverity::Critical
    );
    assert_eq!(IncidentSeverity::Warning.to_string(), "warning");
    assert_eq!(
        IncidentSeverity::parse("info").unwrap_err().field,
        "severity"
    );
    assert_eq!(
        RuleName::parse(" Stream down ").unwrap().as_str(),
        "Stream down"
    );
    for bad in ["", "  ", "tab\there"] {
        assert!(RuleName::parse(bad).is_err(), "accepted {bad:?}");
    }
    assert!(RuleName::parse(&"r".repeat(101)).is_err());
    assert_eq!(RuleName::restore("x".to_owned()).as_str(), "x");
}

fn rule(selector_raw: &str, enabled: bool) -> AlertRule {
    AlertRule::new(NewAlertRule {
        id: AlertRuleId::from_uuid(Uuid::from_u128(1)),
        tenant_id: tenant(),
        name: RuleName::parse("Premium down").unwrap(),
        selector: selector(selector_raw),
        condition: Condition::Status(StatusCondition::down()),
        severity: IncidentSeverity::Critical,
        hold: Hold::restore(10, 60),
        enabled,
        now: t(0),
    })
}

#[test]
fn a_rule_judges_the_channels_its_selector_matches_while_enabled() {
    let premium = labels(&[("tier", "premium"), ("customer", "Example Sports")]);
    let basic = labels(&[("tier", "basic")]);
    assert!(rule("tier=premium", true).judges(&premium));
    assert!(!rule("tier=premium", true).judges(&basic));
    assert!(
        rule("", true).judges(&basic),
        "an empty selector matches every channel"
    );
    assert!(
        !rule("", false).judges(&basic),
        "a disabled rule judges nothing"
    );
}

#[test]
fn a_rule_update_moves_the_version_only_when_something_changes() {
    let rule = rule("", true);
    assert_eq!(rule.version(), 1);
    assert!(rule.apply(AlertRuleChanges::default(), t(5)).is_none());
    assert!(
        rule.apply(
            AlertRuleChanges {
                enabled: Some(true),
                hold: Some(Hold::restore(10, 60)),
                ..AlertRuleChanges::default()
            },
            t(5)
        )
        .is_none(),
        "the same values are no change"
    );
    let next = rule
        .apply(
            AlertRuleChanges {
                name: Some(RuleName::parse("Renamed").unwrap()),
                selector: Some(selector("tier=premium")),
                condition: Some(Condition::Status(StatusCondition::degraded())),
                severity: Some(IncidentSeverity::Warning),
                hold: Some(Hold::restore(1, 2)),
                enabled: Some(false),
            },
            t(5),
        )
        .unwrap();
    assert_eq!(next.version(), 2);
    assert_eq!(next.updated_at(), t(5));
    assert_eq!(next.created_at(), t(0));
    assert_eq!(next.name().as_str(), "Renamed");
    assert_eq!(next.selector(), &selector("tier=premium"));
    assert_eq!(
        next.condition(),
        &Condition::Status(StatusCondition::degraded())
    );
    assert_eq!(next.severity(), IncidentSeverity::Warning);
    assert_eq!(next.hold(), Hold::restore(1, 2));
    assert!(!next.enabled());
    let restored = AlertRule::restore(StoredAlertRule {
        id: next.id(),
        tenant_id: next.tenant_id(),
        name: next.name().clone(),
        selector: next.selector().clone(),
        condition: next.condition().clone(),
        severity: next.severity(),
        hold: next.hold(),
        enabled: next.enabled(),
        created_at: next.created_at(),
        updated_at: next.updated_at(),
        version: next.version(),
    });
    assert_eq!(restored, next);
}

#[test]
fn every_tenant_starts_with_the_two_stream_rules_of_d3() {
    let defaults = default_rules();
    let summary: Vec<_> = defaults
        .iter()
        .map(|rule| {
            let Condition::Status(condition) = &rule.condition;
            (
                rule.name,
                condition.statuses().to_vec(),
                rule.severity,
                rule.hold.open_after().as_secs(),
                rule.hold.resolve_after().as_secs(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (
                "Stream down",
                vec![Status::Down],
                IncidentSeverity::Critical,
                10,
                60
            ),
            (
                "Stream degraded",
                vec![Status::Degraded],
                IncidentSeverity::Warning,
                120,
                120
            ),
        ]
    );
    let seeded = defaults[0].for_tenant(AlertRuleId::from_uuid(Uuid::from_u128(9)), tenant(), t(0));
    assert!(seeded.enabled());
    assert!(seeded.selector().is_empty());
    assert_eq!(seeded.name().as_str(), "Stream down");
    assert_eq!(seeded.version(), 1);
}

// --- mutes -------------------------------------------------------------------------------------

fn mute(selector_raw: &str, from: i64, to: i64) -> Mute {
    Mute::new(NewMute {
        id: MuteId::from_uuid(Uuid::from_u128(3)),
        tenant_id: tenant(),
        selector: selector(selector_raw),
        span: MuteSpan::new(t(from), t(to), t(0)).unwrap(),
        reason: MuteReason::parse("encoder maintenance").unwrap(),
        created_by: Some(UserId::from_uuid(Uuid::from_u128(5))),
        now: t(0),
    })
}

#[test]
fn a_mute_covers_matching_channels_from_its_start_until_its_end() {
    let premium = labels(&[("tier", "premium")]);
    let basic = labels(&[("tier", "basic")]);
    let mute = mute("tier=premium", 100, 200);
    assert!(!mute.covers(&premium, t(99)));
    assert!(mute.covers(&premium, t(100)));
    assert!(mute.covers(&premium, t(199)));
    assert!(!mute.covers(&premium, t(200)), "the end is not muted");
    assert!(!mute.covers(&basic, t(150)));
    let mutes = [mute, self::mute("", 300, 400)];
    assert!(
        muted(&mutes, &basic, t(350)),
        "an empty selector mutes every channel"
    );
    assert!(!muted(&mutes, &basic, t(250)));
    assert_eq!(next_mute_change(&mutes, &premium, t(0)), Some(t(100)));
    assert_eq!(next_mute_change(&mutes, &premium, t(100)), Some(t(200)));
    assert_eq!(next_mute_change(&mutes, &basic, t(100)), Some(t(300)));
    assert_eq!(next_mute_change(&mutes, &basic, t(400)), None);
}

#[test]
fn a_mute_span_ends_after_it_starts_in_the_future_within_a_month() {
    assert!(MuteSpan::new(t(10), t(20), t(0)).is_ok());
    let cases = [
        (t(20), t(20), "must be after starts_at"),
        (t(20), t(10), "must be after starts_at"),
        (t(0), t(31 * 86_400 + 1), "at most 31 days"),
        (t(-20), t(-10), "in the future"),
    ];
    for (from, to, words) in cases {
        let errors = MuteSpan::new(from, to, t(0)).unwrap_err();
        assert!(
            errors
                .as_slice()
                .iter()
                .any(|e| e.field == "ends_at" && e.reason.contains(words)),
            "{errors}"
        );
    }
    assert!(MuteSpan::new(t(0), t(31 * 86_400), t(0)).is_ok());
}

#[test]
fn a_mute_reason_is_bounded_text() {
    assert_eq!(
        MuteReason::parse(" planned\nmaintenance ")
            .unwrap()
            .as_str(),
        "planned\nmaintenance"
    );
    assert!(MuteReason::parse("").is_err());
    assert!(MuteReason::parse("bell\u{7}").is_err());
    assert!(MuteReason::parse(&"m".repeat(501)).is_err());
}

#[test]
fn a_mute_update_moves_the_version_only_when_something_changes() {
    let mute = mute("", 100, 200);
    assert!(mute.apply(MuteChanges::default(), t(5)).is_none());
    let next = mute
        .apply(
            MuteChanges {
                selector: Some(selector("tier=premium")),
                span: Some(MuteSpan::restore(t(100), t(300))),
                reason: Some(MuteReason::parse("longer").unwrap()),
            },
            t(5),
        )
        .unwrap();
    assert_eq!(next.version(), 2);
    assert_eq!(next.span().ends_at(), t(300));
    assert_eq!(next.reason().as_str(), "longer");
    assert_eq!(next.created_by(), mute.created_by());
    let restored = Mute::restore(StoredMute {
        id: next.id(),
        tenant_id: next.tenant_id(),
        selector: next.selector().clone(),
        span: next.span(),
        reason: next.reason().clone(),
        created_by: next.created_by(),
        created_at: next.created_at(),
        updated_at: next.updated_at(),
        version: next.version(),
    });
    assert_eq!(restored, next);
}

// --- routes ------------------------------------------------------------------------------------

fn route(n: u128, severities: &[IncidentSeverity], selector_raw: &str, to: &[u128]) -> Route {
    Route::new(NewRoute {
        id: RouteId::from_uuid(Uuid::from_u128(n)),
        tenant_id: tenant(),
        name: RouteName::parse(&format!("route {n}")).unwrap(),
        target: RouteTarget::new(
            severities.iter().copied(),
            selector(selector_raw),
            to.iter().map(|n| channel(*n)),
        )
        .unwrap(),
        now: t(0),
    })
}

#[test]
fn every_matching_route_applies_and_their_channels_are_united() {
    use IncidentSeverity::{Critical, Warning};
    let routes = [
        route(1, &[Critical], "", &[10]),
        route(2, &[Critical, Warning], "", &[20, 10]),
        route(3, &[Critical], "tier=premium", &[30]),
    ];
    let premium = labels(&[("tier", "premium")]);
    let basic = labels(&[("tier", "basic")]);
    let ids = |set: std::collections::BTreeSet<NotificationChannelId>| -> Vec<_> {
        set.into_iter().collect()
    };
    assert_eq!(
        ids(recipients(&routes, Critical, &premium)),
        [channel(10), channel(20), channel(30)]
    );
    assert_eq!(
        ids(recipients(&routes, Critical, &basic)),
        [channel(10), channel(20)]
    );
    assert_eq!(
        ids(recipients(&routes, Warning, &premium)),
        [channel(10), channel(20)]
    );
    assert!(recipients(&[], Critical, &premium).is_empty());
}

#[test]
fn a_route_names_a_severity_and_at_most_32_channels() {
    let errors = RouteTarget::new([], LabelSelector::default(), (0..33).map(channel)).unwrap_err();
    let fields: Vec<_> = errors.as_slice().iter().map(|e| e.field.as_ref()).collect();
    assert_eq!(fields, ["severities", "channel_ids"]);
    assert!(
        RouteTarget::new(
            [IncidentSeverity::Warning],
            LabelSelector::default(),
            (0..32).map(channel)
        )
        .is_ok()
    );
}

#[test]
fn every_tenant_starts_with_empty_pages_and_chat_routes() {
    let defaults = default_routes();
    let names: Vec<_> = defaults
        .iter()
        .map(|route| (route.name, route.severities))
        .collect();
    assert_eq!(
        names,
        [
            ("Pages", &[IncidentSeverity::Critical][..]),
            (
                "Chat",
                &[IncidentSeverity::Critical, IncidentSeverity::Warning][..]
            ),
        ]
    );
    let pages = defaults[0].for_tenant(RouteId::from_uuid(Uuid::from_u128(4)), tenant(), t(0));
    assert_eq!(pages.name().as_str(), "Pages");
    assert_eq!(pages.target().channels().count(), 0);
    assert!(pages.target().selector().is_empty());
    assert!(
        pages
            .target()
            .matches(IncidentSeverity::Critical, &Labels::default())
    );
    assert!(
        !pages
            .target()
            .matches(IncidentSeverity::Warning, &Labels::default())
    );
}

#[test]
fn a_route_update_moves_the_version_only_when_something_changes() {
    let route = route(1, &[IncidentSeverity::Critical], "", &[10]);
    assert!(route.apply(RouteChanges::default(), t(1)).is_none());
    let next = route
        .apply(
            RouteChanges {
                name: Some(RouteName::parse("Pages").unwrap()),
                target: Some(RouteTarget::restore(
                    [IncidentSeverity::Warning],
                    LabelSelector::default(),
                    [channel(11)],
                )),
            },
            t(1),
        )
        .unwrap();
    assert_eq!(next.version(), 2);
    assert_eq!(
        next.target().severities().collect::<Vec<_>>(),
        [IncidentSeverity::Warning]
    );
    let restored = Route::restore(StoredRoute {
        id: next.id(),
        tenant_id: next.tenant_id(),
        name: next.name().clone(),
        target: next.target().clone(),
        created_at: next.created_at(),
        updated_at: next.updated_at(),
        version: next.version(),
    });
    assert_eq!(restored, next);
}

// --- notification channels ---------------------------------------------------------------------

#[test]
fn notification_channel_kinds_have_stable_names_and_pagerduty_takes_no_updates() {
    let names: Vec<_> = NotificationChannelKind::ALL
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(names, ["pagerduty", "slack", "webhook"]);
    for kind in NotificationChannelKind::ALL {
        assert_eq!(NotificationChannelKind::parse(kind.as_str()).unwrap(), kind);
    }
    assert_eq!(
        NotificationChannelKind::parse("email").unwrap_err().field,
        "kind"
    );
    assert!(!NotificationChannelKind::PagerDuty.takes_updates());
    assert!(NotificationChannelKind::Slack.takes_updates());
    assert!(NotificationChannelKind::Webhook.takes_updates());
    // A late PagerDuty trigger pages for a stream that already recovered; a late Slack post
    // or webhook call only informs.
    assert!(NotificationChannelKind::PagerDuty.supersedes_unsent_trigger());
    assert!(!NotificationChannelKind::Slack.supersedes_unsent_trigger());
    assert!(!NotificationChannelKind::Webhook.supersedes_unsent_trigger());
}

#[test]
fn a_channel_token_is_checked_by_rule_and_never_shown_whole() {
    let key = "0123456789abcdef0123456789abcdef";
    let token = ChannelToken::parse("routing_key", SecretString::from(key)).unwrap();
    assert_eq!(token.expose(), key);
    assert_eq!(token.summary("routing key"), "routing key ending in cdef");
    assert!(!format!("{token:?}").contains("cdef"));
    // A short token shows nothing of itself: four characters would be a quarter of it or more.
    let short = ChannelToken::parse("bot_token", SecretString::from("0123456789abcde")).unwrap();
    assert_eq!(short.summary("bot token"), "bot token set");
    let longest = "k".repeat(ChannelToken::MAX_LEN);
    assert!(ChannelToken::parse("bot_token", SecretString::from(longest.as_str())).is_ok());
    let too_long = format!("{longest}k");
    for bad in ["", "two words", "tab\tkey", " leading", too_long.as_str()] {
        let error = ChannelToken::parse("bot_token", SecretString::from(bad)).unwrap_err();
        assert_eq!(error.field, "bot_token");
        if !bad.trim().is_empty() {
            assert!(!error.reason.contains(bad.trim()), "{error}");
        }
    }
}

#[test]
fn a_webhook_url_follows_the_stream_url_rules_under_its_own_field() {
    let url = WebhookUrl::parse(&SecretString::from(
        "https://Hooks.Example.com:443/services/T000/B000/abcdef?sig=xyz",
    ))
    .unwrap();
    assert_eq!(
        url.expose(),
        "https://hooks.example.com/services/T000/B000/abcdef?sig=xyz"
    );
    assert_eq!(url.summary(), "https://hooks.example.com");
    assert!(!format!("{url:?}").contains("services"));
    for bad in [
        "",
        "ftp://hooks.example.com/x",
        "https://user:hunter2secret@hooks.example.com/x",
        "https://hooks.example.com/x#frag",
        "/relative/only",
        "https://hooks.example.com/with space",
    ] {
        let error = WebhookUrl::parse(&SecretString::from(bad)).unwrap_err();
        assert_eq!(error.field, "url", "{bad:?}");
        assert!(!error.reason.contains("hooks.example.com"), "{error}");
        assert!(!error.reason.contains("hunter2"), "{error}");
    }
}

#[test]
fn a_webhook_url_with_a_user_name_or_password_is_refused_in_its_own_words() {
    for bad in [
        "https://user:hunter2secret@hooks.example.com/x",
        "https://user@hooks.example.com/x",
        "https://:hunter2secret@hooks.example.com/x",
    ] {
        let error = WebhookUrl::parse(&SecretString::from(bad)).unwrap_err();
        assert_eq!(error.field, "url", "{bad:?}");
        assert_eq!(
            error.reason, "a webhook URL cannot hold a user name or password",
            "{bad:?}"
        );
    }
    // A stream URL keeps its own advice, which points at auth profiles.
    let error =
        PlaybackUrl::parse("https://user:hunter2secret@cdn.example.com/x.m3u8").unwrap_err();
    assert_eq!(error.field, "source.url");
    assert_eq!(
        error.reason,
        "must not carry a user name or password; put credentials in an auth profile"
    );
}

#[test]
fn a_slack_conversation_is_an_id_or_a_name_without_spaces() {
    assert_eq!(
        SlackConversation::parse(" #noc-alerts ").unwrap().as_str(),
        "#noc-alerts"
    );
    assert!(SlackConversation::parse("C0123ABCD").is_ok());
    for bad in ["", "two words", "tab\there", &"c".repeat(81)] {
        let error = SlackConversation::parse(bad).unwrap_err();
        assert_eq!(error.field, "slack_channel", "{bad:?}");
    }
}

#[test]
fn a_notification_channel_keeps_its_kind_and_moves_its_secret_generation_on_replacement() {
    let slack = NotificationChannel::new(NewNotificationChannel {
        id: channel(1),
        tenant_id: tenant(),
        name: NotificationChannelName::parse("NOC chat").unwrap(),
        config: NotificationChannelConfig::Slack {
            slack_channel: SlackConversation::parse("#noc").unwrap(),
        },
        secret_summary: "token ending 1a2b".to_owned(),
        now: t(0),
    });
    assert_eq!(slack.kind(), NotificationChannelKind::Slack);
    assert_eq!((slack.version(), slack.secret_generation()), (1, 1));
    assert!(
        slack
            .apply(NotificationChannelChanges::default(), t(1))
            .unwrap()
            .is_none()
    );
    let renamed = slack
        .apply(
            NotificationChannelChanges {
                name: Some(NotificationChannelName::parse("Chat").unwrap()),
                ..NotificationChannelChanges::default()
            },
            t(1),
        )
        .unwrap()
        .unwrap();
    assert_eq!((renamed.version(), renamed.secret_generation()), (2, 1));
    // The same summary still means a new secret: a rotation always counts.
    let rotated = renamed
        .apply(
            NotificationChannelChanges {
                secret_summary: Some("token ending 1a2b".to_owned()),
                ..NotificationChannelChanges::default()
            },
            t(2),
        )
        .unwrap()
        .unwrap();
    assert_eq!((rotated.version(), rotated.secret_generation()), (3, 2));
    let error = rotated
        .apply(
            NotificationChannelChanges {
                config: Some(NotificationChannelConfig::Webhook),
                ..NotificationChannelChanges::default()
            },
            t(3),
        )
        .unwrap_err();
    assert_eq!(error.field, "kind");
    let restored = NotificationChannel::restore(StoredNotificationChannel {
        id: rotated.id(),
        tenant_id: rotated.tenant_id(),
        name: rotated.name().clone(),
        config: rotated.config().clone(),
        secret_summary: rotated.secret_summary().to_owned(),
        secret_generation: rotated.secret_generation(),
        created_at: rotated.created_at(),
        updated_at: rotated.updated_at(),
        version: rotated.version(),
    });
    assert_eq!(restored, rotated);
    assert_eq!(
        NotificationChannelConfig::PagerDuty.kind(),
        NotificationChannelKind::PagerDuty
    );
}

// --- notification intents ----------------------------------------------------------------------

fn intent(n: u128, action: NotificationAction, state: DeliveryState) -> NotificationIntent {
    NotificationIntent {
        channel: channel(n),
        action,
        state,
    }
}

fn pagerduty_and_slack() -> [(NotificationChannelId, NotificationChannelKind); 2] {
    [
        (channel(1), NotificationChannelKind::PagerDuty),
        (channel(2), NotificationChannelKind::Slack),
    ]
}

#[test]
fn an_incident_triggers_every_recipient_and_resolves_where_it_triggered() {
    use DeliveryState::Pending;
    use NotificationAction::{Resolve, Trigger, Update};
    let (recipients, intents) = Recipients::open(pagerduty_and_slack(), false);
    assert_eq!(
        intents,
        [intent(1, Trigger, Pending), intent(2, Trigger, Pending)]
    );
    assert_eq!(
        recipients.as_slice(),
        [
            Recipient {
                channel: channel(1),
                kind: NotificationChannelKind::PagerDuty,
                trigger: TriggerState::Queued
            },
            Recipient {
                channel: channel(2),
                kind: NotificationChannelKind::Slack,
                trigger: TriggerState::Queued
            },
        ]
    );
    // PagerDuty keeps one incident from trigger to resolve: updates go to Slack only.
    assert_eq!(recipients.update(false), [intent(2, Update, Pending)]);
    assert_eq!(
        recipients.resolve(),
        [intent(1, Resolve, Pending), intent(2, Resolve, Pending)]
    );
}

#[test]
fn a_muted_incident_holds_its_notifications_back_until_the_mute_ends() {
    use DeliveryState::{Pending, Suppressed};
    use NotificationAction::{Resolve, Trigger, Update};
    let (mut recipients, intents) = Recipients::open(pagerduty_and_slack(), true);
    assert_eq!(
        intents,
        [
            intent(1, Trigger, Suppressed),
            intent(2, Trigger, Suppressed)
        ]
    );
    assert_eq!(
        recipients.update(true),
        [],
        "nothing was sent, so there is nothing to update"
    );
    assert_eq!(
        recipients.resolve(),
        [
            intent(1, Resolve, Suppressed),
            intent(2, Resolve, Suppressed)
        ],
        "resolved while still held back: shown as not sent"
    );
    // The mute ends with the incident still open: the triggers go out, once.
    assert_eq!(
        recipients.unmute(),
        [intent(1, Trigger, Pending), intent(2, Trigger, Pending)]
    );
    assert_eq!(recipients.unmute(), []);
    assert_eq!(recipients.update(false), [intent(2, Update, Pending)]);
    assert_eq!(
        recipients.resolve(),
        [intent(1, Resolve, Pending), intent(2, Resolve, Pending)]
    );
}

#[test]
fn a_mute_that_begins_after_the_trigger_holds_updates_but_never_the_resolve() {
    use DeliveryState::{Pending, Suppressed};
    use NotificationAction::{Resolve, Update};
    let (recipients, _) = Recipients::open(pagerduty_and_slack(), false);
    assert_eq!(recipients.update(true), [intent(2, Update, Suppressed)]);
    // PagerDuty holds an open incident: muting must not leave it open for good.
    assert_eq!(
        recipients.resolve(),
        [intent(1, Resolve, Pending), intent(2, Resolve, Pending)]
    );
    assert_eq!(
        Recipients::restore(recipients.as_slice().to_vec()),
        recipients
    );
}

#[test]
fn an_incident_with_no_recipient_notifies_nobody() {
    let (mut recipients, intents) = Recipients::open([], false);
    assert!(intents.is_empty());
    assert!(recipients.update(false).is_empty());
    assert!(recipients.resolve().is_empty());
    assert!(recipients.unmute().is_empty());
}

#[test]
fn the_dedup_key_is_stonefly_and_the_incident_id() {
    let id = IncidentId::from_uuid(Uuid::from_u128(0x0192_8f3a_0000_7000_8000_0000_0000_0001));
    let key = DedupKey::for_incident(id);
    assert_eq!(
        key.as_str(),
        "stonefly:01928f3a-0000-7000-8000-000000000001"
    );
    assert_eq!(key.to_string(), key.as_str());
    let incident = Incident {
        id,
        tenant_id: tenant(),
        rule_id: AlertRuleId::from_uuid(Uuid::from_u128(1)),
        channel_id: ChannelId::from_uuid(Uuid::from_u128(2)),
        severity: IncidentSeverity::Critical,
        summary: "down: playlist_stalled".to_owned(),
        opened_at: t(0),
        resolved_at: None,
        resolution: None,
        muted: false,
    };
    assert_eq!(incident.dedup_key(), key);
    assert_eq!(incident.status(), IncidentStatus::Open);
    let resolved = Incident {
        resolved_at: Some(t(90)),
        resolution: Some(Resolution::Recovered),
        ..incident
    };
    assert_eq!(resolved.status(), IncidentStatus::Resolved);
}

#[test]
fn alerting_names_are_stable() {
    let names = |all: &[&str]| all.join(",");
    assert_eq!(
        names(&IncidentStatus::ALL.map(IncidentStatus::as_str)),
        "open,resolved"
    );
    assert_eq!(
        names(&Resolution::ALL.map(Resolution::as_str)),
        "recovered,schedule_ended,stream_deleted,stream_paused,rule_changed"
    );
    assert_eq!(
        names(&IncidentEventKind::ALL.map(IncidentEventKind::as_str)),
        "opened,status_changed,muted,unmuted,blind,resolved"
    );
    assert_eq!(
        names(&DeliveryState::ALL.map(DeliveryState::as_str)),
        "pending,delivering,delivered,retrying,failed,suppressed,superseded"
    );
    assert_eq!(
        names(&NotificationAction::ALL.map(NotificationAction::as_str)),
        "trigger,update,resolve,test"
    );
    assert_eq!(
        names(&ExpectedState::ALL.map(ExpectedState::as_str)),
        "live,off,always"
    );
    for status in IncidentStatus::ALL {
        assert_eq!(IncidentStatus::parse(&status.to_string()), Some(status));
    }
    for resolution in Resolution::ALL {
        assert_eq!(Resolution::parse(&resolution.to_string()), Some(resolution));
    }
    for kind in IncidentEventKind::ALL {
        assert_eq!(IncidentEventKind::parse(&kind.to_string()), Some(kind));
    }
    for state in DeliveryState::ALL {
        assert_eq!(DeliveryState::parse(&state.to_string()), Some(state));
    }
    for action in NotificationAction::ALL {
        assert_eq!(NotificationAction::parse(&action.to_string()), Some(action));
    }
    for state in ExpectedState::ALL {
        assert_eq!(ExpectedState::parse(&state.to_string()), Some(state));
    }
    assert_eq!(Resolution::parse("fixed"), None);
}
