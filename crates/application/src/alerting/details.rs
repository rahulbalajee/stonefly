//! What audit entries record about alerting configuration: names, selectors, conditions,
//! holds, spans, zones, windows, notification channels and routes. Nothing here is secret:
//! notification channel secrets are recorded by which parts changed, never by value.

use jiff::Timestamp;
use serde_json::{Map, Value, json};
use stonefly_domain::alerting::{
    AlertRule, Condition, IncidentSeverity, Mute, NotificationChannel, NotificationChannelConfig,
    NotificationChannelKind, Route, Schedule, Weekdays, Window,
};
use stonefly_domain::identity::Actor;
use stonefly_domain::monitoring::LabelSelector;
use uuid::Uuid;

use crate::audit::{AuditActor, AuditEntry};

pub(super) fn entry(
    id: Uuid,
    actor: &Actor,
    at: Timestamp,
    action: &'static str,
    target_kind: &'static str,
    target_id: Uuid,
    details: Value,
) -> AuditEntry {
    AuditEntry {
        id,
        tenant_id: actor.tenant(),
        occurred_at: at,
        actor: AuditActor::from(actor),
        action,
        target_kind,
        target_id: Some(target_id),
        details,
    }
}

pub(super) fn change(before: Value, after: Value) -> Value {
    let mut fields = Map::new();
    fields.insert("before".to_owned(), before);
    fields.insert("after".to_owned(), after);
    Value::Object(fields)
}

fn selector(selector: &LabelSelector) -> Value {
    Value::Object(
        selector
            .terms()
            .map(|(k, v)| (k.to_owned(), Value::from(v)))
            .collect::<Map<_, _>>(),
    )
}

fn condition(condition: &Condition) -> Value {
    match condition {
        Condition::Status(status) => json!({
            "kind": condition.kind().as_str(),
            "statuses": status.statuses().iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        }),
    }
}

pub(super) fn alert_rule(rule: &AlertRule) -> Value {
    json!({
        "name": rule.name().as_str(),
        "selector": selector(rule.selector()),
        "condition": condition(rule.condition()),
        "severity": rule.severity().as_str(),
        "open_after_seconds": rule.hold().open_after().as_secs(),
        "resolve_after_seconds": rule.hold().resolve_after().as_secs(),
        "enabled": rule.enabled(),
    })
}

pub(super) fn mute(mute: &Mute) -> Value {
    json!({
        "selector": selector(mute.selector()),
        "starts_at": mute.span().starts_at().to_string(),
        "ends_at": mute.span().ends_at().to_string(),
        "reason": mute.reason().as_str(),
    })
}

fn window(window: &Window) -> Value {
    match window {
        Window::Once { start, end } => json!({
            "kind": "once",
            "start": start.to_string(),
            "end": end.to_string(),
        }),
        Window::Weekly {
            days,
            start,
            duration,
        } => json!({
            "kind": "weekly",
            "days": days.iter().map(Weekdays::name).collect::<Vec<_>>(),
            "start": start.to_string(),
            "duration": duration.to_string(),
        }),
    }
}

pub(super) fn schedule(schedule: &Schedule) -> Value {
    let spec = schedule.spec();
    json!({
        "name": schedule.name().as_str(),
        "time_zone": spec.zone().name(),
        "windows": spec.windows().iter().map(window).collect::<Vec<_>>(),
        "start_grace_seconds": spec.start_grace().as_secs(),
        "end_grace_seconds": spec.end_grace().as_secs(),
    })
}

/// A notification channel without its secret: not even the summary, which shows the last
/// characters of a key and a webhook's host. What changed of the secret is recorded by part, as
/// booleans ([`secret_replaced`]).
pub(super) fn notification_channel(channel: &NotificationChannel) -> Value {
    let mut fields = Map::new();
    fields.insert("name".to_owned(), Value::from(channel.name().as_str()));
    fields.insert("kind".to_owned(), Value::from(channel.kind().as_str()));
    match channel.config() {
        NotificationChannelConfig::Slack { slack_channel } => {
            fields.insert(
                "slack_channel".to_owned(),
                Value::from(slack_channel.as_str()),
            );
        }
        NotificationChannelConfig::PagerDuty | NotificationChannelConfig::Webhook => {}
    }
    Value::Object(fields)
}

/// Which parts of a channel's secret an update replaced, by the request's field names, one
/// boolean each. `replaced` says the secret was; `url` says a webhook's URL was among it, since
/// a webhook's signing secret is replaced with its URL or alone, on rotation.
pub(super) fn secret_replaced(kind: NotificationChannelKind, replaced: bool, url: bool) -> Value {
    let parts = match kind {
        NotificationChannelKind::PagerDuty => vec![("routing_key", replaced)],
        NotificationChannelKind::Slack => vec![("bot_token", replaced)],
        NotificationChannelKind::Webhook => vec![("url", url), ("signing_secret", replaced)],
    };
    Value::Object(
        parts
            .into_iter()
            .map(|(part, replaced)| (part.to_owned(), Value::Bool(replaced)))
            .collect(),
    )
}

pub(super) fn route(route: &Route) -> Value {
    let target = route.target();
    json!({
        "name": route.name().as_str(),
        "severities": target.severities().map(IncidentSeverity::as_str).collect::<Vec<_>>(),
        "selector": selector(target.selector()),
        "channel_ids": target.channels().map(|id| id.as_uuid().to_string()).collect::<Vec<_>>(),
    })
}
