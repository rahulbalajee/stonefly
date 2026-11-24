//! Credentials added to outgoing requests: the `CredentialScheme` port (plan 4.0) and its first
//! kind, static credentials.
//!
//! A scheme only adds to a request: headers and query parameters. It cannot change the host or
//! the path, because a CDN token is bound to the host it was issued for (CloudFront refuses a
//! token whose edge hostname differs from Host) and re-pointing a request is not a credential's
//! job. Secret values are held as [`SecretString`], marked sensitive on the wire (never
//! indexed by HTTP/2 header compression), and never shown by `Debug`.
//!
//! Later kinds, such as signed-URL generators per CDN, are a new [`CredentialKind`], a new
//! [`CredentialSpec`] variant and a new adapter. Nothing else changes.

use std::fmt;
use std::sync::Arc;

use jiff::Timestamp;
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret, SecretString};
use url::{Url, form_urlencoded};

use crate::redact::Redaction;

/// The credential kinds this fetcher can apply. The names are stable: endpoints store them, and
/// agents advertise the kinds they support.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CredentialKind {
    /// Fixed headers, query parameters, cookies and a bearer token.
    Static,
}

impl CredentialKind {
    pub const ALL: [Self; 1] = [Self::Static];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == raw)
    }
}

impl fmt::Display for CredentialKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One request about to be sent, as a credential scheme may change it.
pub struct OutgoingRequest {
    url: Url,
    headers: HeaderMap,
    at: Timestamp,
}

impl OutgoingRequest {
    pub fn new(url: Url, at: Timestamp) -> Self {
        Self {
            url,
            headers: HeaderMap::new(),
            at,
        }
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    /// When the request is made, for schemes that sign with an expiry.
    pub fn at(&self) -> Timestamp {
        self.at
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Sets a header, replacing any earlier value, and marks it sensitive.
    pub fn set_header(&mut self, name: HeaderName, mut value: HeaderValue) {
        value.set_sensitive(true);
        self.headers.insert(name, value);
    }

    /// Sets a query parameter, replacing any of the same name. The other parameters keep
    /// their exact spelling: re-encoding them could break a signature computed over them.
    pub fn set_query_param(&mut self, name: &str, value: &str) {
        let kept = self
            .url
            .query()
            .unwrap_or_default()
            .split('&')
            .filter(|pair| {
                !pair.is_empty()
                    && form_urlencoded::parse(pair.as_bytes())
                        .next()
                        .is_none_or(|(existing, _)| existing != name)
            });
        let added = form_urlencoded::Serializer::new(String::new())
            .append_pair(name, value)
            .finish();
        let query = kept
            .chain(std::iter::once(added.as_str()))
            .collect::<Vec<_>>()
            .join("&");
        self.url.set_query(Some(&query));
    }

    pub(crate) fn into_parts(self) -> (Url, HeaderMap) {
        (self.url, self.headers)
    }
}

impl fmt::Debug for OutgoingRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutgoingRequest")
            .field("url", &Redaction::new().url(&self.url))
            .field(
                "headers",
                &self
                    .headers
                    .keys()
                    .map(HeaderName::as_str)
                    .collect::<Vec<_>>(),
            )
            .field("at", &self.at)
            .finish()
    }
}

/// Adds credentials to requests. Built once per endpoint from its auth profile, applied to
/// every request of that endpoint while the request stays on the endpoint's origin.
pub trait CredentialScheme: fmt::Debug + Send + Sync {
    fn kind(&self) -> CredentialKind;

    /// Adds this scheme's credentials to one request. It cannot fail: a scheme checks its
    /// configuration when it is built, so a bad profile is refused when saved, not mid-probe.
    fn apply(&self, request: &mut OutgoingRequest);

    /// The query parameters this scheme sets. Records redact their values even when the
    /// endpoint keeps query values, in case a server echoes them in a redirect.
    fn secret_query_names(&self) -> Vec<String>;
}

/// A credential configuration, by kind: what an auth profile decrypts to on the agent.
#[derive(Debug, Clone)]
pub enum CredentialSpec {
    Static(StaticCredentials),
}

impl CredentialSpec {
    pub fn kind(&self) -> CredentialKind {
        match self {
            Self::Static(_) => CredentialKind::Static,
        }
    }

