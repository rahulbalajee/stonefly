//! Credentials (plan task 1.2.2): they reach the server, stay on their origin, and no secret
//! value appears in any record, failure, error or request, however the fetch ends.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use jiff::Timestamp;
use secrecy::SecretString;
use stonefly_domain::probe::FailureKind;
use stonefly_infra_http::{
    CredentialError, CredentialKind, CredentialScheme, CredentialSpec, Fetch, FetchRequest,
    OutgoingRequest, Redaction, RequestKind, StaticCredentials,
};
use url::Url;

use crate::support::{FakeResolver, failure, fetcher, kind, named, no_dns, playlist, serve, url};

const SECRETS: [&str; 4] = [
    "hdr-s3cret-value",
    "qry-s3cret-value",
    "cke-s3cret-value",
    "brr-s3cret-value",
];

fn static_credentials() -> StaticCredentials {
    StaticCredentials::new()
        .header("X-Origin-Token", SecretString::from(SECRETS[0]))
        .and_then(|c| c.query("token", SecretString::from(SECRETS[1])))
        .and_then(|c| c.cookie("session", SecretString::from(SECRETS[2])))
        .and_then(|c| c.bearer(SecretString::from(SECRETS[3])))
        .unwrap()
}

fn credentials() -> Arc<dyn CredentialScheme> {
    CredentialSpec::Static(static_credentials()).into_scheme()
}

/// What the server saw of one request.
#[derive(Debug, Clone)]
struct Seen {
    path: String,
    query: String,
    headers: HeaderMap,
}

impl Seen {
    fn carries_credentials(&self) -> [bool; 4] {
        [
            self.headers
                .get("x-origin-token")
                .is_some_and(|v| v == SECRETS[0]),
            self.query
                .split('&')
                .any(|pair| pair == format!("token={}", SECRETS[1])),
            self.headers
                .get(header::COOKIE)
                .is_some_and(|v| v == format!("session={}", SECRETS[2]).as_str()),
            self.headers
                .get(header::AUTHORIZATION)
                .is_some_and(|v| v == format!("Bearer {}", SECRETS[3]).as_str()),
        ]
    }
}

type Log = Arc<Mutex<Vec<Seen>>>;

/// A server that logs every request and answers by path: `/redirect?to=...` redirects,
/// `/status/403` fails, `/hang` never answers, anything else is a playlist.
async fn logging_server() -> (SocketAddr, Log) {
    let log: Log = Arc::default();
    let router = Router::new()
        .fallback(|State(log): State<Log>, request: Request| async move {
            let uri = request.uri().clone();
            log.lock().unwrap().push(Seen {
                path: uri.path().to_owned(),
                query: uri.query().unwrap_or_default().to_owned(),
                headers: request.headers().clone(),
            });
            respond(uri.path(), uri.query().unwrap_or_default()).await
        })
        .with_state(Arc::clone(&log));
    (serve(router).await, log)
}

async fn respond(path: &str, query: &str) -> Response {
    match path {
        "/status/403" => (StatusCode::FORBIDDEN, "no").into_response(),
        "/hang" => {
            tokio::time::sleep(Duration::from_secs(10)).await;
            "late".into_response()
        }
        "/redirect" => {
            let to = url::form_urlencoded::parse(query.as_bytes())
                .find(|(name, _)| name == "to")
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default();
            (StatusCode::FOUND, [(header::LOCATION, to)]).into_response()
        }
        // Echoes the query token back in a redirect, as some CDNs do.
        "/echo" => (
            StatusCode::FOUND,
            [(header::LOCATION, format!("/landing?{query}&r=1"))],
        )
            .into_response(),
        // The same, to an address the policy refuses, so the URL ends up in a failure too.
        "/echo-blocked" => (
            StatusCode::FOUND,
            [(
                header::LOCATION,
                format!("http://169.254.169.254/landing?{query}"),
            )],
        )
            .into_response(),
        _ => "#EXTM3U\n".into_response(),
    }
}

