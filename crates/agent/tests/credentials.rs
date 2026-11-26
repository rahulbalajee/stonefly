//! Credentials through the real fetcher: an assignment's credential reaches only the hosts its
//! auth profile allows, on every request a session makes, never over plain http when the
//! endpoint is https, and no credential value reaches a report or a log line. Real sockets on
//! loopback, so real time.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::io;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use ipnet::IpNet;
use jiff::SignedDuration;
use stonefly_agent_core::http::Http;
use stonefly_agent_core::registry::Registries;
use stonefly_agent_core::session::{ProbeSessions, SessionSettings};
use stonefly_agent_core::sink::{Item, ObservationSink};
use stonefly_agent_core::supervisor::SessionFactory;
use stonefly_application::system::SystemClock;
use stonefly_infra_http::{
    AddressPolicy, Fetch, FetchRecord, FetchRequest, Fetcher, HostResolver, Limits, Redaction,
    ResponseRecord,
};
use stonefly_protocol::{
    Assignment, Credential, FailureKind, ProbeSettings, ReadOutcome, RenditionSelection, Sampling,
    SecretValue, Source,
};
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

/// One request the server saw: its host, path and the credential-bearing parts.
#[derive(Debug, Clone)]
struct Seen {
    host: String,
    path: String,
    query: Option<String>,
    token_header: Option<String>,
    cookie: Option<String>,
}

#[derive(Clone)]
struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
}

