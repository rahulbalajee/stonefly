//! The local key file: 32 random bytes written as 64 hexadecimal characters.

use std::fmt;
use std::path::{Path, PathBuf};

use secrecy::zeroize::Zeroizing;
use secrecy::{ExposeSecret, SecretBox};
use sha2::{Digest, Sha256};

/// AES-256 takes a 256-bit key.
pub(crate) const KEY_LEN: usize = 32;

/// Separates key ids from any other use of the same hash.
const KEY_ID_DOMAIN: &[u8] = b"stonefly/secrets-key-id/v1\0";

/// Why a key file was refused. No variant carries key material.
#[derive(Debug, thiserror::Error)]
pub enum KeyFileError {
    #[error("cannot read the secrets key file {}", .path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "the secrets key must be written as hexadecimal characters only \
         (create one with `openssl rand -hex 32`)"
    )]
    Encoding,

    #[error(
        "the secrets key must be 32 bytes (64 hexadecimal characters); this one is {found} bytes"
    )]
    WrongSize { found: usize },
}

/// A 256-bit key from the local key file, and its id.
///
/// The id is derived from the key: `local:` and the first 8 bytes of a SHA-256 over the key
/// (with a domain prefix), in hex. No setting can pair the wrong id with a key, the same key
/// always has the same id on every replica, and the id says nothing useful about the key. The
/// `local:` prefix names the key source, so a KMS key source later cannot collide with it.
pub struct LocalKey {
    id: String,
    key: SecretBox<[u8; KEY_LEN]>,
}

impl fmt::Debug for LocalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalKey")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

fn hex_value(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

impl LocalKey {
    /// Reads a key file. Surrounding whitespace (a trailing newline from `openssl rand -hex 32
    /// > file`) is ignored; anything but 64 hexadecimal characters is refused.
    pub fn from_file(path: &Path) -> Result<Self, KeyFileError> {
        let contents =
            Zeroizing::new(std::fs::read(path).map_err(|source| KeyFileError::Read {
                path: path.to_owned(),
                source,
            })?);
        let text = std::str::from_utf8(&contents).map_err(|_| KeyFileError::Encoding)?;
        Self::from_hex(text)
    }

    /// Parses the key file's contents.
    pub fn from_hex(text: &str) -> Result<Self, KeyFileError> {
        let hex = text.trim().as_bytes();
        if !hex.len().is_multiple_of(2) {
            return Err(KeyFileError::Encoding);
        }
        let mut bytes = Zeroizing::new(Vec::with_capacity(hex.len() / 2));
        for [high, low] in hex.as_chunks::<2>().0 {
            match (hex_value(*high), hex_value(*low)) {
                (Some(high), Some(low)) => bytes.push(high << 4 | low),
                (None, _) | (_, None) => return Err(KeyFileError::Encoding),
            }
        }
        if bytes.len() != KEY_LEN {
            return Err(KeyFileError::WrongSize { found: bytes.len() });
        }
        let key = SecretBox::init_with_mut(|key: &mut [u8; KEY_LEN]| {
            key.copy_from_slice(&bytes);
        });
        let digest = Sha256::new()
            .chain_update(KEY_ID_DOMAIN)
            .chain_update(key.expose_secret())
            .finalize();
        let mut id = String::from("local:");
        for byte in &digest[..8] {
            id.push_str(&format!("{byte:02x}"));
        }
        Ok(Self { id, key })
    }

    /// The key's id, stored next to every ciphertext it seals.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The id and the key bytes, for the cipher that takes the key over. The bytes are zeroed
    /// when the returned box drops.
    pub(crate) fn into_parts(self) -> (String, SecretBox<[u8; KEY_LEN]>) {
        (self.id, self.key)
    }
}
