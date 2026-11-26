//! Credentials added to outgoing requests: the `CredentialScheme` port (plan 4.0) and its first
//! kind, static credentials.
//!
//! A scheme only adds to a request: headers, cookies and query parameters, through the setters
//! of [`OutgoingRequest`], which refuse what no credential of any kind may set. Names follow the
//! auth-profile grammar of the domain crate, the one copy of it. It cannot change
//! the host or the path, because a CDN token is bound to the host it was issued for (CloudFront
//! refuses a token whose edge hostname differs from Host) and re-pointing a request is not a
//! credential's job. Secret values are held as [`SecretString`], marked sensitive on the wire
//! (never indexed by HTTP/2 header compression), and never shown by `Debug`.
//!
//! Later kinds, such as signed-URL generators per CDN, are a new [`CredentialKind`], a new
//! [`CredentialSpec`] variant and a new adapter. Nothing else changes.

use std::fmt;
use std::sync::Arc;

use jiff::Timestamp;
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret, SecretString};
use stonefly_domain::monitoring;
use url::{Url, form_urlencoded};

use crate::redact::{QUERY_SEPARATORS, Redaction, name_holds_jwt, query_parts};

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

/// One request about to be sent, as a credential scheme may change it. Every scheme writes
/// through these setters, so what no credential may set is refused here, for every kind,
/// instead of by each scheme's own checks.
pub struct OutgoingRequest {
    url: Url,
    headers: HeaderMap,
    at: Timestamp,
    /// The first thing a scheme tried to set and was refused. The fetcher does not send the
    /// request then, even if the scheme ignored the setter's error.
    refused: Option<CredentialError>,
    /// The query parameters the scheme set, held to what it declares as secret.
    query_names: Vec<String>,
    /// Every value the scheme set, so the fetcher can scrub a server's echo of it from the
    /// record.
    sent: Vec<SecretString>,
}

