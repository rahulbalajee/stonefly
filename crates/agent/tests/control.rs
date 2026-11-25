//! The control-plane client against a fake agent listener on loopback: what each call sends
//! (bearer token, query parameters, JSON), how each refusal reads, and that a 503 from
//! ingestion is sent again under the same batch id.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use serde_json::{Value, json};
use stonefly_agent_core::clock::ClockOffset;
use stonefly_agent_core::control::{
    AgentToken, ControlError, ControlPlane, HttpControlPlane, PollQuery,
};
use stonefly_agent_core::link::Link;
use stonefly_agent_core::sink::{Item, ObservationSink, Observed};
use stonefly_agent_core::uploader::{Uploader, UploaderSettings};
use stonefly_application::system::SystemClock;
use stonefly_protocol::{
    BatchReceipt, Capabilities, DeregisterRequest, FencedEndpoint, ObservationBatch,
    ProbeTestOutcome, ProbeTestResult, Problem, RegisterRequest, Sample, SampleOutcome,
    StaleGeneration,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

// Split so a secret scanner looking for agent tokens never matches a test literal.
const TOKEN: &str = concat!(
    "sfa_",
    "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
);

#[derive(Debug, Clone)]
struct Seen {
    path: String,
    query: Option<String>,
    authorization: Option<String>,
    body: Value,
}

#[derive(Clone, Default)]
struct Fake {
    seen: Arc<Mutex<Vec<Seen>>>,
    /// The answer to give the next request: status and body.
    answer: Arc<Mutex<Option<(u16, Value)>>>,
}

async fn record(
    State(fake): State<Fake>,
    uri: Uri,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    fake.seen.lock().unwrap().push(Seen {
        path: uri.path().to_owned(),
        query,
        authorization: headers
            .get(header::AUTHORIZATION)
            .map(|value| value.to_str().unwrap().to_owned()),
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    });
    let answer = fake.answer.lock().unwrap().take();
    match answer {
        Some((status, body)) => (
            StatusCode::from_u16(status).unwrap(),
            [(header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        )
            .into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

async fn serve() -> (Fake, Url) {
    let fake = Fake::default();
    let app = Router::new()
        .route("/agent/v1/register", post(record))
        .route("/agent/v1/assignments", get(record))
        .route("/agent/v1/observations", post(record))
        .route("/agent/v1/probe-tests/{id}/result", post(record))
        .route("/agent/v1/deregister", post(record))
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, Url::parse(&format!("http://{address}")).unwrap())
}

fn client(base: Url) -> HttpControlPlane {
    HttpControlPlane::new(
        base,
        AgentToken::parse(&SecretString::from(TOKEN)).unwrap(),
        Duration::from_secs(5),
    )
    .unwrap()
}

fn problem(status: u16, code: &str) -> Value {
    problem_with(status, code, "detail from the server")
}

fn problem_with(status: u16, code: &str, detail: &str) -> Value {
    serde_json::to_value(Problem::new(status, code, detail)).unwrap()
}

fn registration() -> RegisterRequest {
    RegisterRequest {
        name: "agent-1".to_owned(),
        agent_version: "0.1.0".to_owned(),
        protocol_version: 1,
        capabilities: Capabilities {
            source_kinds: vec!["static".to_owned()],
            credential_kinds: vec!["static".to_owned()],
            formats: vec!["hls".to_owned()],
        },
    }
}

#[tokio::test]
async fn each_call_sends_the_bearer_token_and_its_message() {
    let (fake, base) = serve().await;
    let plane = client(base);

    *fake.answer.lock().unwrap() = Some((
        200,
        json!({
            "agent_id": Uuid::from_u128(0xa1),
            "region": "home",
            "protocol_version": 1,
            "server_time": "2027-01-15T08:00:00Z",
            "liveness_timeout": "PT15S",
        }),
    ));
    let registered = plane.register(&registration()).await.unwrap();
    assert_eq!(registered.region, "home");
    assert_eq!(registered.liveness_timeout, SignedDuration::from_secs(15));

    *fake.answer.lock().unwrap() = Some((
        200,
        json!({ "version": "v9", "server_time": "2027-01-15T08:00:01Z" }),
    ));
    let answer = plane
        .assignments(&PollQuery {
            agent_id: Uuid::from_u128(0xa1),
            version: Some("v 8&x".to_owned()),
            clock_offset_ms: Some(-250),
            timeout: Duration::from_secs(5),
        })
        .await
        .unwrap();
    assert_eq!(answer.version, "v9");
    assert!(answer.assignments.is_none());

    *fake.answer.lock().unwrap() = Some((200, json!({ "stored": [Uuid::from_u128(7)] })));
    let batch = ObservationBatch {
        agent_id: Uuid::from_u128(0xa1),
        batch_id: Uuid::from_u128(0xb1),
        reports: Vec::new(),
    };
    let receipt = plane.observations(&batch).await.unwrap();
    assert_eq!(receipt.stored, [Uuid::from_u128(7)]);

    let result = ProbeTestResult {
        started_at: Timestamp::constant(1_800_000_000, 0),
        requests: Vec::new(),
        outcome: ProbeTestOutcome::Failed(stonefly_protocol::Failure {
            kind: stonefly_protocol::FailureKind::Timeout,
            status: None,
            detail: "no answer".to_owned(),
        }),
    };
    plane
        .probe_test_result(Uuid::from_u128(0xa1), Uuid::from_u128(0x7e57), &result)
        .await
        .unwrap();
    plane
        .deregister(&DeregisterRequest {
            agent_id: Uuid::from_u128(0xa1),
        })
        .await
        .unwrap();

    let seen = fake.seen.lock().unwrap().clone();
    let paths: Vec<&str> = seen.iter().map(|seen| seen.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/agent/v1/register",
            "/agent/v1/assignments",
            "/agent/v1/observations",
            "/agent/v1/probe-tests/00000000-0000-0000-0000-000000007e57/result",
            "/agent/v1/deregister",
        ]
    );
    for call in &seen {
        assert_eq!(
            call.authorization.as_deref(),
            Some(format!("Bearer {TOKEN}").as_str())
        );
    }
    assert_eq!(seen[0].body["capabilities"]["formats"], json!(["hls"]));
    assert_eq!(
        seen[1].query.as_deref(),
        Some("agent_id=00000000-0000-0000-0000-0000000000a1&version=v+8%26x&clock_offset_ms=-250")
    );
    assert_eq!(seen[2].body["batch_id"], json!(Uuid::from_u128(0xb1)));
    assert_eq!(
        seen[3].query.as_deref(),
        Some("agent_id=00000000-0000-0000-0000-0000000000a1")
    );
    assert_eq!(seen[3].body["outcome"]["failed"]["kind"], json!("timeout"));
    assert_eq!(seen[4].body, json!({ "agent_id": Uuid::from_u128(0xa1) }));
}

#[tokio::test]
async fn refusals_read_as_what_the_agent_must_do() {
    let (fake, base) = serve().await;
    let plane = client(base);
    let batch = ObservationBatch {
        agent_id: Uuid::from_u128(0xa1),
        batch_id: Uuid::from_u128(0xb2),
        reports: Vec::new(),
    };

    let stale = StaleGeneration::new(
        vec![FencedEndpoint {
            endpoint_id: Uuid::from_u128(5),
            current_generation: Some(9),
        }],
        BatchReceipt {
            stored: vec![Uuid::from_u128(6)],
            ..BatchReceipt::default()
        },
    );
    *fake.answer.lock().unwrap() = Some((409, serde_json::to_value(&stale).unwrap()));
    let ControlError::StaleGeneration(fenced) = plane.observations(&batch).await.unwrap_err()
    else {
        panic!("not fenced");
    };
    assert_eq!(*fenced, stale);

    let cases = [
        (401, problem(401, "unauthenticated")),
        (404, problem(404, "unknown_agent")),
        (413, problem(413, "payload_too_large")),
        (422, problem(422, "invalid_report")),
        (503, problem(503, "unavailable")),
    ];
    let mut errors = Vec::new();
    for (status, body) in cases {
        *fake.answer.lock().unwrap() = Some((status, body));
        errors.push(plane.observations(&batch).await.unwrap_err());
    }
    assert_eq!(errors[0], ControlError::Unauthenticated);
    assert_eq!(errors[1], ControlError::UnknownAgent);
    assert_eq!(
        errors[2],
        ControlError::TooLarge("detail from the server".to_owned())
    );
    assert_eq!(
        errors[3],
        ControlError::Refused {
            status: 422,
            code: "invalid_report".to_owned(),
            detail: "detail from the server".to_owned(),
        }
    );
    assert!(matches!(errors[4], ControlError::Unavailable(_)));
    for error in &errors {
        assert!(!error.to_string().contains(&TOKEN[4..]), "{error}");
    }
}

#[tokio::test]
async fn a_redirect_is_never_followed_and_refuses_the_call() {
    // A 302 turns POST /observations into a GET elsewhere, whose answer would read as a
    // receipt for a batch never stored; a 307 would post the batch, token and all, wherever
    // the Location says. The control plane's URL is configured: a redirect means it is wrong.
    let moved = Arc::new(Mutex::new(Vec::<String>::new()));
    let statuses = Arc::new(Mutex::new(vec![302_u16, 307]));
    let app = Router::new()
        .route(
            "/agent/v1/observations",
            post({
                let statuses = statuses.clone();
                move || async move {
                    let status = statuses.lock().unwrap().remove(0);
                    (
                        StatusCode::from_u16(status).unwrap(),
                        [(header::LOCATION, "/agent/v1/moved")],
                    )
                }
            }),
        )
        .route(
            "/agent/v1/moved",
            get({
                let moved = moved.clone();
                move || async move {
                    moved.lock().unwrap().push("GET".to_owned());
                    json!({ "stored": [Uuid::from_u128(7)] }).to_string()
                }
            })
            .post({
                let moved = moved.clone();
                move || async move {
                    moved.lock().unwrap().push("POST".to_owned());
                    json!({ "stored": [Uuid::from_u128(7)] }).to_string()
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let batch = ObservationBatch {
        agent_id: Uuid::from_u128(0xa1),
        batch_id: Uuid::from_u128(0xb3),
        reports: Vec::new(),
    };
    let plane = client(Url::parse(&format!("http://{address}")).unwrap());
    for expected in [302, 307] {
        let error = plane.observations(&batch).await.unwrap_err();
        let ControlError::Refused { status, detail, .. } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(*status, expected, "{error:?}");
        assert!(detail.contains("redirect"), "{detail}");
    }
    assert!(
        moved.lock().unwrap().is_empty(),
        "{:?}",
        moved.lock().unwrap()
    );
}

#[tokio::test]
async fn an_unreachable_control_plane_is_unavailable_and_never_shows_the_token() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let plane = client(Url::parse(&format!("http://{address}")).unwrap());
    let error = plane.register(&registration()).await.unwrap_err();
    let ControlError::Unavailable(detail) = &error else {
        panic!("{error:?}");
    };
    assert!(!detail.contains(&TOKEN[4..]), "{detail}");
    assert!(!format!("{plane:?}").contains(&TOKEN[4..]));
}

#[tokio::test]
async fn a_poll_held_then_refused_401_reads_as_any_other_401() {
    // The server checks the agent's standing at each recheck of a held poll and answers 401
    // once the token is revoked: after the hold, not at once.
    let app = Router::new().route(
        "/agent/v1/assignments",
        get(|| async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            (
                StatusCode::UNAUTHORIZED,
                [(header::CONTENT_TYPE, "application/json")],
                problem(401, "unauthenticated").to_string(),
            )
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let plane = client(Url::parse(&format!("http://{address}")).unwrap());
    let error = plane
        .assignments(&PollQuery {
            agent_id: Uuid::from_u128(0xa1),
            version: Some("v1".to_owned()),
            clock_offset_ms: None,
            timeout: Duration::from_secs(5),
        })
        .await
        .unwrap_err();
    assert_eq!(error, ControlError::Unauthenticated);
}

#[tokio::test]
async fn a_poll_waits_as_long_as_its_query_allows() {
    // The link sets each poll's timeout from the liveness timeout the server stated: a poll
    // held within it is answered, one held past it fails and is retried.
    let app = Router::new().route(
        "/agent/v1/assignments",
        get(|| async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            json!({ "version": "v1", "server_time": "2027-01-15T08:00:01Z" }).to_string()
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let plane = client(Url::parse(&format!("http://{address}")).unwrap());
    let query = |timeout| PollQuery {
        agent_id: Uuid::from_u128(0xa1),
        version: None,
        clock_offset_ms: None,
        timeout,
    };
    let answered = plane.assignments(&query(Duration::from_secs(3))).await;
    assert_eq!(answered.unwrap().version, "v1");
    let started = std::time::Instant::now();
    let error = plane
        .assignments(&query(Duration::from_millis(100)))
        .await
        .unwrap_err();
    assert!(matches!(error, ControlError::Unavailable(_)), "{error:?}");
    assert!(started.elapsed() < Duration::from_millis(350), "{error:?}");
}

#[tokio::test]
async fn an_opaque_version_with_a_plus_comes_back_to_the_server_as_it_was() {
    // The server's version may carry `+` (the digest of withheld credentials). In a query a
    // bare `+` decodes as a space, so it must go as %2B.
    let (fake, base) = serve().await;
    let plane = client(base);
    *fake.answer.lock().unwrap() = Some((
        200,
        json!({ "version": "v13+9f3a", "server_time": "2027-01-15T08:00:01Z" }),
    ));
    plane
        .assignments(&PollQuery {
            agent_id: Uuid::from_u128(0xa1),
            version: Some("v12+9f3a".to_owned()),
            clock_offset_ms: None,
            timeout: Duration::from_secs(5),
        })
        .await
        .unwrap();
    let query = fake.seen.lock().unwrap()[0].query.clone().unwrap();
    assert!(query.contains("version=v12%2B9f3a"), "{query}");
    let decoded: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    assert!(
        decoded.contains(&("version".to_owned(), "v12+9f3a".to_owned())),
        "{decoded:?}"
    );
}

#[tokio::test]
async fn a_503_from_ingestion_is_retried_under_the_same_batch_id_with_backoff() {
    // Ingestion answers 503 while its connections are taken, when a status change
    // transaction is cut at its time bound, and during a rollout that brings a newer memory
    // format: each time nothing of the batch was stored, so it goes again as it was.
    let posts: Arc<Mutex<Vec<(std::time::Instant, Value)>>> = Arc::default();
    let app = Router::new()
        .route(
            "/agent/v1/register",
            post(|| async {
                json!({
                    "agent_id": Uuid::from_u128(0xa1),
                    "region": "home",
                    "protocol_version": 1,
                    "server_time": Timestamp::now(),
                    "liveness_timeout": "PT15S",
                })
                .to_string()
            }),
        )
        .route(
            "/agent/v1/observations",
            post({
                let posts = posts.clone();
                move |body: Bytes| async move {
                    let batch: Value = serde_json::from_slice(&body).unwrap();
                    let attempt = {
                        let mut posts = posts.lock().unwrap();
                        posts.push((std::time::Instant::now(), batch.clone()));
                        posts.len()
                    };
                    let detail = match attempt {
                        1 => "ingestion's connections are all taken: try again",
                        2 => "a status change took longer than its bound: try again",
                        3 => "the endpoint's memory has a newer format: try again",
                        _ => {
                            let endpoints: Vec<Value> = batch["reports"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|report| report["endpoint_id"].clone())
                                .collect();
                            return (
                                StatusCode::OK,
                                [(header::CONTENT_TYPE, "application/json")],
                                json!({ "stored": endpoints }).to_string(),
                            );
                        }
                    };
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [(header::CONTENT_TYPE, "application/json")],
                        problem_with(503, "unavailable", detail).to_string(),
                    )
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let link = Arc::new(Link::new(
        Arc::new(client(Url::parse(&format!("http://{address}")).unwrap())),
        Arc::new(SystemClock),
        registration(),
        ClockOffset::default(),
    ));
    let (sink, receiver) = ObservationSink::channel(100);
    let (events, _events) = mpsc::unbounded_channel();
    let settings = UploaderSettings {
        flush_after: Duration::from_millis(10),
        retry_min: Duration::from_millis(100),
        retry_max: Duration::from_millis(800),
        ..UploaderSettings::default()
    };
    let uploader = Uploader::new(link, events, settings);
    let stop = CancellationToken::new();
    let task = tokio::spawn(uploader.clone().run(receiver, stop.clone()));
    assert!(sink.emit(Observed {
        endpoint_id: Uuid::from_u128(0xe1),
        generation: 3,
        item: Item::Sample(Sample {
            rendition: "360p/index.m3u8".to_owned(),
            sequence: 7,
            started_at: Timestamp::now(),
            segment_duration: SignedDuration::from_secs(4),
            outcome: SampleOutcome::Downloaded {
                time_to_first_byte: SignedDuration::from_millis(40),
                total: SignedDuration::from_millis(300),
                bytes: 500_000,
            },
            request: None,
        }),
        clock_offset: None,
    }));
    let started = std::time::Instant::now();
    while posts.lock().unwrap().len() < 4 && started.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    stop.cancel();
    task.await.unwrap();

    let posts = posts.lock().unwrap().clone();
    assert_eq!(posts.len(), 4, "three 503s, then stored");
    let ids: Vec<&Value> = posts.iter().map(|(_, batch)| &batch["batch_id"]).collect();
    assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
    // The waits back off: each at least half its step, the steps doubling from 100 ms.
    let waits: Vec<Duration> = posts.windows(2).map(|pair| pair[1].0 - pair[0].0).collect();
    for (wait, step) in waits.iter().zip([100, 200, 400]) {
        let step = Duration::from_millis(step);
        assert!(*wait >= step / 2 && *wait <= step * 3, "{waits:?}");
    }
    let stats = uploader.stats();
    assert_eq!((stats.delivered, stats.dropped), (1, 0), "{stats:?}");
}
