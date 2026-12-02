//! Agent tokens and webhook signing secrets: a prefix secret scanners recognise (`sfa_`,
//! `sfws_`) and 256 bits from the operating system's random number generator, written as 64
//! lowercase hexadecimal characters. An agent token is stored as the SHA-256 of the whole
//! string (ADR 0013); a signing secret is sealed with its webhook's URL.

use secrecy::SecretString;
use sha2::{Digest, Sha256};
use stonefly_application::ports::{
    EntropyUnavailable, SIGNING_SECRET_HEX_DIGITS, SIGNING_SECRET_PREFIX, SigningSecretGenerator,
    TokenHash, TokenMinter,
};
use stonefly_domain::agents::{AGENT_TOKEN_HEX_DIGITS, AGENT_TOKEN_PREFIX};

/// The [`TokenMinter`] the server runs with.
#[derive(Debug, Clone, Copy, Default)]
pub struct RandomTokenMinter;

/// The [`SigningSecretGenerator`] the server runs with.
#[derive(Debug, Clone, Copy, Default)]
pub struct RandomSigningSecrets;

impl SigningSecretGenerator for RandomSigningSecrets {
    fn generate(&self) -> Result<SecretString, EntropyUnavailable> {
        prefixed_random_hex::<{ SIGNING_SECRET_HEX_DIGITS / 2 }>(SIGNING_SECRET_PREFIX)
    }
}

impl TokenMinter for RandomTokenMinter {
    fn mint(&self) -> Result<SecretString, EntropyUnavailable> {
        prefixed_random_hex::<{ AGENT_TOKEN_HEX_DIGITS / 2 }>(AGENT_TOKEN_PREFIX)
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

/// `prefix` and `N` random bytes as `2 * N` lowercase hexadecimal characters. The prefix is
/// what lets a secret scanner recognise a leaked one.
fn prefixed_random_hex<const N: usize>(prefix: &str) -> Result<SecretString, EntropyUnavailable> {
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes).map_err(|_| EntropyUnavailable)?;
    let mut secret = String::with_capacity(prefix.len() + 2 * N);
    secret.push_str(prefix);
    for byte in bytes {
        secret.push(HEX[usize::from(byte >> 4)]);
        secret.push(HEX[usize::from(byte & 0x0f)]);
    }
    Ok(SecretString::from(secret))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use secrecy::ExposeSecret;
    use stonefly_domain::agents::has_agent_token_form;

    use super::*;

    /// `sfws_` and 64 lowercase hexadecimal characters: the form secret scanners match
    /// (`sfws_[0-9a-f]{64}`), as they match the agent token's `sfa_`.
    #[test]
    fn signing_secrets_are_sfws_and_64_lowercase_hex_characters_and_never_repeat() {
        let first = RandomSigningSecrets.generate().unwrap();
        let second = RandomSigningSecrets.generate().unwrap();
        let secret = first.expose_secret();
        assert_eq!(secret.len(), 69);
        let hex = secret.strip_prefix("sfws_").unwrap();
        assert_eq!(hex.len(), 64);
        assert!(
            hex.bytes()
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
