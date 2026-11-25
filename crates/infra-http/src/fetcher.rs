//! The fetcher: one HTTP client per agent, used for every request a probe makes.
//!
//! It behaves like a careful player (one pooled client, connection reuse, decompression) and
//! like a guard (redirects followed by hand and checked hop by hop, addresses vetted after
//! DNS, every phase under a time limit, bodies capped after decompression). Every fetch leaves
//! a [`FetchRecord`], on success and on failure, from which every secret value it sent is
//! scrubbed, wherever a server echoed it.

use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use jiff::{SignedDuration, Timestamp};
use reqwest::Response;
use reqwest::header::{HeaderMap, HeaderValue, LOCATION};
use secrecy::SecretString;
use stonefly_application::ports::Clock;
use stonefly_application::system::SystemClock;
use stonefly_domain::probe::{FailureKind, FetchFailure};
use tokio::time::{Instant, timeout_at};
use url::Url;

use crate::auth::{CredentialScheme, OutgoingRequest};
use crate::guard::{MAX_REDIRECTS, Rejection, check_redirect, check_target};
use crate::limits::{InvalidLimits, Limits, RequestKind};
use crate::policy::AddressPolicy;
use crate::record::{FetchRecord, Redirect, ResponseRecord, capture_headers};
use crate::redact::Redaction;
use crate::resolver::{GuardedResolver, HostResolver, ResolveError, SystemResolver};
use crate::scrub::Secrets;

/// The user agent when the agent does not set one.
pub const DEFAULT_USER_AGENT: &str = concat!("stonefly-agent/", env!("CARGO_PKG_VERSION"));

/// One request to make.
#[derive(Clone)]
pub struct FetchRequest {
    url: Url,
    kind: RequestKind,
    total: Duration,
    credentials: Option<Arc<dyn CredentialScheme>>,
    redaction: Redaction,
}

impl FetchRequest {
    /// `total` bounds the whole fetch, redirects and body included; the fetcher caps it at
    /// [`Limits::max_total`]. [`Limits::total_budget`] gives the value for a stream. Zero is
    /// refused: it would fail the request as a timeout before anything was sent.
    pub fn new(url: Url, kind: RequestKind, total: Duration) -> Result<Self, InvalidLimits> {
        if total.is_zero() {
            return Err(InvalidLimits { field: "total" });
        }
        Ok(Self {
            url,
            kind,
            total,
            credentials: None,
            redaction: Redaction::new(),
        })
    }

    /// Credentials for the request's origin. They are not sent past a redirect to another
    /// origin, as browsers drop `Authorization` there.
    #[must_use]
    pub fn credentials(mut self, scheme: Arc<dyn CredentialScheme>) -> Self {
        self.credentials = Some(scheme);
        self
    }

    /// How the record shows URLs. Redacts every query value unless set otherwise.
    #[must_use]
    pub fn redaction(mut self, redaction: Redaction) -> Self {
        self.redaction = redaction;
        self
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn kind(&self) -> RequestKind {
        self.kind
    }

    pub fn total(&self) -> Duration {
        self.total
    }

    /// How every URL of this request is shown: the request's redaction, plus the query names
    /// its credential scheme declares secret. Debug, the record and failure texts all take it
    /// from here, so none can show a value the others hide, such as an old value of the
    /// scheme's parameter still written in the stored URL.
    fn shown_by(&self) -> Redaction {
        self.redaction.clone().with_secret_query_names(
            self.credentials
                .as_deref()
                .map(CredentialScheme::secret_query_names)
                .unwrap_or_default(),
        )
    }
}

impl fmt::Debug for FetchRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The scheme by its kind only: a scheme is not `Debug`, so its own formatting, which
        // a scheme of another kind could derive over its secrets, never reaches a log.
        let credentials = self.credentials.as_deref().map(CredentialScheme::kind);
        f.debug_struct("FetchRequest")
            .field("url", &self.shown_by().url(&self.url))
            .field("kind", &self.kind)
            .field("total", &self.total)
            .field("credentials", &credentials)
            .finish()
    }
}

/// What one fetch produced: always a record, then the body or why there is none. The body is
/// empty for segments, which are counted and dropped.
#[derive(Clone, PartialEq)]
pub struct Fetch {
    pub record: FetchRecord,
    pub outcome: Result<Bytes, FetchFailure>,
    /// The last URL requested, after every redirect followed, as written: what the body came
    /// from on success. Unredacted, without the credential scheme's additions.
    final_url: Url,
}

