//! Probe tests against the fake origin, in process on paused time: what the console's Test
//! button shows for a ladder, a media playlist, an origin that fails and an assignment the
//! agent cannot use, posted once under the agent's id before the deadline.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

mod support;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use jiff::SignedDuration;
use stonefly_agent_core::clock::ClockOffset;
use stonefly_agent_core::control::{ControlError, ControlPlane, PollQuery};
use stonefly_agent_core::link::Link;
use stonefly_agent_core::probe_test::ProbeTests;
use stonefly_agent_core::registry::Registries;
use stonefly_agent_core::supervisor::ProbeTestLauncher;
use stonefly_application::ports::Clock;
use stonefly_protocol::{
    AssignmentsResponse, BatchReceipt, Capabilities, Credential, DeregisterRequest, FailureKind,
    ObservationBatch, ProbeTestJob, ProbeTestOutcome, ProbeTestResult, RegisterRequest,
    RegisterResponse, SecretValue, Source,
};
use stonefly_testkit::origin::{Fault, Target};
use uuid::Uuid;

use support::{LadderHttp, OriginHttp, PausedClock, origin};

/// Records each result posted; the first `failures` posts fail as an unreachable server would.
#[derive(Default)]
struct Results {
    posted: Mutex<Vec<(Uuid, Uuid, ProbeTestResult)>>,
    failures: AtomicU32,
}

struct Plane {
    clock: PausedClock,
    results: Arc<Results>,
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
        agent_id: Uuid,
        test: Uuid,
        result: &ProbeTestResult,
    ) -> Result<(), ControlError> {
        let failures = &self.results.failures;
        if failures.load(Ordering::SeqCst) > 0 {
            failures.fetch_sub(1, Ordering::SeqCst);
            return Err(ControlError::Unavailable("connection refused".to_owned()));
        }
        self.results
            .posted
            .lock()
            .unwrap()
            .push((agent_id, test, result.clone()));
        Ok(())
    }
}

struct Harness {
    clock: PausedClock,
    origin: stonefly_testkit::origin::Origin,
    http: Arc<OriginHttp>,
    results: Arc<Results>,
    tests: ProbeTests,
}

fn link(clock: &PausedClock, results: &Arc<Results>) -> Arc<Link> {
    Arc::new(Link::new(
        Arc::new(Plane {
            clock: clock.clone(),
            results: results.clone(),
        }),
        Arc::new(clock.clone()),
        RegisterRequest {
            name: "agent-7".to_owned(),
            agent_version: "0.1.0".to_owned(),
            protocol_version: 1,
            capabilities: Capabilities::default(),
        },
        ClockOffset::default(),
    ))
}

fn job(clock: &PausedClock, url: &str) -> ProbeTestJob {
    ProbeTestJob {
        id: Uuid::from_u128(0x7e57),
        format: "hls".to_owned(),
        source: Source::Static {
            url: url.to_owned(),
        },
        credential: None,
        allowed_hosts: Vec::new(),
        deadline: clock
            .now()
            .checked_add(SignedDuration::from_secs(30))
            .unwrap(),
    }
}

fn harness() -> Harness {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let http = Arc::new(OriginHttp::new(&origin, clock.clone()));
    let results = Arc::new(Results::default());
    let tests = ProbeTests::new(
        Arc::new(Registries::builtin()),
        http.clone(),
        Arc::new(clock.clone()),
        link(&clock, &results),
        4,
    );
    Harness {
        clock,
        origin,
        http,
        results,
        tests,
    }
}

impl Harness {
    fn job(&self, url: &str) -> ProbeTestJob {
        job(&self.clock, url)
    }

    async fn run(&self, job: ProbeTestJob) -> Vec<(Uuid, Uuid, ProbeTestResult)> {
        self.tests.launch(job);
        tokio::time::sleep(Duration::from_secs(40)).await;
        self.results.posted.lock().unwrap().clone()
    }
}

