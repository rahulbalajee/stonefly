use async_trait::async_trait;
use secrecy::SecretSlice;
use stonefly_application::ports::{Cipher, CipherError, SealedSecret, SecretContext};

/// The cipher of a local development server started without a key file: it refuses to seal
/// or open anything, so auth profiles answer with a clear "not configured" while the rest of
/// the API works. Production refuses to start without a key instead (see the server's
/// `--secrets-key-file`).
#[derive(Debug, Clone, Copy, Default)]
pub struct UnconfiguredCipher;

#[async_trait]
impl Cipher for UnconfiguredCipher {
    async fn seal(
        &self,
        _plaintext: &[u8],
        _context: &SecretContext,
    ) -> Result<SealedSecret, CipherError> {
        Err(CipherError::NotConfigured)
    }

    async fn open(
        &self,
        _sealed: &SealedSecret,
        _context: &SecretContext,
    ) -> Result<SecretSlice<u8>, CipherError> {
        Err(CipherError::NotConfigured)
    }
}
