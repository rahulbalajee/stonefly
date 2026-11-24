//! From the fetcher's record to the protocol's: the request log entry behind an observation.
//! The fetcher has already redacted and scrubbed it (ADR 0016); this only changes its shape.

use stonefly_infra_http::FetchRecord;
use stonefly_protocol::{Header, Redirect, RequestRecord};

pub(crate) fn request_record(record: &FetchRecord) -> RequestRecord {
    let response = record.response.as_ref();
    RequestRecord {
        url: record.url.as_str().to_owned(),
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
                to: redirect.to.as_str().to_owned(),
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
}