impl Fetch {
    pub fn new(record: FetchRecord, outcome: Result<Bytes, FetchFailure>, final_url: Url) -> Self {
        Self {
            record,
            outcome,
            final_url,
        }
    }

    /// The URL the response came from, after redirects: the base for the relative URIs its
    /// body lists (RFC 3986 section 5.1.3, as every player resolves them). A redirect that
    /// changes the path (`master.m3u8` to `/session/abc/master.m3u8`) moves every rendition
    /// and segment with it, so resolving against the URL asked for would read the wrong ones.
    ///
    /// It may carry a token the server put there, so it is for requests only: never log it or
    /// put it in a record. `Debug` leaves it out, and the record keeps its redacted copy.
    pub fn final_url(&self) -> &Url {
        &self.final_url
    }
}

/// Shows the body's length, never the body: a media playlist lists segment URIs, and those
/// carry the stream's tokens. Debug output ends up in logs and test failures. The final URL is
/// left out too: the record shows each redirect, redacted.
impl fmt::Debug for Fetch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let outcome = self
            .outcome
            .as_ref()
            .map(|body| format!("{} bytes", body.len()));
        f.debug_struct("Fetch")
            .field("record", &self.record)
            .field("outcome", &outcome)
            .finish()
    }
}

/// Why a fetcher could not be built.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error(transparent)]
    Limits(#[from] InvalidLimits),
    #[error("the user agent {0:?} is not a valid header value")]
    UserAgent(String),
    #[error("the HTTP client could not be built: {0}")]
    Client(String),
}

/// Builds a [`Fetcher`]. The policy is required; the rest has production defaults.
pub struct FetcherBuilder {
    policy: AddressPolicy,
    resolver: Arc<dyn HostResolver>,
    clock: Arc<dyn Clock>,
    limits: Limits,
    user_agent: String,
    #[cfg(feature = "test-tls-root")]
    test_root: Option<Vec<u8>>,
}

impl fmt::Debug for FetcherBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FetcherBuilder")
            .field("policy", &self.policy)
            .field("resolver", &self.resolver)
            .field("limits", &self.limits)
            .field("user_agent", &self.user_agent)
            .finish_non_exhaustive()
    }
}

impl FetcherBuilder {
    #[must_use]
    pub fn resolver(mut self, resolver: Arc<dyn HostResolver>) -> Self {
        self.resolver = resolver;
        self
    }

    /// The wall clock for records and for credential schemes that sign with an expiry. The
    /// system clock unless set; durations are measured on a monotonic clock whatever this is.
    #[must_use]
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    #[must_use]
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    #[must_use]
    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    /// Test only, behind the `test-tls-root` feature: trust this one root certificate (DER)
    /// and nothing else, so a test can serve TLS from a throwaway authority. It replaces the
    /// platform's roots instead of adding to it, so a build that enabled the feature by
    /// mistake could not widen what the fetcher trusts: every real host would fail instead.
    #[cfg(feature = "test-tls-root")]
    #[doc(hidden)]
    #[must_use]
    pub fn trust_only_test_root(mut self, der: Vec<u8>) -> Self {
        self.test_root = Some(der);
        self
    }

    pub fn build(self) -> Result<Fetcher, BuildError> {
        self.limits.validate()?;
        let user_agent = HeaderValue::from_str(&self.user_agent)
            .map_err(|_| BuildError::UserAgent(self.user_agent.clone()))?;
        let resolver = GuardedResolver::new(self.resolver, self.policy.clone(), self.limits.dns);
        let client = reqwest::Client::builder()
            // A proxy from the environment would make the connection, and so the address
            // check, someone else's.
            .no_proxy()
            // reqwest retries some failed requests by default (an HTTP/2 stream the server
            // refused, a graceful GOAWAY). A monitor must see every failure, and a hidden
            // retry would also skew the timings.
            .retry(reqwest::retry::never())
            // Redirects are followed by hand, so every hop is checked before it is requested.
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .dns_resolver(resolver)
            // Covers DNS, TCP and TLS together; the resolver has its own, shorter limit inside.
            .connect_timeout(self.limits.connect)
            .user_agent(user_agent);
        #[cfg(feature = "test-tls-root")]
        let client = match &self.test_root {
            Some(der) => client.tls_certs_only([reqwest::Certificate::from_der(der)
                .map_err(|error| BuildError::Client(describe(&error)))?]),
            None => client,
        };
        let client = client
            .build()
            .map_err(|error| BuildError::Client(describe(&error.without_url())))?;
        Ok(Fetcher {
            client,
            policy: self.policy,
            clock: self.clock,
            limits: self.limits,
        })
    }
}

