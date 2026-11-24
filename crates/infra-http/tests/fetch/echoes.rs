//! Servers echo what they receive: a CDN that reflects a header into `x-cache`, a redirect
//! that carries a token on in its Location, an error that quotes a host it could not find.
//! Nothing the fetch sent may come back into its record or its failure that way, written as
//! it was sent, under any percent-encoding or in another case.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use secrecy::SecretString;
use stonefly_infra_http::{
    CredentialScheme, CredentialSpec, Fetch, MAX_HEADER_VALUE, Redaction, StaticCredentials,
};
use url::Url;

use crate::support::{fetcher, no_dns, playlist, serve, url};

/// Credential values with bytes that are written differently in a header, a query and a path.
/// Every one contains `s3cret`, so a leak in any form shows as that word.
const HEADER: &str = "hdr s3cret/value+1";
const QUERY: &str = "qry s3cret/value+2";
const COOKIE: &str = "cke-s3cret-value3";
const BEARER: &str = "brr.s3cret-value/4=";
/// A value as short as ordinary text. The scheme set it, so it is scrubbed all the same.
const SHORT: &str = "eu";
/// Credential values shorter than `REDACTED`, in the same places: a scheme may set them, so
/// an echo of one must not be recorded either. Lower case, so the leak checks below can look
/// for them as written; the upper-case values after them cover a change of case.
const SHORT_VALUES: [&str; 4] = ["hq7xk2", "qq7xk2", "cq7xk2", "bq7xk2"];
/// Credential values with upper-case letters, which a host name or a server may change.
const UPPER_HEADER: &str = "Hdr S3CRET/Value+8";
const UPPER_COOKIE: &str = "Cke-S3CRET-Value9";

/// A synthetic JWT, built from parts so no tool mistakes the source for a real one.
fn jwt() -> String {
    [
        "eyJhbGciOiJub25lIn0",
        "eyJqb2IiOiJzeW50aGV0aWMifQ",
        "c3luLXNpZw",
    ]
    .join(".")
}

fn credentials() -> Arc<dyn CredentialScheme> {
    let credentials = StaticCredentials::new()
        .header("X-Origin-Token", SecretString::from(HEADER))
        .and_then(|c| c.query("token", SecretString::from(QUERY)))
        .and_then(|c| c.cookie("session", SecretString::from(COOKIE)))
        .and_then(|c| c.cookie("region", SecretString::from(SHORT)))
        .and_then(|c| c.bearer(SecretString::from(BEARER)))
        .unwrap();
    CredentialSpec::Static(credentials).into_scheme()
}

fn short_credentials() -> Arc<dyn CredentialScheme> {
    let [header, query, cookie, bearer] = SHORT_VALUES.map(SecretString::from);
    let credentials = StaticCredentials::new()
        .header("X-Origin-Token", header)
        .and_then(|c| c.query("token", query))
        .and_then(|c| c.cookie("session", cookie))
        .and_then(|c| c.cookie("region", SecretString::from(SHORT)))
        .and_then(|c| c.bearer(bearer))
        .unwrap();
    CredentialSpec::Static(credentials).into_scheme()
}

fn upper_case_credentials() -> Arc<dyn CredentialScheme> {
    let credentials = StaticCredentials::new()
        .header("X-Origin-Token", SecretString::from(UPPER_HEADER))
        .and_then(|c| c.cookie("session", SecretString::from(UPPER_COOKIE)))
        .unwrap();
    CredentialSpec::Static(credentials).into_scheme()
}

/// Every byte but letters and digits as `%XX`, as an over-eager encoder writes it.
fn encode_all(raw: &str) -> String {
    raw.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// The same with lower-case hex digits, as other encoders write it.
fn encode_all_lower_hex(raw: &str) -> String {
    raw.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02x}")
            }
        })
        .collect()
}

fn received(headers: &HeaderMap, name: header::HeaderName) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

/// The `token` parameter as it arrived on the wire, still form-encoded.
fn wire_token(query: &str) -> String {
    query
        .split('&')
        .find_map(|part| part.strip_prefix("token="))
        .unwrap_or_default()
        .to_owned()
}

