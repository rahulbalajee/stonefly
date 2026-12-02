use std::sync::Arc;

use secrecy::SecretString;
use serde_json::Value;
use stonefly_domain::alerting::{
    ChannelToken, NewNotificationChannel, NotificationChannel, NotificationChannelChanges,
    NotificationChannelConfig, NotificationChannelId, NotificationChannelKind,
    NotificationChannelName, SlackConversation, WebhookUrl,
};
use stonefly_domain::identity::{Actor, Permission};
use stonefly_domain::{ValidationError, Validator};

use super::notification_secrets::open_stored;
use super::{channel_codec, details, written};
use crate::AppError;
use crate::ports::{
    ChannelSecret, Cipher, Clock, IdGenerator, NotificationChannelRepository, Page, PageRequest,
    RepoError, SealedSecret, SecretContext, SigningSecretGenerator,
};

const ENTITY: &str = "notification channel";

/// What a summary calls each secret.
const ROUTING_KEY: &str = "routing key";
const BOT_TOKEN: &str = "bot token";

/// A new channel's kind with everything it needs, secret parts included.
#[derive(Debug, Clone)]
pub enum ChannelSettings {
    PagerDuty {
        routing_key: ChannelToken,
    },
    Slack {
        slack_channel: SlackConversation,
        bot_token: ChannelToken,
    },
    /// The signing secret is generated, never given.
    Webhook {
        url: WebhookUrl,
    },
}

#[derive(Debug, Clone)]
pub struct CreateNotificationChannel {
    pub name: NotificationChannelName,
    pub settings: ChannelSettings,
}

/// The fields to change; `None` leaves a field as it is. The kind is fixed, so each setting
/// belongs to one kind and is refused on a channel of another. A secret part sent replaces the
/// whole secret: a webhook's `url` comes with a new signing secret, and
/// `rotate_signing_secret` makes one under the stored URL.
#[derive(Debug, Clone)]
pub struct UpdateNotificationChannel {
    /// The version the caller read.
    pub version: i64,
    pub name: Option<NotificationChannelName>,
    pub slack_channel: Option<SlackConversation>,
    pub routing_key: Option<ChannelToken>,
    pub bot_token: Option<ChannelToken>,
    pub url: Option<WebhookUrl>,
    /// A webhook's new signing secret under its stored URL. A new `url` makes one anyway.
    pub rotate_signing_secret: bool,
}

/// A channel as stored, and the signing secret made for it when this write made one: shown
/// once, here, and never again.
#[derive(Debug)]
pub struct SavedNotificationChannel {
    pub channel: NotificationChannel,
    pub signing_secret: Option<SecretString>,
}

/// Notification channels for the public API. It seals secrets and opens one only to rotate a
/// webhook's signing secret, whose URL it seals again without letting it out: secrets are
/// write-only there, and opening for delivery is [`super::NotificationSecrets`]'s job.
pub struct NotificationChannelService {
    channels: Arc<dyn NotificationChannelRepository>,
    cipher: Arc<dyn Cipher>,
    signing_secrets: Arc<dyn SigningSecretGenerator>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
}

impl std::fmt::Debug for NotificationChannelService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotificationChannelService")
            .finish_non_exhaustive()
    }
}

impl NotificationChannelService {
    pub fn new(
        channels: Arc<dyn NotificationChannelRepository>,
        cipher: Arc<dyn Cipher>,
        signing_secrets: Arc<dyn SigningSecretGenerator>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        Self {
            channels,
            cipher,
            signing_secrets,
            clock,
            ids,
        }
    }

    pub async fn list(
        &self,
        actor: &Actor,
        page: PageRequest,
    ) -> Result<Page<NotificationChannel>, AppError> {
        actor.require(Permission::AlertingRead)?;
        Ok(self.channels.list(actor.tenant(), page).await?)
    }

    pub async fn get(
        &self,
        actor: &Actor,
        id: NotificationChannelId,
    ) -> Result<NotificationChannel, AppError> {
        actor.require(Permission::AlertingRead)?;
        self.find(actor, id).await
    }