/// The hardened fetcher. Cheap to clone: clones share the connection pool.
#[derive(Clone)]
pub struct Fetcher {
    client: reqwest::Client,
    policy: AddressPolicy,
    clock: Arc<dyn Clock>,
    limits: Limits,
}

impl fmt::Debug for Fetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fetcher")
            .field("policy", &self.policy)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl Fetcher {
    pub fn builder(policy: AddressPolicy) -> FetcherBuilder {
        FetcherBuilder {
            policy,
            resolver: Arc::new(SystemResolver::default()),
            clock: Arc::new(SystemClock),
            limits: Limits::default(),
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            #[cfg(feature = "test-tls-root")]
            test_root: None,
        }
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn policy(&self) -> &AddressPolicy {
        &self.policy
    }

    /// Fetches one URL. Never panics and always returns a record.
    pub async fn fetch(&self, request: &FetchRequest) -> Fetch {
        let started_at = self.clock.now();
        let start = Instant::now();
        let total = request.total.min(self.limits.max_total);
        let scheme = request.credentials.as_deref();
        let redaction = request.shown_by();
        let mut record = FetchRecord::new(started_at, request.kind, redaction.url(&request.url));
        let mut location = request.url.clone();
        location.set_fragment(None);
        let mut attempt = Attempt {
            fetcher: self,
            kind: request.kind,
            scheme,
            redaction: &redaction,
            started_at,
            start,
            total,
            deadline: after(start, total),
            sent: Secrets::default(),
            location,
        };
        let outcome = attempt.run(&mut record).await;
        record.elapsed = signed(start.elapsed());
        // Servers chose much of what the record and the failure hold (headers, Location
        // URLs, host names, error texts), and may have echoed a secret the fetch sent.
        record.scrub(&attempt.sent);
        let outcome = outcome.map_err(|failure| {
            FetchFailure::new(failure.kind, attempt.sent.scrub(&failure.detail))
        });
        Fetch::new(record, outcome, attempt.location)
    }
}

/// One fetch in progress: the request's settings and its clock.
struct Attempt<'a> {
    fetcher: &'a Fetcher,
    kind: RequestKind,
    scheme: Option<&'a dyn CredentialScheme>,
    redaction: &'a Redaction,
    started_at: Timestamp,
    start: Instant,
    total: Duration,
    deadline: Instant,
    /// Every secret value sent so far: the scheme's and those redaction hides in each URL.
    sent: Secrets,
    /// The URL requested last, as the chain wrote it (never with the scheme's additions):
    /// the fetch's final URL.
    location: Url,
}