/// Reflects what it received, as a misbehaving origin or a chatty CDN does.
async fn reflect(request: Request) -> Response {
    let path = request.uri().path().to_owned();
    let query = request.uri().query().unwrap_or_default().to_owned();
    let headers = request.headers();
    let token = received(headers, header::HeaderName::from_static("x-origin-token"));
    let cookie = received(headers, header::COOKIE);
    let session = cookie
        .split("; ")
        .find_map(|pair| pair.strip_prefix("session="))
        .unwrap_or_default()
        .to_owned();
    let authorization = received(headers, header::AUTHORIZATION);
    let bearer = authorization
        .strip_prefix("Bearer ")
        .unwrap_or_default()
        .to_owned();
    match path.as_str() {
        "/reflect" => (
            [
                ("server", token.clone()),
                ("via", format!("1.1 {}", encode_all(&token))),
                ("x-cache", format!("Hit {}", wire_token(&query))),
                ("x-served-by", authorization),
                ("x-amz-cf-pop", bearer),
                ("cf-ray", encode_all(&encode_all(&session))),
                (
                    "x-amzn-mediapackage-cut",
                    format!("{}{token}", "a".repeat(250)),
                ),
                ("x-amzn-mediapackage-region", "region-eu-west".to_owned()),
            ],
            "#EXTM3U\n",
        )
            .into_response(),
        "/reflect-redirect" => (
            StatusCode::FOUND,
            [(
                header::LOCATION,
                format!(
                    "/landing/{}/x.m3u8?seen={session}&q={}",
                    encode_all(&token),
                    wire_token(&query)
                ),
            )],
        )
            .into_response(),
        "/reflect-case" => (
            [
                ("server", token.to_lowercase()),
                ("via", token.to_uppercase()),
                ("x-cache", encode_all_lower_hex(&token.to_lowercase())),
                ("cf-ray", encode_all_lower_hex(&session)),
            ],
            "#EXTM3U\n",
        )
            .into_response(),
        "/reflect-host" => (
            StatusCode::FOUND,
            [(header::LOCATION, format!("http://{session}.test/"))],
        )
            .into_response(),
        "/reflect-blocked" => (
            StatusCode::FOUND,
            [(
                header::LOCATION,
                format!("http://169.254.169.254/{}", encode_all(&token)),
            )],
        )
            .into_response(),
        path if path.ends_with("/reflect-path") => {
            ([("x-amzn-mediapackage-path", path.to_owned())], "#EXTM3U\n").into_response()
        }
        _ => "#EXTM3U\n".into_response(),
    }
}

async fn reflecting_server() -> SocketAddr {
    serve(Router::new().fallback(reflect)).await
}

/// Every way the fetch can be shown or stored.
fn shown(fetch: &Fetch) -> String {
    let mut shown = format!("{fetch:?}\n{:?}\n{}", fetch.record, fetch.record.url);
    for redirect in &fetch.record.redirects {
        shown.push_str(&format!("\n{}", redirect.to));
    }
    if let Err(failure) = &fetch.outcome {
        shown.push_str(&format!("\n{failure}\n{failure:?}"));
    }
    shown
}

fn assert_nothing_echoed(fetch: &Fetch) {
    let shown = shown(fetch);
    for leak in ["s3cret", "eyJ", "abcdef123456"] {
        assert!(!shown.contains(leak), "{leak} leaked:\n{shown}");
    }
}

fn recorded_header(fetch: &Fetch, name: &str) -> String {
    let response = fetch.record.response.as_ref().unwrap();
    let header = response.headers.iter().find(|header| header.name == name);
    header.unwrap().value.clone()
}

