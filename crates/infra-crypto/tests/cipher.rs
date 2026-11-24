//! The AES-256-GCM cipher and its key file: round trips, context binding, tampering, key ids,
//! rotation, and the key file rules the server relies on to refuse a bad key at start.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::path::PathBuf;

use secrecy::ExposeSecret;
use stonefly_application::ports::{Cipher, CipherError, SealedSecret, SecretContext};
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::AuthProfileId;
use stonefly_infra_crypto::{AesGcmCipher, KeyFileError, LocalKey, UnconfiguredCipher};
use uuid::Uuid;

const KEY_A: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const KEY_B: &str = "f0e0d0c0b0a090807060504030201000f0e0d0c0b0a090807060504030201000";

fn key(hex: &str) -> LocalKey {
    LocalKey::from_hex(hex).unwrap()
}

fn context(tenant: u128, profile: u128) -> SecretContext {
    context_at(tenant, profile, 1)
}

fn context_at(tenant: u128, profile: u128, generation: i64) -> SecretContext {
    SecretContext::auth_profile(
        TenantId::from_uuid(Uuid::from_u128(tenant)),
        AuthProfileId::from_uuid(Uuid::from_u128(profile)),
        generation,
    )
}

const PLAINTEXT: &[u8] = br#"{"headers":[["x-token","not-a-real-token"]]}"#;

/// A fresh directory for one test's key files, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("stonefly-crypto-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn key_file(&self, contents: &[u8]) -> PathBuf {
        let path = self.0.join("secrets.key");
        std::fs::write(&path, contents).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn a_sealed_secret_opens_with_its_own_context() {
    let cipher = AesGcmCipher::new(key(KEY_A));

    let sealed = cipher.seal(PLAINTEXT, &context(1, 2)).await.unwrap();
    let opened = cipher.open(&sealed, &context(1, 2)).await.unwrap();

    assert_eq!(opened.expose_secret(), PLAINTEXT);
    assert_eq!(sealed.key_id, key(KEY_A).id());
    // Version byte, 12-byte nonce, the ciphertext, 16-byte tag.
    assert_eq!(sealed.ciphertext.len(), 1 + 12 + PLAINTEXT.len() + 16);
    assert!(
        !sealed
            .ciphertext
            .windows(16)
            .any(|w| PLAINTEXT.windows(16).any(|p| p == w)),
        "plaintext visible in the ciphertext"
    );
}

#[tokio::test]
async fn a_ciphertext_moved_to_another_profile_tenant_or_generation_fails_to_open() {
    let cipher = AesGcmCipher::new(key(KEY_A));
    let sealed = cipher.seal(PLAINTEXT, &context(1, 2)).await.unwrap();

    for (name, other) in [
        ("another profile", context(1, 3)),
        ("another tenant", context(9, 2)),
        // A credential replaced since: the ciphertext of generation 1 copied over the one of
        // generation 4 must not put the revoked credential back.
        ("a later generation", context_at(1, 2, 4)),
    ] {
        let err = cipher.open(&sealed, &other).await.unwrap_err();
        assert!(matches!(err, CipherError::Open), "{name}: {err:?}");
    }
}

#[tokio::test]
async fn any_flipped_byte_fails_to_open() {
    let cipher = AesGcmCipher::new(key(KEY_A));
    let sealed = cipher.seal(PLAINTEXT, &context(1, 2)).await.unwrap();

    // The nonce, the body and the tag (the version byte is a format check of its own).
    for index in [1, 12, 13, 20, sealed.ciphertext.len() - 1] {
        let mut tampered = sealed.clone();
        tampered.ciphertext[index] ^= 0x01;
        let err = cipher.open(&tampered, &context(1, 2)).await.unwrap_err();
        assert!(matches!(err, CipherError::Open), "byte {index}: {err:?}");
    }
}

#[tokio::test]
async fn sealing_twice_uses_a_fresh_nonce() {
    let cipher = AesGcmCipher::new(key(KEY_A));

    let first = cipher.seal(PLAINTEXT, &context(1, 2)).await.unwrap();
    let second = cipher.seal(PLAINTEXT, &context(1, 2)).await.unwrap();

    assert_ne!(first.ciphertext[1..13], second.ciphertext[1..13]);
    assert_ne!(first.ciphertext, second.ciphertext);
}