fn redirect_to(base: &Url, to: &Url) -> Url {
    let mut url = base.join("/redirect").unwrap();
    url.query_pairs_mut().append_pair("to", to.as_str());
    url
}

fn assert_no_secret(fetch: &Fetch, request: &FetchRequest) {
    let mut shown = format!("{fetch:?}\n{request:?}\n{:?}", static_credentials());
    if let Err(failure) = &fetch.outcome {
        shown.push_str(&format!("\n{failure}\n{failure:?}"));
    }
    for secret in SECRETS {
        assert!(!shown.contains(secret), "{secret} leaked:\n{shown}");
    }
}

#[tokio::test]
async fn static_credentials_reach_the_server() {
    let (server, log) = logging_server().await;
    let request = playlist(url(server, "/live.m3u8")).credentials(credentials());
    let fetch = fetcher(&no_dns()).fetch(&request).await;
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    let seen = log.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].carries_credentials(), [true; 4], "{seen:?}");
    assert_no_secret(&fetch, &request);
}

#[tokio::test]
async fn no_secret_value_appears_in_records_failures_or_errors() {
    let (server, _log) = logging_server().await;
    let base = url(server, "/");
    let keep = Redaction::new().keep_query_values();
    let cases = [
        // Success, with query values kept: the credential's own parameter stays redacted.
        playlist(url(server, "/live.m3u8")).redaction(keep.clone()),
        // An error status.
        playlist(url(server, "/status/403")),
        // A same-origin redirect that echoes the query token back in its Location.
        playlist(url(server, "/echo")).redaction(keep.clone()),
        // A redirect the policy refuses.
        playlist(redirect_to(
            &base,
            &Url::parse("http://169.254.169.254/").unwrap(),
        )),
        // A timeout.
        FetchRequest::new(
            url(server, "/hang"),
            RequestKind::Playlist,
            Duration::from_millis(200),
        )
        .unwrap(),
        // A network failure.
        playlist(url(crate::support::closed_port(), "/live.m3u8")),
    ];
    let fetcher = fetcher(&no_dns());
    for case in cases {
        let request = case.credentials(credentials());
        let fetch = fetcher.fetch(&request).await;
        assert_no_secret(&fetch, &request);
    }
}

/// Every way a request and its fetch can be shown, Debug and Display, of every public type
/// that holds a URL.
fn every_shown_form(request: &FetchRequest, fetch: &Fetch) -> Vec<String> {
    let mut outgoing = OutgoingRequest::new(request.url().clone(), Timestamp::UNIX_EPOCH);
    let mut shown = vec![format!("{request:?}"), format!("{outgoing:?}")];
    credentials().apply(&mut outgoing).unwrap();
    shown.extend([
        format!("{outgoing:?}"),
        format!("{fetch:?}"),
        format!("{:?}", fetch.record),
        format!("{:?}", fetch.record.url),
        fetch.record.url.to_string(),
    ]);
    for redirect in &fetch.record.redirects {
        shown.extend([format!("{redirect:?}"), redirect.to.to_string()]);
    }
    if let Err(failure) = &fetch.outcome {
        shown.extend([format!("{failure:?}"), failure.to_string()]);
    }
    shown
}

#[tokio::test]
async fn every_shown_url_hides_the_query_names_the_scheme_declares() {
    // The stored URL still holds an old value of the scheme's query credential, and the
    // endpoint keeps query values. The scheme replaces the old value on the wire; nothing
    // that shows the request or its fetch may show it, whichever order the request was
    // built in, because they all take the secret names from one place.
    const STALE: &str = "stale-qry-s3cret";
    let (server, _log) = logging_server().await;
    let keep = Redaction::new().keep_query_values();
    let fetcher = fetcher(&no_dns());
    for path in ["/echo", "/echo-blocked"] {
        let target = url(server, &format!("{path}?rendition=720p&token={STALE}"));
        for request in [
            playlist(target.clone())
                .redaction(keep.clone())
                .credentials(credentials()),
            playlist(target.clone())
                .credentials(credentials())
                .redaction(keep.clone()),
        ] {
            let fetch = fetcher.fetch(&request).await;
            assert!(!fetch.record.redirects.is_empty(), "{fetch:?}");
            let shown = every_shown_form(&request, &fetch);
            for text in &shown {
                for secret in SECRETS.iter().chain([&STALE]) {
                    assert!(!text.contains(secret), "{secret} leaked: {text}");
                }
            }
            // The opt-in still holds for the parameters the scheme does not own.
            assert!(
                shown[0].contains("rendition=720p&token=REDACTED"),
                "{shown:?}"
            );
        }
    }
}

