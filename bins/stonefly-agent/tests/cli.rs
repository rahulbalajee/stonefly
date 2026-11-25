//! The real binary: `--help` documents every setting, a token is never shown, and a started
//! agent serves its operations port, is not ready while it cannot reach the control plane, and
//! stops cleanly on SIGTERM.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// Split so a secret scanner looking for agent tokens never matches a test literal.
const TOKEN: &str = concat!(
    "sfa_",
    "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
);

fn agent() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_stonefly-agent"));
    command.env_clear().env("STONEFLY_LOG_FORMAT", "json");
    command
}

fn output(command: &mut Command) -> (bool, String) {
    let output = command.output().unwrap();
    (
        output.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    )
}

#[test]
fn help_lists_every_setting_with_its_variable() {
    let (ok, help) = output(agent().arg("--help"));
    assert!(ok, "{help}");
    for (flag, variable) in [
        ("--control-plane-url", "STONEFLY_AGENT_CONTROL_PLANE_URL"),
        ("--token-file", "STONEFLY_AGENT_TOKEN_FILE"),
        ("--token", "STONEFLY_AGENT_TOKEN"),
        ("--name", "STONEFLY_AGENT_NAME"),
        ("--ops-listen", "STONEFLY_AGENT_OPS_LISTEN"),
        ("--request-timeout", "STONEFLY_AGENT_REQUEST_TIMEOUT"),
        ("--poll-timeout", "STONEFLY_AGENT_POLL_TIMEOUT"),
        ("--fetch-allow-cidr", "STONEFLY_AGENT_FETCH_ALLOW_CIDR"),
        ("--fetch-deny-cidr", "STONEFLY_AGENT_FETCH_DENY_CIDR"),
        ("--fetch-nat64-prefix", "STONEFLY_AGENT_FETCH_NAT64_PREFIX"),
        ("--upload-buffer", "STONEFLY_AGENT_UPLOAD_BUFFER"),
        (
            "--upload-buffer-bytes",
            "STONEFLY_AGENT_UPLOAD_BUFFER_BYTES",
        ),
        ("--max-renditions", "STONEFLY_AGENT_MAX_RENDITIONS"),
        (
            "--playlist-fetches-at-once",
            "STONEFLY_AGENT_PLAYLIST_FETCHES_AT_ONCE",
        ),
        (
            "--probe-tests-at-once",
            "STONEFLY_AGENT_PROBE_TESTS_AT_ONCE",
        ),
        ("--shutdown-grace", "STONEFLY_AGENT_SHUTDOWN_GRACE"),
        ("--log-format", "STONEFLY_LOG_FORMAT"),
        ("--log-filter", "STONEFLY_LOG"),
    ] {
        assert!(help.contains(flag), "{flag} missing from --help");
        assert!(
            help.contains(&format!("env: {variable}")),
            "{variable} missing from --help"
        );
    }
    let (ok, version) = output(agent().arg("--version"));
    assert!(ok && version.starts_with("stonefly-agent "), "{version}");
}

#[test]
fn a_token_in_the_environment_is_never_shown() {
    // --help with the variable set: clap hides its value.
    let (_, help) = output(agent().arg("--help").env("STONEFLY_AGENT_TOKEN", TOKEN));
    assert!(!help.contains(TOKEN), "--help showed the token");

    // A malformed token stops the start without quoting it.
    let bad = "sfa_this-is-not-the-token-form-but-is-still-secret";
    let (ok, log) = output(
        agent()
            .env("STONEFLY_AGENT_CONTROL_PLANE_URL", "http://127.0.0.1:1")
            .env("STONEFLY_AGENT_TOKEN", bad),
    );
    assert!(!ok);
    assert!(log.contains("sfa_ followed by 64"), "{log}");
    assert!(!log.contains("this-is-not"), "{log}");

    // No token at all.
    let (ok, log) = output(agent().env("STONEFLY_AGENT_CONTROL_PLANE_URL", "http://127.0.0.1:1"));
    assert!(!ok);
    assert!(log.contains("STONEFLY_AGENT_TOKEN_FILE"), "{log}");
}

#[test]
fn an_empty_fetch_list_means_none() {
    // Deployment templates often render an unused list as an empty variable. The start then
    // fails later, at the malformed token, not at the list.
    for empty in ["", " ", ",", " , "] {
        let (ok, log) = output(
            agent()
                .env("STONEFLY_AGENT_CONTROL_PLANE_URL", "http://127.0.0.1:1")
                .env("STONEFLY_AGENT_TOKEN", "sfa_malformed")
                .env("STONEFLY_AGENT_FETCH_ALLOW_CIDR", empty)
                .env("STONEFLY_AGENT_FETCH_DENY_CIDR", empty)
                .env("STONEFLY_AGENT_FETCH_NAT64_PREFIX", empty),
        );
        assert!(!ok);
        assert!(log.contains("sfa_ followed by 64"), "{empty:?}: {log}");
        assert!(!log.contains("CIDR"), "{empty:?}: {log}");
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A GET on loopback: the status line and the body.
fn get(port: u16, path: &str) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    let status = response.split(' ').nth(1)?.parse().ok()?;
    let body = response
        .split("\r\n\r\n")
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    Some((status, body))
}

#[test]
fn a_started_agent_serves_its_ops_port_and_stops_on_sigterm() {
    let port = free_port();
    let child = agent()
        // Nothing listens on port 1: the agent keeps trying to register.
        .env("STONEFLY_AGENT_CONTROL_PLANE_URL", "http://127.0.0.1:1")
        .env("STONEFLY_AGENT_TOKEN", TOKEN)
        .env("STONEFLY_AGENT_OPS_LISTEN", format!("127.0.0.1:{port}"))
        .env("STONEFLY_AGENT_NAME", "agent-under-test")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let livez = loop {
        if let Some(answer) = get(port, "/livez") {
            break answer;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "no /livez");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(livez, (200, r#"{"status":"ok"}"#.to_owned()));
    let (status, body) = get(port, "/readyz").unwrap();
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("not registered"), "{body}");
    let (status, _) = get(port, "/metrics").unwrap();
    assert_eq!(status, 200);

    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let output = child.wait_with_output().unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{log}");
    assert!(log.contains("agent-under-test"), "{log}");
    assert!(log.contains("outbound fetch policy"), "{log}");
    assert!(log.contains("\"stopped\""), "{log}");
    assert!(!log.contains(TOKEN), "the token reached the log");
}