async fn handle(State(server): State<Server>, request: Request) -> Response {
    let headers = request.headers();
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let host = text("host").unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default().to_owned();
    server.seen.lock().unwrap().push(Seen {
        host,
        path: request.uri().path().to_owned(),
        query: request.uri().query().map(str::to_owned),
        token_header: text("x-token"),
        cookie: text("cookie"),
    });
    let port = server.port;
    let playlist = |body: String| {
        (
            [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
            body,
        )
            .into_response()
    };
    match request.uri().path() {
        // The ladder lists one rendition on its own host and one on another CDN's.
        "/live/master.m3u8" => playlist(format!(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nlow/index.m3u8\n\
             #EXT-X-STREAM-INF:BANDWIDTH=2800000\nhttp://other.example.test:{port}/live/high/index.m3u8\n"
        )),
        "/live/low/index.m3u8" | "/live/high/index.m3u8" => playlist(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:7\n\
             #EXTINF:1.0,\n7.ts\n#EXTINF:1.0,\n8.ts\n"
                .to_owned(),
        ),
        // A same-origin redirect keeps the credential; the chain is still on an allowed host.
        "/live/low/8.ts" => {
            (StatusCode::FOUND, [(header::LOCATION, "/media/low-8.ts")]).into_response()
        }
        "/media/low-8.ts" | "/live/high/8.ts" => vec![0_u8; 1_000].into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve() -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = Server {
        port: listener.local_addr().unwrap().port(),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new().fallback(handle).with_state(server.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });
    server
}

fn assignment(port: u16) -> Assignment {
    Assignment {
        endpoint_id: Uuid::from_u128(0xe2),
        channel_id: Uuid::from_u128(0xc2),
        generation: 1,
        config_version: "1.0.full".to_owned(),
        format: "hls".to_owned(),
        source: Source::Static {
            url: format!("http://cdn.example.test:{port}/live/master.m3u8"),
        },
        credential: Some(Credential::Static {
            headers: vec![(
                "x-token".to_owned(),
                SecretValue::from("h3ader-s3cret".to_owned()),
            )],
            query_parameters: vec![(
                "sig".to_owned(),
                SecretValue::from("qu3ry-s3cret".to_owned()),
            )],
            cookies: vec![(
                "session".to_owned(),
                SecretValue::from("c00kie-s3cret".to_owned()),
            )],
            bearer_token: None,
        }),
        allowed_hosts: vec!["cdn.example.test".to_owned()],
        probe: ProbeSettings {
            profile: "full".to_owned(),
            renditions: RenditionSelection::All,
            sampling: Sampling::EveryNewSegment {},
        },
    }
}

#[tokio::test]
async fn a_credential_reaches_only_the_allowed_hosts_and_no_report() {
    let server = serve().await;
    let fetcher =
        Fetcher::builder(AddressPolicy::new().allow(["127.0.0.1/32".parse::<IpNet>().unwrap()]))
            .resolver(Arc::new(Loopback))
            .build()
            .unwrap();
    let (sink, mut receiver) = ObservationSink::channel(1_000);
    let sessions = ProbeSessions::new(
        Arc::new(Registries::builtin()),
        Arc::new(fetcher),
        Arc::new(SystemClock),
        sink,
        SessionSettings::default(),
    );
    let stop = CancellationToken::new();
    let task = sessions.start(assignment(server.port), stop.clone());
    tokio::time::sleep(Duration::from_millis(700)).await;
    stop.cancel();
    task.await.unwrap();

    let seen = server.seen.lock().unwrap().clone();
    let on = |host: &str| -> Vec<&Seen> { seen.iter().filter(|seen| seen.host == host).collect() };
    let allowed = on("cdn.example.test");
    let other = on("other.example.test");
    let paths =
        |seen: &[&Seen]| -> Vec<String> { seen.iter().map(|seen| seen.path.clone()).collect() };
    assert!(
        paths(&allowed).contains(&"/live/master.m3u8".to_owned()),
        "{seen:?}"
    );
    assert!(
        paths(&allowed).contains(&"/media/low-8.ts".to_owned()),
        "{seen:?}"
    );
    assert!(
        paths(&other).contains(&"/live/high/index.m3u8".to_owned()),
        "{seen:?}"
    );
    assert!(
        paths(&other).contains(&"/live/high/8.ts".to_owned()),
        "{seen:?}"
    );
    for seen in &allowed {
        assert_eq!(
            seen.token_header.as_deref(),
            Some("h3ader-s3cret"),
            "{seen:?}"
        );
        assert_eq!(seen.query.as_deref(), Some("sig=qu3ry-s3cret"), "{seen:?}");
        assert_eq!(
            seen.cookie.as_deref(),
            Some("session=c00kie-s3cret"),
            "{seen:?}"
        );
    }
    for seen in &other {
        assert_eq!(seen.token_header, None, "{seen:?}");
        assert_eq!(seen.query, None, "{seen:?}");
        assert_eq!(seen.cookie, None, "{seen:?}");
    }

    let mut observed = Vec::new();
    while let Ok(item) = receiver.try_recv() {
        observed.push(item);
    }
    let reads = observed.iter().filter_map(|observed| match &observed.item {
        Item::Poll(poll) => Some(poll.renditions.clone()),
        Item::Sample(_) => None,
    });
    let reads: Vec<_> = reads.flatten().collect();
    assert!(reads.len() >= 2);
    assert!(
        reads
            .iter()
            .all(|read| matches!(read.outcome, ReadOutcome::Ok(_)))
    );
    let everything = format!("{observed:?}");
    for secret in ["h3ader-s3cret", "qu3ry-s3cret", "c00kie-s3cret"] {
        assert!(!everything.contains(secret), "{secret} reached a report");
    }
}

/// The real fetcher behind an https ladder the test cannot serve without TLS: requests for an
/// https URL get `ladder`, as the endpoint's origin would answer; every other request goes
/// through the fetcher, credentials and all.
struct HttpsLadder {
    fetcher: Fetcher,
    ladder: String,
}

#[async_trait]
impl Http for HttpsLadder {
    async fn fetch(&self, request: &FetchRequest) -> Fetch {
        if request.url().scheme() != "https" {
            return self.fetcher.fetch(request).await;
        }
        let record = FetchRecord {
            started_at: jiff::Timestamp::now(),
            kind: request.kind(),
            url: Redaction::new().url(request.url()),
            redirects: Vec::new(),
            elapsed: SignedDuration::from_millis(5),
            response: Some(ResponseRecord {
                status: 200,
                server_ip: None,
                headers: Vec::new(),
                time_to_first_byte: SignedDuration::from_millis(5),
                bytes: u64::try_from(self.ladder.len()).unwrap(),
            }),
        };
        Fetch::new(
            record,
            Ok(Bytes::from(self.ladder.clone())),
            request.url().clone(),
        )
    }

    fn limits(&self) -> Limits {
        *self.fetcher.limits()
    }
}

#[tokio::test]
async fn an_https_endpoints_credential_never_goes_over_plain_http() {
    // The https ladder lists one rendition over plain http on an allowed host (the credential
    // would go there in clear) and one on a host off the list (nothing to withhold).
    let server = serve().await;
    let port = server.port;
    let http = HttpsLadder {
        fetcher: Fetcher::builder(
            AddressPolicy::new().allow(["127.0.0.1/32".parse::<IpNet>().unwrap()]),
        )
        .resolver(Arc::new(Loopback))
        .build()
        .unwrap(),
        ladder: format!(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\n\
             http://cdn.example.test:{port}/live/low/index.m3u8\n\
             #EXT-X-STREAM-INF:BANDWIDTH=2800000\n\
             http://other.example.test:{port}/live/high/index.m3u8\n"
        ),
    };
    let mut assignment = assignment(port);
    assignment.source = Source::Static {
        url: "https://cdn.example.test/live/master.m3u8".to_owned(),
    };
    let (sink, mut receiver) = ObservationSink::channel(1_000);
    let sessions = ProbeSessions::new(
        Arc::new(Registries::builtin()),
        Arc::new(http),
        Arc::new(SystemClock),
        sink,
        SessionSettings::default(),
    );
    let stop = CancellationToken::new();
    let task = sessions.start(assignment, stop.clone());
    tokio::time::sleep(Duration::from_millis(700)).await;
    stop.cancel();
    task.await.unwrap();

    let seen = server.seen.lock().unwrap().clone();
    assert!(
        seen.iter().all(|seen| seen.host != "cdn.example.test"),
        "a request went to the allowed host over http: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|seen| seen.host == "other.example.test" && seen.token_header.is_none()),
        "{seen:?}"
    );

    let mut reads = Vec::new();
    while let Ok(observed) = receiver.try_recv() {
        if let Item::Poll(poll) = observed.item {
            reads.extend(poll.renditions);
        }
    }
    let low: Vec<_> = reads
        .iter()
        .filter(|read| read.rendition.contains("low/"))
        .collect();
    assert!(!low.is_empty(), "{reads:?}");
    for read in low {
        let ReadOutcome::Failed(failure) = &read.outcome else {
            panic!("read over plain http: {read:?}");
        };
        assert_eq!(failure.kind, FailureKind::Blocked);
        assert!(
            failure.detail.contains("endpoint is https") && failure.detail.contains("withheld"),
            "{}",
            failure.detail
        );
    }
    assert!(
        reads
            .iter()
            .filter(|read| read.rendition.contains("high/"))
            .all(|read| matches!(read.outcome, ReadOutcome::Ok(_)))
    );
    let everything = format!("{reads:?}");
    for secret in ["h3ader-s3cret", "qu3ry-s3cret", "c00kie-s3cret"] {
        assert!(!everything.contains(secret), "{secret} reached a report");
    }
}
