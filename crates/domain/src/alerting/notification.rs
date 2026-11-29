//! Notifications: the channels they go to, what each one says, and who gets which.
//!
//! An incident's notifications are decided in the transaction that decides the incident and
//! written to an outbox (ADR 0018); this module is the pure part of that decision. Kinds of
//! notification channel are a registry, as condition kinds are: a new kind is a variant with
//! its own configuration and an adapter behind the `Notifier` port.

use std::fmt;

use super::IncidentId;
use super::NotificationChannelId;
use crate::ValidationError;

/// The registry of notification channel kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NotificationChannelKind {
    /// PagerDuty Events API v2: a trigger at open and a resolve at close, by dedup key.
    PagerDuty,
    /// Slack Web API with a bot token: one message per incident, updated, with each
    /// transition as a reply in its thread.
    Slack,
    /// A signed JSON POST to an operator's URL.
    Webhook,
}

impl NotificationChannelKind {
    pub const ALL: [Self; 3] = [Self::PagerDuty, Self::Slack, Self::Webhook];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PagerDuty => "pagerduty",
            Self::Slack => "slack",
            Self::Webhook => "webhook",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == raw.trim())
            .ok_or_else(|| {
                ValidationError::new("kind", "must be one of: pagerduty, slack, webhook")
            })
    }

    /// Whether the kind is told of changes while an incident is open. PagerDuty is not: it
    /// keeps one incident from trigger to resolve, and the detail lives on Stonefly's incident
    /// page.
    pub fn takes_updates(self) -> bool {
        match self {
            Self::PagerDuty => false,
            Self::Slack | Self::Webhook => true,
        }
    }

    /// Whether an incident's resolve, written while its trigger has not reached the channel,
    /// supersedes that trigger so neither is sent (ADR 0018). PagerDuty does: a trigger sent
    /// after the stream recovered pages on-call for nothing. Slack and webhooks get both, late
    /// but informative.
    pub fn supersedes_unsent_trigger(self) -> bool {
        match self {
            Self::PagerDuty => true,
            Self::Slack | Self::Webhook => false,
        }
    }
}

impl fmt::Display for NotificationChannelKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a notification asks its channel to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotificationAction {
    /// An incident opened.
    Trigger,
    /// An open incident changed (a status change, a blind spell, a mute).
    Update,
    /// An incident resolved.
    Resolve,
    /// An operator's "send test" of the channel.
    Test,
}

impl NotificationAction {
    pub const ALL: [Self; 4] = [Self::Trigger, Self::Update, Self::Resolve, Self::Test];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trigger => "trigger",
            Self::Update => "update",
            Self::Resolve => "resolve",
            Self::Test => "test",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|action| action.as_str() == raw)
    }
}

impl fmt::Display for NotificationAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where one notification to one channel stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeliveryState {
    /// Written, waiting for its first attempt.
    Pending,
    /// An attempt holds its lease.
    Delivering,
    Delivered,
    /// An attempt failed in a way that may pass; the next one is scheduled.
    Retrying,
    /// Given up: a permanent refusal, or still failing after a day.
    Failed,
    /// Not sent, because a mute covered the incident's channel.
    Suppressed,
    /// Not sent, and never will be: the incident resolved before its trigger reached a channel
    /// whose kind [supersedes an unsent
    /// trigger](NotificationChannelKind::supersedes_unsent_trigger), so the trigger and the
    /// resolve both end here.
    Superseded,
}

impl DeliveryState {
    pub const ALL: [Self; 7] = [
        Self::Pending,
        Self::Delivering,
        Self::Delivered,
        Self::Retrying,
        Self::Failed,
        Self::Suppressed,
        Self::Superseded,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Delivering => "delivering",
            Self::Delivered => "delivered",
            Self::Retrying => "retrying",
            Self::Failed => "failed",
            Self::Suppressed => "suppressed",
            Self::Superseded => "superseded",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == raw)
    }
}

impl fmt::Display for DeliveryState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The key that ties an incident's trigger and resolve together at PagerDuty, and that a
/// webhook receiver can deduplicate by: `stonefly:<incident id>`. One incident, one key, so a
/// retried trigger never opens a second PagerDuty incident and the resolve closes the right
/// one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DedupKey(String);

