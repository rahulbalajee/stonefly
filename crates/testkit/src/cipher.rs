//! A cipher for service tests: reversible without a key, but it binds the context exactly like
//! the real one, so a test sees a wrong context fail and never finds plaintext in the store.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use secrecy::SecretSlice;
use stonefly_application::ports::{Cipher, CipherError, SealedSecret, SecretContext};

use crate::lock;

const KEY_ID: &str = "fake:1";
const MASK: u8 = 0x5a;

/// `set_configured(false)` makes it behave like a server started without a key.
#[derive(Debug)]
pub struct FakeCipher {
    configured: AtomicBool,
    last_context: Mutex<Option<SecretContext>>,
    opens: AtomicUsize,
}

impl Default for FakeCipher {
    fn default() -> Self {
        Self {
            configured: AtomicBool::new(true),
            last_context: Mutex::new(None),
            opens: AtomicUsize::new(0),
        }
    }
}

impl FakeCipher {
    pub fn key_id(&self) -> &'static str {
        KEY_ID
    }

    pub fn set_configured(&self, configured: bool) {
        self.configured.store(configured, Ordering::SeqCst);
    }

    /// How many opens were asked for, failed ones included: what a cache of opened secrets
    /// saves.
    pub fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }

    /// The context of the most recent seal.
    pub fn last_context(&self) -> Option<SecretContext> {
        *lock(&self.last_context)
    }

    fn ensure_configured(&self) -> Result<(), CipherError> {
        if self.configured.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(CipherError::NotConfigured)
        }
    }
}

#[async_trait]
impl Cipher for FakeCipher {
    async fn seal(
        &self,
        plaintext: &[u8],
        context: &SecretContext,
    ) -> Result<SealedSecret, CipherError> {
        self.ensure_configured()?;
        *lock(&self.last_context) = Some(*context);
        let aad = context.associated_data();
        let aad_len = u32::try_from(aad.len()).map_err(|_| CipherError::Seal)?;
        let mut ciphertext = aad_len.to_be_bytes().to_vec();
        ciphertext.extend_from_slice(&aad);
        ciphertext.extend(plaintext.iter().map(|b| b ^ MASK));
        Ok(SealedSecret {
            key_id: KEY_ID.to_owned(),
            ciphertext,
        })
    }

    async fn open(
        &self,
        sealed: &SealedSecret,
        context: &SecretContext,
    ) -> Result<SecretSlice<u8>, CipherError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        self.ensure_configured()?;
        if sealed.key_id != KEY_ID {
            return Err(CipherError::UnknownKey(sealed.key_id.clone()));
        }
        let Some((len, rest)) = sealed.ciphertext.split_first_chunk::<4>() else {
            return Err(CipherError::Malformed("no context length"));
        };
        let len = usize::try_from(u32::from_be_bytes(*len))
            .map_err(|_| CipherError::Malformed("context length"))?;
        if rest.len() < len {
            return Err(CipherError::Malformed("shorter than its context"));
        }
        let (aad, body) = rest.split_at(len);
        if aad != context.associated_data() {
            return Err(CipherError::Open);
        }
        Ok(SecretSlice::from(
            body.iter().map(|b| b ^ MASK).collect::<Vec<u8>>(),
        ))
    }
}