    pub async fn create(
        &self,
        actor: &Actor,
        cmd: CreateNotificationChannel,
    ) -> Result<SavedNotificationChannel, AppError> {
        actor.require(Permission::AlertingWrite)?;
        let (config, secret, summary) = match cmd.settings {
            ChannelSettings::PagerDuty { routing_key } => (
                NotificationChannelConfig::PagerDuty,
                self.pagerduty(&routing_key),
                routing_key.summary(ROUTING_KEY),
            ),
            ChannelSettings::Slack {
                slack_channel,
                bot_token,
            } => (
                NotificationChannelConfig::Slack { slack_channel },
                self.slack(&bot_token),
                bot_token.summary(BOT_TOKEN),
            ),
            ChannelSettings::Webhook { url } => (
                NotificationChannelConfig::Webhook,
                self.webhook(SecretString::from(url.expose()))?,
                url.summary().to_owned(),
            ),
        };
        let now = self.clock.now();
        let channel = NotificationChannel::new(NewNotificationChannel {
            id: NotificationChannelId::from_uuid(self.ids.new_id()),
            tenant_id: actor.tenant(),
            name: cmd.name,
            config,
            secret_summary: summary,
            now,
        });
        let sealed = self.seal(&channel, &secret).await?;
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "notification_channel.created",
            "notification_channel",
            channel.id().as_uuid(),
            details::notification_channel(&channel),
        );
        let outcome = self.channels.insert(&channel, &sealed, &audit).await?;
        written(ENTITY, Some(channel.name().as_str()), outcome)?;
        Ok(SavedNotificationChannel {
            channel,
            signing_secret: signing_secret(secret),
        })
    }

    pub async fn update(
        &self,
        actor: &Actor,
        id: NotificationChannelId,
        cmd: UpdateNotificationChannel,
    ) -> Result<SavedNotificationChannel, AppError> {
        actor.require(Permission::AlertingWrite)?;
        let current = self.find(actor, id).await?;
        if current.version() != cmd.version {
            return Err(AppError::VersionConflict {
                entity: ENTITY,
                current: current.version(),
            });
        }
        let kind = current.kind();
        refuse_other_kinds(kind, &cmd)?;
        let url_replaced = cmd.url.is_some();
        let (secret, summary) = match (cmd.routing_key, cmd.bot_token, cmd.url) {
            (Some(routing_key), _, _) => (
                Some(self.pagerduty(&routing_key)),
                Some(routing_key.summary(ROUTING_KEY)),
            ),
            (_, Some(bot_token), _) => (
                Some(self.slack(&bot_token)),
                Some(bot_token.summary(BOT_TOKEN)),
            ),
            (_, _, Some(url)) => (
                Some(self.webhook(SecretString::from(url.expose()))?),
                Some(url.summary().to_owned()),
            ),
            // The same summary, given again, still moves the secret's generation.
            (None, None, None) if cmd.rotate_signing_secret => (
                Some(self.rotated(&current).await?),
                Some(current.secret_summary().to_owned()),
            ),
            (None, None, None) => (None, None),
        };
        let config = cmd
            .slack_channel
            .map(|slack_channel| NotificationChannelConfig::Slack { slack_channel });
        let now = self.clock.now();
        let changes = NotificationChannelChanges {
            name: cmd.name,
            config,
            secret_summary: summary,
        };
        let Some(next) = current.apply(changes, now)? else {
            return Ok(SavedNotificationChannel {
                channel: current,
                signing_secret: None,
            });
        };
        // Sealed for the channel as it will be stored: a replaced secret's generation is the
        // one `apply` moved on to.
        let sealed = match &secret {
            Some(secret) => Some(self.seal(&next, secret).await?),
            None => None,
        };
        let mut change = details::change(
            details::notification_channel(&current),
            details::notification_channel(&next),
        );
        if let Value::Object(fields) = &mut change {
            fields.insert(
                "secret_replaced".to_owned(),
                details::secret_replaced(kind, sealed.is_some(), url_replaced),
            );
        }
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "notification_channel.updated",
            "notification_channel",
            id.as_uuid(),
            change,
        );
        let outcome = self
            .channels
            .update(&next, sealed.as_ref(), cmd.version, &audit)
            .await?;
        written(ENTITY, Some(next.name().as_str()), outcome)?;
        Ok(SavedNotificationChannel {
            channel: next,
            signing_secret: secret.and_then(signing_secret),
        })
    }

    /// Refused while anything could still send to the channel (see
    /// [`NotificationChannelRepository::delete`]). Its secret is erased with it.
    pub async fn delete(
        &self,
        actor: &Actor,
        id: NotificationChannelId,
        version: i64,
    ) -> Result<(), AppError> {
        actor.require(Permission::AlertingWrite)?;
        let current = self.find(actor, id).await?;
        if current.version() != version {
            return Err(AppError::VersionConflict {
                entity: ENTITY,
                current: current.version(),
            });
        }
        let now = self.clock.now();
        let audit = details::entry(
            self.ids.new_id(),
            actor,
            now,
            "notification_channel.deleted",
            "notification_channel",
            id.as_uuid(),
            details::notification_channel(&current),
        );
        let outcome = self
            .channels
            .delete(actor.tenant(), id, version, now, &audit)
            .await?;
        written(ENTITY, Some(current.name().as_str()), outcome)
    }

    fn pagerduty(&self, routing_key: &ChannelToken) -> ChannelSecret {
        ChannelSecret::PagerDuty {
            routing_key: SecretString::from(routing_key.expose()),
        }
    }

    fn slack(&self, bot_token: &ChannelToken) -> ChannelSecret {
        ChannelSecret::Slack {
            bot_token: SecretString::from(bot_token.expose()),
        }
    }

    /// A webhook's secret: `url` and a signing secret made now.
    fn webhook(&self, url: SecretString) -> Result<ChannelSecret, AppError> {
        let signing_secret = self
            .signing_secrets
            .generate()
            .map_err(|err| AppError::Internal(RepoError::Other(Box::new(err))))?;
        Ok(ChannelSecret::Webhook {
            url,
            signing_secret,
        })
    }

    /// The webhook `channel`'s secret with a new signing secret: its stored URL, opened here
    /// only to be sealed again. A change made since `channel` was read is refused by the
    /// version the write expects, so a URL read from a newer secret is never stored.
    async fn rotated(&self, channel: &NotificationChannel) -> Result<ChannelSecret, AppError> {
        let stored = self
            .channels
            .sealed_secret(channel.tenant_id(), channel.id())
            .await?
            .ok_or(AppError::NotFound { entity: ENTITY })?;
        let opened = open_stored(
            self.cipher.as_ref(),
            channel.tenant_id(),
            channel.id(),
            &stored,
        )
        .await?;
        match opened {
            ChannelSecret::Webhook { url, .. } => self.webhook(url),
            ChannelSecret::PagerDuty { .. } | ChannelSecret::Slack { .. } => {
                Err(AppError::Internal(RepoError::Corrupt(
                    "a webhook channel's secret is of another kind".into(),
                )))
            }
        }
    }

    /// Seals `secret` for `channel`: its tenant, its id and its secret generation.
    async fn seal(
        &self,
        channel: &NotificationChannel,
        secret: &ChannelSecret,
    ) -> Result<SealedSecret, AppError> {
        let plaintext = channel_codec::encode(secret)?;
        let context = SecretContext::notification_channel(
            channel.tenant_id(),
            channel.id(),
            channel.secret_generation(),
        );
        Ok(self.cipher.seal(&plaintext, &context).await?)
    }

    async fn find(
        &self,
        actor: &Actor,
        id: NotificationChannelId,
    ) -> Result<NotificationChannel, AppError> {
        self.channels
            .get(actor.tenant(), id)
            .await?
            .ok_or(AppError::NotFound { entity: ENTITY })
    }
}

