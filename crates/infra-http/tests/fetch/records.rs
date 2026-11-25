//! What a fetch records: timings, the server's address, cache headers, redacted URLs, and the
//! record kept on an error status. Connections are reused like a player's.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderName, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use stonefly_domain::probe::FailureKind;
use stonefly_infra_http::{
    CredentialError, CredentialKind, CredentialScheme, CredentialSpec, Fetcher, HostResolver,
    OutgoingRequest, Redaction, StaticCredentials,
};
use stonefly_testkit::FixedClock;

use crate::support::{
    FakeResolver, failure, fetcher, kind, loopback_policy, named, no_dns, playlist, serve,
    short_limits, url,
};

const JWT: &str =
    "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJzeW50aGV0aWMifQ.c3ludGhldGljLXNpZ25hdHVyZQ";

const PLAYLIST: &str = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n";

fn cache_headers() -> [(HeaderName, &'static str); 7] {
    [
        (header::AGE, "3"),
        (header::CACHE_CONTROL, "max-age=1"),
        (header::VIA, "1.1 edge.example.com"),
        (HeaderName::from_static("x-cache"), "Hit from cloudfront"),
        (
            HeaderName::from_static("x-amzn-mediapackage-endpoint-id"),
            "synthetic",
        ),
        (header::SET_COOKIE, "edge-session=should-not-be-recorded"),
        (HeaderName::from_static("x-internal-debug"), "not-recorded"),
    ]
}

#[tokio::test]
async fn timings_server_ip_and_cache_headers_are_recorded() {
    let server = serve(Router::new().route(
        "/live.m3u8",
        get(|| async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            (cache_headers(), PLAYLIST)
        }),
    ))
    .await;
    let before = Timestamp::now();
    let fetch = fetcher(&no_dns())
        .fetch(&playlist(url(server, "/live.m3u8")))
        .await;
    let after = Timestamp::now();
    assert_eq!(
        fetch.outcome.as_deref(),
        Ok(PLAYLIST.as_bytes()),
        "{fetch:?}"
    );
    let record = &fetch.record;
    assert!(before <= record.started_at && record.started_at <= after);
    assert_eq!(record.url.as_str(), url(server, "/live.m3u8").as_str());
    let response = record.response.as_ref().unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.server_ip, Some(server.ip()));
    assert_eq!(response.bytes, PLAYLIST.len() as u64);
    assert!(response.time_to_first_byte >= SignedDuration::from_millis(100));
    assert!(record.elapsed >= response.time_to_first_byte);
    assert!(record.elapsed < SignedDuration::from_secs(2));
    let names: Vec<&str> = response.headers.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "age",
            "cache-control",
            "via",
            "x-cache",
            "x-amzn-mediapackage-endpoint-id"
        ]
    );
}

/// Notes the time each request was signed at.
#[derive(Debug, Default)]
struct SigningTimes(Mutex<Vec<Timestamp>>);

impl CredentialScheme for SigningTimes {
    fn kind(&self) -> CredentialKind {
        CredentialKind::Static
    }

    fn apply(&self, request: &mut OutgoingRequest) -> Result<(), CredentialError> {
        self.0.lock().unwrap().push(request.at());
        Ok(())
    }

    fn secret_query_names(&self) -> Vec<String> {
        Vec::new()
    }
}

#[tokio::test]
async fn wall_clock_times_come_from_the_injected_clock() {
    let server = serve(Router::new().route("/live.m3u8", get(|| async { PLAYLIST }))).await;
    let clock = Arc::new(FixedClock::default_start());
    let resolver: Arc<dyn HostResolver> = no_dns();
    let fetcher = Fetcher::builder(loopback_policy())
        .resolver(resolver)
        .limits(short_limits())
        .clock(clock.clone())
        .build()
        .unwrap();
    let signing = Arc::new(SigningTimes::default());
    let request = playlist(url(server, "/live.m3u8")).credentials(signing.clone());
    let fetch = fetcher.fetch(&request).await;
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    let start = Timestamp::constant(1_800_000_000, 0);
    assert_eq!(fetch.record.started_at, start);
    // A signing scheme sees the same time, so a signature's expiry follows the clock too.
    assert_eq!(*signing.0.lock().unwrap(), [start]);
    clock.advance(SignedDuration::from_secs(60));
    let later = fetcher.fetch(&request).await;
    assert_eq!(
        later.record.started_at,
        start + SignedDuration::from_secs(60)
    );
}

