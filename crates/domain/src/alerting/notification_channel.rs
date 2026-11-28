//! Notification channels: where notifications go. Each kind carries its own configuration and
//! a secret: the PagerDuty routing key, the Slack bot token, or the webhook's URL and signing
//! secret. The domain holds the configuration only; the secret is sealed by the application
//! (ADR 0014's cipher, purpose `notification_channel`) and opened only to deliver.

use jiff::Timestamp;

use super::{NotificationChannelId, NotificationChannelKind};
use crate::ValidationError;
use crate::identity::TenantId;

/// A notification channel's name, 1 to 100 characters after trimming. Unique among a tenant's
/// notification channels, ignoring case.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NotificationChannelName(String);

impl NotificationChannelName {
    pub const MAX_LEN: usize = 100;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        super::parse_name(raw, Self::MAX_LEN).map(Self)
    }

    /// A stored name, trusted as it passed [`Self::parse`]. Only repositories call this.
    pub fn restore(stored: String) -> Self {
        Self(stored)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The Slack conversation a Slack channel posts to: its id (`C0123ABCD`) or name
/// (`#noc-alerts`), as `chat.postMessage` accepts. 1 to 80 characters, no spaces or control
/// characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SlackConversation(String);

impl SlackConversation {
    pub const MAX_LEN: usize = 80;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let value = raw.trim();
        if value.is_empty() || value.chars().count() > Self::MAX_LEN {
            return Err(ValidationError::new(
                "config.slack_channel",
                format!("must be 1 to {} characters long", Self::MAX_LEN),
            ));
        }
        if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(ValidationError::new(
                "config.slack_channel",
                "must be a Slack channel id or name, without spaces",
            ));
        }
        Ok(Self(value.to_owned()))
    }

    /// A stored value, trusted as it passed [`Self::parse`]. Only repositories call this.
    pub fn restore(stored: String) -> Self {
        Self(stored)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A notification channel's kind with the configuration that is not secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationChannelConfig {
    /// The routing key is the whole configuration, and it is secret.
    PagerDuty,
    Slack {
        slack_channel: SlackConversation,
    },
    /// The URL (often itself the credential) and the signing secret are both secret.
    Webhook,
}

impl NotificationChannelConfig {
    pub fn kind(&self) -> NotificationChannelKind {
        match self {
            Self::PagerDuty => NotificationChannelKind::PagerDuty,
            Self::Slack { .. } => NotificationChannelKind::Slack,
            Self::Webhook => NotificationChannelKind::Webhook,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NewNotificationChannel {
    pub id: NotificationChannelId,
    pub tenant_id: TenantId,
    pub name: NotificationChannelName,
    pub config: NotificationChannelConfig,
    /// What the console shows of the secret (the webhook's scheme and host, the last characters
    /// of a key), built by whoever sealed it.
    pub secret_summary: String,
    pub now: Timestamp,
}

/// The fields a notification channel update may change. `None` leaves a field as it is;
/// `secret_summary` is given exactly when the secret is replaced.
#[derive(Debug, Clone, Default)]
pub struct NotificationChannelChanges {
    pub name: Option<NotificationChannelName>,
    pub config: Option<NotificationChannelConfig>,
    pub secret_summary: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StoredNotificationChannel {
    pub id: NotificationChannelId,
    pub tenant_id: TenantId,
    pub name: NotificationChannelName,
    pub config: NotificationChannelConfig,
    pub secret_summary: String,
    pub secret_generation: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub version: i64,
}

/// A notification channel, without its secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationChannel {
    id: NotificationChannelId,
    tenant_id: TenantId,
    name: NotificationChannelName,
    config: NotificationChannelConfig,
    secret_summary: String,
    secret_generation: i64,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl NotificationChannel {
    pub fn new(new: NewNotificationChannel) -> Self {
        Self {
            id: new.id,
            tenant_id: new.tenant_id,
            name: new.name,
            config: new.config,
            secret_summary: new.secret_summary,
            secret_generation: 1,
            created_at: new.now,
            updated_at: new.now,
            version: 1,
        }
    }

    /// Rebuilds a stored channel. Only repositories call this.
    pub fn restore(stored: StoredNotificationChannel) -> Self {
        Self {
            id: stored.id,
            tenant_id: stored.tenant_id,
            name: stored.name,
            config: stored.config,
            secret_summary: stored.secret_summary,
            secret_generation: stored.secret_generation,
            created_at: stored.created_at,
            updated_at: stored.updated_at,
            version: stored.version,
        }
    }

    /// The channel after `changes`, one version later, or `None` when nothing would change. A
    /// replaced secret (a new summary) always counts as a change and moves the secret's
    /// generation on, so the old ciphertext no longer opens in its place. The kind never
    /// changes: a configuration of another kind is refused.
    pub fn apply(
        &self,
        changes: NotificationChannelChanges,
        now: Timestamp,
    ) -> Result<Option<Self>, ValidationError> {
        let mut next = self.clone();
        if let Some(name) = changes.name {
            next.name = name;
        }
        if let Some(config) = changes.config {
            if config.kind() != self.config.kind() {
                return Err(ValidationError::new(
                    "kind",
                    "cannot change; create a channel of the other kind instead",
                ));
            }
            next.config = config;
        }
        if let Some(summary) = changes.secret_summary {
            next.secret_summary = summary;
            next.secret_generation = self.secret_generation + 1;
        }
        // A replaced secret is a change even under the same summary: the generation moved.
        Ok((next != *self).then(|| {
            next.updated_at = now;
            next.version = self.version + 1;
            next
        }))
    }

    pub fn id(&self) -> NotificationChannelId {
        self.id
    }

    pub fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    pub fn name(&self) -> &NotificationChannelName {
        &self.name
    }

    pub fn kind(&self) -> NotificationChannelKind {
        self.config.kind()
    }

    pub fn config(&self) -> &NotificationChannelConfig {
        &self.config
    }

    pub fn secret_summary(&self) -> &str {
        &self.secret_summary
    }

    /// Moves every time the secret is replaced; bound into the sealed secret's context.
    pub fn secret_generation(&self) -> i64 {
        self.secret_generation
    }

    pub fn created_at(&self) -> Timestamp {
        self.created_at
    }

    pub fn updated_at(&self) -> Timestamp {
        self.updated_at
    }

    pub fn version(&self) -> i64 {
        self.version
    }
}