    /// The scheme for this configuration. The single place a credential kind is registered.
    pub fn into_scheme(self) -> Arc<dyn CredentialScheme> {
        match self {
            Self::Static(credentials) => Arc::new(credentials),
        }
    }
}

/// Why a credential configuration was refused. Names the field, never the value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CredentialError {
    #[error("{0:?} is not a valid header name")]
    HeaderName(String),
    #[error("the header {0} is managed by the fetcher and cannot come from an auth profile")]
    ReservedHeader(String),
    #[error("the value of {0} is not valid in an HTTP request")]
    Value(String),
    #[error("{0:?} is not a valid cookie name")]
    CookieName(String),
    #[error("a query parameter needs a name")]
    EmptyQueryName,
    #[error("{0} is set twice")]
    Duplicate(String),
}

/// Headers the fetcher owns: framing, connection management, the host the token is bound to,
/// and decompression, which the body caps rely on. Cookies have their own setter.
const RESERVED_HEADERS: [&str; 12] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "proxy-authorization",
    "proxy-connection",
    "accept-encoding",
    "cookie",
];

/// The `static` kind: the same headers, query parameters, cookies and bearer token on every
/// request. Covers every standard BLIVE stream and most customer CDNs (plan D4).
#[derive(Clone, Default)]
pub struct StaticCredentials {
    headers: Vec<(HeaderName, SecretString)>,
    query: Vec<(String, SecretString)>,
    cookies: Vec<(String, SecretString)>,
    bearer: Option<SecretString>,
}

impl StaticCredentials {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn header(mut self, name: &str, value: SecretString) -> Result<Self, CredentialError> {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| CredentialError::HeaderName(name.to_owned()))?;
        if RESERVED_HEADERS.contains(&name.as_str()) {
            return Err(CredentialError::ReservedHeader(name.as_str().to_owned()));
        }
        let field = format!("header {name}");
        let taken = self.headers.iter().any(|(existing, _)| *existing == name)
            || (name == header::AUTHORIZATION && self.bearer.is_some());
        if taken {
            return Err(CredentialError::Duplicate(field));
        }
        if HeaderValue::from_str(value.expose_secret()).is_err() {
            return Err(CredentialError::Value(field));
        }
        self.headers.push((name, value));
        Ok(self)
    }

    pub fn query(mut self, name: &str, value: SecretString) -> Result<Self, CredentialError> {
        if name.is_empty() {
            return Err(CredentialError::EmptyQueryName);
        }
        if self.query.iter().any(|(existing, _)| existing == name) {
            return Err(CredentialError::Duplicate(format!(
                "query parameter {name}"
            )));
        }
        self.query.push((name.to_owned(), value));
        Ok(self)
    }

    /// A cookie, held to RFC 6265: a token for the name, cookie octets for the value, so it
    /// cannot break out of the `Cookie` header.
    pub fn cookie(mut self, name: &str, value: SecretString) -> Result<Self, CredentialError> {
        if name.is_empty() || !name.bytes().all(is_token_byte) {
            return Err(CredentialError::CookieName(name.to_owned()));
        }
        let field = format!("cookie {name}");
        if self.cookies.iter().any(|(existing, _)| existing == name) {
            return Err(CredentialError::Duplicate(field));
        }
        if !value.expose_secret().bytes().all(is_cookie_octet) {
            return Err(CredentialError::Value(field));
        }
        self.cookies.push((name.to_owned(), value));
        Ok(self)
    }

    /// Sent as `Authorization: Bearer <token>`. The token must follow RFC 6750's grammar.
    pub fn bearer(mut self, token: SecretString) -> Result<Self, CredentialError> {
        if self
            .headers
            .iter()
            .any(|(existing, _)| *existing == header::AUTHORIZATION)
        {
            return Err(CredentialError::Duplicate(
                "header authorization".to_owned(),
            ));
        }
        if !is_b64token(token.expose_secret()) {
            return Err(CredentialError::Value("the bearer token".to_owned()));
        }
        self.bearer = Some(token);
        Ok(self)
    }
}

/// RFC 9110 `tchar`.
fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// RFC 6265 `cookie-octet`: visible ASCII without the quote, comma, semicolon and backslash.
fn is_cookie_octet(b: u8) -> bool {
    matches!(b, 0x21 | 0x23..=0x2b | 0x2d..=0x3a | 0x3c..=0x5b | 0x5d..=0x7e)
}

