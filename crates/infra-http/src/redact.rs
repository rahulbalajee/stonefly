//! What of a URL may be recorded.
//!
//! Brightcove viewer URLs carry their credential in the path:
//! `https://<cdn>/<job>/<region>/<account>/<pathmap JWT>/<file>`, and the pathmap token has no
//! expiry, so a recorded URL would grant playback for good. Forensic-watermark jobs carry
//! `/wmt:<jwt>/` instead. Other CDNs put tokens in the query. So every URL that reaches a record,
//! a failure or a log goes through here first: query values become `REDACTED` unless the
//! endpoint opts in, and path segments that look like JWTs become `REDACTED` always.

use std::fmt;

use url::Url;

/// What a redacted value is replaced with.
pub const REDACTED: &str = "REDACTED";

/// How much of a URL's query a record may keep. Path tokens and the query parameters a
/// credential scheme adds are redacted whatever this says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Redaction {
    keep_query_values: bool,
    secret_query_names: Vec<String>,
}

impl Redaction {
    /// Redacts every query value: the default for an endpoint.
    pub fn new() -> Self {
        Self::default()
    }

    /// Keeps query values, for an endpoint whose operator opted in because the query holds
    /// nothing secret and its values help diagnose (a rendition selector, a session id).
    /// Values that look like JWTs are still redacted.
    #[must_use]
    pub fn keep_query_values(mut self) -> Self {
        self.keep_query_values = true;
        self
    }

    /// Query parameters whose values are always redacted: those a credential scheme adds.
    #[must_use]
    pub fn with_secret_query_names(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.secret_query_names.extend(names);
        self
    }

    /// The URL as a record may show it. Credentials in the URL's authority and the fragment
    /// are dropped too: the fetcher refuses the first and never sends the second.
    pub fn url(&self, url: &Url) -> RedactedUrl {
        let mut shown = format!("{}://", url.scheme());
        if let Some(host) = url.host_str() {
            shown.push_str(host);
        }
        if let Some(port) = url.port() {
            shown.push_str(&format!(":{port}"));
        }
        let path: Vec<String> = url.path().split('/').map(redact_segment).collect();
        shown.push_str(&path.join("/"));
        if let Some(query) = url.query() {
            let pairs: Vec<String> = query
                .split('&')
                .map(|pair| self.redact_pair(pair))
                .collect();
            shown.push('?');
            shown.push_str(&pairs.join("&"));
        }
        RedactedUrl(shown)
    }

    /// One `name=value` pair of a query, as written in the URL. The name is kept as written;
    /// the decision looks at the decoded name and value.
    fn redact_pair(&self, pair: &str) -> String {
        let Some((raw_name, raw_value)) = pair.split_once('=') else {
            return pair.to_owned();
        };
        if raw_value.is_empty() {
            return pair.to_owned();
        }
        let (name, value) = url::form_urlencoded::parse(pair.as_bytes())
            .next()
            .unwrap_or_default();
        let secret = !self.keep_query_values
            || self.secret_query_names.iter().any(|secret| *secret == name)
            || looks_like_jwt(&value);
        if secret {
            format!("{raw_name}={REDACTED}")
        } else {
            pair.to_owned()
        }
    }
}

/// A path segment, with a token replaced: the whole segment, or what follows a `name:` prefix
/// (the `wmt:<jwt>` form of watermarked jobs).
fn redact_segment(segment: &str) -> String {
    if looks_like_jwt(segment) {
        return REDACTED.to_owned();
    }
    match segment.split_once(':') {
        Some((prefix, token))
            if !prefix.is_empty()
                && prefix.bytes().all(|b| b.is_ascii_alphanumeric())
                && looks_like_jwt(token) =>
        {
            format!("{prefix}:{REDACTED}")
        }
        Some(_) | None => segment.to_owned(),
    }
}

/// A URL with its secrets removed. It can only be made by [`Redaction::url`], so a record
/// field of this type cannot hold a raw URL by mistake.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RedactedUrl(String);

