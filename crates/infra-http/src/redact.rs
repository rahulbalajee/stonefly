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
//! - **Decoding.** Path segments, query names and query values are percent-decoded until no
//!   escape is left, so `%252F` reads as `/`: a server, or a proxy in front of it, may decode
//!   more than once, and what any of them reads must be what is judged here.
//! - **Query.** The query is cut into parts at `&` and `;`. A `name=value` part keeps its name
//!   and its value becomes `REDACTED`; a part without `=` is a value as a whole. An endpoint may
//!   opt in to keeping values, and even then a value is redacted when its name is one a
//!   credential scheme sets or when a JWT appears anywhere in it.
//! - **Path.** Each segment is cut into pieces at `:`, `=`, `;`, `~` and `,`. A piece that
//!   follows `=` is the value of a path parameter and is redacted whole. A JWT anywhere in a
//!   piece is redacted, keeping a file extension after it (`<jwt>.m3u8` shows as
//!   `REDACTED.m3u8`). JWTs are looked for in runs of base64url characters and dots, so any
//!   other byte ends a run, a decoded `/` or `\` included: `/job%2F<jwt>/` shows as
//!   `/job%2FREDACTED/`. Within a run every stretch shaped like a JWT is redacted, so text of
//!   those same bytes against a token (`_<jwt>`, `<jwt>.playlist`, a second token) cannot hide
//!   it. A segment with nothing redacted keeps its exact spelling.
//! - User information and the fragment are dropped.
//!
//! What these rules hide in a URL the fetcher sends is handed on as well: a server may echo it
//! anywhere it controls, so the fetcher scrubs those values from the whole record (see
//! `scrub.rs`).
//!
//! What these rules cannot see is a secret that is a whole path segment of no recognisable
//! shape (`/a1b2c3/` as a bare token). ADR 0016 says how such an endpoint is handled.

use std::fmt;
use std::ops::Range;

use secrecy::SecretString;
use stonefly_application::ports::UrlRedaction;
use url::Url;

use crate::scrub::Secrets;

/// What a redacted value is replaced with.
pub const REDACTED: &str = "REDACTED";

/// Where a path segment is cut into pieces. `=` also marks the next piece as a value. A
/// decoded `/` is not among them: a path parameter's value runs on across it, because base64
/// values are often written with `%2F` and their tail would otherwise show.
const PIECE_DELIMITERS: [u8; 5] = *b":=;~,";

/// Where a query is cut into parameters: at `&`, and at `;`, which some servers read as a
/// separator too. Redaction and [`crate::OutgoingRequest::set_query_param`] both cut here, so
/// a parameter one of them sees is a parameter the other sees.
pub(crate) const QUERY_SEPARATORS: [char; 2] = ['&', ';'];

/// The query's parts as written, each with the separator after it (empty for the last).
pub(crate) fn query_parts(query: &str) -> impl Iterator<Item = (&str, &str)> {
    query.split_inclusive(QUERY_SEPARATORS).map(|chunk| {
        let part = chunk.strip_suffix(QUERY_SEPARATORS).unwrap_or(chunk);
        (part, chunk.get(part.len()..).unwrap_or_default())
    })
}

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
        self.url_and_hidden(url).0
    }

    /// The URL as a record may show it, and the values redaction hid in it: secrets a request
    /// for this URL carries, which the fetcher also scrubs from what servers send back.
    pub(crate) fn url_and_hidden(&self, url: &Url) -> (RedactedUrl, Vec<SecretString>) {
        let mut hidden = Vec::new();
        let mut shown = format!("{}://", url.scheme());
        if let Some(host) = url.host_str() {
            shown.push_str(host);
        }
        if let Some(port) = url.port() {
            shown.push_str(&format!(":{port}"));
        }
        let path: Vec<String> = url
            .path()
            .split('/')
            .map(|segment| redact_segment(segment, &mut hidden))
            .collect();
        shown.push_str(&path.join("/"));
        if let Some(query) = url.query() {
            shown.push('?');
            shown.push_str(&self.redact_query(query, &mut hidden));
        }
        (RedactedUrl(shown), hidden)
    }

    /// The query with each part redacted, separators kept as written.
    fn redact_query(&self, query: &str, hidden: &mut Vec<SecretString>) -> String {
        query_parts(query)
            .map(|(part, separator)| self.redact_part(part, hidden) + separator)
            .collect()
    }

    /// One part of a query, as written in the URL: `name=value`, or a bare value. The decision
    /// looks at the decoded name and value. A name that holds a JWT is replaced as a value
    /// would be (`?<jwt>=1`); any other name is kept as written.
    fn redact_part(&self, part: &str, hidden: &mut Vec<SecretString>) -> String {
        let (raw_name, raw_value) = match part.split_once('=') {
            Some((name, value)) => (Some(name), value),
            None => (None, part),
        };
        let name = raw_name.map(|raw| {
            let decoded = decode_form(raw);
            if holds_jwt(&decoded) {
                hidden.push(SecretString::from(decoded));
                REDACTED.to_owned()
            } else {
                raw.to_owned()
            }
        });
        if raw_value.is_empty() {
            return match name {
                Some(name) => format!("{name}="),
                None => part.to_owned(),
            };
        }
        let value = decode_form(raw_value);
        let secret = !self.keep_query_values
            || raw_name.is_some_and(|raw| self.secret_query_names.contains(&decode_form(raw)))
            || holds_jwt(&value);
        if secret {
            hidden.push(SecretString::from(value));
        }
        match (secret, name) {
            (false, Some(name)) => format!("{name}={raw_value}"),
            (false, None) => part.to_owned(),
            (true, Some(name)) => format!("{name}={REDACTED}"),
            (true, None) => REDACTED.to_owned(),
        }
    }
}