/// RFC 6750 `b64token`: `1*( ALPHA / DIGIT / "-" / "." / "_" / "~" / "+" / "/" ) *"="`.
fn is_b64token(token: &str) -> bool {
    let body = token.trim_end_matches('=');
    !body.is_empty()
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
}

impl fmt::Debug for StaticCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticCredentials")
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .field(
                "query",
                &self
                    .query
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .field(
                "cookies",
                &self
                    .cookies
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .field("bearer", &self.bearer.is_some())
            .finish()
    }
}

impl CredentialScheme for StaticCredentials {
    fn kind(&self) -> CredentialKind {
        CredentialKind::Static
    }

    fn apply(&self, request: &mut OutgoingRequest) {
        // Every value was checked when the credentials were built, so the conversions below
        // cannot fail; a value that somehow did would be skipped rather than sent malformed.
        for (name, value) in &self.headers {
            if let Ok(value) = HeaderValue::from_str(value.expose_secret()) {
                request.set_header(name.clone(), value);
            }
        }
        if let Some(token) = &self.bearer
            && let Ok(value) = HeaderValue::from_str(&format!("Bearer {}", token.expose_secret()))
        {
            request.set_header(header::AUTHORIZATION, value);
        }
        if !self.cookies.is_empty() {
            let cookies = self
                .cookies
                .iter()
                .map(|(name, value)| format!("{name}={}", value.expose_secret()))
                .collect::<Vec<_>>()
                .join("; ");
            if let Ok(value) = HeaderValue::from_str(&cookies) {
                request.set_header(header::COOKIE, value);
            }
        }
        for (name, value) in &self.query {
            request.set_query_param(name, value.expose_secret());
        }
    }

