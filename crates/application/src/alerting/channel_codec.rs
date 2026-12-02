//! The plaintext a notification channel's secret is sealed as: JSON, tagged by kind, as auth
//! profile credentials are (`monitoring::credential_codec`).
//!
//! Errors never carry serde's message: on a type mismatch it quotes the offending value, which
//! here would be a secret.

use secrecy::zeroize::Zeroizing;
use secrecy::{ExposeSecret, SecretSlice, SecretString};
use serde::{Deserialize, Serialize};

use crate::AppError;
use crate::ports::{ChannelSecret, RepoError};

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Sealing<'a> {
    Pagerduty {
        routing_key: &'a str,
    },
    Slack {
        bot_token: &'a str,
    },
    Webhook {
        url: &'a str,
        signing_secret: &'a str,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Opened {
    Pagerduty {
        routing_key: SecretString,
    },
    Slack {
        bot_token: SecretString,
    },
    Webhook {
        url: SecretString,
        signing_secret: SecretString,
    },
}

/// The secret as bytes to seal, zeroed when dropped.
pub(super) fn encode(secret: &ChannelSecret) -> Result<Zeroizing<Vec<u8>>, AppError> {
    let sealing = match secret {
        ChannelSecret::PagerDuty { routing_key } => Sealing::Pagerduty {
            routing_key: routing_key.expose_secret(),
        },
        ChannelSecret::Slack { bot_token } => Sealing::Slack {
            bot_token: bot_token.expose_secret(),
        },
        ChannelSecret::Webhook {
            url,
            signing_secret,
        } => Sealing::Webhook {
            url: url.expose_secret(),
            signing_secret: signing_secret.expose_secret(),
        },
    };
    serde_json::to_vec(&sealing)
        .map(Zeroizing::new)
        .map_err(|_| {
            AppError::Internal(RepoError::Other(
                "a notification channel secret could not be serialised".into(),
            ))
        })
}

/// The secret an opened plaintext holds. Only its structure is checked: it passed the rules
/// when it was sealed, and a rule tightened since must not stop delivery.
pub(super) fn decode(plaintext: &SecretSlice<u8>) -> Result<ChannelSecret, AppError> {
    let opened: Opened = serde_json::from_slice(plaintext.expose_secret()).map_err(|_| {
        AppError::Internal(RepoError::Corrupt(
            "a sealed notification channel secret does not decode".into(),
        ))
    })?;
    Ok(match opened {
        Opened::Pagerduty { routing_key } => ChannelSecret::PagerDuty { routing_key },
        Opened::Slack { bot_token } => ChannelSecret::Slack { bot_token },
        Opened::Webhook {
            url,
            signing_secret,
        } => ChannelSecret::Webhook {
            url,
            signing_secret,
        },
    })
}