impl RedactedUrl {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RedactedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A compact JWS: three base64url parts separated by dots, the first one a JSON header, which
/// in base64url always starts with `eyJ` (`{"`). The signature may be empty (`alg: none`).
fn looks_like_jwt(raw: &str) -> bool {
    let parts: Vec<&str> = raw.split('.').collect();
    let base64url = |part: &str| {
        part.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    match parts.as_slice() {
        [header, payload, signature] => {
            header.starts_with("eyJ")
                && !payload.is_empty()
                && base64url(header)
                && base64url(payload)
                && base64url(signature)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const JWT: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJzeW50aGV0aWMifQ.c3ludGhldGljLXNpZ25hdHVyZQ";

    fn redact(raw: &str, redaction: &Redaction) -> String {
        let url = Url::parse(raw).unwrap();
        redaction.url(&url).to_string()
    }

    #[test]
    fn query_values_are_redacted_and_names_kept() {
        assert_eq!(
            redact(
                "https://cdn.example.com/live/index.m3u8?token=abc123&rendition=720p&flag&empty=",
                &Redaction::new()
            ),
            "https://cdn.example.com/live/index.m3u8?token=REDACTED&rendition=REDACTED&flag&empty="
        );
    }

    #[test]
    fn an_endpoint_may_keep_query_values_but_never_secret_names_or_jwts() {
        let redaction = Redaction::new()
            .keep_query_values()
            .with_secret_query_names(["hdnts".to_owned()]);
        let raw = format!(
            "https://cdn.example.com/live/index.m3u8?rendition=720p&hdnts=exp%3D1~hmac%3Dff&t={JWT}"
        );
        assert_eq!(
            redact(&raw, &redaction),
            "https://cdn.example.com/live/index.m3u8?rendition=720p&hdnts=REDACTED&t=REDACTED"
        );
        // A secret name is matched after decoding, so an encoded name cannot slip through.
        assert_eq!(
            redact("https://cdn.example.com/?hdn%74s=secret", &redaction),
            "https://cdn.example.com/?hdn%74s=REDACTED"
        );
    }

    #[test]
    fn pathmap_and_watermark_tokens_in_the_path_are_redacted() {
        let pathmap =
            format!("https://live.example.com/job1/us-east-1/acct1/{JWT}/playlist.m3u8?x=1#frag");
        assert_eq!(
            redact(&pathmap, &Redaction::new().keep_query_values()),
            "https://live.example.com/job1/us-east-1/acct1/REDACTED/playlist.m3u8?x=1"
        );
        let watermark = format!("https://live.example.com/job1/wmt:{JWT}/rendition_1.m3u8");
        assert_eq!(
            redact(&watermark, &Redaction::new()),
            "https://live.example.com/job1/wmt:REDACTED/rendition_1.m3u8"
        );
    }

    #[test]
    fn credentials_in_the_authority_are_dropped_and_ports_kept() {
        assert_eq!(
            redact("http://user:hunter2@[::1]:8080/a/b.ts", &Redaction::new()),
            "http://[::1]:8080/a/b.ts"
        );
        assert_eq!(
            redact("https://example.com:443/", &Redaction::new()),
            "https://example.com/"
        );
    }

    #[test]
    fn only_jwt_shaped_segments_count_as_tokens() {
        for token in [
            JWT,
            "eyJhbGciOiJub25lIn0.eyJzdWIiOiJ4In0.",
            "eyJ.e.s",
            "eyJ-_.abc_-.x",
        ] {
            assert!(looks_like_jwt(token), "{token}");
        }
        for plain in [
            "index.m3u8",
            "segment_00012.ts",
            "eyJ.only-two",
            "eyJ.a.b.c",
            "abc.def.ghi",
            ".eyJ.a",
            "eyJ.a+b.c",
            "eyJ..c",
            "",
        ] {
            assert!(!looks_like_jwt(plain), "{plain}");
        }
    }

    #[test]
    fn a_redacted_url_shows_itself_and_nothing_else() {
        let url = Redaction::new().url(&Url::parse("https://example.com/a?b=c").unwrap());
        assert_eq!(url.as_str(), "https://example.com/a?b=REDACTED");
        assert_eq!(
            format!("{url:?}"),
            "RedactedUrl(\"https://example.com/a?b=REDACTED\")"
        );
    }
}
