//! A stream URL that redirects to another path, through the real fetcher and the fake origin
//! on loopback (real time: real sockets and a paused clock do not mix).
//!
//! Packagers and CDNs answer an entry URL with a redirect to a session path
//! (`/entry/master.m3u8` to `/live/demo/master.m3u8`). Players resolve the relative URIs of
//! what they get against the URL it came from (RFC 3986 section 5.1.3), so the renditions and
//! segments live under the new path. A probe that resolved them against the URL it asked for
//! would read 404s while every player plays, and page for nothing.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::io;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use ipnet::IpNet;
use jiff::{SignedDuration, Timestamp};
use stonefly_agent_core::clock::ClockOffset;
use stonefly_agent_core::control::{ControlError, ControlPlane, PollQuery};
use stonefly_agent_core::link::Link;
use stonefly_agent_core::probe_test::ProbeTests;
use stonefly_agent_core::registry::Registries;
use stonefly_agent_core::session::{ProbeSessions, SessionSettings};
use stonefly_agent_core::sink::{Item, ObservationSink, Observed};
use stonefly_agent_core::supervisor::{ProbeTestLauncher, SessionFactory};
use stonefly_application::ports::Clock;
use stonefly_application::system::SystemClock;
use stonefly_infra_http::{AddressPolicy, Fetcher, HostResolver};
use stonefly_protocol::{
    Assignment, AssignmentsResponse, BatchReceipt, Capabilities, DeregisterRequest,
    ObservationBatch, ProbeSettings, ProbeTestJob, ProbeTestOutcome, ProbeTestResult, ReadOutcome,
    RegisterRequest, RegisterResponse, RenditionSelection, SampleOutcome, Sampling, Source,
};
use stonefly_testkit::origin::{Origin, OriginConfig, SyntheticSegments};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Every name resolves to 127.0.0.1, which the policy allows as it allows a CDN.
#[derive(Debug)]
struct Loopback;

#[async_trait]
impl HostResolver for Loopback {
    async fn lookup(&self, _host: &str) -> io::Result<Vec<IpAddr>> {
        Ok(vec!["127.0.0.1".parse().unwrap()])
    }
}

fn fetcher() -> Arc<Fetcher> {
    Arc::new(
        Fetcher::builder(AddressPolicy::new().allow(["127.0.0.1/32".parse::<IpNet>().unwrap()]))
            .resolver(Arc::new(Loopback))
            .build()
            .unwrap(),
    )
}

/// The fake origin, 1 s segments on the real clock, behind entry URLs that redirect to it
/// under another path. Returns the port.
async fn serve() -> u16 {
    let config = OriginConfig::from_json(
        r#"{"streams": [{
            "name": "demo", "segment_duration": "1s", "window": 6,
            "renditions": [
                {"name": "720p", "bandwidth": 2800000, "resolution": "1280x720", "codecs": "avc1.64001f,mp4a.40.2"},
                {"name": "360p", "bandwidth": 800000, "resolution": "640x360", "codecs": "avc1.4d401e,mp4a.40.2"}
            ]
        }]}"#,
    )
    .unwrap();
    let origin = Origin::new(config, Arc::new(SystemClock), Arc::new(SyntheticSegments)).unwrap();
    let redirect = |to: &'static str| {
        move || async move { (StatusCode::FOUND, [(header::LOCATION, to)]).into_response() }
    };
    let app = Router::new()
        .route(
            "/entry/master.m3u8",
            get(redirect("/live/demo/master.m3u8?session=abc")),
        )
        .route(
            "/entry/360p.m3u8",
            get(redirect("/live/demo/360p/index.m3u8")),
        )
        .merge(origin.router());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await });
    port
}

fn assignment(url: String) -> Assignment {
    Assignment {
        endpoint_id: Uuid::from_u128(0xe3),
        channel_id: Uuid::from_u128(0xc3),
        generation: 1,
        config_version: "1.0.full".to_owned(),
        format: "hls".to_owned(),
        source: Source::Static { url },
        credential: None,
        allowed_hosts: Vec::new(),
        probe: ProbeSettings {
            profile: "full".to_owned(),
            renditions: RenditionSelection::All,
            sampling: Sampling::EveryNewSegment {},
        },
    }
}

/// Runs a session for `for_` and returns what it reported.
async fn probe(url: String, for_: Duration) -> Vec<Observed> {
    let (sink, mut receiver) = ObservationSink::channel(10_000);
    let sessions = ProbeSessions::new(
        Arc::new(Registries::builtin()),
        fetcher(),
        Arc::new(SystemClock),
        sink,
        SessionSettings::default(),
    );
    let stop = CancellationToken::new();
    let task = sessions.start(assignment(url), stop.clone());
    tokio::time::sleep(for_).await;
    stop.cancel();
    task.await.unwrap();
    let mut observed = Vec::new();
    while let Ok(item) = receiver.try_recv() {
        observed.push(item);
    }
    observed
}

