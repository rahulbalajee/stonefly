//! AES-256-GCM over the local key.

use std::fmt;

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, Generate, KeyInit, Nonce, Payload};
use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretSlice};
use stonefly_application::ports::{Cipher, CipherError, SealedSecret, SecretContext};

use crate::key::LocalKey;

/// The layout of a sealed value: this byte, the 12-byte nonce, then the ciphertext with its
/// 16-byte tag. A later layout gets a new byte and both stay readable.
const FORMAT_V1: u8 = 1;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

struct LoadedKey {
    id: String,
    cipher: Aes256Gcm,
}

impl LoadedKey {
    fn new(key: LocalKey) -> Self {
        let (id, bytes) = key.into_parts();
        Self {
            id,
            cipher: Aes256Gcm::new(bytes.expose_secret().into()),
        }
    }
}

/// Seals with one active key and opens with it or any retired key, chosen by the key id the
/// ciphertext records.
///
/// Nonces are 96 random bits from the operating system for every seal. With random nonces
/// AES-GCM stays safe for about 2^32 messages per key; auth profile secrets are written a
/// handful of times a day, so a key is rotated for other reasons long before that.
pub struct AesGcmCipher {
    active: LoadedKey,
    retired: Vec<LoadedKey>,
}

impl fmt::Debug for AesGcmCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AesGcmCipher")
            .field("active", &self.active.id)
            .field(
                "retired",
                &self.retired.iter().map(|k| &k.id).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl AesGcmCipher {
    pub fn new(active: LocalKey) -> Self {
        Self {
            active: LoadedKey::new(active),
            retired: Vec::new(),
        }
    }

    /// Adds a key that still opens what it sealed but never seals again: the state during a
    /// rotation, until every value has been sealed again under the active key.
    #[must_use]
    pub fn with_retired(mut self, key: LocalKey) -> Self {
        self.retired.push(LoadedKey::new(key));
        self
    }

    pub fn active_key_id(&self) -> &str {
        &self.active.id
    }

    fn key(&self, id: &str) -> Option<&LoadedKey> {
        std::iter::once(&self.active)
            .chain(&self.retired)
            .find(|key| key.id == id)
    }
}

#[async_trait]
impl Cipher for AesGcmCipher {
    async fn seal(
        &self,
        plaintext: &[u8],
        context: &SecretContext,
    ) -> Result<SealedSecret, CipherError> {
        let nonce = Nonce::<Aes256Gcm>::try_generate().map_err(|_| CipherError::Seal)?;
        let aad = context.associated_data();
        let body = self
            .active
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| CipherError::Seal)?;
        let mut ciphertext = Vec::with_capacity(1 + NONCE_LEN + body.len());
        ciphertext.push(FORMAT_V1);
        ciphertext.extend_from_slice(&nonce);
        ciphertext.extend_from_slice(&body);
        Ok(SealedSecret {
            key_id: self.active.id.clone(),
            ciphertext,
        })
    }

    async fn open(
        &self,
        sealed: &SealedSecret,
        context: &SecretContext,
    ) -> Result<SecretSlice<u8>, CipherError> {
        let key = self
            .key(&sealed.key_id)
            .ok_or_else(|| CipherError::UnknownKey(sealed.key_id.clone()))?;
        let Some((&format, rest)) = sealed.ciphertext.split_first() else {
            return Err(CipherError::Malformed("empty"));
        };
        if format != FORMAT_V1 {
            return Err(CipherError::Malformed("unknown format version"));
        }
        if rest.len() < NONCE_LEN + TAG_LEN {
            return Err(CipherError::Malformed("shorter than a nonce and a tag"));
        }
        let (nonce, body) = rest.split_at(NONCE_LEN);
        let nonce =
            Nonce::<Aes256Gcm>::try_from(nonce).map_err(|_| CipherError::Malformed("nonce"))?;
        let aad = context.associated_data();
        let plaintext = key
            .cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: body,
                    aad: &aad,
                },
            )
            .map_err(|_| CipherError::Open)?;
        Ok(SecretSlice::from(plaintext))
    }
}