impl DedupKey {
    pub const PREFIX: &'static str = "stonefly:";

    pub fn for_incident(id: IncidentId) -> Self {
        Self(format!("{}{}", Self::PREFIX, id.as_uuid().hyphenated()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DedupKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What an incident's trigger to one recipient became when it was decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TriggerState {
    /// Written to the outbox to send: whatever happens to it since, the resolve follows it.
    Queued,
    /// Held back by a mute; sent when the mute ends if the incident is still open.
    Suppressed,
}

/// One notification channel an incident goes to, and what its trigger became.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recipient {
    pub channel: NotificationChannelId,
    pub kind: NotificationChannelKind,
    pub trigger: TriggerState,
}

/// One notification to write to the outbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationIntent {
    pub channel: NotificationChannelId,
    pub action: NotificationAction,
    /// `Pending` to send, or `Suppressed` to show as "not sent: muted".
    pub state: DeliveryState,
}

/// The channels an incident notifies, fixed when it opens: a route edited later applies to the
/// next incident, so a resolve always goes where its trigger went.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recipients(Vec<Recipient>);

impl Recipients {
    /// Rebuilds stored recipients. Only repositories call this.
    pub fn restore(recipients: Vec<Recipient>) -> Self {
        Self(recipients)
    }

    pub fn as_slice(&self) -> &[Recipient] {
        &self.0
    }

    /// An incident opens: a trigger to each channel (`channels` as the routes chose them, each
    /// with its kind), held back if `muted`.
    pub fn open(
        channels: impl IntoIterator<Item = (NotificationChannelId, NotificationChannelKind)>,
        muted: bool,
    ) -> (Self, Vec<NotificationIntent>) {
        let trigger = if muted {
            TriggerState::Suppressed
        } else {
            TriggerState::Queued
        };
        let recipients = Self(
            channels
                .into_iter()
                .map(|(channel, kind)| Recipient {
                    channel,
                    kind,
                    trigger,
                })
                .collect(),
        );
        let intents = recipients
            .0
            .iter()
            .map(|recipient| NotificationIntent {
                channel: recipient.channel,
                action: NotificationAction::Trigger,
                state: held_back(muted),
            })
            .collect();
        (recipients, intents)
    }

    /// The open incident changed: an update to each recipient that takes updates and was sent
    /// the trigger, held back if `muted`. A recipient whose trigger is still held back hears
    /// nothing: its trigger, when the mute ends, says where the incident stands.
    pub fn update(&self, muted: bool) -> Vec<NotificationIntent> {
        self.0
            .iter()
            .filter(|recipient| {
                recipient.trigger == TriggerState::Queued && recipient.kind.takes_updates()
            })
            .map(|recipient| NotificationIntent {
                channel: recipient.channel,
                action: NotificationAction::Update,
                state: held_back(muted),
            })
            .collect()
    }

    /// The incident resolved: a resolve to each recipient, muted or not, so an incident a
    /// pager holds open is always closed. One whose trigger was held back gets its resolve
    /// held back too, so the incident's deliveries show both as not sent. Where the trigger
    /// was queued but has not reached its channel, the outbox decides at delivery whether the
    /// resolve supersedes it (`Outbox::claim`, ADR 0018): only it knows, in the same
    /// transaction, what was sent.
    pub fn resolve(&self) -> Vec<NotificationIntent> {
        self.0
            .iter()
            .map(|recipient| NotificationIntent {
                channel: recipient.channel,
                action: NotificationAction::Resolve,
                state: held_back(recipient.trigger == TriggerState::Suppressed),
            })
            .collect()
    }

    /// A mute over the open incident ended: the triggers it held back go out now, once.
    pub fn unmute(&mut self) -> Vec<NotificationIntent> {
        self.0
            .iter_mut()
            .filter(|recipient| recipient.trigger == TriggerState::Suppressed)
            .map(|recipient| {
                recipient.trigger = TriggerState::Queued;
                NotificationIntent {
                    channel: recipient.channel,
                    action: NotificationAction::Trigger,
                    state: DeliveryState::Pending,
                }
            })
            .collect()
    }
}

fn held_back(muted: bool) -> DeliveryState {
    if muted {
        DeliveryState::Suppressed
    } else {
        DeliveryState::Pending
    }
}
