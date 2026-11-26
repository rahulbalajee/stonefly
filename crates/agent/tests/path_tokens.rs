//! Tokens in a rendition's path never leave the agent. A BLIVE viewer URL carries a pathmap JWT
//! with no expiry as a path segment, and a ladder may list its renditions with one too:
//! absolute, relative, as a file name, or in a path parameter. A session probes such a ladder
//! and the Test button reads it, and nothing either sends holds the token: not a rendition key,
//! not the ladder's list of them, not a warning about a broken line that quotes one. In
//! process on paused time.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

mod support;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use jiff::SignedDuration;
use stonefly_agent_core::clock::ClockOffset;
use stonefly_agent_core::control::{ControlError, ControlPlane, PollQuery};
use stonefly_agent_core::http::Http;
use stonefly_agent_core::link::Link;
use stonefly_agent_core::probe_test::ProbeTests;
use stonefly_agent_core::registry::Registries;
use stonefly_agent_core::session::{ProbeSessions, SessionSettings};
use stonefly_agent_core::sink::ObservationSink;
use stonefly_agent_core::supervisor::{ProbeTestLauncher, SessionFactory};
use stonefly_application::ports::Clock;
use stonefly_domain::probe::{FailureKind, FetchFailure};
use stonefly_infra_http::{
    Fetch, FetchRecord, FetchRequest, Limits, Redaction, RequestKind, ResponseRecord,
};
use stonefly_protocol::{
    AssignmentsResponse, BatchReceipt, Capabilities, DeregisterRequest, EndpointReport,
    LadderOutcome, ObservationBatch, ProbeTestJob, ProbeTestOutcome, ProbeTestResult, ReadOutcome,
    RegisterRequest, RegisterResponse, Source,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use support::{PausedClock, assignment, profile, split};

// Two made-up tokens shaped like real ones (header, payload, signature), written in parts so
// no secret scanner matches a literal. Only their payloads and signatures differ.
const HEADER: &str = concat!("eyJ", "hbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9");
const PAYLOAD_A: &str = concat!("eyJ", "zdWIiOiJzdG9uZWZseS1wYXRoLXRva2VuLWEifQ");
const PAYLOAD_B: &str = concat!("eyJ", "zdWIiOiJzdG9uZWZseS1wYXRoLXRva2VuLWIifQ");
const SIGNATURE_A: &str = "bm90LWEtcmVhbC1zaWduYXR1cmUtZm9yLXRlc3RzLWE";
const SIGNATURE_B: &str = "bm90LWEtcmVhbC1zaWduYXR1cmUtZm9yLXRlc3RzLWI";
/// A path parameter's value, which redaction treats as a secret whatever its shape.
const PARAMETER: &str = "s3cr3t-path-param";

fn token_a() -> String {
    format!("{HEADER}.{PAYLOAD_A}.{SIGNATURE_A}")
}

fn token_b() -> String {
    format!("{HEADER}.{PAYLOAD_B}.{SIGNATURE_B}")
}

/// What must appear nowhere the agent sends: each part of each token, the start every JWT
/// shares, and the parameter's value.
fn secrets() -> Vec<String> {
    vec![
        HEADER.trim_start_matches("eyJ").to_owned(),
        PAYLOAD_A.trim_start_matches("eyJ").to_owned(),
        PAYLOAD_B.trim_start_matches("eyJ").to_owned(),
        SIGNATURE_A.to_owned(),
        SIGNATURE_B.to_owned(),
        "eyJ".to_owned(),
        PARAMETER.to_owned(),
    ]
}

fn master_url() -> String {
    format!("https://cdn.example.com/live/{}/master.m3u8", token_a())
}

/// The keys the ladder's renditions must have: what tells them apart, never a token.
const KEYS: [&str; 6] = [
    "720p/index.m3u8",
    "360p/index.m3u8",
    "REDACTED/low.m3u8",
    "REDACTED/low.m3u8 (2)",
    "fallback/key=REDACTED.m3u8",
    "audio/REDACTED.m3u8",
];

/// The ladder: a rendition listed absolute with the token in its path, one relative under
/// another token, two that differ only in their token, one with the secret in a path
/// parameter, an audio rendition named by the token, and a subtitles line broken so that a
/// warning about it could quote its URI.
fn ladder() -> String {
    let (a, b) = (token_a(), token_b());
    format!(
        "#EXTM3U\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aac\",NAME=\"en\",URI=\"audio/{a}.m3u8\"\n\
         #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"en\",https://cdn.example.com/live/{a}/subs.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=2800000,RESOLUTION=1280x720\n\
         https://cdn.example.com/live/{a}/720p/index.m3u8?t=1\n\
         #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\n\
         {b}/360p/index.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=400000\n\
         {a}/low.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=300000\n\
         {b}/low.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=100000\n\
         fallback/key={PARAMETER}.m3u8\n"
    )
}

/// Serves [`ladder`] at [`master_url`], a live media playlist (a 4 s segment every 4 s, the
/// token in each segment's path) at every other playlist path, and an empty segment for the
/// rest. Records are redacted as the fetcher redacts them.
struct TokenOrigin {
    clock: PausedClock,
    served: Mutex<BTreeSet<String>>,
}

#[async_trait]
impl Http for TokenOrigin {
    async fn fetch(&self, request: &FetchRequest) -> Fetch {
        let url = request.url();
        let path = url.path().to_owned();
        self.served.lock().unwrap().insert(path.clone());
        let body = if request.kind() == RequestKind::Segment {
            String::new()
        } else if url.as_str().split('?').next() == Some(master_url().as_str()) {
            ladder()
        } else {
            let newest = 3 + self.clock.elapsed().as_secs() / 4;
            let mut body = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:{}\n",
                newest - 2
            );
            for sequence in newest - 2..=newest {
                body.push_str(&format!("#EXTINF:4.0,\nseg/{}/{sequence}.ts\n", token_a()));
            }
            body
        };
        let record = FetchRecord {
            started_at: self.clock.now(),
            kind: request.kind(),
            url: Redaction::new().url(url),
            redirects: Vec::new(),
            elapsed: SignedDuration::from_millis(20),
            response: Some(ResponseRecord {
                status: 200,
                server_ip: None,
                headers: Vec::new(),
                time_to_first_byte: SignedDuration::from_millis(10),
                bytes: u64::try_from(body.len()).unwrap(),
            }),
        };
        let outcome: Result<Bytes, FetchFailure> =
            if path.ends_with(".m3u8") || path.ends_with(".ts") {
                Ok(Bytes::from(body))
            } else {
                Err(FetchFailure::new(FailureKind::HttpStatus(404), ""))
            };
        Fetch::new(record, outcome, url.clone())
    }

    fn limits(&self) -> Limits {
        Limits::default()
    }
}

