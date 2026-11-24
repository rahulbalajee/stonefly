//! The plaintext a credential is sealed as: JSON, tagged by kind.
//!
//! Names and values are sealed together, so opening a profile yields a complete credential.
//! Errors never carry serde's message: on a type mismatch it quotes the offending value, which
//! here would be a secret.

use secrecy::zeroize::Zeroizing;
use secrecy::{ExposeSecret, SecretSlice, SecretString};
use serde::{Deserialize, Serialize};
use stonefly_domain::monitoring::{Credential, StaticCredential};

use crate::AppError;
use crate::ports::RepoError;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Sealing<'a> {
    Static {
        headers: Vec<(&'a str, &'a str)>,
        query_parameters: Vec<(&'a str, &'a str)>,
        cookies: Vec<(&'a str, &'a str)>,
        bearer_token: Option<&'a str>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Opened {
    Static {
        headers: Vec<(String, SecretString)>,
        query_parameters: Vec<(String, SecretString)>,
        cookies: Vec<(String, SecretString)>,
        bearer_token: Option<SecretString>,
    },
}

fn exposed<'a>(
    entries: impl Iterator<Item = (&'a str, &'a SecretString)>,
) -> Vec<(&'a str, &'a str)> {
    entries
        .map(|(name, value)| (name, value.expose_secret()))
        .collect()
}

/// The credential as bytes to seal, zeroed when dropped.
pub(super) fn encode(credential: &Credential) -> Result<Zeroizing<Vec<u8>>, AppError> {
    let sealing = match credential {
        Credential::Static(c) => Sealing::Static {
            headers: exposed(c.headers()),
            query_parameters: exposed(c.query_parameters()),
            cookies: exposed(c.cookies()),
            bearer_token: c.bearer_token().map(ExposeSecret::expose_secret),
        },
    };
    serde_json::to_vec(&sealing)
        .map(Zeroizing::new)
        .map_err(|_| {
            AppError::Internal(RepoError::Other(
                "the credential could not be serialised".into(),
            ))
        })
}

/// The credential an opened plaintext holds. Only its structure is checked: it passed the rules
/// when it was sealed, and a rule tightened since must not leave agents without it.
pub(super) fn decode(plaintext: &SecretSlice<u8>) -> Result<Credential, AppError> {
    let corrupt = || {
        AppError::Internal(RepoError::Corrupt(
            "a sealed credential does not decode to a valid credential".into(),
        ))
    };
    let opened: Opened =
        serde_json::from_slice(plaintext.expose_secret()).map_err(|_| corrupt())?;
    match opened {
        Opened::Static {
            headers,
            query_parameters,
            cookies,
            bearer_token,
        } => Ok(Credential::Static(StaticCredential::restore(
            headers,
            query_parameters,
            cookies,
            bearer_token,
        ))),
    }
}
