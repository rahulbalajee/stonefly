//! Agent tokens: `sfa_` and 256 bits from the operating system's random number generator,
//! written as 64 lowercase hexadecimal characters, and stored as the SHA-256 of the whole
//! string (ADR 0013).

use secrecy::SecretString;
use sha2::{Digest, Sha256};
use stonefly_application::ports::{
    EntropyUnavailable, SigningSecretGenerator, TokenHash, TokenMinter,
};
use stonefly_domain::agents::{AGENT_TOKEN_HEX_DIGITS, AGENT_TOKEN_PREFIX};

/// The [`TokenMinter`] the server runs with.
#[derive(Debug, Clone, Copy, Default)]
pub struct RandomTokenMinter;

/// The [`SigningSecretGenerator`] the server runs with: 256 bits from the operating system's
/// random number generator as 64 lowercase hexadecimal characters, without a prefix, since no
/// name for one was chosen.
#[derive(Debug, Clone, Copy, Default)]
pub struct RandomSigningSecrets;

impl SigningSecretGenerator for RandomSigningSecrets {
    fn generate(&self) -> Result<SecretString, EntropyUnavailable> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| EntropyUnavailable)?;
        let mut secret = String::with_capacity(64);
        for byte in bytes {
            secret.push(HEX[usize::from(byte >> 4)]);
            secret.push(HEX[usize::from(byte & 0x0f)]);
        }
        Ok(SecretString::from(secret))
    }
}

impl TokenMinter for RandomTokenMinter {
    fn mint(&self) -> Result<SecretString, EntropyUnavailable> {
        let mut bytes = [0_u8; AGENT_TOKEN_HEX_DIGITS / 2];
        getrandom::fill(&mut bytes).map_err(|_| EntropyUnavailable)?;
        let mut token = String::with_capacity(AGENT_TOKEN_PREFIX.len() + AGENT_TOKEN_HEX_DIGITS);
        // The prefix is what lets a secret scanner recognise a leaked token.
        token.push_str(AGENT_TOKEN_PREFIX);
        for byte in bytes {
            token.push(HEX[usize::from(byte >> 4)]);
            token.push(HEX[usize::from(byte & 0x0f)]);
        }
        Ok(SecretString::from(token))
    }

    /// A plain hash is enough: a token is 256 random bits, so there is nothing to guess and no
    /// dictionary to salt against, and a lookup by hash needs no per-token salt. It covers the
    /// token exactly as presented, prefix included.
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
    use stonefly_domain::agents::has_agent_token_form;

    use super::*;

    #[test]
    fn signing_secrets_are_64_lowercase_hex_characters_and_never_repeat() {
        let first = RandomSigningSecrets.generate().unwrap();
        let second = RandomSigningSecrets.generate().unwrap();
        let secret = first.expose_secret();
        assert_eq!(secret.len(), 64);
        assert!(
            secret
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert_ne!(secret, second.expose_secret());
    }

    #[test]
    fn tokens_are_sfa_and_64_lowercase_hex_characters_and_never_repeat() {
        let first = RandomTokenMinter.mint().unwrap();
        let second = RandomTokenMinter.mint().unwrap();
        let token = first.expose_secret();
        assert_eq!(token.len(), 68);
        let hex = token.strip_prefix("sfa_").unwrap();
        assert!(
            hex.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert!(has_agent_token_form(token));
        assert_ne!(first.expose_secret(), second.expose_secret());
    }

    /// The hash covers the whole token as presented, prefix included: a scanner's match is the
    /// credential itself, and a token stripped of its prefix is another, unknown token.
    #[test]
    fn the_stored_hash_covers_the_whole_token() {
        let token = format!("sfa_{}", "0".repeat(64));
        let hex =
            |hash: TokenHash| -> String { hash.0.iter().map(|b| format!("{b:02x}")).collect() };
        // Pinned from an independent implementation: printf '%s' "$token" | shasum -a 256
        assert_eq!(
            hex(RandomTokenMinter.hash(&token)),
            "4407b4f2ef781bfd6277d5c97f760aa6f3c81cfb1cd551faf5ce80af1852a1dc"
        );
        assert_ne!(
            RandomTokenMinter.hash(&token),
            RandomTokenMinter.hash(&token[4..])
        );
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
