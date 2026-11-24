#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]
//! `stonefly-testorigin` as a process: it reports its version, starts with the built-in
//! configuration or a media directory, logs where it listens as JSON, serves, and refuses a
//! configuration it cannot serve before it listens.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::Value;

const BINARY: &str = env!("CARGO_BIN_EXE_stonefly-testorigin");

fn command() -> Command {
    let mut command = Command::new(BINARY);
    command
        .env_remove("STONEFLY_TESTORIGIN_CONFIG")
        .env_remove("STONEFLY_TESTORIGIN_MEDIA_DIR")
        .env("STONEFLY_LOG_FORMAT", "json")
        .env("STONEFLY_LOG", "info")
        .args(["--listen", "127.0.0.1:0", "--control-listen", "127.0.0.1:0"]);
    command
}

/// A running process, killed when dropped, with its JSON log lines arriving on a channel.
struct Process {
    child: Child,
    lines: mpsc::Receiver<Value>,
}

impl Process {
    fn spawn(mut command: Command) -> Self {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let parsed = serde_json::from_str(&line)
                    .unwrap_or_else(|err| panic!("not a JSON log line ({err}): {line}"));
                if sender.send(parsed).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    /// The first log line whose message is `message`, within 20 s.
    fn wait_for(&self, message: &str) -> Value {
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(20))
                .unwrap_or_else(|err| panic!("no {message:?} log line: {err}"));
            if line["message"] == message {
                return line;
            }
        }
    }

    fn address(&self, line: &Value, field: &str) -> SocketAddr {
        line[field]
            .as_str()
            .unwrap_or_else(|| panic!("{field} missing from {line}"))
            .parse()
            .unwrap()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A plain HTTP/1.1 exchange: status code and body.
fn http(address: SocketAddr, method: &str, path: &str) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: origin\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 0\r\n\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    let head = String::from_utf8_lossy(&response[..split]);
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, response[split + 4..].to_vec())
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "stonefly-testorigin-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn file(&self, relative: &str, content: &[u8]) -> PathBuf {
        let path = self.0.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn version_names_the_binary() {
    let output = Command::new(BINARY).arg("--version").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with("stonefly-testorigin "), "{stdout}");
}

#[test]
fn it_serves_the_builtin_stream_and_logs_where_it_listens() {
    let process = Process::spawn(command());
    let starting = process.wait_for("starting");
    assert_eq!(starting["service"], "stonefly-testorigin");
    assert!(starting["revision"].is_string());
    let serving = process.wait_for("serving");
    assert_eq!(serving["segments"], "synthetic");
    assert_eq!(serving["streams"], "demo");
    assert_eq!(serving["media_dir"], "none");
    let media = process.address(&serving, "listen");
    let control = process.address(&serving, "control_listen");

    assert_eq!(http(media, "GET", "/healthz").0, 200);
    let (status, body) = http(media, "GET", "/live/demo/master.m3u8");
    assert_eq!(status, 200);
    let master = String::from_utf8(body).unwrap();
    assert!(master.contains("360p/index.m3u8"), "{master}");
    assert_eq!(http(media, "GET", "/live/demo/720p/index.m3u8").0, 200);

    let (status, body) = http(control, "GET", "/control/streams");
    assert_eq!(status, 200);
    let streams: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(streams[0]["stream"], "demo");
}

/// The manifest the image's render stage writes, for the built-in ladder.
fn manifest(segment_duration: &str, loop_segments: u32) -> String {
    format!(
        r#"{{"segment_duration": "{segment_duration}", "loop_segments": {loop_segments},
            "renditions": [{{"name": "720p", "resolution": "1280x720"}},
                           {{"name": "540p", "resolution": "960x540"}},
                           {{"name": "360p", "resolution": "640x360"}}]}}"#
    )
}

