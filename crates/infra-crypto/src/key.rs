//! The local key file: 32 random bytes written as 64 hexadecimal characters.

use std::fmt;
use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};

use secrecy::zeroize::Zeroizing;
use secrecy::{ExposeSecret, SecretBox};
use sha2::{Digest, Sha256};

/// AES-256 takes a 256-bit key.
pub(crate) const KEY_LEN: usize = 32;

/// Separates key ids from any other use of the same hash.
const KEY_ID_DOMAIN: &[u8] = b"stonefly/secrets-key-id/v1\0";

/// The most a key file may hold. A key is 64 hexadecimal characters; this leaves room for
/// whitespace and a trailing newline. A larger file is not a key file (a wrong path pointing at
/// a log, a device), and reading it whole into memory at start would be a mistake.
pub const MAX_KEY_FILE_LEN: u64 = 4096;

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

    #[error("the secrets key file is larger than {limit} bytes, so it is not a key file")]
    TooLarge { limit: u64 },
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
    /// Reads a key file. Surrounding whitespace (the trailing newline `openssl rand -hex 32`
    /// writes) is ignored; anything but 64 hexadecimal characters is refused, and so is a file
    /// over [`MAX_KEY_FILE_LEN`] bytes, read no further than that. A file that others may
    /// access, or that its group may write, still loads, with a warning in the log. Group read
    /// alone is accepted: Kubernetes adds it to every Secret volume with an fsGroup.
    pub fn from_file(path: &Path) -> Result<Self, KeyFileError> {
        let read_error = |source| KeyFileError::Read {
            path: path.to_owned(),
            source,
        };
        let file = File::open(path).map_err(read_error)?;
        let metadata = file.metadata().map_err(read_error)?;
        warn_if_exposed(path, &metadata);
        let mut contents = Zeroizing::new(Vec::new());
        file.take(MAX_KEY_FILE_LEN + 1)
            .read_to_end(&mut contents)
            .map_err(read_error)?;
        if u64::try_from(contents.len()).unwrap_or(u64::MAX) > MAX_KEY_FILE_LEN {
            return Err(KeyFileError::TooLarge {
                limit: MAX_KEY_FILE_LEN,
            });
        }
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

/// Logs a warning when others have any access to the key file or its group may write it:
/// whoever reads the key can open every stored credential, and whoever writes it can replace
/// the key. Only the mode bits are logged, never the contents.
///
/// Group read alone is accepted, because on Kubernetes it cannot be removed and is how the
/// server reads the key at all: a Secret volume's files belong to root and to the pod's
/// fsGroup, and the kubelet adds group read for that group whatever defaultMode asks (0400
/// arrives as 0440), so the non-root server reads the file through the pod's own group.
/// Accepting it only when the file's group is the process's own group would need the process's
/// group id, which std does not expose: reading it takes a syscall, so `unsafe` code (which the
/// workspace forbids) or a new dependency, and on macOS the check would still pass the `staff`
/// group every local user shares. The mode bits cannot say who is in a group, so on a
/// workstation the advice stays `chmod 600`.
#[cfg(unix)]
fn warn_if_exposed(path: &Path, metadata: &Metadata) {
    use std::os::unix::fs::PermissionsExt;

    /// Group write, and any access for others. Group execute is left alone: it grants nothing
    /// on a file that is read, never run.
    const EXPOSED: u32 = 0o027;

    let mode = metadata.permissions().mode() & 0o777;
    if mode & EXPOSED != 0 {
        tracing::warn!(
            path = %path.display(),
            mode = format!("{mode:o}"),
            "the secrets key file is open to others or writable by its group: whoever reads it \
             can open every stored credential, and whoever writes it can replace the key. Run \
             chmod 600 on it; on Kubernetes, mount the Secret with defaultMode 0400 and a pod \
             fsGroup (the group read Kubernetes adds for that fsGroup is accepted)"
        );
    }
}

/// Other platforms have no group and other bits to check.
#[cfg(not(unix))]
fn warn_if_exposed(_path: &Path, _metadata: &Metadata) {}
