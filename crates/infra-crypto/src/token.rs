//! Agent tokens: 256 bits from the operating system's random number generator, written as 64
//! lowercase hexadecimal characters, and stored as their SHA-256 (ADR 0013).

use secrecy::SecretString;
use sha2::{Digest, Sha256};
use stonefly_application::ports::{EntropyUnavailable, TokenHash, TokenMinter};

/// The [`TokenMinter`] the server runs with.
#[derive(Debug, Clone, Copy, Default)]
pub struct RandomTokenMinter;

impl TokenMinter for RandomTokenMinter {
    fn mint(&self) -> Result<SecretString, EntropyUnavailable> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| EntropyUnavailable)?;
        let mut token = String::with_capacity(64);
        for byte in bytes {
            token.push(HEX[usize::from(byte >> 4)]);
            token.push(HEX[usize::from(byte & 0x0f)]);
        }
        Ok(SecretString::from(token))
    }

    /// A plain hash is enough: a token is 256 random bits, so there is nothing to guess and no
    /// dictionary to salt against, and a lookup by hash needs no per-token salt.
    fn hash(&self, token: &str) -> TokenHash {
        TokenHash(Sha256::digest(token.as_bytes()).into())
    }
}

const HEX: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
];

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use secrecy::ExposeSecret;

    use super::*;

    #[test]
    fn tokens_are_64_hex_characters_and_never_repeat() {
        let first = RandomTokenMinter.mint().unwrap();
        let second = RandomTokenMinter.mint().unwrap();
        assert_eq!(first.expose_secret().len(), 64);
        assert!(
            first
                .expose_secret()
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert_ne!(first.expose_secret(), second.expose_secret());
    }

    #[test]
    fn the_hash_is_sha256_of_the_token() {
        // Pinned from an independent implementation: printf '%s' abc | shasum -a 256
        let hash = RandomTokenMinter.hash("abc");
        let hex: String = hash.0.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