#[test]
fn it_serves_rendered_media_from_a_media_directory() {
    let media_dir = Scratch::new();
    media_dir.file("manifest.json", manifest("4s", 3).as_bytes());
    for rendition in ["720p", "540p", "360p"] {
        for index in 0..3 {
            media_dir.file(
                &format!("{rendition}/{index:03}.ts"),
                format!("{rendition} file {index}").as_bytes(),
            );
        }
    }
    let mut command = command();
    command.arg("--media-dir").arg(media_dir.path());
    let process = Process::spawn(command);
    let serving = process.wait_for("serving");
    assert_eq!(serving["segments"], "media-directory");
    let media = process.address(&serving, "listen");

    let (status, playlist) = http(media, "GET", "/live/demo/540p/index.m3u8");
    assert_eq!(status, 200);
    let playlist = String::from_utf8(playlist).unwrap();
    let newest = playlist
        .lines()
        .rev()
        .find(|line| line.ends_with(".ts"))
        .unwrap();
    let sequence: u64 = newest.trim_end_matches(".ts").parse().unwrap();
    let (status, body) = http(media, "GET", &format!("/live/demo/540p/{newest}"));
    assert_eq!(status, 200);
    assert_eq!(body, format!("540p file {}", sequence % 3).into_bytes());
    // The loop restarts every 3 segments, so a 6-segment window shows a discontinuity.
    assert!(playlist.contains("#EXT-X-DISCONTINUITY\n"), "{playlist}");
}

#[test]
fn a_configuration_it_cannot_serve_stops_it_before_it_listens() {
    let config = Scratch::new();
    let path = config.file(
        "origin.json",
        br#"{"streams": [{"name": "other", "renditions": [
            {"name": "4k", "bandwidth": 1000, "codecs": "avc1.64001f"}]}]}"#,
    );
    let media_dir = Scratch::new();
    media_dir.file("manifest.json", manifest("4s", 1).as_bytes());
    for rendition in ["720p", "540p", "360p"] {
        media_dir.file(&format!("{rendition}/000.ts"), b"x");
    }
    // Rendered for 2 s segments; the built-in stream has 4 s ones.
    let other_duration = Scratch::new();
    other_duration.file("manifest.json", manifest("2s", 1).as_bytes());
    for rendition in ["720p", "540p", "360p"] {
        other_duration.file(&format!("{rendition}/000.ts"), b"x");
    }

    let cases: Vec<(Vec<String>, &str)> = vec![
        (
            vec!["--config".into(), "/nonexistent/origin.json".into()],
            "/nonexistent/origin.json",
        ),
        (
            vec![
                "--config".into(),
                path.display().to_string(),
                "--media-dir".into(),
                media_dir.path().display().to_string(),
            ],
            "4k",
        ),
        (
            vec!["--media-dir".into(), "/nonexistent/media".into()],
            "/nonexistent/media",
        ),
        (
            vec![
                "--media-dir".into(),
                other_duration.path().display().to_string(),
            ],
            "segment_duration 4s differs from the media's",
        ),
        (
            vec!["--segments".into(), "media".into()],
            "needs --media-dir",
        ),
    ];
    for (args, expected) in cases {
        let output = command().args(&args).output().unwrap();
        assert!(!output.status.success(), "{args:?} started");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(expected), "{args:?}: {stdout}");
        assert!(!stdout.contains("\"serving\""), "{args:?}: {stdout}");
    }
}

#[test]
fn synthetic_segments_serve_a_stream_the_media_was_not_rendered_for() {
    let media_dir = Scratch::new();
    media_dir.file("manifest.json", manifest("4s", 1).as_bytes());
    for rendition in ["720p", "540p", "360p"] {
        media_dir.file(&format!("{rendition}/000.ts"), b"x");
    }
    let config = Scratch::new();
    let path = config.file(
        "origin.json",
        br#"{"streams": [{"name": "fast", "segment_duration": "1s", "renditions": [
            {"name": "720p", "bandwidth": 800000, "codecs": "avc1.64001f"}]}]}"#,
    );
    let mut command = command();
    command
        .arg("--config")
        .arg(&path)
        .arg("--media-dir")
        .arg(media_dir.path())
        .args(["--segments", "synthetic"]);
    let process = Process::spawn(command);
    let serving = process.wait_for("serving");
    assert_eq!(serving["segments"], "synthetic");
    assert_eq!(serving["media_dir"], "none");
    let media = process.address(&serving, "listen");
    let (status, playlist) = http(media, "GET", "/live/fast/720p/index.m3u8");
    assert_eq!(status, 200);
    assert!(
        String::from_utf8(playlist)
            .unwrap()
            .contains("#EXT-X-TARGETDURATION:1\n")
    );
}