#[tokio::test]
async fn a_ciphertext_from_an_unknown_key_is_refused_by_id() {
    let sealed_by_b = AesGcmCipher::new(key(KEY_B))
        .seal(PLAINTEXT, &context(1, 2))
        .await
        .unwrap();
    let cipher = AesGcmCipher::new(key(KEY_A));

    let err = cipher.open(&sealed_by_b, &context(1, 2)).await.unwrap_err();
    assert!(
        matches!(&err, CipherError::UnknownKey(id) if *id == key(KEY_B).id()),
        "{err:?}"
    );

    // Relabelled with the loaded key's id, it still fails: the id selects, the tag decides.
    let relabelled = SealedSecret {
        key_id: key(KEY_A).id().to_owned(),
        ciphertext: sealed_by_b.ciphertext,
    };
    let err = cipher.open(&relabelled, &context(1, 2)).await.unwrap_err();
    assert!(matches!(err, CipherError::Open), "{err:?}");
}

#[tokio::test]
async fn malformed_ciphertexts_are_named_as_such() {
    let cipher = AesGcmCipher::new(key(KEY_A));
    let sealed = cipher.seal(PLAINTEXT, &context(1, 2)).await.unwrap();

    let mut wrong_version = sealed.clone();
    wrong_version.ciphertext[0] = 0x7f;
    let short = SealedSecret {
        key_id: sealed.key_id.clone(),
        ciphertext: sealed.ciphertext[..28].to_vec(),
    };
    let empty = SealedSecret {
        key_id: sealed.key_id.clone(),
        ciphertext: Vec::new(),
    };
    for bad in [wrong_version, short, empty] {
        let err = cipher.open(&bad, &context(1, 2)).await.unwrap_err();
        assert!(matches!(err, CipherError::Malformed(_)), "{err:?}");
    }
}

#[tokio::test]
async fn a_retired_key_still_opens_while_new_secrets_use_the_active_key() {
    let old = AesGcmCipher::new(key(KEY_A))
        .seal(PLAINTEXT, &context(1, 2))
        .await
        .unwrap();
    let rotated = AesGcmCipher::new(key(KEY_B)).with_retired(key(KEY_A));

    let opened = rotated.open(&old, &context(1, 2)).await.unwrap();
    let fresh = rotated.seal(PLAINTEXT, &context(1, 2)).await.unwrap();

    assert_eq!(opened.expose_secret(), PLAINTEXT);
    assert_eq!(fresh.key_id, key(KEY_B).id());
    assert_eq!(rotated.active_key_id(), key(KEY_B).id());
    let debug = format!("{rotated:?} {fresh:?}");
    assert!(
        debug.contains(key(KEY_A).id()) && debug.contains(key(KEY_B).id()),
        "{debug}"
    );
    assert!(
        !debug.contains(&KEY_A[..16]) && !debug.contains(&KEY_B[..16]),
        "{debug}"
    );
}

#[tokio::test]
async fn without_a_key_nothing_is_sealed_or_opened() {
    let cipher = UnconfiguredCipher;
    let sealed = AesGcmCipher::new(key(KEY_A))
        .seal(PLAINTEXT, &context(1, 2))
        .await
        .unwrap();

    let seal = cipher.seal(PLAINTEXT, &context(1, 2)).await.unwrap_err();
    let open = cipher.open(&sealed, &context(1, 2)).await.unwrap_err();

    assert!(matches!(seal, CipherError::NotConfigured), "{seal:?}");
    assert!(matches!(open, CipherError::NotConfigured), "{open:?}");
}

#[test]
fn key_ids_are_derived_from_the_key_and_do_not_reveal_it() {
    let a = key(KEY_A);
    let id = a.id();

    assert_eq!(id, key(KEY_A).id());
    assert_ne!(id, key(KEY_B).id());
    let suffix = id.strip_prefix("local:").unwrap();
    assert_eq!(suffix.len(), 16);
    assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()));
    assert!(!KEY_A.contains(suffix), "the id is a slice of the key");
    let debug = format!("{a:?}");
    assert!(!debug.contains(&KEY_A[..16]), "{debug}");
}