#[tokio::test]
async fn an_error_status_keeps_its_record() {
    let server = serve(Router::new().route(
        "/live.m3u8",
        get(|| async {
            (StatusCode::SERVICE_UNAVAILABLE, cache_headers(), "down").into_response()
        }),
    ))
    .await;
    let fetch = fetcher(&no_dns())
        .fetch(&playlist(url(server, "/live.m3u8")))
        .await;
    assert_eq!(kind(&fetch), FailureKind::HttpStatus(503));
    assert_eq!(failure(&fetch).to_string(), "HTTP 503: Service Unavailable");
    let response = fetch.record.response.unwrap();
    assert_eq!(response.server_ip, Some(server.ip()));
    assert_eq!(response.headers.len(), 5);
    assert_eq!(response.bytes, 0);
}

#[tokio::test]
async fn debug_output_shows_the_body_length_and_not_the_body() {
    // A media playlist lists tokenized segment URIs; Debug output ends up in logs.
    const BODY: &str = "#EXTM3U\nsegment_1.ts?token=s3gment-t0ken\n";
    let server = serve(Router::new().route("/live.m3u8", get(|| async { BODY }))).await;
    let fetch = fetcher(&no_dns())
        .fetch(&playlist(url(server, "/live.m3u8")))
        .await;
    assert_eq!(fetch.outcome.as_deref(), Ok(BODY.as_bytes()));
    let shown = format!("{fetch:?}");
    assert!(!shown.contains("s3gment-t0ken"), "{shown}");
    assert!(
        shown.contains(&format!("outcome: Ok(\"{} bytes\")", BODY.len())),
        "{shown}"
    );
}

#[tokio::test]
async fn connections_are_reused_like_a_player() {
    let server = serve(Router::new().route("/live.m3u8", get(|| async { PLAYLIST }))).await;
    let resolver = Arc::new(FakeResolver::default().host("origin.test", &["127.0.0.1"]));
    let fetcher = fetcher(&resolver);
    let request = playlist(named("origin.test", server, "/live.m3u8"));
    for _ in 0..3 {
        assert!(fetcher.fetch(&request).await.outcome.is_ok());
    }
    // One lookup: the second and third requests went over the pooled connection.
    assert_eq!(resolver.lookups(), 1);
}

#[tokio::test]
async fn path_parameters_and_a_bare_query_token_are_recorded_redacted() {
    let server = serve(Router::new().route("/{token}/live.m3u8", get(|| async { PLAYLIST }))).await;
    let request = playlist(url(
        server,
        "/hdntl=exp=1700000000~hmac=0123abcd/live.m3u8?s3cr3t-signature",
    ));
    let fetch = fetcher(&no_dns()).fetch(&request).await;
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    assert_eq!(
        fetch.record.url.as_str(),
        format!("http://{server}/hdntl=REDACTED=REDACTED~hmac=REDACTED/live.m3u8?REDACTED")
    );
    let shown = format!("{fetch:?} {request:?}");
    assert!(
        !shown.contains("0123abcd") && !shown.contains("s3cr3t"),
        "{shown}"
    );
}