#[tokio::test]
async fn credential_values_echoed_in_recorded_headers_are_scrubbed() {
    let server = reflecting_server().await;
    let request = playlist(url(server, "/reflect")).credentials(credentials());
    let fetch = fetcher(&no_dns()).fetch(&request).await;
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    for (name, value) in [
        // As sent.
        ("server", "REDACTED".to_owned()),
        // Percent-encoded, every byte that could be.
        ("via", "1.1 REDACTED".to_owned()),
        // As the query went on the wire: form-encoded, a space as `+`.
        ("x-cache", "Hit REDACTED".to_owned()),
        // The whole Authorization header, and its credentials alone.
        ("x-served-by", "REDACTED".to_owned()),
        ("x-amz-cf-pop", "REDACTED".to_owned()),
        // Encoded twice.
        ("cf-ray", "REDACTED".to_owned()),
        // A secret across the cut is scrubbed before the cut, so no prefix of it is kept.
        (
            "x-amzn-mediapackage-cut",
            format!(
                "{}{}",
                "a".repeat(250),
                &"REDACTED"[..MAX_HEADER_VALUE - 250]
            ),
        ),
        // Even a value as short as the region cookie: the scheme set it as a credential.
        (
            "x-amzn-mediapackage-region",
            "region-REDACTED-west".to_owned(),
        ),
    ] {
        assert_eq!(recorded_header(&fetch, name), value, "{name}");
    }
    assert_nothing_echoed(&fetch);
}

#[tokio::test]
async fn short_credential_values_echoed_anywhere_are_scrubbed() {
    // The scrub keeps no minimum length for what a scheme set: a six-character query token
    // or bearer token is no guess away, and the scheme declared it a credential.
    let server = reflecting_server().await;
    let fetcher = fetcher(&no_dns());
    let keep = Redaction::new().keep_query_values();
    let reflected = fetcher
        .fetch(&playlist(url(server, "/reflect")).credentials(short_credentials()))
        .await;
    assert!(reflected.outcome.is_ok(), "{reflected:?}");
    for (name, value) in [
        ("server", "REDACTED".to_owned()),
        ("via", "1.1 REDACTED".to_owned()),
        ("x-cache", "Hit REDACTED".to_owned()),
        ("x-served-by", "REDACTED".to_owned()),
        ("x-amz-cf-pop", "REDACTED".to_owned()),
        ("cf-ray", "REDACTED".to_owned()),
        // `REDACTED` is longer than the value it replaced: the cut still holds.
        (
            "x-amzn-mediapackage-cut",
            format!("{}REDACT", "a".repeat(250)),
        ),
        (
            "x-amzn-mediapackage-region",
            "region-REDACTED-west".to_owned(),
        ),
    ] {
        assert_eq!(recorded_header(&reflected, name), value, "{name}");
    }
    let redirected = fetcher
        .fetch(
            &playlist(url(server, "/reflect-redirect"))
                .redaction(keep)
                .credentials(short_credentials()),
        )
        .await;
    assert!(redirected.outcome.is_ok(), "{redirected:?}");
    assert_eq!(
        redirected.record.redirects[0].to.as_str(),
        format!("http://{server}/landing/REDACTED/x.m3u8?seen=REDACTED&q=REDACTED")
    );
    let host = fetcher
        .fetch(&playlist(url(server, "/reflect-host")).credentials(short_credentials()))
        .await;
    assert_eq!(
        host.record.redirects[0].to.as_str(),
        "http://REDACTED.test/"
    );
    for fetch in [&reflected, &redirected, &host] {
        let shown = shown(fetch);
        for leak in SHORT_VALUES.iter().chain([&"-eu-"]) {
            assert!(!shown.contains(leak), "{leak} leaked:\n{shown}");
        }
    }
}

#[tokio::test]
async fn credential_values_echoed_in_a_redirect_are_scrubbed_from_the_chain() {
    let server = reflecting_server().await;
    // The endpoint keeps query values, so only scrubbing hides an echo under another name.
    let request = playlist(url(server, "/reflect-redirect"))
        .redaction(Redaction::new().keep_query_values())
        .credentials(credentials());
    let fetch = fetcher(&no_dns()).fetch(&request).await;
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    assert_eq!(
        fetch.record.redirects[0].to.as_str(),
        format!("http://{server}/landing/REDACTED/x.m3u8?seen=REDACTED&q=REDACTED")
    );
    assert_nothing_echoed(&fetch);
}