#[test]
fn the_key_file_holds_64_hex_characters_with_optional_surrounding_whitespace() {
    let scratch = Scratch::new();
    let path = scratch.key_file(format!("  {}\n", KEY_A.to_uppercase()).as_bytes());

    let loaded = LocalKey::from_file(&path).unwrap();

    assert_eq!(loaded.id(), key(KEY_A).id());
}

#[test]
fn a_key_file_of_the_wrong_size_is_refused() {
    let scratch = Scratch::new();
    for hex in [&KEY_A[..62], &format!("{KEY_A}00")[..], ""] {
        let path = scratch.key_file(hex.as_bytes());
        let err = LocalKey::from_file(&path).unwrap_err();
        assert!(
            matches!(err, KeyFileError::WrongSize { found } if found == hex.len() / 2),
            "{}: {err:?}",
            hex.len()
        );
        let message = err.to_string();
        assert!(message.contains("32 bytes"), "{message}");
        if !hex.is_empty() {
            assert!(!message.contains(&hex[..16]), "{message}");
        }
    }
}

#[test]
fn a_key_file_that_is_not_hex_is_refused_without_echoing_it() {
    let raw = "zz0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    let scratch = Scratch::new();
    for contents in [raw.as_bytes(), &[0xff_u8; 32][..], b"0"] {
        let path = scratch.key_file(contents);
        let err = LocalKey::from_file(&path).unwrap_err();
        assert!(matches!(err, KeyFileError::Encoding), "{err:?}");
        assert!(!err.to_string().contains("zz01"), "{err}");
    }
}

#[test]
fn a_missing_key_file_names_the_path() {
    let scratch = Scratch::new();
    let path = scratch.0.join("absent.key");

    let err = LocalKey::from_file(&path).unwrap_err();

    assert!(matches!(err, KeyFileError::Read { .. }), "{err:?}");
    assert!(err.to_string().contains("absent.key"), "{err}");
}

#[test]
fn an_oversized_key_file_is_refused() {
    // A valid key padded far past any key file's size: whatever such a file holds, it is not
    // a key file, and the server must not read an unbounded file into memory at start.
    let scratch = Scratch::new();
    let mut contents = KEY_A.as_bytes().to_vec();
    contents.extend(std::iter::repeat_n(b' ', 8192));
    let path = scratch.key_file(&contents);

    let err = LocalKey::from_file(&path).unwrap_err();

    assert!(
        matches!(err, KeyFileError::TooLarge { limit: 4096 }),
        "{err:?}"
    );
}

/// Log lines written while `f` runs.
fn capture_logs<T>(f: impl FnOnce() -> T) -> (T, String) {
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(captured.clone())
        .with_ansi(false)
        .finish();
    let value = tracing::subscriber::with_default(subscriber, f);
    let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    (value, text)
}

#[derive(Clone, Default)]
struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Group read is accepted: Kubernetes adds it for the pod's fsGroup on every Secret volume
/// (defaultMode 0400 arrives as 0440), so warning about it would warn on every start there.
/// Any access for others, and write access for the group, still warn, and the advice must be
/// one that both a workstation and Kubernetes can follow.
#[cfg(unix)]
#[test]
fn a_key_file_open_to_others_or_writable_by_its_group_loads_with_a_warning() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = Scratch::new();
    let path = scratch.key_file(KEY_A.as_bytes());
    for (mode, warned) in [
        (0o600, false),
        (0o400, false),
        // A Kubernetes Secret volume with defaultMode 0400 and an fsGroup.
        (0o440, false),
        (0o640, false),
        // Group execute grants nothing on a file that is read, never run.
        (0o650, false),
        (0o604, true),
        (0o644, true),
        (0o444, true),
        (0o602, true),
        (0o601, true),
        (0o620, true),
        (0o660, true),
    ] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();

        let (loaded, log) = capture_logs(|| LocalKey::from_file(&path));

        assert_eq!(loaded.unwrap().id(), key(KEY_A).id(), "{mode:o}");
        assert_eq!(log.contains("WARN"), warned, "{mode:o}: {log}");
        if warned {
            assert!(
                log.contains(&format!("mode=\"{mode:o}\"")),
                "{mode:o}: {log}"
            );
            for advice in ["chmod 600", "defaultMode 0400", "fsGroup"] {
                assert!(log.contains(advice), "{mode:o} lacks {advice:?}: {log}");
            }
        }
        assert!(!log.contains(&KEY_A[..16]), "{log}");
    }
}
