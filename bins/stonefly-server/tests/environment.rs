//! Settings read from the environment, through the real binary: clap reads environment
//! variables itself, and a test process cannot set its own environment safely.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::process::Command;

/// Runs `stonefly-server api` with only these variables set, plus listen addresses that make
/// the start fail at validation, so the process exits at once and its log says why.
fn api_refusal(variables: &[(&str, &str)]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_stonefly-server"))
        .arg("api")
        .env_clear()
        .env("DATABASE_URL", "postgres://user@localhost:5432/unused")
        .env("STONEFLY_ENVIRONMENT", "local")
        .env("STONEFLY_AUTH", "dev")
        .env("STONEFLY_LOG_FORMAT", "pretty")
        .env("STONEFLY_LISTEN", "127.0.0.1:1")
        .env("STONEFLY_OPS_LISTEN", "127.0.0.1:1")
        .envs(variables.iter().copied())
        .output()
        .unwrap();
    assert!(!output.status.success(), "the start was meant to fail");
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn an_empty_retired_key_list_means_no_retired_keys() {
    // Deployment templates often render an unused list as an empty variable.
    for empty in ["", " ", ",", " , "] {
        let log = api_refusal(&[("STONEFLY_SECRETS_RETIRED_KEY_FILES", empty)]);

        assert!(log.contains("must differ"), "{empty:?}: {log}");
        assert!(!log.contains("RETIRED"), "{empty:?}: {log}");
        assert!(!log.contains("a value is required"), "{empty:?}: {log}");
    }
}

#[test]
fn a_retired_key_list_without_an_active_key_is_still_refused() {
    let log = api_refusal(&[("STONEFLY_SECRETS_RETIRED_KEY_FILES", "/run/secrets/old.key")]);

    assert!(log.contains("STONEFLY_SECRETS_RETIRED_KEY_FILES"), "{log}");
}