impl OutgoingRequest {
    pub fn new(url: Url, at: Timestamp) -> Self {
        Self {
            url,
            headers: HeaderMap::new(),
            at,
            refused: None,
            query_names: Vec::new(),
            sent: Vec::new(),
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

    /// Sets a header, replacing any earlier value, and marks it sensitive. A header the
    /// fetcher owns is refused (`Host`, `Accept-Encoding`, framing and connection headers), as
    /// are those that route a request (`X-Forwarded-Host`, the method overrides) and `Cookie`,
    /// which [`OutgoingRequest::set_cookie`] builds; so is a name outside the auth-profile
    /// grammar or one that holds a JWT.
    pub fn set_header(
        &mut self,
        name: HeaderName,
        mut value: HeaderValue,
    ) -> Result<(), CredentialError> {
        if let Err(error) = check_header_name(&name) {
            return Err(self.refuse(error));
        }
        let text = String::from_utf8_lossy(value.as_bytes());
        // `<scheme> <credentials>`, as in Authorization: a server may echo the credentials
        // without the scheme's name.
        if let Some((scheme, credentials)) = text.split_once(' ')
            && !scheme.is_empty()
            && scheme.bytes().all(is_token_byte)
        {
            self.sent.push(SecretString::from(credentials));
        }
        self.sent.push(SecretString::from(text.into_owned()));
        value.set_sensitive(true);
        self.headers.insert(name, value);
        Ok(())
    }

    /// Adds a cookie to the request's one `Cookie` header, replacing a cookie of the same
    /// name. Held to RFC 6265, a token of the auth-profile grammar for the name and cookie
    /// octets for the value, so a value cannot carry cookies of its own; a name that holds a
    /// JWT is refused.
    pub fn set_cookie(&mut self, name: &str, value: &str) -> Result<(), CredentialError> {
        if let Err(error) = check_cookie(name, value) {
            return Err(self.refuse(error));
        }
        let existing = self
            .headers
            .get(header::COOKIE)
            .and_then(|cookies| cookies.to_str().ok())
            .unwrap_or_default();
        let mut cookies: Vec<String> = existing
            .split("; ")
            .filter(|pair| {
                !pair.is_empty() && pair.split_once('=').is_none_or(|(other, _)| other != name)
            })
            .map(str::to_owned)
            .collect();
        cookies.push(format!("{name}={value}"));
        self.sent.push(SecretString::from(value));
        // Cannot fail: names and values were checked above, and "; " is visible ASCII.
        let Ok(mut cookies) = HeaderValue::from_str(&cookies.join("; ")) else {
            return Err(self.refuse(CredentialError::Value(format!("cookie {name}"))));
        };
        cookies.set_sensitive(true);
        self.headers.insert(header::COOKIE, cookies);
        Ok(())
    }

    /// Sets a query parameter, replacing any of the same name, whichever separator, `&` or
    /// `;`, comes before it: the query is cut where redaction cuts it. Every other part keeps
    /// its exact spelling and the separator written after it, because re-encoding could break
    /// a signature computed over them; empty parts are dropped. The new parameter goes last.
    ///
    /// The name is held to the auth-profile grammar, which refuses `&`, `=`, `#` and control
    /// characters, and refused when it holds a JWT: records keep query names as written, so a
    /// name must not be able to carry a value (`token=<secret>`) or be one.
    pub fn set_query_param(&mut self, name: &str, value: &str) -> Result<(), CredentialError> {
        if let Err(error) = check_query_name(name) {
            return Err(self.refuse(error));
        }
        let mut query = String::new();
        for (part, separator) in query_parts(self.url.query().unwrap_or_default()) {
            let replaced = form_urlencoded::parse(part.as_bytes())
                .next()
                .is_some_and(|(existing, _)| existing == name);
            if !part.is_empty() && !replaced {
                query.push_str(part);
                query.push_str(separator);
            }
        }
        // After the separator a replaced parameter left behind, so a `;` query stays one.
        if !query.is_empty() && !query.ends_with(QUERY_SEPARATORS) {
            query.push('&');
        }
        query.push_str(
            &form_urlencoded::Serializer::new(String::new())
                .append_pair(name, value)
                .finish(),
        );
        self.url.set_query(Some(&query));
        self.sent.push(SecretString::from(value));
        if !self.query_names.iter().any(|set| set == name) {
            self.query_names.push(name.to_owned());
        }
        Ok(())
    }

    /// Notes the first refusal and hands the error back to the scheme.
    fn refuse(&mut self, error: CredentialError) -> CredentialError {
        self.refused.get_or_insert_with(|| error.clone());
        error
    }

    /// The URL and headers to send and every value the scheme set, or the first thing the
    /// scheme was refused. A query parameter the scheme set without declaring it in
    /// `declared`, its [`CredentialScheme::secret_query_names`], is refused here: redaction
    /// knows only the declared names, so a server that echoed the parameter in a redirect
    /// would have its value recorded.
    pub(crate) fn into_parts(
        self,
        declared: &[String],
    ) -> Result<(Url, HeaderMap, Vec<SecretString>), CredentialError> {
        if let Some(error) = self.refused {
            return Err(error);
        }
        if let Some(name) = self
            .query_names
            .into_iter()
            .find(|name| !declared.contains(name))
        {
            return Err(CredentialError::UndeclaredQueryName(name));
        }
        Ok((self.url, self.headers, self.sent))
    }
}

impl fmt::Debug for OutgoingRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The request does not know whether its endpoint keeps query values, so it shows the
        // strictest form, every query value redacted, which hides all that a record hides.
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
///
/// Deliberately not `Debug`: a scheme holds secrets, and one of another kind could derive its
/// `Debug` over them. Nothing can format a `dyn CredentialScheme`, so whatever holds one shows
/// its [`CredentialScheme::kind`] instead.
pub trait CredentialScheme: Send + Sync {
    fn kind(&self) -> CredentialKind;

    /// Adds this scheme's credentials to one request. A scheme checks its configuration when
    /// it is built, so a bad profile is refused when saved, not mid-probe. An error here means
    /// the scheme tried to set what no credential may, such as a header the fetcher owns or a
    /// malformed cookie: the request is not sent and fails as blocked. Ignoring a setter's
    /// error changes nothing, because the request remembers the refusal.
    fn apply(&self, request: &mut OutgoingRequest) -> Result<(), CredentialError>;

    /// The query parameters this scheme sets. Records redact their values even when the
    /// endpoint keeps query values, in case a server echoes them in a redirect. A request
    /// that sets a parameter not listed here is refused.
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

/// Why a credential configuration, or a scheme's change to a request, was refused. Names the
/// field, never the value. A name that failed its grammar, or holds a JWT, is not quoted
/// either: it may be anything, a value written where the name belongs included, and the setter
/// that refused it kept nothing for the fetcher to scrub.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CredentialError {
    #[error("a header name is not an HTTP token of 1 to 128 characters")]
    HeaderName,
    #[error(
        "the header {0} is managed by the fetcher or routes the request, so no credential may \
         set it"
    )]
    ReservedHeader(String),
    #[error("the value of {0} is not valid in an HTTP request")]
    Value(String),
    #[error("a cookie name is not an RFC 6265 token of 1 to 128 characters")]
    CookieName,
    #[error(
        "a query parameter name is empty, longer than 128 characters, or holds '&', '=', '#' \
         or a control character"
    )]
    QueryName,
    /// The kind of name, never the name: `header`, `cookie` or `query parameter`.
    #[error("a {0} name holds a JWT, which belongs in a value: records show names as written")]
    JwtInName(&'static str),
    #[error("the query parameter {0} is set but not declared secret, so a record could show it")]
    UndeclaredQueryName(String),
    #[error("{0} is set twice")]
    Duplicate(String),
    /// A credential of an https endpoint asked for on a plain http request: sending it would
    /// put it on the network in clear. Nothing is sent.
    #[error(
        "the endpoint is https but this request is plain http, so the credential is withheld \
         and the request not sent"
    )]
    Downgrade,
}

