//! The hosts an auth profile's credential may be sent to.
//!
//! A credential goes wherever its endpoint's URL points. Without a limit, anyone who may edit
//! endpoints could attach a profile to a URL on a host they control, or move an endpoint's URL
//! there, and collect the secrets once agents send them. So every profile names the hosts it
//! is for, and an endpoint can use it only with a URL on one of them.

use std::fmt;

use crate::{ValidationError, ValidationErrors, Validator};

const FIELD: &str = "allowed_hosts";

/// One entry: a host name matched exactly, or `*.` and a domain, which matches every host below
/// that domain (not the domain itself).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HostPattern {
    Exact(String),
    Subdomains(String),
}

impl HostPattern {
    /// Whether a URL host (lowercase, as URLs normalise it) is covered.
    pub fn permits(&self, host: &str) -> bool {
        match self {
            Self::Exact(name) => host == name,
            Self::Subdomains(domain) => host
                .strip_suffix(domain.as_str())
                .and_then(|rest| rest.strip_suffix('.'))
                .is_some_and(|label| !label.is_empty()),
        }
    }

    /// A stored entry, trusted: `*.` makes it a wildcard.
    fn restore(stored: String) -> Self {
        match stored.strip_prefix("*.") {
            Some(domain) => Self::Subdomains(domain.to_owned()),
            None => Self::Exact(stored),
        }
    }
}

impl fmt::Display for HostPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact(name) => f.write_str(name),
            Self::Subdomains(domain) => write!(f, "*.{domain}"),
        }
    }
}

/// The hosts a profile's credential may be sent to: 1 to [`AllowedHosts::MAX`] entries, each a
/// lowercase host name (`cdn.example.com`) or `*.` and a domain of at least two labels
/// (`*.example.com`). IPv4 addresses match as written; IPv6 addresses are not supported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedHosts(Vec<HostPattern>);

impl AllowedHosts {
    pub const MAX: usize = 50;
    const MAX_HOST_LEN: usize = 253;

    /// Checks every entry and reports each problem by its position (`host 2`). Entries are
    /// trimmed and lowercased; a repeat is refused rather than dropped, so the list stored is
    /// the list sent.
    pub fn parse<S: AsRef<str>>(raw: &[S]) -> Result<Self, ValidationErrors> {
        if raw.is_empty() || raw.len() > Self::MAX {
            return Err(ValidationError::new(
                FIELD,
                format!(
                    "must list 1 to {} hosts the credential may be sent to",
                    Self::MAX
                ),
            )
            .into());
        }
        let mut v = Validator::default();
        let mut patterns: Vec<HostPattern> = Vec::with_capacity(raw.len());
        for (index, entry) in raw.iter().enumerate() {
            let position = index + 1;
            let Some(pattern) = v.check(parse_entry(position, entry.as_ref())) else {
                continue;
            };
            match patterns.iter().position(|seen| *seen == pattern) {
                Some(first) => v.push(ValidationError::new(
                    FIELD,
                    format!("host {position} repeats host {}", first + 1),
                )),
                None => patterns.push(pattern),
            }
        }
        v.finish(|| Some(Self(patterns)))
    }

    /// Stored entries, trusted as they passed [`Self::parse`] when they were written. Only
    /// repositories call this.
    pub fn restore<I>(stored: I) -> Self
    where
        I: IntoIterator<Item = String>,
    {
        Self(stored.into_iter().map(HostPattern::restore).collect())
    }

    /// Whether a URL host (lowercase) is covered by any entry.
    pub fn permits(&self, host: &str) -> bool {
        self.0.iter().any(|pattern| pattern.permits(host))
    }

    pub fn iter(&self) -> impl Iterator<Item = &HostPattern> {
        self.0.iter()
    }

    /// The entries as written (`*.example.com` for a wildcard).
    pub fn to_strings(&self) -> Vec<String> {
        self.0.iter().map(ToString::to_string).collect()
    }
}

fn parse_entry(position: usize, raw: &str) -> Result<HostPattern, ValidationError> {
    let invalid = |reason: &str| {
        Err(ValidationError::new(
            FIELD,
            format!("host {position}: {reason}"),
        ))
    };
    let entry = raw.trim().to_ascii_lowercase();
    if entry.is_empty() {
        return invalid("must not be empty");
    }
    if entry.contains("://") || entry.contains('/') {
        return invalid("write the host only, without a scheme or a path (cdn.example.com)");
    }
    if entry.contains(':') || entry.contains('[') {
        return invalid("write the host only, without a port; IPv6 addresses are not supported");
    }
    const WILDCARD_RULE: &str =
        "a wildcard must cover a domain of at least two labels, such as *.example.com";
    if entry == "*" || entry == "*." {
        return invalid(WILDCARD_RULE);
    }
    let (wildcard, name) = match entry.strip_prefix("*.") {
        Some(domain) => (true, domain),
        None => (false, entry.as_str()),
    };
    if name.contains('*') {
        return invalid("a wildcard may only start an entry, as in *.example.com");
    }
    if !name.is_ascii() {
        return invalid("write an international name in its ASCII form (xn--...)");
    }
    if name.len() > AllowedHosts::MAX_HOST_LEN {
        return invalid("must be at most 253 characters long");
    }
    let labels: Vec<&str> = name.split('.').collect();
    let well_formed = labels.iter().all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    });
    if !well_formed {
        return invalid(
            "must be a host name of letters, digits and hyphens between dots (cdn.example.com), \
             or *. and a domain (*.example.com)",
        );
    }
    if wildcard {
        let top_is_numeric = labels
            .last()
            .is_some_and(|label| label.chars().all(|c| c.is_ascii_digit()));
        if labels.len() < 2 || top_is_numeric {
            return invalid(WILDCARD_RULE);
        }
        return Ok(HostPattern::Subdomains(name.to_owned()));
    }
    Ok(HostPattern::Exact(name.to_owned()))
}
