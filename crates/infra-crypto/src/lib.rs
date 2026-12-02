//! Adapters for the [`Cipher`](stonefly_application::ports::Cipher) port: how auth profile
//! secrets are encrypted at rest.
//!
//! * [`AesGcmCipher`]: AES-256-GCM with a 32-byte key from a local key file ([`LocalKey`]).
//!   Every ciphertext records the id of the key that sealed it and is bound to its
//!   [`SecretContext`](stonefly_application::ports::SecretContext), so it cannot be moved to
//!   another profile or tenant. Retired keys can still open old values during a rotation.
//! * [`UnconfiguredCipher`]: what a local development server without a key file runs with.
//!   Everything else works; storing or reading a secret is refused with a clear error.
//!
//! * [`RandomTokenMinter`]: mints agent tokens and hashes the ones agents present.
//!
//! A KMS envelope adapter (a data key wrapped by KMS, Phase 3) is a second key source behind
//! the same port: its key ids carry their own prefix, so both can be loaded during a migration.
//! ADR 0014 records the choices.

mod gcm;
mod key;
mod token;
mod unconfigured;

pub use gcm::AesGcmCipher;
pub use key::{KeyFileError, LocalKey, MAX_KEY_FILE_LEN};
pub use token::{RandomSigningSecrets, RandomTokenMinter};
pub use unconfigured::UnconfiguredCipher;