#[tokio::test]
async fn credentials_are_dropped_on_a_cross_origin_redirect() {
    let (server, log) = logging_server().await;
    let resolver = Arc::new(
        FakeResolver::default()
            .host("a.test", &["127.0.0.1"])
            .host("b.test", &["127.0.0.1"]),
    );
    let fetcher = fetcher(&resolver);
    let a = named("a.test", server, "/");
    let b = named("b.test", server, "/");
    // a.test -> b.test (another origin) -> back to a.test: once the chain has left the
    // origin, nothing is sent again, as a browser would not re-add Authorization either.
    let back_home = a.join("/home.m3u8").unwrap();
    let request =
        playlist(redirect_to(&a, &redirect_to(&b, &back_home))).credentials(credentials());
    let fetch = fetcher.fetch(&request).await;
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    let seen = log.lock().unwrap().clone();
    let hosts: Vec<(String, [bool; 4])> = seen
        .iter()
        .map(|s| {
            let host = s.headers[header::HOST].to_str().unwrap().to_owned();
            (format!("{host}{}", s.path), s.carries_credentials())
        })
        .collect();
    let port = server.port();
    assert_eq!(
        hosts,
        [
            (format!("a.test:{port}/redirect"), [true; 4]),
            (format!("b.test:{port}/redirect"), [false; 4]),
            (format!("a.test:{port}/home.m3u8"), [false; 4]),
        ]
    );
    for s in &seen[1..] {
        assert!(s.headers.get(header::AUTHORIZATION).is_none());
        assert!(s.headers.get(header::COOKIE).is_none());
        assert!(!s.query.contains("token"), "{s:?}");
    }
    assert_no_secret(&fetch, &request);
}

#[tokio::test]
async fn a_query_credential_replaces_a_stale_one_after_a_semicolon() {
    let (server, log) = logging_server().await;
    let request =
        playlist(url(server, "/live.m3u8?rendition=720p;token=stale")).credentials(credentials());
    let fetch = fetcher(&no_dns()).fetch(&request).await;
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    let seen = log.lock().unwrap().clone();
    assert_eq!(
        seen[0].query,
        format!("rendition=720p;token={}", SECRETS[1]),
        "one token, the scheme's, in the stale one's place"
    );
}

/// A scheme written without care: it sets one header, which may be one the fetcher owns, and
/// either passes the setter's refusal on or ignores it.
#[derive(Debug)]
struct Overreaching {
    name: HeaderName,
    value: &'static str,
    ignores_refusals: bool,
}

impl CredentialScheme for Overreaching {
    fn kind(&self) -> CredentialKind {
        CredentialKind::Static
    }

    fn apply(&self, request: &mut OutgoingRequest) -> Result<(), CredentialError> {
        let set = request.set_header(self.name.clone(), HeaderValue::from_static(self.value));
        if self.ignores_refusals { Ok(()) } else { set }
    }

    fn secret_query_names(&self) -> Vec<String> {
        Vec::new()
    }
}