#[tokio::test]
async fn urls_and_the_redirect_chain_are_recorded_redacted() {
    let server = serve(
        Router::new()
            .route(
                "/{job}/{token}/index.m3u8",
                get(|| async {
                    (
                        StatusCode::MOVED_PERMANENTLY,
                        [(
                            header::LOCATION,
                            format!("/edge/wmt:{JWT}/index.m3u8?sig=abc&r=1"),
                        )],
                    )
                }),
            )
            .route("/edge/{token}/index.m3u8", get(|| async { PLAYLIST })),
    )
    .await;
    let request = playlist(url(server, &format!("/job1/{JWT}/index.m3u8?token=t0k3n")));
    let fetch = fetcher(&no_dns()).fetch(&request).await;
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    let base = format!("http://{server}");
    assert_eq!(
        fetch.record.url.as_str(),
        format!("{base}/job1/REDACTED/index.m3u8?token=REDACTED")
    );
    assert_eq!(fetch.record.redirects.len(), 1);
    assert_eq!(fetch.record.redirects[0].status, 301);
    assert_eq!(
        fetch.record.redirects[0].to.as_str(),
        format!("{base}/edge/wmt:REDACTED/index.m3u8?sig=REDACTED&r=REDACTED")
    );
    let shown = format!("{fetch:?} {request:?}");
    assert!(!shown.contains(JWT) && !shown.contains("t0k3n"), "{shown}");
    // An endpoint that opted in keeps its query values, never its path tokens.
    let kept = fetcher(&no_dns())
        .fetch(
            &request
                .clone()
                .redaction(Redaction::new().keep_query_values()),
        )
        .await;
    assert_eq!(
        kept.record.redirects[0].to.as_str(),
        format!("{base}/edge/wmt:REDACTED/index.m3u8?sig=abc&r=1")
    );
}

#[tokio::test]
async fn the_url_after_redirects_is_kept_for_resolving_and_shown_nowhere() {
    // A session redirect that changes the path, as packagers do to pin a viewer session: the
    // body's relative URIs are relative to where it was served from, not to where we asked.
    let server = serve(
        Router::new()
            .route(
                "/entry/master.m3u8",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(
                            header::LOCATION,
                            "/session/abc/master.m3u8?sig=s3ss10n-s3cret",
                        )],
                    )
                }),
            )
            .route("/session/abc/master.m3u8", get(|| async { PLAYLIST }))
            .route(
                "/entry/gone.m3u8",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(header::LOCATION, "/session/gone.m3u8")],
                    )
                }),
            ),
    )
    .await;
    let base = format!("http://{server}");
    let credentials = CredentialSpec::Static(
        StaticCredentials::new()
            .query("token", SecretString::from("cr3dential-s3cret"))
            .unwrap(),
    )
    .into_scheme();
    let request = playlist(url(server, "/entry/master.m3u8#start")).credentials(credentials);
    let fetch = fetcher(&no_dns()).fetch(&request).await;
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    // Where the body came from, as the server wrote it, without what the scheme adds.
    assert_eq!(
        fetch.final_url().as_str(),
        format!("{base}/session/abc/master.m3u8?sig=s3ss10n-s3cret")
    );
    assert_eq!(
        fetch.final_url().join("720p/index.m3u8").unwrap().as_str(),
        format!("{base}/session/abc/720p/index.m3u8")
    );
    // The record keeps the URL asked for and the redirect, both redacted, and Debug shows
    // neither the final URL nor any secret in it.
    assert_eq!(
        fetch.record.url.as_str(),
        format!("{base}/entry/master.m3u8")
    );
    assert_eq!(
        fetch.record.redirects[0].to.as_str(),
        format!("{base}/session/abc/master.m3u8?sig=REDACTED")
    );
    let shown = format!("{fetch:?}");
    for secret in ["s3ss10n-s3cret", "cr3dential-s3cret"] {
        assert!(!shown.contains(secret), "{shown}");
    }

    // Without a redirect it is the URL asked for, without its fragment.
    let plain = fetcher(&no_dns())
        .fetch(&playlist(url(server, "/session/abc/master.m3u8#x")))
        .await;
    assert_eq!(
        plain.final_url().as_str(),
        format!("{base}/session/abc/master.m3u8")
    );
    // A failure after a redirect names the last URL requested.
    let failed = fetcher(&no_dns())
        .fetch(&playlist(url(server, "/entry/gone.m3u8")))
        .await;
    assert_eq!(kind(&failed), FailureKind::HttpStatus(404));
    assert_eq!(
        failed.final_url().as_str(),
        format!("{base}/session/gone.m3u8")
    );
}
