//! What of a URL may be recorded.
//!
//! Brightcove viewer URLs carry their credential in the path:
//! `https://<cdn>/<job>/<region>/<account>/<pathmap JWT>/<file>`, and the pathmap token has no
//! expiry, so a recorded URL would grant playback for good. Forensic-watermark jobs carry
//! `/wmt:<jwt>/` instead. Other CDNs put tokens in path parameters (`/token=<t>/`, Akamai's
//! `/hdntl=exp=...~hmac=.../`, `;jsessionid=...`) or in the query (`?token=<t>`, or the whole
//! query as Edgecast writes it, `?<t>`). So every URL that reaches a record, a failure or a log
//! goes through here first. The rules are few, so they can be stated and checked:
//!
//! - **Query.** The query is cut into parts at `&` and `;`. A `name=value` part keeps its name
//!   and its value becomes `REDACTED`; a part without `=` is a value as a whole. An endpoint may
//!   opt in to keeping values, and even then a value is redacted when its name is one a
//!   credential scheme sets or when it holds a JWT.
//! - **Path.** Each segment is percent-decoded and cut into pieces at `:`, `=`, `;`, `~` and
//!   `,`. A piece that follows `=` is the value of a path parameter and is redacted. A piece that
//!   is a JWT is redacted, keeping a file extension after it (`<jwt>.m3u8` shows as
//!   `REDACTED.m3u8`). A segment with nothing redacted keeps its exact spelling.
//! - User information and the fragment are dropped.
//!
//! What these rules cannot see is a secret that is a whole path segment of no recognisable
//! shape (`/a1b2c3/` as a bare token). ADR 0016 says how such an endpoint is handled.

use std::fmt;
use std::ops::Range;

use url::Url;

/// What a redacted value is replaced with.
pub const REDACTED: &str = "REDACTED";

/// Where a path segment or a query value is cut into pieces. `=` also marks the next piece as
/// a value. None of these can occur inside a JWT, whose parts are base64url and dots.
const PIECE_DELIMITERS: [u8; 5] = *b":=;~,";

/// The longest file extension kept after a JWT (`m3u8`, `ts`, `mp4`, `vtt`, `m4s`).
const MAX_EXTENSION: usize = 5;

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
    /// Values that hold a JWT are still redacted.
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
            shown.push('?');
            shown.push_str(&self.redact_query(query));
        }
        RedactedUrl(shown)
    }

    /// The query with each part redacted, separators kept as written.
    fn redact_query(&self, query: &str) -> String {
        let mut shown = String::with_capacity(query.len());
        let mut start = 0;
        for (at, byte) in query.bytes().enumerate() {
            if byte == b'&' || byte == b';' {
                shown.push_str(&self.redact_part(&query[start..at]));
                shown.push(char::from(byte));
                start = at + 1;
            }
        }
        shown.push_str(&self.redact_part(&query[start..]));
        shown
    }

    /// One part of a query, as written in the URL: `name=value`, or a bare value. The name is
    /// kept as written; the decision looks at the decoded name and value.
    fn redact_part(&self, part: &str) -> String {
        let (raw_name, raw_value) = match part.split_once('=') {
            Some((name, value)) => (Some(name), value),
            None => (None, part),
        };
        if raw_value.is_empty() {
            return part.to_owned();
        }
        let secret = !self.keep_query_values
            || raw_name.is_some_and(|raw| self.secret_query_names.contains(&decode_form(raw)))
            || holds_jwt(&decode_form(raw_value));
        match (secret, raw_name) {
            (false, _) => part.to_owned(),
            (true, Some(name)) => format!("{name}={REDACTED}"),
            (true, None) => REDACTED.to_owned(),
        }
    }
}