    fn secret_query_names(&self) -> Vec<String> {
        self.query.iter().map(|(name, _)| name.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(value: &str) -> SecretString {
        SecretString::from(value)
    }

    fn request(raw: &str) -> OutgoingRequest {
        OutgoingRequest::new(Url::parse(raw).unwrap(), Timestamp::UNIX_EPOCH)
    }

    fn full() -> StaticCredentials {
        StaticCredentials::new()
            .header("X-Token", secret("header-secret"))
            .unwrap()
            .query("token", secret("query secret/+"))
            .unwrap()
            .cookie("session", secret("cookie-secret"))
            .unwrap()
            .cookie("region", secret("eu"))
            .unwrap()
            .bearer(secret("bearer.secret-token"))
            .unwrap()
    }

    #[test]
    fn kinds_have_stable_names_and_specs_build_their_scheme() {
        for kind in CredentialKind::ALL {
            assert_eq!(CredentialKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(CredentialKind::Static.to_string(), "static");
        assert_eq!(CredentialKind::parse("akamai"), None);
        let spec = CredentialSpec::Static(full());
        assert_eq!(spec.kind(), CredentialKind::Static);
        assert_eq!(spec.into_scheme().kind(), CredentialKind::Static);
    }

    #[test]
    fn static_credentials_reach_the_request_marked_sensitive() {
        let mut outgoing = request("https://cdn.example.com/live/index.m3u8?a=1");
        full().apply(&mut outgoing);
        assert_eq!(outgoing.at(), Timestamp::UNIX_EPOCH);
        let headers = outgoing.headers();
        assert_eq!(headers["x-token"], "header-secret");
        assert_eq!(headers[header::AUTHORIZATION], "Bearer bearer.secret-token");
        assert_eq!(headers[header::COOKIE], "session=cookie-secret; region=eu");
        assert!(headers.values().all(HeaderValue::is_sensitive));
        assert_eq!(
            outgoing.url().as_str(),
            "https://cdn.example.com/live/index.m3u8?a=1&token=query+secret%2F%2B"
        );
        assert_eq!(full().secret_query_names(), ["token"]);
    }

    #[test]
    fn a_query_credential_replaces_its_namesake_and_leaves_the_rest_as_written() {
        let mut outgoing =
            request("https://cdn.example.com/a.m3u8?hdnts=exp=1~acl=/*~hmac=ff&tok%65n=old&b=%7E");
        outgoing.set_query_param("token", "new");
        assert_eq!(
            outgoing.url().query(),
            Some("hdnts=exp=1~acl=/*~hmac=ff&b=%7E&token=new")
        );
        let mut bare = request("https://cdn.example.com/a.m3u8");
        bare.set_query_param("token", "x");
        assert_eq!(bare.url().query(), Some("token=x"));
    }

    #[test]
    fn invalid_configurations_are_refused_without_quoting_the_value() {
        let cases = [
            (
                StaticCredentials::new().header("bad header", secret("v")),
                CredentialError::HeaderName("bad header".to_owned()),
            ),
            (
                StaticCredentials::new().header("Host", secret("evil.example.com")),
                CredentialError::ReservedHeader("host".to_owned()),
            ),
            (
                StaticCredentials::new().header("Cookie", secret("a=b")),
                CredentialError::ReservedHeader("cookie".to_owned()),
            ),
            (
                StaticCredentials::new().header("x-token", secret("line\r\nbreak-secret")),
                CredentialError::Value("header x-token".to_owned()),
            ),
            (
                StaticCredentials::new().cookie("se;ssion", secret("v")),
                CredentialError::CookieName("se;ssion".to_owned()),
            ),
            (
                StaticCredentials::new().cookie("session", secret("semi;colon-secret")),
                CredentialError::Value("cookie session".to_owned()),
            ),
            (
                StaticCredentials::new().query("", secret("v")),
                CredentialError::EmptyQueryName,
            ),
            (
                StaticCredentials::new().bearer(secret("")),
                CredentialError::Value("the bearer token".to_owned()),
            ),
            (
                StaticCredentials::new().bearer(secret("has space-secret")),
                CredentialError::Value("the bearer token".to_owned()),
            ),
        ];
        for (result, expected) in cases {
            let error = result.err().unwrap();
            assert_eq!(error, expected);
            assert!(!error.to_string().contains("secret"), "{error}");
        }
    }

    #[test]
    fn a_credential_cannot_be_set_twice() {
        let duplicate_header = StaticCredentials::new()
            .header("x-token", secret("a"))
            .and_then(|c| c.header("X-Token", secret("b")));
        assert_eq!(
            duplicate_header.err(),
            Some(CredentialError::Duplicate("header x-token".to_owned()))
        );
        let two_authorizations = StaticCredentials::new()
            .header("authorization", secret("Basic a"))
            .and_then(|c| c.bearer(secret("b")));
        assert_eq!(
            two_authorizations.err(),
            Some(CredentialError::Duplicate(
                "header authorization".to_owned()
            ))
        );
        let bearer_then_header = StaticCredentials::new()
            .bearer(secret("b"))
            .and_then(|c| c.header("Authorization", secret("Basic a")));
        assert_eq!(
            bearer_then_header.err(),
            Some(CredentialError::Duplicate(
                "header authorization".to_owned()
            ))
        );
        let duplicate_cookie = StaticCredentials::new()
            .cookie("s", secret("a"))
            .and_then(|c| c.cookie("s", secret("b")));
        assert_eq!(
            duplicate_cookie.err(),
            Some(CredentialError::Duplicate("cookie s".to_owned()))
        );
        let duplicate_query = StaticCredentials::new()
            .query("t", secret("a"))
            .and_then(|c| c.query("t", secret("b")));
        assert_eq!(
            duplicate_query.err(),
            Some(CredentialError::Duplicate("query parameter t".to_owned()))
        );
    }

    #[test]
    fn debug_shows_names_and_never_values() {
        let credentials = full();
        let shown = format!("{credentials:?} {:?}", CredentialSpec::Static(full()));
        assert!(
            shown.contains("x-token") && shown.contains("session"),
            "{shown}"
        );
        for value in [
            "header-secret",
            "query secret",
            "cookie-secret",
            "bearer.secret",
        ] {
            assert!(!shown.contains(value), "{shown}");
        }
        let mut outgoing = request("https://cdn.example.com/a.m3u8");
        credentials.apply(&mut outgoing);
        let shown = format!("{outgoing:?}");
        assert!(!shown.contains("secret"), "{shown}");
        assert!(shown.contains("authorization"), "{shown}");
    }
}
