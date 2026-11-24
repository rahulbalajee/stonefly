//! The record every fetch leaves behind, whether it succeeded or not.
//!
//! A failed request is often the most useful one: a 503 with the server's address and its
//! cache headers tells the NOC which edge failed and whether the error was cached. So the
//! record is kept on every outcome, and failures carry it too.

use std::net::IpAddr;

use jiff::{SignedDuration, Timestamp};
use reqwest::header::HeaderMap;

use crate::limits::RequestKind;
use crate::redact::RedactedUrl;
use crate::scrub::Secrets;

/// Response headers worth keeping: who served the response and how it was cached.
pub const RECORDED_HEADERS: [&str; 8] = [
    "age",
    "cache-control",
    "via",
    "server",
    "x-cache",
    "x-served-by",
    "x-amz-cf-pop",
    "cf-ray",
];

/// Header name prefixes worth keeping (MediaPackage reports its origin's view in these).
pub const RECORDED_HEADER_PREFIXES: [&str; 1] = ["x-amzn-mediapackage-"];

/// The longest header value kept, in bytes. Cache and server headers are short; anything
/// longer is noise or abuse, and every record is stored for days.
pub const MAX_HEADER_VALUE: usize = 256;

/// The most headers kept from one response, so a server cannot bloat records with repeats.
pub const MAX_HEADERS: usize = 32;

/// One fetch: what was asked, where it was redirected, how long it took, and the response to
/// the last request made when one arrived. Holds no secret: URLs are redacted, the headers we
/// sent are never stored, response headers pass an allowlist, and every secret value the fetch
/// sent is scrubbed from all of it, in case a server echoed one.
#[derive(Debug, Clone, PartialEq)]
pub struct FetchRecord {
    /// Wall-clock time the fetch started.
    pub started_at: Timestamp,
    pub kind: RequestKind,
    /// The URL asked for.
    pub url: RedactedUrl,
    /// Each redirect in order, including one the fetcher refused to follow.
    pub redirects: Vec<Redirect>,
    /// From the start of the fetch to its end, whatever the outcome.
    pub elapsed: SignedDuration,
    /// The response to the last request sent, when its headers arrived.
    pub response: Option<ResponseRecord>,
}

impl FetchRecord {
    pub(crate) fn new(started_at: Timestamp, kind: RequestKind, url: RedactedUrl) -> Self {
        Self {
            started_at,
            kind,
            url,
            redirects: Vec::new(),
            elapsed: SignedDuration::ZERO,
            response: None,
        }
    }

    /// The final status, when a response arrived.
    pub fn status(&self) -> Option<u16> {
        self.response.as_ref().map(|response| response.status)
    }

    /// Replaces the secrets a fetch sent wherever they appear in the record. Header values
    /// were scrubbed once already, before their cut; doing it again here keeps every field in
    /// one place. `REDACTED` can be longer than a short secret it replaces, so the values are
    /// cut again.
    pub(crate) fn scrub(&mut self, secrets: &Secrets) {
        self.url.scrub(secrets);
        for redirect in &mut self.redirects {
            redirect.to.scrub(secrets);
        }
        for header in self.response.iter_mut().flat_map(|r| r.headers.iter_mut()) {
            header.value = truncate(secrets.scrub(&header.value));
        }
    }
}

/// One redirect: the status that asked for it and where it pointed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    pub status: u16,
    pub to: RedactedUrl,
}

/// What is kept of a response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseRecord {
    pub status: u16,
    /// The address the response came from: which edge served it.
    pub server_ip: Option<IpAddr>,
    /// The allowlisted response headers, names in lower case, in the order received.
    pub headers: Vec<RecordedHeader>,
    /// From the start of the fetch to this response's headers, redirects included, as a
    /// player experiences it.
    pub time_to_first_byte: SignedDuration,
    /// Body bytes read, after decompression. Zero when the body was not read (an error status).
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedHeader {
    pub name: String,
    pub value: String,
}

/// The allowlisted headers of a response, values cut at [`MAX_HEADER_VALUE`] bytes. Secrets
/// the fetch sent are scrubbed before the cut, so a secret across it leaves no prefix behind.
pub(crate) fn capture_headers(headers: &HeaderMap, secrets: &Secrets) -> Vec<RecordedHeader> {
    headers
        .iter()
        .filter(|(name, _)| is_recorded(name.as_str()))
        .take(MAX_HEADERS)
        .map(|(name, value)| RecordedHeader {
            name: name.as_str().to_owned(),
            value: truncate(secrets.scrub(&String::from_utf8_lossy(value.as_bytes()))),
        })
        .collect()
}