/// Whether no credential may set this header. The auth-profile validation's list comes first,
/// so the two cannot drift: framing and connection management belong to the HTTP stack; Host
/// must stay the host of the URL the fetcher checked, because hyper sends a Host it is given
/// instead of the URL's, so the server at the checked address would route it to another
/// virtual host (and a CDN token is bound to the URL's host anyway); Accept-Encoding is
/// negotiated by the decompression the body caps rely on; and the forwarding, rewrite and
/// method override headers some CDNs and origins honour could send the request, and its
/// credential, to another site, path or method than its URL names. Cookie is added here: it is
/// built by [`OutgoingRequest::set_cookie`], which holds every cookie to RFC 6265.
fn is_reserved(name: &HeaderName) -> bool {
    *name == header::COOKIE || monitoring::RESERVED_HEADERS.contains(&name.as_str())
}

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
        let name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|_| CredentialError::HeaderName)?;
        check_header_name(&name)?;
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
        check_query_name(name)?;
        if self.query.iter().any(|(existing, _)| existing == name) {
            return Err(CredentialError::Duplicate(format!(
                "query parameter {name}"
            )));
        }
        self.query.push((name.to_owned(), value));
        Ok(self)
    }

    /// A cookie, held to RFC 6265 as [`OutgoingRequest::set_cookie`] holds it, checked here
    /// too so a bad profile is refused when it is saved.
    pub fn cookie(mut self, name: &str, value: SecretString) -> Result<Self, CredentialError> {
        check_cookie(name, value.expose_secret())?;
        if self.cookies.iter().any(|(existing, _)| existing == name) {
            return Err(CredentialError::Duplicate(format!("cookie {name}")));
        }
        self.cookies.push((name.to_owned(), value));
        Ok(self)
    }

    /// Sent as `Authorization: Bearer <token>`. The token must follow RFC 6750's grammar.
    pub fn bearer(mut self, token: SecretString) -> Result<Self, CredentialError> {
        // A second token would silently replace the first, so it is refused like any other
        // second Authorization.
        let taken = self.bearer.is_some()
            || self
                .headers
                .iter()
                .any(|(existing, _)| *existing == header::AUTHORIZATION);
        if taken {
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

/// Refuses a header no credential may set, whichever scheme asks: a name outside the
/// auth-profile grammar (`HeaderName` takes up to 64 KiB, the grammar 128 bytes), one that
/// holds a JWT, and a reserved header.
fn check_header_name(name: &HeaderName) -> Result<(), CredentialError> {
    if monitoring::check_header_name(name.as_str()).is_err() {
        return Err(CredentialError::HeaderName);
    }
    if name_holds_jwt(name.as_str()) {
        return Err(CredentialError::JwtInName("header"));
    }
    if is_reserved(name) {
        return Err(CredentialError::ReservedHeader(name.as_str().to_owned()));
    }
    Ok(())
}

/// The auth-profile grammar for a query parameter name, and no JWT in it.
fn check_query_name(name: &str) -> Result<(), CredentialError> {
    if monitoring::check_query_name(name).is_err() {
        return Err(CredentialError::QueryName);
    }
    if name_holds_jwt(name) {
        return Err(CredentialError::JwtInName("query parameter"));
    }
    Ok(())
}

/// RFC 6265: a token of the auth-profile grammar for the name, and no JWT in it; cookie octets
/// for the value, so a cookie cannot break out of the `Cookie` header or add cookies of its
/// own.
fn check_cookie(name: &str, value: &str) -> Result<(), CredentialError> {
    if monitoring::check_cookie_name(name).is_err() {
        return Err(CredentialError::CookieName);
    }
    if name_holds_jwt(name) {
        return Err(CredentialError::JwtInName("cookie"));
    }
    if !value.bytes().all(is_cookie_octet) {
        return Err(CredentialError::Value(format!("cookie {name}")));
    }
    Ok(())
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

    fn apply(&self, request: &mut OutgoingRequest) -> Result<(), CredentialError> {
        // Every value was checked when the credentials were built, so none of this fails; if
        // something did, the request fails as blocked instead of going out malformed.
        for (name, value) in &self.headers {
            let value = HeaderValue::from_str(value.expose_secret())
                .map_err(|_| CredentialError::Value(format!("header {name}")))?;
            request.set_header(name.clone(), value)?;
        }
        if let Some(token) = &self.bearer {
            let value = HeaderValue::from_str(&format!("Bearer {}", token.expose_secret()))
                .map_err(|_| CredentialError::Value("the bearer token".to_owned()))?;
            request.set_header(header::AUTHORIZATION, value)?;
        }
        for (name, value) in &self.cookies {
            request.set_cookie(name, value.expose_secret())?;
        }
        for (name, value) in &self.query {
            request.set_query_param(name, value.expose_secret())?;
        }
        Ok(())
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
        full().apply(&mut outgoing).unwrap();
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
        outgoing.set_query_param("token", "new").unwrap();
        assert_eq!(
            outgoing.url().query(),
            Some("hdnts=exp=1~acl=/*~hmac=ff&b=%7E&token=new")
        );
        let mut bare = request("https://cdn.example.com/a.m3u8");
        bare.set_query_param("token", "x").unwrap();
        assert_eq!(bare.url().query(), Some("token=x"));
    }

    #[test]
    fn a_query_credential_replaces_its_namesake_after_either_separator() {
        // `;` separates parameters for some servers, as it does for redaction: a stale token
        // after one must go too. Everything else keeps its bytes and its separators.
        for (query, expected) in [
            ("rendition=720p;token=old", "rendition=720p;token=new"),
            ("token=old;rendition=720p", "rendition=720p&token=new"),
            ("a=1;token=old&b=%7E;tok%65n=x", "a=1;b=%7E;token=new"),
            (
                "hdnts=exp=1~acl=/*~hmac=ff;token=old",
                "hdnts=exp=1~acl=/*~hmac=ff;token=new",
            ),
            ("a=1;;b=2&&token=old", "a=1;b=2&token=new"),
            ("range=0;100", "range=0;100&token=new"),
            ("a=1;", "a=1;token=new"),
            ("", "token=new"),
        ] {
            let mut outgoing = request(&format!("https://cdn.example.com/a.m3u8?{query}"));
            outgoing.set_query_param("token", "new").unwrap();
            assert_eq!(outgoing.url().query(), Some(expected), "{query}");
        }
    }

    #[test]
    fn the_request_refuses_what_no_scheme_may_set() {
        for name in monitoring::RESERVED_HEADERS.into_iter().chain(["cookie"]) {
            let mut outgoing = request("https://cdn.example.com/a.m3u8");
            let refused =
                outgoing.set_header(HeaderName::from_static(name), HeaderValue::from_static("v"));
            let expected = CredentialError::ReservedHeader(name.to_owned());
            assert_eq!(refused, Err(expected.clone()));
            assert!(outgoing.headers().is_empty(), "{name}");
            assert_eq!(outgoing.into_parts(&[]).err(), Some(expected));
        }
        let long = "n".repeat(129);
        let cases = [
            (
                request("https://cdn.example.com/a.m3u8?a=1").set_query_param("", "v-secret"),
                CredentialError::QueryName,
            ),
            // A value written where the name belongs, and a name past the grammar's length.
            (
                request("https://cdn.example.com/a.m3u8").set_query_param("token=a-secret", ""),
                CredentialError::QueryName,
            ),
            (
                request("https://cdn.example.com/a.m3u8").set_query_param(&long, "v"),
                CredentialError::QueryName,
            ),
            (
                request("https://cdn.example.com/").set_cookie(&long, "v"),
                CredentialError::CookieName,
            ),
            (
                request("https://cdn.example.com/").set_header(
                    HeaderName::from_bytes(long.as_bytes()).unwrap(),
                    HeaderValue::from_static("v"),
                ),
                CredentialError::HeaderName,
            ),
            (
                request("https://cdn.example.com/").set_cookie("se;ssion", "v-secret"),
                CredentialError::CookieName,
            ),
            (
                request("https://cdn.example.com/").set_cookie("session", "a-secret; admin=1"),
                CredentialError::Value("cookie session".to_owned()),
            ),
        ];
        for (result, expected) in cases {
            assert_eq!(result.as_ref().err(), Some(&expected));
            assert!(!expected.to_string().contains("secret"), "{expected}");
        }
        // The refusal outlives the setter's error: a scheme that ignores it and goes on to set
        // something valid still has its request refused, with the first reason.
        let mut outgoing = request("https://cdn.example.com/a.m3u8?a=1");
        let _ignored = outgoing.set_query_param("", "v");
        let _ignored = outgoing.set_header(header::HOST, HeaderValue::from_static("x"));
        outgoing.set_cookie("session", "ok").unwrap();
        assert_eq!(outgoing.url().query(), Some("a=1"));
        assert_eq!(
            outgoing.into_parts(&[]).err(),
            Some(CredentialError::QueryName)
        );
    }

    /// Names a credential might be given, none with surrounding whitespace: the auth-profile
    /// validation trims a name before judging it, and the setters see the stored name.
    fn candidate_names() -> Vec<String> {
        let mut names: Vec<String> = [
            "token",
            "X-Token",
            "x_token.v2",
            "a b",
            "a;b",
            "a,b",
            "a:b",
            "a/b",
            "a+b",
            "a%3Db",
            "a?b",
            "a\"b",
            "(",
            "!#$%&'*+-.^_`|~",
            "a&b",
            "a=b",
            "a#b",
            "a\u{0}b",
            "a\tb",
            "a\u{7f}b",
            "a\u{85}b",
            "\u{fc}",
            "",
            "cookie",
            "host",
            "authorization",
            // Headers some CDNs and origins route by, and `Expect`.
            "x-forwarded-host",
            "Forwarded",
            "x-original-url",
            "x-http-method-override",
            "expect",
        ]
        .map(str::to_owned)
        .to_vec();
        names.extend([
            "n".repeat(128),
            "n".repeat(129),
            "\u{fc}".repeat(128),
            "\u{fc}".repeat(129),
        ]);
        names
    }

    #[test]
    fn the_setters_take_a_name_exactly_when_an_auth_profile_does() {
        // One grammar for every name a credential sets, PR 1.3's: a profile saved there never
        // fails on the agent, and a scheme of another kind cannot put a value where only a
        // name belongs (`token=<secret>`, `a&sig=<secret>`), which records keep as written.
        use stonefly_domain::monitoring::StaticCredential;
        let entry = |name: &str| vec![(name.to_owned(), secret("v"))];
        for name in candidate_names() {
            let profile_takes_query =
                StaticCredential::new(Vec::new(), entry(&name), Vec::new(), None).is_ok();
            let mut outgoing = request("https://cdn.example.com/a.m3u8?a=1");
            let takes_query = outgoing.set_query_param(&name, "v").is_ok();
            assert_eq!(takes_query, profile_takes_query, "query parameter {name:?}");
            if !takes_query {
                assert_eq!(outgoing.url().query(), Some("a=1"), "{name:?}");
            }
            let profile_takes_cookie =
                StaticCredential::new(Vec::new(), Vec::new(), entry(&name), None).is_ok();
            let takes_cookie = request("https://cdn.example.com/")
                .set_cookie(&name, "v")
                .is_ok();
            assert_eq!(takes_cookie, profile_takes_cookie, "cookie {name:?}");
            let profile_takes_header =
                StaticCredential::new(entry(&name), Vec::new(), Vec::new(), None).is_ok();
            let takes_header = HeaderName::from_bytes(name.as_bytes()).is_ok_and(|header| {
                request("https://cdn.example.com/")
                    .set_header(header, HeaderValue::from_static("v"))
                    .is_ok()
            });
            assert_eq!(takes_header, profile_takes_header, "header {name:?}");
        }
    }

    /// A string shaped like a compact JWS, built here so no tool takes it for a real token.
    fn jwt_shaped() -> String {
        format!(
            "eyJ{}.{}.{}",
            "a".repeat(12),
            "b".repeat(12),
            "c".repeat(12)
        )
    }

    #[test]
    fn no_setter_takes_a_name_that_holds_a_jwt() {
        // Records show names as written, so a name that redaction would hide as a value is a
        // credential in the wrong place, written as it is, percent-encoded or in another case
        // (a header name reaches the setter lowercased).
        let jwt = jwt_shaped();
        for name in [
            jwt.clone(),
            format!("x_{jwt}"),
            format!("{jwt}.v2"),
            jwt.replacen('.', "%2E", 2),
            jwt.to_ascii_uppercase(),
        ] {
            let mut outgoing = request("https://cdn.example.com/a.m3u8");
            let query = outgoing.set_query_param(&name, "v");
            let cookie = outgoing.set_cookie(&name, "v");
            let header = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| CredentialError::HeaderName)
                .and_then(|header| outgoing.set_header(header, HeaderValue::from_static("v")));
            for (refused, what) in [
                (query, "query parameter"),
                (cookie, "cookie"),
                (header, "header"),
            ] {
                let error = refused.err();
                assert_eq!(error, Some(CredentialError::JwtInName(what)), "{name}");
                let shown = error.map(|error| error.to_string()).unwrap_or_default();
                assert!(!shown.contains("eyJ"), "{shown}");
            }
            assert!(outgoing.into_parts(&[name]).is_err());
        }
        // A name with `eyJ` in it and fewer than three dotted parts after is no token.
        let mut outgoing = request("https://cdn.example.com/a.m3u8");
        for name in ["keyJar", "eyJ.only-two"] {
            outgoing.set_query_param(name, "v").unwrap();
            outgoing.set_cookie(name, "v").unwrap();
        }
    }

    #[test]
    fn a_request_is_refused_a_query_parameter_its_scheme_did_not_declare() {
        let mut outgoing = request("https://cdn.example.com/a.m3u8?sig=stale");
        outgoing.set_query_param("token", "t-secret").unwrap();
        outgoing.set_query_param("sig", "s-secret").unwrap();
        outgoing.set_query_param("token", "again").unwrap();
        let declared = ["token".to_owned()];
        let refused = outgoing.into_parts(&declared).err().unwrap();
        assert_eq!(
            refused,
            CredentialError::UndeclaredQueryName("sig".to_owned())
        );
        assert!(
            !refused.to_string().contains("t-secret") && !refused.to_string().contains("s-secret"),
            "{refused}"
        );
        // The static kind declares exactly what it sets.
        let mut outgoing = request("https://cdn.example.com/a.m3u8");
        let credentials = full();
        credentials.apply(&mut outgoing).unwrap();
        assert!(
            outgoing
                .into_parts(&credentials.secret_query_names())
                .is_ok()
        );
    }

    #[test]
    fn every_value_a_scheme_sets_is_handed_on_to_be_scrubbed() {
        let mut outgoing = request("https://cdn.example.com/a.m3u8");
        full().apply(&mut outgoing).unwrap();
        let (_, _, sent) = outgoing.into_parts(&["token".to_owned()]).unwrap();
        let sent: Vec<&str> = sent.iter().map(ExposeSecret::expose_secret).collect();
        // A value of the form `<scheme> <credentials>` hands on its credentials alone too.
        assert_eq!(
            sent,
            [
                "header-secret",
                "bearer.secret-token",
                "Bearer bearer.secret-token",
                "cookie-secret",
                "eu",
                "query secret/+",
            ]
        );
        let mut outgoing = request("https://cdn.example.com/a.m3u8");
        for value in ["a,b c-secret", " leading-space"] {
            outgoing
                .set_header(
                    HeaderName::from_static("x-token"),
                    HeaderValue::from_str(value).unwrap(),
                )
                .unwrap();
        }
        let (_, _, sent) = outgoing.into_parts(&[]).unwrap();
        let sent: Vec<&str> = sent.iter().map(ExposeSecret::expose_secret).collect();
        assert_eq!(sent, ["a,b c-secret", " leading-space"]);
    }

    #[test]
    fn cookies_share_one_header_and_replace_their_namesakes() {
        let mut outgoing = request("https://cdn.example.com/a.m3u8");
        for (name, value) in [("a", "1"), ("b", ""), ("a", "3")] {
            outgoing.set_cookie(name, value).unwrap();
        }
        let (_, headers, _) = outgoing.into_parts(&[]).unwrap();
        assert_eq!(headers[header::COOKIE], "b=; a=3");
        assert!(headers[header::COOKIE].is_sensitive());
    }

    #[test]
    fn invalid_configurations_are_refused_without_quoting_the_value() {
        let cases = [
            (
                StaticCredentials::new().header("bad header", secret("v")),
                CredentialError::HeaderName,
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
                CredentialError::CookieName,
            ),
            // A value written where the name belongs is not quoted back.
            (
                StaticCredentials::new().cookie("session=a-secret", secret("v")),
                CredentialError::CookieName,
            ),
            (
                StaticCredentials::new().header("x-token: a-secret", secret("v")),
                CredentialError::HeaderName,
            ),
            (
                StaticCredentials::new().cookie("session", secret("semi;colon-secret")),
                CredentialError::Value("cookie session".to_owned()),
            ),
            (
                StaticCredentials::new().query("", secret("v")),
                CredentialError::QueryName,
            ),
            (
                StaticCredentials::new().query("token=a-secret", secret("v")),
                CredentialError::QueryName,
            ),
            (
                StaticCredentials::new().query("eyJa-secret.b.c", secret("v")),
                CredentialError::JwtInName("query parameter"),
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
        // A second bearer token would silently replace the first.
        let two_bearers = StaticCredentials::new()
            .bearer(secret("a"))
            .and_then(|c| c.bearer(secret("b")));
        assert_eq!(
            two_bearers.err(),
            Some(CredentialError::Duplicate(
                "header authorization".to_owned()
            ))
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
        credentials.apply(&mut outgoing).unwrap();
        let shown = format!("{outgoing:?}");
        assert!(!shown.contains("secret"), "{shown}");
        assert!(shown.contains("authorization"), "{shown}");
    }
}