/// The server reads records by the same rules: it fills a recorded URL back from its endpoint's
/// URL and accepts the fill only when these rules turn it back into the URL recorded
/// (`stonefly_application::monitoring::fill_url`), so a fill they would show otherwise is
/// refused.
impl UrlRedaction for Redaction {
    fn redact(&self, url: &Url) -> String {
        self.url(url).0
    }
}

/// A path segment with its secrets replaced, or exactly as written when it has none. What is
/// replaced goes to `hidden`.
fn redact_segment(raw: &str, hidden: &mut Vec<SecretString>) -> String {
    let decoded = percent_decode(raw);
    let mut shown = String::with_capacity(raw.len());
    let mut changed = false;
    let mut is_value = false;
    for chunk in decoded.split_inclusive(|(byte, _)| PIECE_DELIMITERS.contains(byte)) {
        let (piece, delimiter) = match chunk.split_last() {
            Some((last, piece)) if PIECE_DELIMITERS.contains(&last.0) => (piece, Some(last)),
            Some(_) | None => (chunk, None),
        };
        if !piece.is_empty() {
            let replaced = if is_value {
                hidden.push(SecretString::from(text(piece)));
                Some(REDACTED.to_owned())
            } else {
                redact_jwts(piece, raw, hidden)
            };
            match replaced {
                Some(replaced) => {
                    changed = true;
                    shown.push_str(&replaced);
                }
                None => shown.push_str(spelling(piece, raw)),
            }
        }
        if let Some(last) = delimiter {
            shown.push_str(spelling(std::slice::from_ref(last), raw));
            is_value = last.0 == b'=';
        }
    }
    if changed { shown } else { raw.to_owned() }
}

/// The piece with each JWT in it replaced, or `None` when it holds none. JWTs are looked for
/// in every run of the bytes they can be written with, so whatever surrounds a run, a decoded
/// `/` or `\` that a server reads as a path separator, a `?` or a space, is a boundary; and
/// within a run, every stretch shaped like a JWT is replaced, so text of those same bytes
/// against a token (`_<jwt>`, `<jwt>.playlist`, a second token) cannot hide it. Each stretch
/// replaced goes to `hidden`; the rest keeps its spelling.
fn redact_jwts(
    piece: &[(u8, Range<usize>)],
    raw: &str,
    hidden: &mut Vec<SecretString>,
) -> Option<String> {
    let mut shown = String::with_capacity(raw.len());
    let mut found = false;
    for run in piece.chunk_by(|(a, _), (b, _)| is_jwt_byte(*a) == is_jwt_byte(*b)) {
        let bytes: Vec<u8> = run.iter().map(|(byte, _)| *byte).collect();
        let mut shown_to = 0;
        for span in jwt_spans(&bytes) {
            found = true;
            let before = run.get(shown_to..span.start).unwrap_or_default();
            shown.push_str(spelling(before, raw));
            hidden.push(SecretString::from(text(
                run.get(span.clone()).unwrap_or_default(),
            )));
            shown.push_str(REDACTED);
            shown_to = span.end;
        }
        shown.push_str(spelling(run.get(shown_to..).unwrap_or_default(), raw));
    }
    found.then_some(shown)
}