/// The rendition reads and the samples among what a session reported.
fn reads_and_samples(
    observed: &[Observed],
) -> (
    Vec<stonefly_protocol::RenditionRead>,
    Vec<stonefly_protocol::Sample>,
) {
    let mut reads = Vec::new();
    let mut samples = Vec::new();
    for observed in observed {
        match &observed.item {
            Item::Poll(poll) => reads.extend(poll.renditions.iter().cloned()),
            Item::Sample(sample) => samples.push(sample.clone()),
        }
    }
    (reads, samples)
}

#[tokio::test]
async fn renditions_and_segments_resolve_against_the_url_the_ladder_came_from() {
    let port = serve().await;
    let observed = probe(
        format!("http://cdn.example.test:{port}/entry/master.m3u8"),
        Duration::from_millis(1_500),
    )
    .await;
    let (reads, samples) = reads_and_samples(&observed);
    let keys: std::collections::BTreeSet<&str> =
        reads.iter().map(|read| read.rendition.as_str()).collect();
    assert_eq!(
        keys,
        ["360p/index.m3u8", "720p/index.m3u8"].into(),
        "{observed:?}"
    );
    for read in &reads {
        assert!(
            matches!(read.outcome, ReadOutcome::Ok(_)),
            "{read:?} was read under the entry path"
        );
        let url = &read.request.as_ref().unwrap().url;
        assert!(url.contains("/live/demo/"), "{url}");
    }
    assert!(samples.len() >= 2, "{samples:?}");
    for sample in &samples {
        assert!(
            matches!(sample.outcome, SampleOutcome::Downloaded { .. }),
            "{sample:?}"
        );
    }
}

#[tokio::test]
async fn a_media_playlist_behind_a_redirect_samples_its_segments_where_it_was_served() {
    let port = serve().await;
    let observed = probe(
        format!("http://cdn.example.test:{port}/entry/360p.m3u8"),
        Duration::from_millis(1_500),
    )
    .await;
    let (reads, samples) = reads_and_samples(&observed);
    assert!(!reads.is_empty());
    // Keyed by the endpoint's own URL, which is the one read each time.
    assert!(reads.iter().all(|read| read.rendition == "360p.m3u8"));
    assert!(
        reads
            .iter()
            .all(|read| matches!(read.outcome, ReadOutcome::Ok(_)))
    );
    assert!(!samples.is_empty());
    for sample in &samples {
        assert!(
            matches!(sample.outcome, SampleOutcome::Downloaded { .. }),
            "{sample:?}"
        );
        let url = &sample.request.as_ref().unwrap().url;
        assert!(url.contains("/live/demo/360p/"), "{url}");
    }
}

/// Takes the probe test's result.
struct Plane {
    posted: Mutex<Vec<ProbeTestResult>>,
}

#[async_trait]
impl ControlPlane for Plane {
    async fn register(&self, _request: &RegisterRequest) -> Result<RegisterResponse, ControlError> {
        Ok(RegisterResponse {
            agent_id: Uuid::from_u128(0xa1),
            region: "home".to_owned(),
            protocol_version: 1,
            server_time: SystemClock.now(),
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

#[tokio::test]
async fn the_test_button_reads_the_renditions_where_the_ladder_was_served() {
    let port = serve().await;
    let plane = Arc::new(Plane {
        posted: Mutex::new(Vec::new()),
    });
    let link = Arc::new(Link::new(
        plane.clone(),
        Arc::new(SystemClock),
        RegisterRequest {
            name: "agent-9".to_owned(),
            agent_version: "0.1.0".to_owned(),
            protocol_version: 1,
            capabilities: Capabilities::default(),
        },
        ClockOffset::default(),
    ));
    let tests = ProbeTests::new(
        Arc::new(Registries::builtin()),
        fetcher(),
        Arc::new(SystemClock),
        link,
        1,
    );
    tests.launch(ProbeTestJob {
        id: Uuid::from_u128(0x7e58),
        format: "hls".to_owned(),
        source: Source::Static {
            url: format!("http://cdn.example.test:{port}/entry/master.m3u8"),
        },
        credential: None,
        allowed_hosts: Vec::new(),
        deadline: Timestamp::now()
            .checked_add(SignedDuration::from_secs(10))
            .unwrap(),
    });
    let mut waited = Duration::ZERO;
    while plane.posted.lock().unwrap().is_empty() {
        assert!(waited < Duration::from_secs(5), "no result posted");
        tokio::time::sleep(Duration::from_millis(20)).await;
        waited += Duration::from_millis(20);
    }
    let result = plane.posted.lock().unwrap()[0].clone();
    let ProbeTestOutcome::Ok(findings) = &result.outcome else {
        panic!("the test failed: {result:?}");
    };
    assert!(findings.notes.is_empty(), "{:?}", findings.notes);
    assert_eq!(result.requests.len(), 3);
    assert!(
        result
            .requests
            .iter()
            .all(|request| request.status == Some(200)),
        "{:?}",
        result.requests
    );
}