impl Attempt<'_> {
    async fn run(&mut self, record: &mut FetchRecord) -> Result<Bytes, FetchFailure> {
        let mut current = self.location.clone();
        check_target(&current, &self.fetcher.policy).map_err(|rejection| blocked(&rejection))?;
        let origin = current.origin();
        // Once the chain leaves the endpoint's origin, credentials stay off for the rest of
        // it, even if it comes back: the server that sent us away chose where we land.
        let mut with_credentials = true;
        let mut visited = vec![current.clone()];
        let response = loop {
            let response = self.send(&current, with_credentials, record).await?;
            let Some(next) = self.next_hop(&current, &response, &visited, record)? else {
                break response;
            };
            if next.origin() != origin {
                with_credentials = false;
            }
            visited.push(next.clone());
            record.response = None;
            self.location.clone_from(&next);
            current = next;
        };
        self.read_body(response, record).await
    }

    /// Sends one request and records its response's headers when they arrive. The secrets
    /// the request carries are kept first, so its own response is scrubbed of them.
    async fn send(
        &mut self,
        url: &Url,
        with_credentials: bool,
        record: &mut FetchRecord,
    ) -> Result<Response, FetchFailure> {
        let (url, headers, sent) = self.prepare(url, with_credentials)?;
        self.sent.extend(sent);
        self.sent
            .extend_hidden(self.redaction.url_and_hidden(&url).1);
        let sending = self.fetcher.client.get(url).headers(headers).send();
        let first_byte = self.fetcher.limits.first_byte;
        let first_byte_by = after(Instant::now(), first_byte);
        match timeout_at(first_byte_by.min(self.deadline), sending).await {
            Ok(Ok(response)) => {
                record.response = Some(ResponseRecord {
                    status: response.status().as_u16(),
                    server_ip: response.remote_addr().map(|address| address.ip()),
                    headers: capture_headers(response.headers(), &self.sent),
                    time_to_first_byte: signed(self.start.elapsed()),
                    bytes: 0,
                });
                Ok(response)
            }
            Ok(Err(error)) => Err(self.classify(error)),
            Err(_) if self.deadline <= first_byte_by => {
                Err(self.out_of_time("no response headers yet"))
            }
            Err(_) => Err(FetchFailure::new(
                FailureKind::Timeout,
                format!("no response headers within {:#}", signed(first_byte)),
            )),
        }
    }

    /// The URL and headers of one request, with the scheme's credentials when they go to it.
    /// Something the scheme was refused fails the request as blocked before it is sent, even
    /// when the scheme ignored the error: a request it did not mean to make would read as a
    /// stream fault (a 403 for a missing header), and the cause belongs in the failure. The
    /// failure names what was refused, never a value. Also returns every value the scheme set.
    fn prepare(
        &self,
        url: &Url,
        with_credentials: bool,
    ) -> Result<(Url, HeaderMap, Vec<SecretString>), FetchFailure> {
        let Some(scheme) = self.scheme.filter(|_| with_credentials) else {
            return Ok((url.clone(), HeaderMap::new(), Vec::new()));
        };
        let mut outgoing = OutgoingRequest::new(url.clone(), self.started_at);
        scheme
            .apply(&mut outgoing)
            .and_then(|()| outgoing.into_parts(&scheme.secret_query_names()))
            .map_err(|error| {
                FetchFailure::new(
                    FailureKind::Blocked,
                    format!("the {} credentials were refused: {error}", scheme.kind()),
                )
            })
    }

    /// Where a response redirects to, after every rule is checked; `None` when it is final.
    fn next_hop(
        &self,
        current: &Url,
        response: &Response,
        visited: &[Url],
        record: &mut FetchRecord,
    ) -> Result<Option<Url>, FetchFailure> {
        let status = response.status().as_u16();
        // 300, 304 and 305 are 3xx answers, not redirects to follow.
        if !matches!(status, 301 | 302 | 303 | 307 | 308) {
            return Ok(None);
        }
        // A missing, empty or unparsable Location is the server's fault, said as its status.
        // An empty one must be caught before joining: it resolves to the URL itself and would
        // read as a redirect loop.
        let mut next = response
            .headers()
            .get(LOCATION)
            .and_then(|location| std::str::from_utf8(location.as_bytes()).ok())
            .map(str::trim)
            .filter(|location| !location.is_empty())
            .and_then(|location| current.join(location).ok())
            .ok_or_else(|| {
                FetchFailure::new(
                    FailureKind::HttpStatus(status),
                    "redirect without a usable Location",
                )
            })?;
        next.set_fragment(None);
        let shown = self.redaction.url(&next);
        record.redirects.push(Redirect {
            status,
            to: shown.clone(),
        });
        let refuse = |rejection: Rejection| {
            FetchFailure::new(
                FailureKind::Blocked,
                format!("redirect to {shown} refused: {rejection}"),
            )
        };
        if record.redirects.len() > MAX_REDIRECTS {
            return Err(refuse(Rejection::TooManyRedirects));
        }
        check_redirect(current, &next).map_err(refuse)?;
        check_target(&next, &self.fetcher.policy).map_err(refuse)?;
        if visited.contains(&next) {
            return Err(refuse(Rejection::Loop));
        }
        Ok(Some(next))
    }

    /// Reads the final response's body chunk by chunk, counting decompressed bytes against
    /// the cap so a compression bomb is cut early, and keeping the bytes only for playlists.
    async fn read_body(
        &self,
        mut response: Response,
        record: &mut FetchRecord,
    ) -> Result<Bytes, FetchFailure> {
        let status = response.status();
        if !status.is_success() {
            return Err(FetchFailure::new(
                FailureKind::HttpStatus(status.as_u16()),
                status.canonical_reason().unwrap_or_default(),
            ));
        }
        let kind = self.kind;
        let cap = self.fetcher.limits.body_cap(kind);
        // Known only for bodies that arrive uncompressed; a compressed one is counted below.
        if let Some(declared) = response.content_length()
            && declared > cap
        {
            return Err(FetchFailure::new(
                FailureKind::TooLarge,
                format!(
                    "the server declared {declared} bytes, over the {cap}-byte limit for a {kind}"
                ),
            ));
        }
        let mut body = BytesMut::new();
        let mut read: u64 = 0;
        let outcome = loop {
            match timeout_at(self.deadline, response.chunk()).await {
                Err(_) => break Err(self.out_of_time(&format!("{read} bytes of the body read"))),
                Ok(Err(error)) => break Err(self.classify(error)),
                Ok(Ok(None)) => break Ok(()),
                Ok(Ok(Some(chunk))) => {
                    read = read.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
                    if read > cap {
                        break Err(FetchFailure::new(
                            FailureKind::TooLarge,
                            format!("the body passed the {cap}-byte limit for a {kind}"),
                        ));
                    }
                    if kind.keeps_body() {
                        body.extend_from_slice(&chunk);
                    }
                }
            }
        };
        if let Some(response) = record.response.as_mut() {
            response.bytes = read;
        }
        outcome.map(|()| body.freeze())
    }

    fn out_of_time(&self, phase: &str) -> FetchFailure {
        FetchFailure::new(
            FailureKind::Timeout,
            format!(
                "the request did not finish within its {:#} limit ({phase})",
                signed(self.total)
            ),
        )
    }

    /// Maps a reqwest error to a failure kind. The guarded resolver's own errors travel
    /// inside reqwest's connect error, so the source chain is searched for them first.
    fn classify(&self, error: reqwest::Error) -> FetchFailure {
        // The URL may carry credentials; the record already has the redacted one.
        let error = error.without_url();
        if let Some(resolve) = find_source::<ResolveError>(&error) {
            let kind = match resolve {
                ResolveError::Refused { .. } => FailureKind::Blocked,
                ResolveError::TimedOut { .. } | ResolveError::GaveUp { .. } => FailureKind::Timeout,
                ResolveError::Failed { .. } | ResolveError::NoAddress { .. } => {
                    FailureKind::Network
                }
            };
            return FetchFailure::new(kind, resolve.to_string());
        }
        if error.is_timeout() && error.is_connect() {
            return FetchFailure::new(
                FailureKind::Timeout,
                format!(
                    "could not connect within {:#}",
                    signed(self.fetcher.limits.connect)
                ),
            );
        }
        let kind = if error.is_timeout() {
            FailureKind::Timeout
        } else {
            FailureKind::Network
        };
        FetchFailure::new(kind, describe(&error))
    }
}