/// Header names arrive in lower case from the http crate.
fn is_recorded(name: &str) -> bool {
    RECORDED_HEADERS.contains(&name)
        || RECORDED_HEADER_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

fn truncate(mut value: String) -> String {
    if value.len() > MAX_HEADER_VALUE {
        let mut end = MAX_HEADER_VALUE;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value.truncate(end);
    }
    value
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderName, HeaderValue};
    use secrecy::SecretString;
    use url::Url;

    use super::*;
    use crate::redact::Redaction;

    fn capture_headers_plain(headers: &HeaderMap) -> Vec<RecordedHeader> {
        capture_headers(headers, &Secrets::default())
    }

    fn headers(pairs: &[(&str, &[u8])]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_bytes(value).unwrap(),
            );
        }
        map
    }

    #[test]
    fn only_allowlisted_headers_are_kept() {
        let captured = capture_headers_plain(&headers(&[
            ("Age", b"12"),
            ("Cache-Control", b"max-age=2"),
            ("Via", b"1.1 abc.cloudfront.net (CloudFront)"),
            ("Via", b"1.1 varnish"),
            ("Server", b"synthetic-origin"),
            ("X-Cache", b"Hit from cloudfront"),
            ("X-Served-By", b"cache-iad-1"),
            ("X-Amz-Cf-Pop", b"IAD89-C1"),
            ("CF-Ray", b"8a1b2c3d4e5f-IAD"),
            ("X-Amzn-MediaPackage-Endpoint-Id", b"synthetic"),
            ("Set-Cookie", b"session=secret"),
            ("X-Token", b"secret"),
            ("Content-Type", b"application/vnd.apple.mpegurl"),
        ]));
        let pairs: Vec<(&str, &str)> = captured
            .iter()
            .map(|header| (header.name.as_str(), header.value.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("age", "12"),
                ("cache-control", "max-age=2"),
                ("via", "1.1 abc.cloudfront.net (CloudFront)"),
                ("via", "1.1 varnish"),
                ("server", "synthetic-origin"),
                ("x-cache", "Hit from cloudfront"),
                ("x-served-by", "cache-iad-1"),
                ("x-amz-cf-pop", "IAD89-C1"),
                ("cf-ray", "8a1b2c3d4e5f-IAD"),
                ("x-amzn-mediapackage-endpoint-id", "synthetic"),
            ]
        );
    }

    #[test]
    fn long_and_binary_values_are_cut_and_made_readable() {
        let long = "é".repeat(200);
        let euros = "€".repeat(100);
        let captured = capture_headers_plain(&headers(&[
            ("x-cache", long.as_bytes()),
            ("server", b"edge \xff\xfe"),
            ("via", euros.as_bytes()),
        ]));
        assert_eq!(captured[0].value.len(), MAX_HEADER_VALUE);
        assert!(long.starts_with(&captured[0].value));
        assert_eq!(captured[1].value, "edge \u{fffd}\u{fffd}");
        // Three-byte characters do not divide 256: the cut moves back to a whole character.
        assert_eq!(captured[2].value.len(), 255);
        assert!(euros.starts_with(&captured[2].value));
    }

    #[test]
    fn a_server_cannot_flood_the_record_with_repeats() {
        let many: Vec<(&str, &[u8])> = (0..100).map(|_| ("via", b"1.1 x".as_slice())).collect();
        assert_eq!(capture_headers_plain(&headers(&many)).len(), MAX_HEADERS);
    }

    #[test]
    fn a_secret_is_scrubbed_before_the_cut_and_from_every_field() {
        let mut secrets = Secrets::default();
        secrets.add(&SecretString::from("s3cret-value"));
        let long = format!("{}s3cret-value", "a".repeat(MAX_HEADER_VALUE - 4));
        let captured = capture_headers(
            &headers(&[("via", b"1.1 s3cret%2Dvalue"), ("x-cache", long.as_bytes())]),
            &secrets,
        );
        assert_eq!(captured[0].value, "1.1 REDACTED");
        assert_eq!(
            captured[1].value,
            format!("{}REDA", "a".repeat(MAX_HEADER_VALUE - 4))
        );
        let keep = Redaction::new().keep_query_values();
        let url = |raw: &str| keep.url(&Url::parse(raw).unwrap());
        let mut record = FetchRecord::new(
            Timestamp::UNIX_EPOCH,
            RequestKind::Playlist,
            url("https://s3cret-value.example.com/a?x=s3cret-value"),
        );
        record.redirects.push(Redirect {
            status: 302,
            to: url("https://example.com/s3cret-value/b"),
        });
        record.response = Some(ResponseRecord {
            status: 200,
            server_ip: None,
            headers: vec![RecordedHeader {
                name: "server".to_owned(),
                value: "edge s3cret-value".to_owned(),
            }],
            time_to_first_byte: SignedDuration::ZERO,
            bytes: 0,
        });
        record.scrub(&secrets);
        assert_eq!(
            record.url.as_str(),
            "https://REDACTED.example.com/a?x=REDACTED"
        );
        assert_eq!(
            record.redirects[0].to.as_str(),
            "https://example.com/REDACTED/b"
        );
        assert_eq!(record.response.unwrap().headers[0].value, "edge REDACTED");
    }

    #[test]
    fn scrubbing_a_cut_header_again_keeps_it_within_the_cut() {
        // A short secret makes `REDACTED` longer than what it replaced, and the cut can leave
        // a piece of `REDACTED` that a short secret matches: the final pass cuts again.
        let mut secrets = Secrets::default();
        secrets.add(&SecretString::from("EDA"));
        let cut = format!("{}REDA", "a".repeat(MAX_HEADER_VALUE - 4));
        let url = Redaction::new().url(&Url::parse("https://example.com/").unwrap());
        let mut record = FetchRecord::new(Timestamp::UNIX_EPOCH, RequestKind::Playlist, url);
        record.response = Some(ResponseRecord {
            status: 200,
            server_ip: None,
            headers: vec![RecordedHeader {
                name: "server".to_owned(),
                value: cut,
            }],
            time_to_first_byte: SignedDuration::ZERO,
            bytes: 0,
        });
        record.scrub(&secrets);
        let value = &record.response.unwrap().headers[0].value;
        assert_eq!(value.len(), MAX_HEADER_VALUE, "{value}");
        assert!(!value.contains("EDA"), "{value}");
    }

    #[test]
    fn the_status_is_that_of_the_response_when_one_arrived() {
        let url = Redaction::new().url(&Url::parse("https://example.com/").unwrap());
        let mut record = FetchRecord::new(Timestamp::UNIX_EPOCH, RequestKind::Playlist, url);
        assert_eq!(record.status(), None);
        record.response = Some(ResponseRecord {
            status: 503,
            server_ip: None,
            headers: Vec::new(),
            time_to_first_byte: SignedDuration::ZERO,
            bytes: 0,
        });
        assert_eq!(record.status(), Some(503));
    }
}