/// Decoded bytes as text.
fn text(decoded: &[(u8, Range<usize>)]) -> String {
    let bytes: Vec<u8> = decoded.iter().map(|(byte, _)| *byte).collect();
    String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

/// How decoded bytes were written in `raw`.
fn spelling<'a>(decoded: &[(u8, Range<usize>)], raw: &'a str) -> &'a str {
    let (Some((_, first)), Some((_, last))) = (decoded.first(), decoded.last()) else {
        return "";
    };
    raw.get(first.start..last.end).unwrap_or_default()
}

/// Whether a name a credential sets holds a JWT once decoded as a query name is: redaction
/// would hide such text as a value, but records show names as written. The JWT's `eyJ` is
/// looked for in any case, because a header name reaches the setter lowercased (`HeaderName`)
/// and a name has no reason to hold one in any case.
pub(crate) fn name_holds_jwt(name: &str) -> bool {
    holds_jwt(&decode_form(name).to_ascii_lowercase().replace("eyj", "eyJ"))
}

/// Whether a JWT appears anywhere in a decoded query value.
fn holds_jwt(value: &str) -> bool {
    value
        .as_bytes()
        .split(|byte| !is_jwt_byte(*byte))
        .any(|run| !jwt_spans(run).is_empty())
}

/// The bytes a compact JWS is written with: base64url and the dots between its parts.
fn is_jwt_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

/// The stretches of a run of JWT bytes that are shaped like a compact JWS, in order and merged
/// where they overlap. A compact JWS is three base64url parts separated by dots, the first a
/// JSON header, which in base64url always starts with `eyJ` (`{"`); the signature may be empty
/// (`alg: none`). Within a run, a token's header may follow other base64url text in its part
/// (`_eyJ...`), and its signature cannot be told from base64url text after it, so a stretch
/// runs from the first `eyJ` of a part to the end of the part two dots on. Every part with an
/// `eyJ` and two more parts after it starts one, payloads included (they are JSON objects too),
/// so a token cannot hide behind a false start or another token, and the union covers them all.
/// One exception keeps records readable: a last part of a few letters and digits after a
/// complete JWT is its file extension (`<jwt>.m3u8`), since no real signature is that short.
/// Each part is searched once, so the time is linear in the run.
fn jwt_spans(run: &[u8]) -> Vec<Range<usize>> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (at, _) in run.iter().enumerate().filter(|(_, byte)| **byte == b'.') {
        parts.push(start..at);
        start = at + 1;
    }
    parts.push(start..run.len());
    let considered = match parts.as_slice() {
        [.., header, payload, _, extension]
            if is_extension(run.get(extension.clone()).unwrap_or_default())
                && header_start(run, header).is_some()
                && !payload.is_empty() =>
        {
            parts.len() - 1
        }
        _ => parts.len(),
    };
    let mut spans: Vec<Range<usize>> = Vec::new();
    for window in parts.get(..considered).unwrap_or_default().windows(3) {
        let [header, payload, signature] = window else {
            continue;
        };
        let Some(start) = header_start(run, header).filter(|_| !payload.is_empty()) else {
            continue;
        };
        match spans.last_mut() {
            Some(last) if start <= last.end => last.end = last.end.max(signature.end),
            Some(_) | None => spans.push(start..signature.end),
        }
    }
    spans
}

/// Where a JWT header could start in a part of a run: at the part's first `eyJ`.
fn header_start(run: &[u8], part: &Range<usize>) -> Option<usize> {
    run.get(part.clone())?
        .windows(3)
        .position(|window| window == b"eyJ")
        .map(|at| part.start + at)
}

/// A short file extension (`m3u8`, `ts`, `mp4`, `vtt`, `m4s`).
fn is_extension(part: &[u8]) -> bool {
    (1..=MAX_EXTENSION).contains(&part.len()) && part.iter().all(u8::is_ascii_alphanumeric)
}

/// Each byte of a percent-decoded string with the span of `raw` it was written as, so a
/// decision taken on decoded text can keep the original spelling of what it does not replace.
/// Decoding goes on until no escape is left: `%252F` is `/`, spanning all five bytes. A server
/// or a proxy may decode more than once, and the text is judged as the last of them reads it.
/// A `%` not followed by two hex digits stands for itself, as browsers read it.
pub(crate) fn percent_decode(raw: &str) -> Vec<(u8, Range<usize>)> {
    let mut decoded = Vec::with_capacity(raw.len());
    for (at, &byte) in raw.as_bytes().iter().enumerate() {
        decoded.push((byte, at..at + 1));
        // Only an escape that ends with the newest byte can be new, so checking the tail
        // after each push finds every escape, nested ones included. Each step removes two
        // bytes, so the work stays linear however deep the nesting.
        while decode_trailing_escape(&mut decoded) {}
    }
    decoded
}

