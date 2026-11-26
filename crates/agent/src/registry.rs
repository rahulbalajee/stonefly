//! The kinds an agent can probe, each behind a port with a registry (plan 4.0): where an
//! endpoint's URL comes from ([`SourceResolver`]), what is added to its requests (the fetcher's
//! `CredentialScheme`) and how its manifests are read (the media crate's `ManifestReader`).
//!
//! The agent advertises exactly what is registered here when it registers (ADR 0013), so the
//! server never assigns it an endpoint it cannot probe. A new kind is a new adapter and one
//! line here; sessions do not change.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use secrecy::SecretString;
use stonefly_domain::monitoring::AllowedHosts;
use stonefly_infra_http::{
    CredentialError, CredentialKind, CredentialScheme, CredentialSpec, OutgoingRequest, Redaction,
    StaticCredentials,
};
use stonefly_infra_media::{ManifestFormat, ManifestReader, reader_for};
use stonefly_protocol::{Capabilities, Credential, SecretValue, Source};
use url::Url;

/// Where an endpoint's playback URL comes from, and when to ask again.
#[async_trait]
pub trait SourceResolver: Send + Sync {
    /// The kind's stable name, as endpoints store it (`static`).
    fn kind(&self) -> &'static str;

    /// The URL to probe now. An error names what is wrong, never a URL or a token, and says
    /// whether it may pass: [`Unusable::Transient`] when the resolver, or a service it asks,
    /// is unavailable or too slow; [`Unusable::Permanent`] when the source as stored can never
    /// give a URL.
    async fn resolve(&self, source: &Source) -> Result<Resolved, Unusable>;
}

/// A resolved source. `Debug` shows the URL redacted: a source's URL carries its token.
#[derive(Clone, PartialEq, Eq)]
pub struct Resolved {
    pub url: Url,
    /// Resolve again after this long (a URL whose token expires); `None` keeps it for the
    /// whole session.
    pub refresh_after: Option<Duration>,
}

impl std::fmt::Debug for Resolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolved")
            .field("url", &Redaction::new().url(&self.url).as_str())
            .field("refresh_after", &self.refresh_after)
            .finish()
    }
}

/// Why an assignment cannot be probed by this agent. Says which part and why, never a secret.
///
/// Whether it may pass decides what the endpoint reads (ADR 0012): the agent's own blindness
/// is no evidence about the stream, so a transient one reports nothing and the endpoint reads
/// unknown; an assignment that can never be probed as it is reports a failed read saying why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Unusable {
    /// Not now: a resolver, or the service behind it, is unavailable or too slow. Nothing is
    /// reported for the endpoint while it lasts; the agent logs it, counts it and asks again.
    #[error("{0}")]
    Transient(String),
    /// Not as the assignment stands: a format, source kind or credential this agent cannot
    /// use, a stored URL that does not parse. Reported as a failed read until it changes.
    #[error("{0}")]
    Permanent(String),
}

impl Unusable {
    /// Why, for an operator.
    pub fn reason(&self) -> &str {
        match self {
            Self::Transient(reason) | Self::Permanent(reason) => reason,
        }
    }
}

/// The `static` kind: the stored URL, as it is.
#[derive(Debug, Clone, Copy, Default)]
pub struct StaticSource;

#[async_trait]
impl SourceResolver for StaticSource {
    fn kind(&self) -> &'static str {
        "static"
    }

    async fn resolve(&self, source: &Source) -> Result<Resolved, Unusable> {
        match source {
            Source::Static { url } => {
                let url = Url::parse(url).map_err(|error| {
                    Unusable::Permanent(format!(
                        "the endpoint's static URL does not parse: {error}"
                    ))
                })?;
                Ok(Resolved {
                    url,
                    refresh_after: None,
                })
            }
        }
    }
}

/// The stable name of a source's kind.
fn source_kind(source: &Source) -> &'static str {
    match source {
        Source::Static { .. } => "static",
    }
}

/// Every kind this agent supports.
pub struct Registries {
    sources: BTreeMap<&'static str, Arc<dyn SourceResolver>>,
}