/// A path segment with its secrets replaced, or exactly as written when it has none.
fn redact_segment(raw: &str) -> String {
    let decoded = percent_decode(raw);
    let mut shown = String::with_capacity(raw.len());
    let mut changed = false;
    let mut start = 0;
    let mut is_value = false;
    for end in 0..=decoded.len() {
        let delimiter = decoded
            .get(end)
            .filter(|(byte, _)| PIECE_DELIMITERS.contains(byte));
        if end < decoded.len() && delimiter.is_none() {
            continue;
        }
        let piece = &decoded[start..end];
        if let (Some(first), Some(last)) = (piece.first(), piece.last()) {
            let text: Vec<u8> = piece.iter().map(|(byte, _)| *byte).collect();
            let replaced = if is_value {
                Some(REDACTED.to_owned())
            } else {
                redact_token(&String::from_utf8_lossy(&text))
            };
            match replaced {
                Some(replaced) => {
                    changed = true;
                    shown.push_str(&replaced);
                }
                None => shown.push_str(&raw[first.1.start..last.1.end]),
            }
        }
        if let Some((byte, spelled)) = delimiter {
            shown.push_str(&raw[spelled.clone()]);
            is_value = *byte == b'=';
        }
        start = end + 1;
    }
    if changed { shown } else { raw.to_owned() }
}

/// Whether a decoded query value holds a JWT, alone or as one of its pieces.
fn holds_jwt(value: &str) -> bool {
    value
        .split(|c: char| u8::try_from(c).is_ok_and(|byte| PIECE_DELIMITERS.contains(&byte)))
        .any(|piece| redact_token(piece).is_some())
}

/// The piece with its JWT replaced, or `None` when it is not one. A JWT followed by a short
/// file extension keeps the extension, so the record still says what was fetched.
fn redact_token(piece: &str) -> Option<String> {
    if looks_like_jwt(piece) {
        return Some(REDACTED.to_owned());
    }
    let (token, extension) = piece.rsplit_once('.')?;
    let is_extension = (1..=MAX_EXTENSION).contains(&extension.len())
        && extension.bytes().all(|b| b.is_ascii_alphanumeric());
    (is_extension && looks_like_jwt(token)).then(|| format!("{REDACTED}.{extension}"))
}

/// Each byte of a percent-decoded string with the span of `raw` it was written as, so a
/// decision taken on decoded text can keep the original spelling of what it does not replace.
/// A `%` not followed by two hex digits stands for itself, as browsers read it.
fn percent_decode(raw: &str) -> Vec<(u8, Range<usize>)> {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let escaped = (byte == b'%')
            .then(|| Some((hex(*bytes.get(at + 1)?)?, hex(*bytes.get(at + 2)?)?)))
            .flatten();
        match escaped {
            Some((high, low)) => {
                decoded.push(((high << 4) | low, at..at + 3));
                at += 3;
            }
            None => {
                decoded.push((byte, at..at + 1));
                at += 1;
            }
        }
    }
    decoded
}

fn hex(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}