/// The signing secret to show, when `secret` is a webhook's.
fn signing_secret(secret: ChannelSecret) -> Option<SecretString> {
    match secret {
        ChannelSecret::Webhook { signing_secret, .. } => Some(signing_secret),
        ChannelSecret::PagerDuty { .. } | ChannelSecret::Slack { .. } => None,
    }
}

/// Every setting of `cmd` that a channel of `kind` does not have, refused by its field name.
fn refuse_other_kinds(
    kind: NotificationChannelKind,
    cmd: &UpdateNotificationChannel,
) -> Result<(), AppError> {
    let sent = [
        (
            "routing_key",
            cmd.routing_key.is_some(),
            NotificationChannelKind::PagerDuty,
        ),
        (
            "bot_token",
            cmd.bot_token.is_some(),
            NotificationChannelKind::Slack,
        ),
        (
            "slack_channel",
            cmd.slack_channel.is_some(),
            NotificationChannelKind::Slack,
        ),
        ("url", cmd.url.is_some(), NotificationChannelKind::Webhook),
        (
            "rotate_signing_secret",
            cmd.rotate_signing_secret,
            NotificationChannelKind::Webhook,
        ),
    ];
    let mut v = Validator::default();
    for (field, sent, owner) in sent {
        if sent && owner != kind {
            v.push(not_a_setting_of(field, kind));
        }
    }
    Ok(v.finish(|| Some(()))?)
}

/// The refusal of a setting `kind` does not have.
pub fn not_a_setting_of(field: &'static str, kind: NotificationChannelKind) -> ValidationError {
    ValidationError::new(
        field,
        format!("is not a setting of a {} channel", kind.as_str()),
    )
}

/// The refusal of a setting `kind` needs and did not get.
pub fn required_by(field: &'static str, kind: NotificationChannelKind) -> ValidationError {
    ValidationError::new(
        field,
        format!("is required for a {} channel", kind.as_str()),
    )
}

#[cfg(test)]
mod tests {
    use secrecy::ExposeSecret;

    use super::*;

    #[test]
    fn a_webhook_secret_shows_its_signing_secret_and_no_other_kind_has_one() {
        let shown = signing_secret(ChannelSecret::Webhook {
            url: SecretString::from("https://hooks.example.com/x"),
            signing_secret: SecretString::from("s3cr3t"),
        });
        assert_eq!(
            shown.map(|s| s.expose_secret().to_owned()).as_deref(),
            Some("s3cr3t")
        );
        assert!(
            signing_secret(ChannelSecret::PagerDuty {
                routing_key: SecretString::from("k"),
            })
            .is_none()
        );
    }
}