impl std::fmt::Debug for Registries {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registries")
            .field("capabilities", &self.capabilities())
            .finish()
    }
}

impl Default for Registries {
    fn default() -> Self {
        Self::builtin()
    }
}

impl Registries {
    /// The kinds this build ships: the `static` source, every credential kind of the fetcher
    /// and every manifest format of the media crate.
    pub fn builtin() -> Self {
        Self {
            sources: BTreeMap::new(),
        }
        .with_source(Arc::new(StaticSource))
    }

    /// Registers (or replaces) the resolver of one source kind.
    #[must_use]
    pub fn with_source(mut self, resolver: Arc<dyn SourceResolver>) -> Self {
        self.sources.insert(resolver.kind(), resolver);
        self
    }

    /// What the agent tells the server it can probe.
    pub fn capabilities(&self) -> Capabilities {
        Capabilities {
            source_kinds: self.sources.keys().map(|kind| (*kind).to_owned()).collect(),
            credential_kinds: CredentialKind::ALL
                .iter()
                .map(|kind| kind.as_str().to_owned())
                .collect(),
            formats: ManifestFormat::ALL
                .iter()
                .map(|format| format.as_str().to_owned())
                .collect(),
        }
    }

    pub async fn resolve(&self, source: &Source) -> Result<Resolved, Unusable> {
        let kind = source_kind(source);
        let resolver = self.sources.get(kind).ok_or_else(|| {
            Unusable::Permanent(format!("this agent has no resolver for source kind {kind}"))
        })?;
        resolver.resolve(source).await
    }

    /// The reader of a format, by its stable name.
    pub fn reader(&self, format: &str) -> Result<&'static dyn ManifestReader, Unusable> {
        ManifestFormat::parse(format)
            .map(reader_for)
            .ok_or_else(|| {
                Unusable::Permanent(format!("this agent cannot read the format {format:?}"))
            })
    }

    /// The scheme of a credential, sent only to the hosts the auth profile allows: the agent
    /// checks every request, redirects included, before adding it (ADR 0014). A credential
    /// without a usable list of hosts is refused, never sent everywhere. When `endpoint` is
    /// https the credential is never sent over plain http, even to an allowed host a playlist
    /// lists: such a request fails as blocked, unsent, saying why.
    pub fn credential(
        &self,
        credential: &Credential,
        allowed_hosts: &[String],
        endpoint: &Url,
    ) -> Result<Arc<dyn CredentialScheme>, Unusable> {
        let hosts = AllowedHosts::parse(allowed_hosts).map_err(|errors| {
            Unusable::Permanent(format!(
                "the credential's allowed hosts are unusable: {errors}"
            ))
        })?;
        let spec = match credential {
            Credential::Static {
                headers,
                query_parameters,
                cookies,
                bearer_token,
            } => CredentialSpec::Static(
                static_credentials(headers, query_parameters, cookies, bearer_token.as_ref())
                    .map_err(|error| {
                        Unusable::Permanent(format!("the static credential is unusable: {error}"))
                    })?,
            ),
        };
        Ok(Arc::new(HostBound {
            inner: spec.into_scheme(),
            hosts,
            https_only: endpoint.scheme() == "https",
        }))
    }
}

fn secret(value: &SecretValue) -> SecretString {
    value.clone().into_inner()
}

fn static_credentials(
    headers: &[(String, SecretValue)],
    query_parameters: &[(String, SecretValue)],
    cookies: &[(String, SecretValue)],
    bearer_token: Option<&SecretValue>,
) -> Result<StaticCredentials, CredentialError> {
    let mut credentials = StaticCredentials::new();
    for (name, value) in headers {
        credentials = credentials.header(name, secret(value))?;
    }
    for (name, value) in query_parameters {
        credentials = credentials.query(name, secret(value))?;
    }
    for (name, value) in cookies {
        credentials = credentials.cookie(name, secret(value))?;
    }
    if let Some(token) = bearer_token {
        credentials = credentials.bearer(secret(token))?;
    }
    Ok(credentials)
}