/// Replaces a `%XX` at the end of `decoded` with the byte it stands for; false when there is
/// none.
fn decode_trailing_escape(decoded: &mut Vec<(u8, Range<usize>)>) -> bool {
    let escape = match decoded.as_slice() {
        [.., (b'%', percent), (high, _), (low, last)] => hex(*high)
            .zip(hex(*low))
            .map(|(high, low)| ((high << 4) | low, percent.start..last.end)),
        _ => None,
    };
    let Some(escape) = escape else {
        return false;
    };
    decoded.truncate(decoded.len().saturating_sub(3));
    decoded.push(escape);
    true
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

    /// Replaces the secrets a fetch sent wherever they appear, the host included: a server
    /// chose this URL when it came from a redirect. Only removes, so the type's promise holds.
    pub(crate) fn scrub(&mut self, secrets: &Secrets) {
        self.0 = secrets.scrub(&self.0);
    }
}

impl fmt::Display for RedactedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use secrecy::ExposeSecret;
    use stonefly_application::monitoring::{FillRefused, fill_url};

    use super::*;

    const JWT: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJzeW50aGV0aWMifQ.c3ludGhldGljLXNpZ25hdHVyZQ";

    /// The JWT stretches of a run, as `(start, end)` pairs.
    fn spans(run: &[u8]) -> Vec<(usize, usize)> {
        jwt_spans(run)
            .into_iter()
            .map(|span| (span.start, span.end))
            .collect()
    }

    fn redact(raw: &str, redaction: &Redaction) -> String {
        let url = Url::parse(raw).unwrap();
        let shown = redaction.url(&url).to_string();
        // Every case goes the way back too: the server fills what a record shows from the URL
        // itself and must get that URL again, exactly.
        assert_fills_back(&shown, &url, redaction);
        shown
    }

    /// Filling `shown` from `url` gives `url` as the fetcher sends it, without the user
    /// information and fragment that redaction drops and a request never carries. A short
    /// message: some cases are half a megabyte long.
    fn assert_fills_back(shown: &str, url: &Url, redaction: &Redaction) {
        let mut sent = url.clone();
        sent.set_fragment(None);
        let _ = sent.set_username("");
        let _ = sent.set_password(None);
        let filled = fill_url(shown, url, Some(&[]), redaction);
        assert!(
            filled.as_ref().is_ok_and(|filled| filled == &sent),
            "{} bytes not filled back: {:?}",
            shown.len(),
            filled.as_ref().err()
        );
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
    fn a_jwt_in_a_query_name_is_redacted_like_one_in_a_value() {
        // A name can carry a token as well as a value can: `?<jwt>=1`, with text around it,
        // percent-encoded, or with no value at all. Kept values stay kept.
        let keep = Redaction::new().keep_query_values();
        let encoded = format!("%65{}", &JWT[1..]);
        for (raw, kept, default) in [
            (
                format!("?{JWT}=1&r=1"),
                "?REDACTED=1&r=1",
                "?REDACTED=REDACTED&r=REDACTED",
            ),
            (format!("?x_{JWT}=1"), "?REDACTED=1", "?REDACTED=REDACTED"),
            (format!("?{encoded}=1"), "?REDACTED=1", "?REDACTED=REDACTED"),
            (format!("?{JWT}="), "?REDACTED=", "?REDACTED="),
        ] {
            let url = format!("https://cdn.example.com/a.m3u8{raw}");
            assert_eq!(
                redact(&url, &keep),
                format!("https://cdn.example.com/a.m3u8{kept}")
            );
            assert_eq!(
                redact(&url, &Redaction::new()),
                format!("https://cdn.example.com/a.m3u8{default}")
            );
        }
        // The hidden name joins the scrub list, so a server echoing it is scrubbed too.
        let url = Url::parse(&format!("https://cdn.example.com/a.m3u8?{JWT}=1")).unwrap();
        let (_, hidden) = keep.url_and_hidden(&url);
        assert!(hidden.iter().any(|secret| secret.expose_secret() == JWT));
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
    fn a_jwt_after_an_encoded_separator_is_still_found() {
        // A server or proxy that decodes `%2F` or `%5C` reads a separator there, so to it the
        // token after one stands alone. Decoding repeats until nothing is left to decode, as a
        // server that decodes twice would read `%252F`.
        let double_encoded_jwt = JWT.replacen('e', "%2565", 1);
        for (path, shown) in [
            (
                format!("/job%2F{JWT}/playlist.m3u8"),
                "/job%2FREDACTED/playlist.m3u8".to_owned(),
            ),
            (
                format!("/job%2f{JWT}.m3u8"),
                "/job%2fREDACTED.m3u8".to_owned(),
            ),
            (
                format!("/job%5C{JWT}/playlist.m3u8"),
                "/job%5CREDACTED/playlist.m3u8".to_owned(),
            ),
            (
                format!("/job%252F{JWT}/playlist.m3u8"),
                "/job%252FREDACTED/playlist.m3u8".to_owned(),
            ),
            (
                format!("/job%25252F{JWT}/a.m3u8"),
                "/job%25252FREDACTED/a.m3u8".to_owned(),
            ),
            (
                format!("/{double_encoded_jwt}/a.m3u8"),
                "/REDACTED/a.m3u8".to_owned(),
            ),
            // Any byte a JWT cannot hold ends one: a decoded `?`, a space.
            (format!("/a%3F{JWT}/x.ts"), "/a%3FREDACTED/x.ts".to_owned()),
            (format!("/a%20{JWT}/x.ts"), "/a%20REDACTED/x.ts".to_owned()),
            // A path parameter's value is still redacted whole across a decoded slash:
            // base64 values are often written with `%2F`.
            (
                "/token=ab%2Fcd%2Bef/x.ts".to_owned(),
                "/token=REDACTED/x.ts".to_owned(),
            ),
        ] {
            let raw = format!("https://cdn.example.com{path}");
            assert_eq!(
                redact(&raw, &Redaction::new()),
                format!("https://cdn.example.com{shown}"),
                "{path}"
            );
        }
        // The same in a query value an endpoint keeps.
        let keep = Redaction::new().keep_query_values();
        for query in [
            format!("next=/live/{JWT}/a.m3u8"),
            format!("next=%2Flive%2F{JWT}"),
            format!("next=%252Flive%252F{JWT}"),
            format!("next=a%5C{JWT}"),
        ] {
            assert_eq!(
                redact(&format!("https://cdn.example.com/a.m3u8?{query}"), &keep),
                "https://cdn.example.com/a.m3u8?next=REDACTED",
                "{query}"
            );
        }
    }

    #[test]
    fn a_jwt_is_found_inside_a_longer_run_of_the_bytes_it_is_written_with() {
        // Bytes a JWT can hold (letters, digits, `-`, `_`, `.`) may sit right against one: a
        // prefix, a long suffix, another token. Every JWT-shaped stretch is hidden, whatever
        // surrounds it, and a short file extension after the last is still kept.
        for (path, shown) in [
            // Prefixes, in the same piece.
            (format!("/_{JWT}/x.ts"), "/_REDACTED/x.ts"),
            (format!("/job_{JWT}.m3u8"), "/job_REDACTED.m3u8"),
            (format!("/v2.{JWT}/x.ts"), "/v2.REDACTED/x.ts"),
            (format!("/a-{JWT}.m3u8"), "/a-REDACTED.m3u8"),
            // Suffixes: a signature cannot be told from what follows it without a dot, and a
            // long word after a dot is not taken for an extension.
            (format!("/{JWT}_/x.ts"), "/REDACTED/x.ts"),
            (format!("/{JWT}.playlist/x.ts"), "/REDACTED/x.ts"),
            (format!("/{JWT}.playlist.m3u8"), "/REDACTED.m3u8"),
            (format!("/_{JWT}-v2.m3u8"), "/_REDACTED.m3u8"),
            // Several tokens in one segment, joined by a dot or by a byte a JWT can hold.
            (format!("/{JWT}.{JWT}/x.ts"), "/REDACTED/x.ts"),
            (format!("/{JWT}_{JWT}.m3u8"), "/REDACTED.m3u8"),
            (format!("/x{JWT}-{JWT}y/x.ts"), "/xREDACTED/x.ts"),
            (
                format!("/{JWT}%2F_{JWT}/x.ts"),
                "/REDACTED%2F_REDACTED/x.ts",
            ),
        ] {
            let raw = format!("https://cdn.example.com{path}");
            assert_eq!(
                redact(&raw, &Redaction::new()),
                format!("https://cdn.example.com{shown}"),
                "{path}"
            );
        }
        // The same in a query value an endpoint keeps.
        let keep = Redaction::new().keep_query_values();
        for query in [
            format!("next=_{JWT}"),
            format!("next={JWT}.playlist"),
            format!("next=a.{JWT}_{JWT}"),
        ] {
            assert_eq!(
                redact(&format!("https://cdn.example.com/a.m3u8?{query}"), &keep),
                "https://cdn.example.com/a.m3u8?next=REDACTED",
                "{query}"
            );
        }
    }

    #[test]
    fn ordinary_file_names_are_not_taken_for_jwts() {
        let keep = Redaction::new().keep_query_values();
        for name in [
            "index.m3u8",
            "segment_00012.ts",
            "rendition_1.m3u8",
            "chunk-stream0-00001.m4s",
            "init.mp4",
            "media_b2000000_1.ts",
            "v1.2.3.tar.gz",
            "abc.def.ghi",
            "keyJar.ts",
            "eyJ.only-two",
            "master.eyJ.m3u8",
            "eyJ..c",
            ".eyJ.a",
        ] {
            let raw = format!("https://cdn.example.com/live/{name}?f={name}");
            assert_eq!(redact(&raw, &keep), raw, "{name}");
        }
        // The price of finding a header after any prefix: a word with `eyJ` inside it and two
        // dotted parts after reads as a token. Hiding too much is the safe side.
        assert_eq!(
            redact("https://cdn.example.com/keyJar.v2.tar", &keep),
            "https://cdn.example.com/kREDACTED"
        );
    }

    #[test]
    fn looking_for_jwts_stays_linear_however_many_parts_a_run_has() {
        // A run of many short parts, each starting like a header, and one long part: both are
        // scanned once, so a large segment cannot stall the record.
        let parts = "eyJa.".repeat(100_000);
        let long = format!("{}.b.c", "eyJ".repeat(100_000));
        for segment in [parts, long] {
            let raw = format!("https://cdn.example.com/{segment}/x.ts");
            let shown = redact(&raw, &Redaction::new());
            assert!(
                shown == "https://cdn.example.com/REDACTED/x.ts",
                "{} bytes shown, starting {:?}",
                shown.len(),
                shown.get(..60)
            );
        }
    }

    #[test]
    fn nested_escapes_decode_to_one_byte_spanning_their_spelling() {
        let deep = format!("%{}2F", "25".repeat(10_000));
        assert_eq!(percent_decode(&deep), [(b'/', 0..deep.len())]);
        // A `%` that starts no escape stands for itself, and may close one later.
        let decoded: Vec<u8> = percent_decode("%%41%zz%4%41")
            .into_iter()
            .map(|(byte, _)| byte)
            .collect();
        assert_eq!(decoded, b"%A%zzJ");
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
    fn only_jwt_shaped_stretches_count_as_tokens() {
        for token in [
            JWT,
            "eyJhbGciOiJub25lIn0.eyJzdWIiOiJ4In0.",
            "eyJ.e.s",
            "eyJ-_.abc_-.x",
        ] {
            assert_eq!(spans(token.as_bytes()), [(0, token.len())], "{token}");
        }
        for plain in [
            "index.m3u8",
            "segment_00012.ts",
            "eyJ.only-two",
            "abc.def.ghi",
            ".eyJ.a",
            "eyJ..c",
            "",
        ] {
            assert_eq!(spans(plain.as_bytes()), [], "{plain}");
        }
        // A short last part after a JWT is its extension, and a byte a JWT cannot hold ends a
        // run, so `+` leaves no three-part token here.
        assert_eq!(spans(b"eyJ.a.b.c"), [(0, 7)]);
        assert_eq!(spans(b"eyJ.eyJ.b.cdef"), [(0, 9)]);
        // A longer last part may be a signature: a payload, which starts like a header, reaches it.
        assert_eq!(spans(b"eyJ.eyJ.b.cdefgh"), [(0, 16)]);
        // And so is a short one when no JWT ends before it.
        assert_eq!(spans(b"a.eyJ.b.c"), [(2, 9)]);
        assert!(!holds_jwt("eyJ.a+b.c"));
    }

    #[test]
    fn what_redaction_hides_is_handed_on_to_be_scrubbed() {
        let url = Url::parse(&format!(
            "https://cdn.example.com/job1/{JWT}.m3u8/token=ab%2Fcd/x?keep=1&secret=s%20v&t={JWT}"
        ))
        .unwrap();
        let redaction = Redaction::new()
            .keep_query_values()
            .with_secret_query_names(["secret".to_owned()]);
        let (shown, hidden) = redaction.url_and_hidden(&url);
        assert_eq!(shown, redaction.url(&url));
        assert_eq!(
            shown.as_str(),
            "https://cdn.example.com/job1/REDACTED.m3u8/token=REDACTED/x?keep=1&secret=REDACTED&t=REDACTED"
        );
        let hidden: Vec<&str> = hidden.iter().map(ExposeSecret::expose_secret).collect();
        assert_eq!(hidden, [JWT, "ab/cd", "s v", JWT]);
        assert_fills_back(shown.as_str(), &url, &redaction);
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

    // --- the way back: a recorded URL filled from its endpoint's URL --------------------------

    /// What the server answers when asked to fill `shown`, a URL of the endpoint at `endpoint`
    /// whose auth profile sets the query parameters `credential`.
    fn fill(shown: &str, endpoint: &str, credential: &[&str]) -> Result<String, FillRefused> {
        let names: Vec<String> = credential.iter().map(|&name| name.to_owned()).collect();
        let endpoint = Url::parse(endpoint).unwrap();
        fill_url(shown, &endpoint, Some(&names), &Redaction::new()).map(String::from)
    }

    /// `raw` as the agent's records show it.
    fn recorded(raw: &str) -> String {
        Redaction::new().url(&Url::parse(raw).unwrap()).to_string()
    }

    #[test]
    fn renditions_and_segments_under_the_endpoint_take_its_pieces_back() {
        // A ladder lists its renditions, and a rendition its segments, relative to the
        // playlist: the endpoint's directory, token and all, is theirs too.
        let pathmap = format!("https://live.example.com/job1/us-east-1/acct1/{JWT}");
        let params = "https://cdn.example.com/token=s3cr3t-value/hdntl=exp=1~hmac=ab%2Fcd/live";
        let watermark = format!("https://live.example.com/job1/wmt:{JWT}");
        let encoded = format!("https://cdn.example.com/job%2F{JWT}");
        for (endpoint, requested) in [
            (
                format!("{pathmap}/playlist.m3u8"),
                format!("{pathmap}/720p/index.m3u8"),
            ),
            (
                format!("{pathmap}/playlist.m3u8"),
                format!("{pathmap}/720p/segment_18452.ts"),
            ),
            (
                format!("{params}/master.m3u8"),
                format!("{params}/720p.m3u8"),
            ),
            (
                format!("{watermark}/master.m3u8"),
                format!("{watermark}/rendition_1.m3u8"),
            ),
            (
                format!("{encoded}/master.m3u8"),
                format!("{encoded}/v1.m3u8"),
            ),
            // A query the endpoint's URL carries, carried on by the ladder under its name.
            (
                "https://cdn.example.com/live/master.m3u8?token=abc123&r=1".to_owned(),
                "https://cdn.example.com/live/720p.m3u8?token=abc123".to_owned(),
            ),
        ] {
            assert_eq!(
                fill(&recorded(&requested), &endpoint, &[]),
                Ok(requested.clone()),
                "{requested}"
            );
        }
        // Nothing redacted: the URL as shown, which is the URL itself.
        assert_eq!(
            fill(
                "https://cdn.example.com/live/720p/segment_1.ts",
                "https://cdn.example.com/live/master.m3u8?token=abc123",
                &[]
            ),
            Ok("https://cdn.example.com/live/720p/segment_1.ts".to_owned())
        );
    }

    #[test]
    fn a_url_of_another_origin_is_refused_whatever_it_holds() {
        let endpoint = format!("https://live.example.com/job1/{JWT}/master.m3u8");
        for requested in [
            // A redirect to an edge: its pieces are the edge's, not the endpoint's.
            format!("https://edge.example.com/job1/{JWT}/v1.m3u8"),
            format!("http://live.example.com/job1/{JWT}/v1.m3u8"),
            format!("https://live.example.com:8443/job1/{JWT}/v1.m3u8"),
            "https://edge.example.com/job1/v1.m3u8".to_owned(),
        ] {
            assert_eq!(
                fill(&recorded(&requested), &endpoint, &[]),
                Err(FillRefused::OtherOrigin),
                "{requested}"
            );
        }
        assert_eq!(fill("not a url", &endpoint, &[]), Err(FillRefused::NotAUrl));
    }

    #[test]
    fn a_redacted_piece_that_does_not_line_up_is_refused_never_guessed() {
        let endpoint = format!("https://cdn.example.com/live/{JWT}/master.m3u8");
        for (requested, refused) in [
            // A redirect within the host moved the token deeper.
            (
                format!("https://cdn.example.com/session/abc/{JWT}/v1.m3u8"),
                FillRefused::Path(3),
            ),
            // The rendition's own token, past what the endpoint's URL holds.
            (
                format!("https://cdn.example.com/live/{JWT}/v1/{JWT}.m3u8"),
                FillRefused::Path(4),
            ),
            // A token where the endpoint's URL has a plain name.
            (
                format!("https://cdn.example.com/{JWT}/x/v1.m3u8"),
                FillRefused::Path(1),
            ),
        ] {
            assert_eq!(
                fill(&recorded(&requested), &endpoint, &[]),
                Err(refused),
                "{requested}"
            );
        }
        // The endpoint's file name is replaced in every URL relative to it: only the
        // endpoint's URL itself gets it back.
        let named = format!("https://cdn.example.com/live/{JWT}.m3u8");
        assert_eq!(
            fill(
                "https://cdn.example.com/live/REDACTED.m3u8/segment_1.ts",
                &named,
                &[]
            ),
            Err(FillRefused::Path(2))
        );
        assert_eq!(fill(&recorded(&named), &named, &[]), Ok(named.clone()));
        // A piece only a scrub hid (a hidden query value found in a rendition's path): where
        // the endpoint's URL holds no secret, nothing is put back.
        assert_eq!(
            fill(
                "https://cdn.example.com/live/REDACTED/v1.m3u8",
                "https://cdn.example.com/live/master.m3u8?t=abcdefgh123",
                &[]
            ),
            Err(FillRefused::Path(2))
        );
        // Not as the records show it (they lowercase the host): no fill can redact back to it.
        assert_eq!(
            fill(
                "https://CDN.example.com/live/REDACTED/v1.m3u8",
                &endpoint,
                &[]
            ),
            Err(FillRefused::NotExact)
        );
    }

    #[test]
    fn a_value_the_credential_sets_is_never_filled_even_from_a_stale_copy() {
        // The credential replaces `token` on the wire: the endpoint's URL holds an old value.
        let endpoint = "https://cdn.example.com/live/master.m3u8?a=1&token=stale-value";
        let requested = "https://cdn.example.com/live/master.m3u8?a=1&token=current-value";
        assert_eq!(
            fill(&recorded(requested), endpoint, &["token"]),
            Err(FillRefused::Credential(2))
        );
        // Its name as any encoding or case spells it.
        assert_eq!(
            fill(
                "https://cdn.example.com/live/master.m3u8?a=REDACTED&TOK%2545N=REDACTED",
                endpoint,
                &["token"]
            ),
            Err(FillRefused::Credential(2))
        );
        // Names not known: no named value is filled, a bare one still is.
        let names = None;
        let bare = "https://cdn.example.com/live/master.m3u8?s3cr3t-signature";
        assert_eq!(
            fill_url(
                &recorded(endpoint),
                &Url::parse(endpoint).unwrap(),
                names,
                &Redaction::new()
            ),
            Err(FillRefused::Credential(1))
        );
        assert_eq!(
            fill_url(
                &recorded(bare),
                &Url::parse(bare).unwrap(),
                names,
                &Redaction::new()
            )
            .map(String::from),
            Ok(bare.to_owned())
        );
    }

    #[test]
    fn a_query_value_the_endpoint_does_not_carry_once_is_refused() {
        let endpoint = "https://cdn.example.com/live/master.m3u8?t=1&t=2&a=1";
        for (requested, refused) in [
            // A value the ladder handed its rendition under a name of its own.
            (
                "https://cdn.example.com/live/v1.m3u8?session=abc",
                FillRefused::Query(1),
            ),
            // Two values under the name: which one is not known.
            (
                "https://cdn.example.com/live/v1.m3u8?a=1&t=1",
                FillRefused::Query(2),
            ),
        ] {
            assert_eq!(
                fill(&recorded(requested), endpoint, &[]),
                Err(refused),
                "{requested}"
            );
        }
        // The endpoint's own request: each value at its place.
        assert_eq!(
            fill(&recorded(endpoint), endpoint, &[]),
            Ok(endpoint.to_owned())
        );
    }

    #[test]
    fn a_query_with_more_parts_than_an_endpoint_url_can_hold_is_refused() {
        use stonefly_domain::monitoring::PlaybackUrl;
        let endpoint = "https://cdn.example.com/live/master.m3u8?t=abc123";
        let url = |parts: usize, part: &str| {
            format!(
                "https://cdn.example.com/live/v1.m3u8?{}",
                vec![part; parts].join("&")
            )
        };
        // No endpoint's URL holds more parts than characters, and up to that many still fill.
        let most = PlaybackUrl::MAX_LEN;
        assert!(
            fill(&url(most, "t=REDACTED"), endpoint, &[]) == Ok(url(most, "t=abc123")),
            "{most} parts not filled"
        );
        let refused = fill(&url(most + 1, "t=REDACTED"), endpoint, &[]).map_err(|r| r.to_string());
        assert!(
            refused.as_ref().is_err_and(
                |reason| reason == "has more query parameters than an endpoint's URL can hold"
            ),
            "{:?}",
            refused.map(|filled| filled.len())
        );
    }
}