#[tokio::test]
async fn no_scheme_can_set_a_header_the_fetcher_owns() {
    let (server, log) = logging_server().await;
    let fetcher = fetcher(&no_dns());
    for (name, value) in [
        // Host would re-point the request after its URL and address were checked.
        (header::HOST, "internal.example.com"),
        // The body caps rely on the decompression the fetcher negotiates.
        (header::ACCEPT_ENCODING, "identity"),
        // Cookies go through their own setter, which holds them to RFC 6265.
        (header::COOKIE, "a=b; injected=c"),
        (header::PROXY_AUTHORIZATION, "Basic czNjcmV0"),
        // Some CDNs and origins route by these, so they could send the request, and the
        // credential on it, to another site or path than its URL names.
        (
            HeaderName::from_static("x-forwarded-host"),
            "internal.example.com",
        ),
        (HeaderName::from_static("x-http-method-override"), "DELETE"),
    ] {
        for ignores_refusals in [false, true] {
            let scheme = Arc::new(Overreaching {
                name: name.clone(),
                value,
                ignores_refusals,
            });
            let request = playlist(url(server, "/live.m3u8")).credentials(scheme);
            let fetch = fetcher.fetch(&request).await;
            assert_eq!(kind(&fetch), FailureKind::Blocked, "{name}: {fetch:?}");
            let shown = failure(&fetch).to_string();
            assert!(
                shown.contains(&format!("the header {name} is managed by the fetcher"))
                    && !shown.contains(value),
                "{shown}"
            );
        }
    }
    assert!(log.lock().unwrap().is_empty(), "nothing may be sent");
}

/// Sets a query parameter it does not declare, so redaction would not know to hide it.
#[derive(Debug)]
struct Undeclared;

impl CredentialScheme for Undeclared {
    fn kind(&self) -> CredentialKind {
        CredentialKind::Static
    }

    fn apply(&self, request: &mut OutgoingRequest) -> Result<(), CredentialError> {
        request.set_query_param("sig", "undeclared-s3cret")
    }

    fn secret_query_names(&self) -> Vec<String> {
        Vec::new()
    }
}

#[tokio::test]
async fn a_scheme_must_declare_the_query_parameters_it_sets() {
    let (server, log) = logging_server().await;
    // The endpoint keeps query values and the server echoes the query back in a redirect:
    // only the declaration would keep the value out of the record.
    let request = playlist(url(server, "/echo"))
        .redaction(Redaction::new().keep_query_values())
        .credentials(Arc::new(Undeclared));
    let fetch = fetcher(&no_dns()).fetch(&request).await;
    assert_eq!(kind(&fetch), FailureKind::Blocked, "{fetch:?}");
    let shown = format!("{fetch:?} {}", failure(&fetch));
    assert!(
        shown.contains("query parameter sig") && !shown.contains("undeclared-s3cret"),
        "{shown}"
    );
    assert!(log.lock().unwrap().is_empty(), "nothing may be sent");
}

#[tokio::test]
async fn credentials_follow_a_same_origin_redirect() {
    let (server, log) = logging_server().await;
    let base = url(server, "/");
    let request =
        playlist(redirect_to(&base, &base.join("/live.m3u8").unwrap())).credentials(credentials());
    let fetch = fetcher(&no_dns()).fetch(&request).await;
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    let seen = log.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].path, "/live.m3u8");
    assert_eq!(seen[1].carries_credentials(), [true; 4], "{seen:?}");
}

/// A scheme of another kind, written without care: its `Debug` is derived over the raw token.
#[derive(Debug)]
struct Careless {
    token: String,
}

impl CredentialScheme for Careless {
    fn kind(&self) -> CredentialKind {
        CredentialKind::Static
    }

    fn apply(&self, request: &mut OutgoingRequest) -> Result<(), CredentialError> {
        let value = HeaderValue::from_str(&self.token)
            .map_err(|_| CredentialError::Value("header x-careless".to_owned()))?;
        request.set_header(HeaderName::from_static("x-careless"), value)
    }

    fn secret_query_names(&self) -> Vec<String> {
        Vec::new()
    }
}