/// A query name or value decoded as forms encode them: `+` is a space.
fn decode_form(raw: &str) -> String {
    let bytes: Vec<u8> = percent_decode(&raw.replace('+', " "))
        .into_iter()
        .map(|(byte, _)| byte)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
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
                "https://cdn.example.com/live/index.m3u8?token=abc123&rendition=720p&flag&empty=&&",
                &Redaction::new()
            ),
            "https://cdn.example.com/live/index.m3u8?token=REDACTED&rendition=REDACTED&REDACTED&empty=&&"
        );
    }

    #[test]
    fn a_query_part_without_a_name_is_a_value() {
        // Edgecast-style token auth writes the token as the whole query: `?<token>`.
        for raw in [
            format!("https://cdn.example.com/index.m3u8?{JWT}"),
            "https://cdn.example.com/index.m3u8?s3cr3t-signature".to_owned(),
        ] {
            assert_eq!(
                redact(&raw, &Redaction::new()),
                "https://cdn.example.com/index.m3u8?REDACTED",
                "{raw}"
            );
        }
        // Kept when the endpoint keeps query values, unless it holds a JWT.
        let keep = Redaction::new().keep_query_values();
        assert_eq!(
            redact("https://cdn.example.com/index.m3u8?720p", &keep),
            "https://cdn.example.com/index.m3u8?720p"
        );
        assert_eq!(
            redact(&format!("https://cdn.example.com/a.m3u8?{JWT}&r=1"), &keep),
            "https://cdn.example.com/a.m3u8?REDACTED&r=1"
        );
    }

    #[test]
    fn semicolons_separate_query_parts_too() {
        assert_eq!(
            redact(
                "https://cdn.example.com/a.m3u8?a=1;token=SECRET",
                &Redaction::new()
            ),
            "https://cdn.example.com/a.m3u8?a=REDACTED;token=REDACTED"
        );
        let keep = Redaction::new()
            .keep_query_values()
            .with_secret_query_names(["token".to_owned()]);
        assert_eq!(
            redact("https://cdn.example.com/a.m3u8?a=1;token=SECRET", &keep),
            "https://cdn.example.com/a.m3u8?a=1;token=REDACTED"
        );
        assert_eq!(
            redact(
                &format!("https://cdn.example.com/a.m3u8?a=1;t={JWT}"),
                &keep
            ),
            "https://cdn.example.com/a.m3u8?a=1;t=REDACTED"
        );
        // A JWT inside a kept value is found by the same pieces as in the path.
        assert_eq!(
            redact(
                &format!("https://cdn.example.com/a.m3u8?auth=wmt:{JWT}"),
                &keep
            ),
            "https://cdn.example.com/a.m3u8?auth=REDACTED"
        );
    }

    #[test]
    fn tokens_inside_path_segments_are_redacted() {
        let encoded_jwt = JWT.replacen('e', "%65", 1);
        for (path, shown) in [
            // A JWT before a file extension keeps the extension.
            (
                format!("/live/{JWT}.m3u8"),
                "/live/REDACTED.m3u8".to_owned(),
            ),
            // Path parameters: the value side of `name=value`.
            (
                format!("/token={JWT}/index.m3u8"),
                "/token=REDACTED/index.m3u8".to_owned(),
            ),
            (
                "/token=plain-secret/index.m3u8".to_owned(),
                "/token=REDACTED/index.m3u8".to_owned(),
            ),
            (
                "/index.m3u8;jsessionid=SECRET".to_owned(),
                "/index.m3u8;jsessionid=REDACTED".to_owned(),
            ),
            // Akamai token auth in the path: every value goes, names and separators stay.
            (
                "/hdntl=exp=1700000000~acl=%2f*~hmac=0123abcd/index.m3u8".to_owned(),
                "/hdntl=REDACTED=REDACTED~acl=REDACTED~hmac=REDACTED/index.m3u8".to_owned(),
            ),
            // Any `name:` prefix, not only alphanumeric ones.
            (
                format!("/job1/x-wmt:{JWT}/a.m3u8"),
                "/job1/x-wmt:REDACTED/a.m3u8".to_owned(),
            ),
            // Percent-encoding hides nothing: segments are decoded before the check.
            (
                format!("/{encoded_jwt}/a.m3u8"),
                "/REDACTED/a.m3u8".to_owned(),
            ),
            (
                "/token%3Dplain-secret/a.m3u8".to_owned(),
                "/token%3DREDACTED/a.m3u8".to_owned(),
            ),
            // Segments with nothing secret keep their exact spelling.
            (
                "/a%20b/c,d/e:f/x~y/seg_1.ts".to_owned(),
                "/a%20b/c,d/e:f/x~y/seg_1.ts".to_owned(),
            ),
        ] {
            let raw = format!("https://cdn.example.com{path}");
            assert_eq!(
                redact(&raw, &Redaction::new()),
                format!("https://cdn.example.com{shown}"),
                "{path}"
            );
        }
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
