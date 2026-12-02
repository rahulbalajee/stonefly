//! Alerting: rules that judge channels, the hysteresis that turns a judgement into incidents,
//! schedules that say when a channel is expected live, mutes, routes and the notifications an
//! incident sends (ADR 0018, ADR 0020).
//!
//! Pure, like the rest of the crate. A rule judges one channel at a time through its
//! [`Condition`]; the condition's [`Truth`], filtered by the channel's [`Expectation`], is a
//! [`Reading`]; an [`AlertState`] per rule and channel turns readings into [`Transition`]s with
//! the rule's [`Hold`]. An opened incident's notifications go to the [`Recipients`] the
//! matching [`Route`]s name, held back while a [`Mute`] covers the channel. Storage, the
//! evaluation hook, the alerts loop and delivery are the outer layers' (PRs 2.2 to 2.5).
//!
//! Kinds are registries: [`ConditionKind`], [`NotificationChannelKind`] and
//! [`ExpectationKind`] are enums whose variants carry and validate their own configuration, so
//! a later kind is a variant, not a schema rewrite.

mod condition;
mod expectation;
mod hysteresis;
mod ids;
mod incident;
mod mute;
mod notification;
mod notification_channel;
mod route;
mod rule;
mod schedule;

pub use condition::{ChannelFacts, Condition, ConditionKind, StatusCondition, Truth};
pub use expectation::{Expectation, ExpectationKind, ExpectedState, LOOKAHEAD, LOOKBACK};
pub use hysteresis::{AlertState, OpenIncident, Phase, Reading, Transition, Unjudged};
pub use ids::{AlertRuleId, IncidentId, MuteId, NotificationChannelId, RouteId, ScheduleId};
pub use incident::{EVIDENCE_MAX_BYTES, Incident, IncidentEventKind, IncidentStatus, Resolution};
pub use mute::{
    Mute, MuteChanges, MuteReason, MuteSpan, NewMute, StoredMute, muted, next_mute_change,
};
pub use notification::{
    DedupKey, DeliveryState, NotificationAction, NotificationChannelKind, NotificationIntent,
    Recipient, Recipients, TriggerState,
};
pub use notification_channel::{
    ChannelToken, NewNotificationChannel, NotificationChannel, NotificationChannelChanges,
    NotificationChannelConfig, NotificationChannelName, SlackConversation,
    StoredNotificationChannel, WebhookUrl,
};
pub use route::{
    DefaultRoute, NewRoute, Route, RouteChanges, RouteName, RouteTarget, StoredRoute,
    default_routes, recipients,
};
pub use rule::{
    AlertRule, AlertRuleChanges, DefaultRule, Hold, IncidentSeverity, NewAlertRule, RuleName,
    StoredAlertRule, default_rules,
};
pub use schedule::{
    LiveSpan, NewSchedule, Schedule, ScheduleChanges, ScheduleName, ScheduleSpec, ScheduleZone,
    StoredSchedule, Weekdays, Window,
};

use crate::ValidationError;

/// A name of 1 to `max` characters after trimming, without control characters: the rule the
/// monitoring names follow too.
fn parse_name(raw: &str, max: usize) -> Result<String, ValidationError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > max {
        return Err(ValidationError::new(
            "name",
            format!("must be 1 to {max} characters long"),
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(ValidationError::new(
            "name",
            "must not contain control characters such as tabs or line breaks",
        ));
    }
    Ok(name.to_owned())
}
