//! The URL a viewer would play.

use url::Url;

use crate::ValidationError;

const FIELD: &str = "source.url";

/// An absolute `http` or `https` URL of a playlist, without user name, password or fragment.
///
/// Credentials never ride in the URL's user part: they belong in an auth profile, where they
/// are encrypted at rest and never returned by the API. The URL is kept in the form the fetcher
/// will send (WHATWG normalisation: lowercase host, default port dropped), and its host is
/// never changed afterwards. That matters for tokenized CDN URLs: Brightcove's CloudFront
/// viewer function refuses a token whose edge host differs from the request's Host.
///
/// Addresses (private ranges, loopback, metadata endpoints) are not judged here: DNS can change
/// after saving, so the fetcher checks the resolved address of every request instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackUrl(Url);

impl PlaybackUrl {
    /// Signed playback URLs carry long tokens in the path; 4 KiB leaves room for them while
    /// staying under every CDN's request-line limit.
    pub const MAX_LEN: usize = 4096;

    /// Errors describe the rule, never the URL: a rejected URL may still carry a token.
    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        Self::parse_as(
            raw,
            FIELD,
            "must not carry a user name or password; put credentials in an auth profile",
        )
    }

    /// As [`Self::parse`], for a URL given in `field` and refused with `userinfo` when it holds
    /// a user name or password: the advice depends on where the URL is used.
    pub(crate) fn parse_as(
        raw: &str,
        field: &'static str,
        userinfo: &'static str,
    ) -> Result<Self, ValidationError> {
        let invalid = |reason: &str| Err(ValidationError::new(field, reason));
        let raw = raw.trim();
        if raw.is_empty() {
            return invalid("must not be empty");
        }
        if raw.chars().count() > Self::MAX_LEN {
            return invalid("must be at most 4096 characters long");
        }
        // The URL parser silently drops tabs and line breaks inside a URL, so a pasted value
        // with one would be stored as something the operator never typed.
        if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return invalid("must not contain spaces or control characters");
        }
        let url = match Url::parse(raw) {
            Ok(url) => url,
            Err(err) => {
                return Err(ValidationError::new(
                    field,
                    format!("is not a valid URL ({err})"),
                ));
            }
        };
        if !matches!(url.scheme(), "http" | "https") {
            return invalid("must use http or https");
        }
        if !url.username().is_empty() || url.password().is_some() {
            return invalid(userinfo);
        }
        if url.host_str().is_none_or(str::is_empty) {
            return invalid("must name a host");
        }
        if url.fragment().is_some() {
            return invalid(
                "must not contain a fragment (the part after '#'), which is never sent to the server",
            );
        }
        if url.as_str().len() > Self::MAX_LEN {
            return invalid("must be at most 4096 characters long once normalised");
        }
        Ok(Self(url))
    }

    /// A stored URL, trusted as it passed [`Self::parse`] when it was written: only its shape
    /// is checked, so a rule tightened later does not reject it. Only repositories call this.
    pub fn restore(stored: &str) -> Result<Self, ValidationError> {
        Url::parse(stored)
            .map(Self)
            .map_err(|_| ValidationError::new(FIELD, "is not a URL"))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// The URL as parsed: its path, query and their pieces as the fetcher sends them.
    pub fn as_url(&self) -> &Url {
        &self.0
    }

    /// The host as written in the URL, IPv6 literals in brackets. Safe to log and audit, unlike
    /// the path and query, which may carry tokens.
    pub fn host(&self) -> &str {
        self.0.host_str().unwrap_or_default()
    }

    /// Which parts of `other` differ from this URL, without either value: what an audit entry
    /// can say about a URL whose path or query carries a token.
    pub fn differences(&self, other: &Self) -> UrlDifferences {
        let (a, b) = (&self.0, &other.0);
        UrlDifferences {
            scheme: a.scheme() != b.scheme(),
            host: a.host_str() != b.host_str(),
            port: a.port_or_known_default() != b.port_or_known_default(),
            path: a.path() != b.path(),
            query: a.query() != b.query(),
        }
    }
}

/// The parts in which two playback URLs differ. Booleans only, so it can be recorded anywhere.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UrlDifferences {
    pub scheme: bool,
    pub host: bool,
    pub port: bool,
    pub path: bool,
    pub query: bool,
}