#[tokio::test(start_paused = true)]
async fn a_ladder_is_summarised_with_every_rendition_and_every_request() {
    let harness = harness();
    let url = "http://origin.example/live/demo/master.m3u8?token=s3cr3t";
    let posted = harness.run(harness.job(url)).await;
    assert_eq!(posted.len(), 1, "posted once");
    let (agent, test, result) = &posted[0];
    assert_eq!((agent.as_u128(), test.as_u128()), (0xa7, 0x7e57));
    let ProbeTestOutcome::Ok(findings) = &result.outcome else {
        panic!("the test failed: {result:?}");
    };
    assert_eq!(findings.manifest, "ladder");
    let keys: Vec<&str> = findings.renditions.iter().map(|r| r.key.as_str()).collect();
    assert_eq!(
        keys,
        ["720p/index.m3u8", "540p/index.m3u8", "360p/index.m3u8"]
    );
    assert_eq!(findings.renditions[0].bandwidth, Some(2_800_000));
    assert_eq!(
        findings.renditions[0].resolution.as_deref(),
        Some("1280x720")
    );
    assert_eq!(
        findings.renditions[2].codecs.as_deref(),
        Some("avc1.4d401e,mp4a.40.2")
    );
    assert_eq!(findings.target_duration, Some(SignedDuration::from_secs(4)));
    assert_eq!(findings.live, Some(true));
    assert_eq!(findings.program_date_time, Some(true));
    assert_eq!(findings.encryption.as_deref(), Some("none"));
    assert!(findings.notes.is_empty(), "{:?}", findings.notes);
    // The ladder and each rendition, once each, redacted.
    assert_eq!(result.requests.len(), 4);
    assert!(
        result.requests[0]
            .url
            .ends_with("master.m3u8?token=REDACTED")
    );
    assert!(!format!("{posted:?}").contains("s3cr3t"));
    assert_eq!(harness.http.served().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn a_media_playlist_is_one_rendition() {
    let harness = harness();
    let posted = harness
        .run(harness.job("http://origin.example/live/demo/540p/index.m3u8"))
        .await;
    let ProbeTestOutcome::Ok(findings) = &posted[0].2.outcome else {
        panic!("the test failed");
    };
    assert_eq!(findings.manifest, "rendition");
    assert_eq!(findings.renditions.len(), 1);
    assert_eq!(findings.renditions[0].key, "index.m3u8");
    assert_eq!(findings.target_duration, Some(SignedDuration::from_secs(4)));
    assert_eq!(posted[0].2.requests.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_origin_that_fails_is_a_failed_test_and_a_failing_rendition_a_note() {
    let harness = harness();
    harness
        .origin
        .apply_fault(
            "demo",
            Fault::HttpStatus {
                target: Target::Multivariant,
                status: 403,
                rendition: None,
            },
        )
        .unwrap();
    let posted = harness
        .run(harness.job("http://origin.example/live/demo/master.m3u8"))
        .await;
    let ProbeTestOutcome::Failed(failure) = &posted[0].2.outcome else {
        panic!("not failed");
    };
    assert_eq!(
        (failure.kind, failure.status),
        (FailureKind::HttpStatus, Some(403))
    );
    assert_eq!(posted[0].2.requests.len(), 1);

    harness.origin.clear_faults("demo").unwrap();
    harness
        .origin
        .apply_fault(
            "demo",
            Fault::HttpStatus {
                target: Target::Media,
                status: 404,
                rendition: Some(stonefly_testkit::origin::Name::parse("540p").unwrap()),
            },
        )
        .unwrap();
    harness.results.posted.lock().unwrap().clear();
    let posted = harness
        .run(harness.job("http://origin.example/live/demo/master.m3u8"))
        .await;
    let ProbeTestOutcome::Ok(findings) = &posted[0].2.outcome else {
        panic!("the test failed");
    };
    assert_eq!(findings.notes.len(), 1, "{:?}", findings.notes);
    assert!(
        findings.notes[0].contains("540p/index.m3u8"),
        "{:?}",
        findings.notes
    );
    assert!(
        findings.notes[0].contains("HTTP 404"),
        "{:?}",
        findings.notes
    );
}

#[tokio::test(start_paused = true)]
async fn a_server_side_ad_insertion_url_gets_a_note() {
    let harness = harness();
    let posted = harness
        .run(harness.job("http://ssai.live.example.com/live/demo/master.m3u8"))
        .await;
    let ProbeTestOutcome::Ok(findings) = &posted[0].2.outcome else {
        panic!("the test failed");
    };
    assert_eq!(findings.notes.len(), 1, "{:?}", findings.notes);
    assert!(findings.notes[0].contains("ad"), "{:?}", findings.notes);
}

#[tokio::test(start_paused = true)]
async fn an_assignment_the_agent_cannot_use_fails_without_a_request() {
    let harness = harness();
    let mut job = harness.job("http://origin.example/live/demo/master.m3u8");
    job.credential = Some(Credential::Static {
        headers: vec![("x-token".to_owned(), SecretValue::from("v4lue".to_owned()))],
        query_parameters: Vec::new(),
        cookies: Vec::new(),
        bearer_token: None,
    });
    let posted = harness.run(job).await;
    let ProbeTestOutcome::Failed(failure) = &posted[0].2.outcome else {
        panic!("not failed");
    };
    assert_eq!(failure.kind, FailureKind::Invalid);
    assert!(
        failure.detail.contains("allowed hosts"),
        "{}",
        failure.detail
    );
    assert!(posted[0].2.requests.is_empty());
    assert!(harness.http.served().is_empty());
    assert!(!format!("{posted:?}").contains("v4lue"));

    let mut job = harness.job("http://origin.example/live/demo/master.m3u8");
    job.format = "dash".to_owned();
    harness.results.posted.lock().unwrap().clear();
    let posted = harness.run(job).await;
    let ProbeTestOutcome::Failed(failure) = &posted[0].2.outcome else {
        panic!("not failed");
    };
    assert!(failure.detail.contains("dash"), "{}", failure.detail);
}

#[tokio::test(start_paused = true)]
async fn a_result_is_posted_again_until_the_deadline_and_never_after() {
    let harness = harness();
    harness.results.failures.store(3, Ordering::SeqCst);
    let posted = harness
        .run(harness.job("http://origin.example/live/demo/master.m3u8"))
        .await;
    assert_eq!(posted.len(), 1);

    // A test whose deadline has passed is not run.
    let mut job = harness.job("http://origin.example/live/demo/master.m3u8");
    job.deadline = harness
        .clock
        .now()
        .checked_sub(SignedDuration::from_secs(1))
        .unwrap();
    let served = harness.http.served().len();
    harness.results.posted.lock().unwrap().clear();
    let posted = harness.run(job).await;
    assert!(posted.is_empty());
    assert_eq!(harness.http.served().len(), served);

    // The server keeps refusing: the agent gives up at the deadline.
    harness.results.failures.store(1_000, Ordering::SeqCst);
    let _ = harness
        .run(harness.job("http://origin.example/live/demo/master.m3u8"))
        .await;
    let left = harness.results.failures.load(Ordering::SeqCst);
    assert!(left > 900, "{} posts", 1_000 - left);
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!(harness.results.failures.load(Ordering::SeqCst), left);
}

#[tokio::test(start_paused = true)]
async fn a_ladder_over_the_limit_is_tested_as_far_as_the_limit_and_says_so() {
    let clock = PausedClock::new();
    let http = Arc::new(LadderHttp::new(&clock, 100, Duration::from_millis(10)));
    let results = Arc::new(Results::default());
    let tests = ProbeTests::new(
        Arc::new(Registries::builtin()),
        http.clone(),
        Arc::new(clock.clone()),
        link(&clock, &results),
        4,
    );
    tests.launch(job(&clock, "http://origin.example/master.m3u8"));
    tokio::time::sleep(Duration::from_secs(40)).await;
    let posted = results.posted.lock().unwrap().clone();
    let ProbeTestOutcome::Ok(findings) = &posted[0].2.outcome else {
        panic!("the test failed");
    };
    assert_eq!(findings.renditions.len(), 64);
    assert_eq!(
        posted[0].2.requests.len(),
        65,
        "the ladder and 64 renditions"
    );
    assert_eq!(http.served().len(), 65);
    assert!(
        findings
            .diagnostics
            .iter()
            .any(|warning| warning.message.contains("lists 100 renditions")),
        "{:?}",
        findings.diagnostics
    );
}

#[tokio::test(start_paused = true)]
async fn a_test_reads_at_most_16_playlists_at_once() {
    let clock = PausedClock::new();
    let http = Arc::new(LadderHttp::new(&clock, 40, Duration::from_secs(1)));
    let results = Arc::new(Results::default());
    let tests = ProbeTests::new(
        Arc::new(Registries::builtin()),
        http.clone(),
        Arc::new(clock.clone()),
        link(&clock, &results),
        4,
    );
    tests.launch(job(&clock, "http://origin.example/master.m3u8"));
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(http.peak(), 16);
    assert_eq!(results.posted.lock().unwrap()[0].2.requests.len(), 41);

    // Tests share the agent's slots with its sessions.
    let http = Arc::new(LadderHttp::new(&clock, 40, Duration::from_secs(1)));
    let tests = ProbeTests::new(
        Arc::new(Registries::builtin()),
        http.clone(),
        Arc::new(clock.clone()),
        link(&clock, &results),
        4,
    )
    .sharing(stonefly_agent_core::http::PlaylistSlots::new(3));
    tests.launch(job(&clock, "http://origin.example/master.m3u8"));
    tests.launch(job(&clock, "http://origin.example/master.m3u8"));
    tokio::time::sleep(Duration::from_secs(40)).await;
    assert_eq!(http.peak(), 3);
}