fn blocked(rejection: &Rejection) -> FetchFailure {
    FetchFailure::new(FailureKind::Blocked, rejection.to_string())
}

fn find_source<'a, T: StdError + 'static>(error: &'a (dyn StdError + 'static)) -> Option<&'a T> {
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(found) = error.downcast_ref::<T>() {
            return Some(found);
        }
        current = error.source();
    }
    None
}

/// An error and its causes on one line, without the repeats reqwest and hyper add.
fn describe(error: &(dyn StdError + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current = Some(error);
    while let Some(error) = current {
        let text = error.to_string();
        if !parts.iter().any(|part| part.contains(&text)) {
            parts.push(text);
        }
        current = error.source();
    }
    parts.join(": ")
}

fn signed(duration: Duration) -> SignedDuration {
    SignedDuration::try_from(duration).unwrap_or(SignedDuration::MAX)
}

/// `start + duration`, saturating at a day for durations no clock can add.
fn after(start: Instant, duration: Duration) -> Instant {
    start
        .checked_add(duration)
        .unwrap_or_else(|| start + Duration::from_secs(86_400))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadlines_and_durations_saturate_instead_of_panicking() {
        let now = Instant::now();
        assert_eq!(
            after(now, Duration::from_secs(1)),
            now + Duration::from_secs(1)
        );
        assert_eq!(after(now, Duration::MAX), now + Duration::from_secs(86_400));
        assert_eq!(
            signed(Duration::from_millis(1500)),
            SignedDuration::from_millis(1500)
        );
        assert_eq!(signed(Duration::MAX), SignedDuration::MAX);
    }

    #[test]
    fn an_error_chain_reads_as_one_line_without_repeats() {
        #[derive(Debug, thiserror::Error)]
        #[error("outer: inner failed")]
        struct Outer(#[source] Inner);
        #[derive(Debug, thiserror::Error)]
        #[error("inner failed")]
        struct Inner(#[source] std::io::Error);
        let error = Outer(Inner(std::io::Error::other("reset by peer")));
        assert_eq!(describe(&error), "outer: inner failed: reset by peer");
    }
}