/// A credential scheme that applies itself only to requests whose host the auth profile
/// allows. The fetcher calls it for every request and every redirect hop it would send
/// credentials on, so a segment on another CDN host, or a redirect the server chose, gets none.
struct HostBound {
    inner: Arc<dyn CredentialScheme>,
    hosts: AllowedHosts,
    /// The endpoint is https: the credential goes over https only.
    https_only: bool,
}

impl CredentialScheme for HostBound {
    fn kind(&self) -> CredentialKind {
        self.inner.kind()
    }

    fn apply(&self, request: &mut OutgoingRequest) -> Result<(), CredentialError> {
        let host = request.url().host_str().unwrap_or_default();
        if self.hosts.permits(host) {
            // A playlist of an https endpoint may list a plain http URI on an allowed host;
            // the fetcher refuses such a downgrade on a redirect but follows what a playlist
            // lists. No auth profile can opt in to sending a credential in clear, so the
            // request fails as blocked, unsent, rather than going without it and reading as a
            // stream fault (a 403).
            if self.https_only && request.url().scheme() != "https" {
                tracing::warn!(
                    host,
                    "credential withheld: an https endpoint lists a plain http URI"
                );
                metrics::counter!("stonefly_agent_credentials_downgrades_refused_total")
                    .increment(1);
                return Err(CredentialError::Downgrade);
            }
            return self.inner.apply(request);
        }
        // The host is not secret; the request goes without the credential.
        tracing::debug!(
            host,
            "credential withheld: the host is not on the auth profile's list"
        );
        metrics::counter!("stonefly_agent_credentials_withheld_total").increment(1);
        Ok(())
    }