#[tokio::test]
async fn credential_values_echoed_into_a_failure_are_scrubbed() {
    let server = reflecting_server().await;
    let fetcher = fetcher(&no_dns());
    // A redirect to a host named after the session cookie, which does not resolve.
    let fetch = fetcher
        .fetch(&playlist(url(server, "/reflect-host")).credentials(credentials()))
        .await;
    assert_eq!(
        fetch.record.redirects[0].to.as_str(),
        "http://REDACTED.test/"
    );
    let detail = &fetch.outcome.as_ref().unwrap_err().detail;
    assert!(detail.contains("REDACTED.test"), "{detail}");
    assert_nothing_echoed(&fetch);
    // A refused redirect, whose target the failure quotes.
    let fetch = fetcher
        .fetch(&playlist(url(server, "/reflect-blocked")).credentials(credentials()))
        .await;
    let detail = &fetch.outcome.as_ref().unwrap_err().detail;
    assert!(
        detail.starts_with("redirect to http://169.254.169.254/REDACTED refused"),
        "{detail}"
    );
    assert_nothing_echoed(&fetch);
}

#[tokio::test]
async fn credential_values_echoed_in_another_case_are_scrubbed() {
    // The URL parser lowercases a host name, so a value a server echoed into a redirect's
    // host is recorded lowercased; and a server may change a value's case wherever it echoes
    // it, percent-encoded with either case of hex digits too.
    let server = reflecting_server().await;
    let fetcher = fetcher(&no_dns());
    let host = fetcher
        .fetch(&playlist(url(server, "/reflect-host")).credentials(upper_case_credentials()))
        .await;
    assert_eq!(
        host.record.redirects[0].to.as_str(),
        "http://REDACTED.test/"
    );
    let detail = &host.outcome.as_ref().unwrap_err().detail;
    assert!(detail.contains("REDACTED.test"), "{detail}");
    let cased = fetcher
        .fetch(&playlist(url(server, "/reflect-case")).credentials(upper_case_credentials()))
        .await;
    assert!(cased.outcome.is_ok(), "{cased:?}");
    for name in ["server", "via", "x-cache", "cf-ray"] {
        assert_eq!(recorded_header(&cased, name), "REDACTED", "{name}");
    }
    for fetch in [&host, &cased] {
        let shown = shown(fetch).to_lowercase();
        assert!(!shown.contains("s3cret"), "leaked:\n{shown}");
    }
}

#[tokio::test]
async fn path_tokens_echoed_in_recorded_headers_are_scrubbed() {
    // What redaction hides in a URL the fetcher sent is a secret it sent too: the pathmap JWT
    // and a path parameter's value, reflected by an origin that reports the path it served.
    let server = reflecting_server().await;
    let target = url(
        server,
        &format!("/job1/{}/token=abcdef123456/reflect-path", jwt()),
    );
    let fetch = fetcher(&no_dns()).fetch(&playlist(target)).await;
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    assert_eq!(
        recorded_header(&fetch, "x-amzn-mediapackage-path"),
        "/job1/REDACTED/token=REDACTED/reflect-path"
    );
    assert_nothing_echoed(&fetch);
}

#[tokio::test]
async fn without_credentials_ordinary_headers_are_kept_as_sent() {
    // Redaction hides the query value `eu` from the record's URL, but a value it only infers
    // is secret is not scrubbed from headers when it is that short: it is ordinary text.
    let server = reflecting_server().await;
    let fetch = fetcher(&no_dns())
        .fetch(&playlist(
            Url::parse(&format!("http://{server}/reflect?region=eu")).unwrap(),
        ))
        .await;
    assert_eq!(
        fetch.record.url.as_str(),
        format!("http://{server}/reflect?region=REDACTED")
    );
    assert_eq!(
        recorded_header(&fetch, "x-amzn-mediapackage-cut"),
        "a".repeat(250)
    );
    assert_eq!(
        recorded_header(&fetch, "x-amzn-mediapackage-region"),
        "region-eu-west"
    );
}