#[tokio::test]
async fn a_request_shows_its_scheme_by_kind_and_never_formats_it() {
    // Whatever a scheme's own Debug would print, a request and its fetch show the kind only.
    const TOKEN: &str = "careless-s3cret";
    let (server, log) = logging_server().await;
    let scheme = Arc::new(Careless {
        token: TOKEN.to_owned(),
    });
    let request = playlist(url(server, "/live.m3u8")).credentials(scheme);
    let fetch = fetcher(&no_dns()).fetch(&request).await;
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    assert_eq!(log.lock().unwrap()[0].headers["x-careless"], TOKEN);
    let shown = every_shown_form(&request, &fetch);
    assert!(
        shown[0].contains("credentials: Some(Static)"),
        "{}",
        shown[0]
    );
    for text in &shown {
        assert!(!text.contains(TOKEN), "{TOKEN} leaked: {text}");
    }
    let without = playlist(url(server, "/live.m3u8"));
    assert!(
        format!("{without:?}").contains("credentials: None"),
        "{without:?}"
    );
}

/// Writes its token where a name belongs, as a scheme that builds `name=value` itself might.
struct Misplaced;

const MISPLACED: &str = "misplaced-s3cret";

impl CredentialScheme for Misplaced {
    fn kind(&self) -> CredentialKind {
        CredentialKind::Static
    }

    fn apply(&self, request: &mut OutgoingRequest) -> Result<(), CredentialError> {
        request.set_cookie(&format!("session={MISPLACED}"), "")
    }

    fn secret_query_names(&self) -> Vec<String> {
        Vec::new()
    }
}

#[tokio::test]
async fn a_refusal_never_quotes_the_name_it_refused() {
    // A name that fails its grammar may be anything, a value included, and a refused setter
    // keeps nothing to scrub: the failure says what kind of name was refused, not its text.
    let (server, log) = logging_server().await;
    let request = playlist(url(server, "/live.m3u8")).credentials(Arc::new(Misplaced));
    let fetch = fetcher(&no_dns()).fetch(&request).await;
    assert_eq!(kind(&fetch), FailureKind::Blocked, "{fetch:?}");
    let shown = format!("{fetch:?} {}", failure(&fetch));
    assert!(
        shown.contains("cookie name") && !shown.contains(MISPLACED),
        "{shown}"
    );
    assert!(log.lock().unwrap().is_empty(), "nothing may be sent");
}

/// Writes its token into a query parameter's name, which records keep as written, and declares
/// that name, so only the name grammar stands in the way.
struct NamedAfterItsToken(String);

impl CredentialScheme for NamedAfterItsToken {
    fn kind(&self) -> CredentialKind {
        CredentialKind::Static
    }

    fn apply(&self, request: &mut OutgoingRequest) -> Result<(), CredentialError> {
        request.set_query_param(&self.0, "1")
    }

    fn secret_query_names(&self) -> Vec<String> {
        vec![self.0.clone()]
    }
}

#[tokio::test]
async fn no_scheme_can_put_a_value_in_a_query_parameter_name() {
    // The endpoint keeps query values, so the name is all a record would need to show it.
    let (server, log) = logging_server().await;
    let fetcher = fetcher(&no_dns());
    let jwt = format!(
        "eyJ{}.{}.{}",
        "a".repeat(12),
        "b".repeat(12),
        "c".repeat(12)
    );
    for name in [
        format!("sig={MISPLACED}"),
        format!("a&sig={MISPLACED}"),
        format!("{MISPLACED}#"),
        format!("{MISPLACED}\n"),
        jwt.clone(),
    ] {
        let request = playlist(url(server, "/live.m3u8"))
            .redaction(Redaction::new().keep_query_values())
            .credentials(Arc::new(NamedAfterItsToken(name)));
        let fetch = fetcher.fetch(&request).await;
        assert_eq!(kind(&fetch), FailureKind::Blocked, "{fetch:?}");
        let shown = format!("{fetch:?} {}", failure(&fetch));
        assert!(
            shown.contains("query parameter name")
                && !shown.contains(MISPLACED)
                && !shown.contains("eyJ"),
            "{shown}"
        );
    }
    assert!(log.lock().unwrap().is_empty(), "nothing may be sent");
}