    fn secret_query_names(&self) -> Vec<String> {
        self.inner.secret_query_names()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

    use jiff::Timestamp;
    use secrecy::ExposeSecret;

    use super::*;

    fn credential() -> Credential {
        Credential::Static {
            headers: vec![(
                "x-token".to_owned(),
                SecretValue::from("h3ader-secret".to_owned()),
            )],
            query_parameters: vec![(
                "token".to_owned(),
                SecretValue::from("qu3ry-secret".to_owned()),
            )],
            cookies: Vec::new(),
            bearer_token: None,
        }
    }

    fn endpoint(scheme: &str) -> Url {
        Url::parse(&format!("{scheme}://cdn.example.com/live/master.m3u8")).unwrap()
    }

    #[test]
    fn a_credential_of_an_https_endpoint_never_goes_over_plain_http() {
        let registries = Registries::builtin();
        let hosts = ["cdn.example.com".to_owned(), "other.example.com".to_owned()];
        let scheme = registries
            .credential(&credential(), &hosts, &endpoint("https"))
            .unwrap();
        // A plain http URI on an allowed host, as a playlist may list: refused, nothing set.
        let mut request = OutgoingRequest::new(
            Url::parse("http://cdn.example.com/live/low/index.m3u8").unwrap(),
            Timestamp::UNIX_EPOCH,
        );
        assert_eq!(scheme.apply(&mut request), Err(CredentialError::Downgrade));
        assert!(request.headers().get("x-token").is_none());
        assert_eq!(request.url().query(), None);
        // Over https it goes as before.
        let request = apply(scheme.as_ref(), "https://other.example.com/live/1.ts");
        assert_eq!(request.headers()["x-token"], "h3ader-secret");
        // A host off the list gets nothing either way, and is not refused for it.
        let request = apply(scheme.as_ref(), "http://elsewhere.example.org/live/1.ts");
        assert!(request.headers().get("x-token").is_none());
        // An http endpoint's credential already goes over http: nothing changes for it.
        let plain = registries
            .credential(&credential(), &hosts, &endpoint("http"))
            .unwrap();
        let request = apply(plain.as_ref(), "http://cdn.example.com/live/low/index.m3u8");
        assert_eq!(request.headers()["x-token"], "h3ader-secret");
    }

    fn apply(scheme: &dyn CredentialScheme, url: &str) -> OutgoingRequest {
        let mut request = OutgoingRequest::new(Url::parse(url).unwrap(), Timestamp::UNIX_EPOCH);
        scheme.apply(&mut request).unwrap();
        request
    }

    #[test]
    fn a_credential_goes_only_to_the_hosts_its_profile_allows() {
        let registries = Registries::builtin();
        let scheme = registries
            .credential(
                &credential(),
                &[
                    "cdn.example.com".to_owned(),
                    "*.edge.example.net".to_owned(),
                ],
                &endpoint("https"),
            )
            .unwrap();
        assert_eq!(scheme.kind(), CredentialKind::Static);
        assert_eq!(scheme.secret_query_names(), ["token"]);

        for allowed in [
            "https://cdn.example.com/live/master.m3u8",
            "https://a.edge.example.net/live/1.ts",
        ] {
            let request = apply(scheme.as_ref(), allowed);
            assert_eq!(request.headers()["x-token"], "h3ader-secret", "{allowed}");
            assert!(
                request
                    .url()
                    .query()
                    .unwrap()
                    .contains("token=qu3ry-secret")
            );
        }
        for refused in [
            "https://other.example.com/live/1.ts",
            "https://edge.example.net/live/1.ts",
            "https://cdn.example.com.attacker.example/live/1.ts",
            "http://192.0.2.10/live/1.ts",
        ] {
            let request = apply(scheme.as_ref(), refused);
            assert!(request.headers().is_empty(), "{refused}");
            assert_eq!(request.url().query(), None, "{refused}");
        }
    }

    #[test]
    fn a_credential_without_usable_hosts_is_refused_and_errors_quote_no_value() {
        let registries = Registries::builtin();
        let Err(error) = registries.credential(&credential(), &[], &endpoint("https")) else {
            panic!("a credential without hosts was accepted");
        };
        assert!(error.reason().contains("allowed hosts"), "{error}");

        let bad = Credential::Static {
            headers: vec![(
                "Host".to_owned(),
                SecretValue::from("v4lue-secret".to_owned()),
            )],
            query_parameters: Vec::new(),
            cookies: Vec::new(),
            bearer_token: Some(SecretValue::from("not a b64 token!".to_owned())),
        };
        let Err(error) =
            registries.credential(&bad, &["cdn.example.com".to_owned()], &endpoint("https"))
        else {
            panic!("a reserved header was accepted");
        };
        assert!(!error.reason().contains("v4lue-secret"), "{error}");
        assert!(error.reason().contains("host"), "{error}");
    }

    #[test]
    fn a_resolved_source_never_shows_its_token() {
        let resolved = Resolved {
            url: Url::parse("https://cdn.example.com/live/master.m3u8?token=s3cr3t").unwrap(),
            refresh_after: Some(Duration::from_secs(60)),
        };
        let shown = format!("{resolved:?}");
        assert!(!shown.contains("s3cr3t"), "{shown}");
        assert!(
            shown.contains("cdn.example.com/live/master.m3u8?token=REDACTED"),
            "{shown}"
        );
        assert!(shown.contains("60s"), "{shown}");
    }

    #[tokio::test]
    async fn the_registries_advertise_what_they_hold() {
        let registries = Registries::builtin();
        let capabilities = registries.capabilities();
        assert_eq!(capabilities.source_kinds, ["static"]);
        assert_eq!(capabilities.credential_kinds, ["static"]);
        assert_eq!(capabilities.formats, ["hls"]);
        assert!(format!("{registries:?}").contains("static"));

        let resolved = registries
            .resolve(&Source::Static {
                url: "https://cdn.example.com/live/master.m3u8?t=1".to_owned(),
            })
            .await
            .unwrap();
        assert_eq!(resolved.url.host_str(), Some("cdn.example.com"));
        assert_eq!(resolved.refresh_after, None);
        let error = registries
            .resolve(&Source::Static {
                url: "not a url".to_owned(),
            })
            .await
            .unwrap_err();
        assert!(!error.reason().contains("not a url"), "{error}");
        assert!(matches!(error, Unusable::Permanent(_)), "{error:?}");

        assert_eq!(
            registries.reader("hls").unwrap().format(),
            ManifestFormat::Hls
        );
        assert!(registries.reader("dash").is_err());
        let secret = SecretValue::from("x".to_owned());
        assert_eq!(super::secret(&secret).expose_secret(), "x");
    }
}