/// Keeps each probe test result posted.
struct Plane {
    clock: PausedClock,
    posted: Mutex<Vec<ProbeTestResult>>,
}

#[async_trait]
impl ControlPlane for Plane {
    async fn register(&self, _request: &RegisterRequest) -> Result<RegisterResponse, ControlError> {
        Ok(RegisterResponse {
            agent_id: Uuid::from_u128(0xa7),
            region: "home".to_owned(),
            protocol_version: 1,
            server_time: self.clock.now(),
            liveness_timeout: SignedDuration::from_secs(15),
        })
    }

    async fn assignments(&self, _query: &PollQuery) -> Result<AssignmentsResponse, ControlError> {
        std::future::pending().await
    }

    async fn observations(&self, _batch: &ObservationBatch) -> Result<BatchReceipt, ControlError> {
        Ok(BatchReceipt::default())
    }

    async fn deregister(&self, _request: &DeregisterRequest) -> Result<(), ControlError> {
        Ok(())
    }

    async fn probe_test_result(
        &self,
        _agent_id: Uuid,
        _test: Uuid,
        result: &ProbeTestResult,
    ) -> Result<(), ControlError> {
        self.posted.lock().unwrap().push(result.clone());
        Ok(())
    }
}

fn assert_holds_no_secret(what: &str, text: &str) {
    for secret in secrets() {
        let Some(at) = text.find(&secret) else {
            continue;
        };
        // The whole text can be long; where the secret is says enough.
        let around: String = text
            .get(at.saturating_sub(200)..)
            .unwrap_or(text)
            .chars()
            .take(400)
            .collect();
        panic!("{what} holds {secret}: {around}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_ladder_with_tokens_in_its_paths_is_probed_and_no_token_leaves_the_agent() {
    let clock = PausedClock::new();
    let http = Arc::new(TokenOrigin {
        clock: clock.clone(),
        served: Mutex::new(BTreeSet::new()),
    });
    let (sink, mut receiver) = ObservationSink::channel(100_000);
    let sessions = ProbeSessions::new(
        Arc::new(Registries::builtin()),
        http.clone(),
        Arc::new(clock.clone()),
        sink,
        SessionSettings::default(),
    );
    let stop = CancellationToken::new();
    let task = sessions.start(
        assignment(&master_url(), profile("full"), None, &[]),
        stop.clone(),
    );
    tokio::time::sleep(Duration::from_secs(12)).await;
    stop.cancel();
    task.await.unwrap();
    let mut observed = Vec::new();
    while let Ok(item) = receiver.try_recv() {
        observed.push(item);
    }
    let (polls, samples) = split(&observed);

    // The ladder lists every rendition, each keyed by what tells it apart.
    let listed = polls
        .iter()
        .find_map(
            |poll| match poll.ladder.as_ref().map(|read| &read.outcome) {
                Some(LadderOutcome::Ok { renditions, .. }) => Some(renditions.clone()),
                _ => None,
            },
        )
        .expect("a good ladder read");
    assert_eq!(listed, KEYS);
    // Each was requested at its real URI, token and all, and read well under its key.
    let read: BTreeSet<&str> = polls
        .iter()
        .flat_map(|poll| &poll.renditions)
        .filter(|read| matches!(read.outcome, ReadOutcome::Ok(_)))
        .map(|read| read.rendition.as_str())
        .collect();
    assert_eq!(read, KEYS.into_iter().collect(), "{polls:#?}");
    let served = http.served.lock().unwrap().clone();
    let (a, b) = (token_a(), token_b());
    for path in [
        format!("/live/{a}/720p/index.m3u8"),
        format!("/live/{a}/{b}/360p/index.m3u8"),
        format!("/live/{a}/{a}/low.m3u8"),
        format!("/live/{a}/{b}/low.m3u8"),
        format!("/live/{a}/fallback/key={PARAMETER}.m3u8"),
        format!("/live/{a}/audio/{a}.m3u8"),
    ] {
        assert!(served.contains(&path), "{path} never requested");
    }
    assert!(!samples.is_empty());
    // The broken line is still reported, without what it holds.
    let warnings: Vec<&str> = polls
        .iter()
        .filter_map(
            |poll| match poll.ladder.as_ref().map(|read| &read.outcome) {
                Some(LadderOutcome::Ok { spec_warnings, .. }) => Some(spec_warnings),
                _ => None,
            },
        )
        .flatten()
        .map(|warning| warning.message.as_str())
        .collect();
    assert!(
        warnings
            .iter()
            .any(|message| message.contains("EXT-X-MEDIA")),
        "{warnings:?}"
    );

    // What the uploader would send for these observations, as it would send it.
    let report = EndpointReport {
        endpoint_id: Uuid::from_u128(0xe1),
        generation: 3,
        clock_offset: None,
        polls,
        samples,
    };
    assert_holds_no_secret("the report", &serde_json::to_string(&report).unwrap());
    assert_holds_no_secret("the observations", &format!("{observed:?}"));

    // The Test button on the same URL.
    let plane = Arc::new(Plane {
        clock: clock.clone(),
        posted: Mutex::new(Vec::new()),
    });
    let link = Arc::new(Link::new(
        plane.clone(),
        Arc::new(clock.clone()),
        RegisterRequest {
            name: "agent-7".to_owned(),
            agent_version: "0.1.0".to_owned(),
            protocol_version: 1,
            capabilities: Capabilities::default(),
        },
        ClockOffset::default(),
    ));
    let tests = ProbeTests::new(
        Arc::new(Registries::builtin()),
        http.clone(),
        Arc::new(clock.clone()),
        link,
        4,
    );
    tests.launch(ProbeTestJob {
        id: Uuid::from_u128(0x7e57),
        format: "hls".to_owned(),
        source: Source::Static { url: master_url() },
        credential: None,
        allowed_hosts: Vec::new(),
        deadline: clock
            .now()
            .checked_add(SignedDuration::from_secs(30))
            .unwrap(),
    });
    tokio::time::sleep(Duration::from_secs(40)).await;
    let posted = plane.posted.lock().unwrap().clone();
    assert_eq!(posted.len(), 1);
    let ProbeTestOutcome::Ok(findings) = &posted[0].outcome else {
        panic!("the test failed: {:?}", posted[0]);
    };
    let keys: Vec<&str> = findings.renditions.iter().map(|r| r.key.as_str()).collect();
    assert_eq!(keys, KEYS);
    // Every rendition was read (the notes name none that could not be).
    assert!(
        findings
            .notes
            .iter()
            .all(|note| !note.contains("could not be read") && !note.contains("does not resolve")),
        "{:?}",
        findings.notes
    );
    assert_holds_no_secret("the test result", &serde_json::to_string(&posted).unwrap());
}
