//! From the fetcher's record to the protocol's: the request log entry behind an observation.
//! The fetcher has already redacted and scrubbed it (ADR 0016); this only changes its shape.

use stonefly_infra_http::FetchRecord;
use stonefly_protocol::{Header, Redirect, RequestRecord};

/// The longest URL a record keeps, in bytes, the cut marked. Redacted stream URLs run to a few
/// hundred bytes; the fetcher allows 8 KiB per URL and five redirects, and every record is
/// stored for days, so a longer URL is kept as its start, which names the host and the path.
pub(crate) const MAX_RECORDED_URL: usize = 2_048;

const CUT: &str = " [cut]";

/// The URL as a record keeps it: whole when short enough, else its start and the marker.
pub(crate) fn cut(url: &str) -> String {
    if url.len() <= MAX_RECORDED_URL {
        return url.to_owned();
    }
    // A URL is ASCII once parsed, but the redaction's text is not promised to be: cut on a
    // character boundary.
    let mut end = MAX_RECORDED_URL - CUT.len();
    while !url.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{CUT}", &url[..end])
}

pub(crate) fn request_record(record: &FetchRecord) -> RequestRecord {
    let response = record.response.as_ref();
    RequestRecord {
        url: cut(record.url.as_str()),
        status: response.map(|response| response.status),
        server_ip: response.and_then(|response| response.server_ip),
        time_to_first_byte: response.map(|response| response.time_to_first_byte),
        elapsed: record.elapsed,
        bytes: response.map_or(0, |response| response.bytes),
        headers: response
            .map(|response| {
                response
                    .headers
                    .iter()
                    .map(|header| Header {
                        name: header.name.clone(),
                        value: header.value.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        redirects: record
            .redirects
            .iter()
            .map(|redirect| Redirect {
                status: redirect.status,
                to: cut(redirect.to.as_str()),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use std::net::{IpAddr, Ipv4Addr};

    use jiff::{SignedDuration, Timestamp};
    use stonefly_infra_http::{
        RecordedHeader, Redaction, Redirect as FetchRedirect, RequestKind, ResponseRecord,
    };
    use url::Url;

    use super::*;

    #[test]
    fn a_record_keeps_its_redacted_urls_timings_and_headers() {
        let redaction = Redaction::new();
        let record = FetchRecord {
            started_at: Timestamp::constant(1_800_000_000, 0),
            kind: RequestKind::Playlist,
            url: redaction.url(&Url::parse("https://cdn.example.com/a.m3u8?token=s3cr3t").unwrap()),
            redirects: vec![FetchRedirect {
                status: 302,
                to: redaction
                    .url(&Url::parse("https://edge.example.com/a.m3u8?token=s3cr3t").unwrap()),
            }],
            elapsed: SignedDuration::from_millis(120),
            response: Some(ResponseRecord {
                status: 200,
                server_ip: Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7))),
                headers: vec![RecordedHeader {
                    name: "age".to_owned(),
                    value: "3".to_owned(),
                }],
                time_to_first_byte: SignedDuration::from_millis(80),
                bytes: 512,
            }),
        };
        let converted = request_record(&record);
        assert_eq!(
            converted.url,
            "https://cdn.example.com/a.m3u8?token=REDACTED"
        );
        assert_eq!(
            converted.redirects[0].to,
            "https://edge.example.com/a.m3u8?token=REDACTED"
        );
        assert_eq!(converted.status, Some(200));
        assert_eq!(
            converted.time_to_first_byte,
            Some(SignedDuration::from_millis(80))
        );
        assert_eq!(converted.bytes, 512);
        assert_eq!(converted.headers[0].value, "3");
        let failed = FetchRecord {
            response: None,
            ..record
        };
        let converted = request_record(&failed);
        assert_eq!((converted.status, converted.bytes), (None, 0));
        assert!(converted.headers.is_empty());
    }

    #[test]
    fn long_urls_are_cut_in_the_record() {
        // Up to the fetcher's 8 KiB per URL and five redirects, each record stored for days.
        let long = |host: &str| {
            Redaction::new().url(
                &Url::parse(&format!("https://{host}.example.com/{}", "é".repeat(4_000))).unwrap(),
            )
        };
        let record = FetchRecord {
            started_at: Timestamp::constant(1_800_000_000, 0),
            kind: RequestKind::Segment,
            url: long("cdn"),
            redirects: vec![FetchRedirect {
                status: 302,
                to: long("edge"),
            }],
            elapsed: SignedDuration::ZERO,
            response: None,
        };
        let converted = request_record(&record);
        for url in [&converted.url, &converted.redirects[0].to] {
            assert_eq!(url.len(), MAX_RECORDED_URL, "{url}");
            assert!(url.ends_with(" [cut]"), "{url}");
        }
        assert!(converted.url.starts_with("https://cdn.example.com/%C3%A9"));
        let short = "https://cdn.example.com/a.m3u8";
        assert_eq!(cut(short), short);
        // Cut on a character boundary whatever the text.
        let wide = cut(&"é".repeat(2_000));
        assert!(wide.len() <= MAX_RECORDED_URL && wide.ends_with(" [cut]"));
    }
}
