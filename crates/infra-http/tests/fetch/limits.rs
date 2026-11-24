//! Time limits and body caps: oversize bodies, compression bombs, trickled bodies, servers that
//! never answer, slow DNS.

use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::header;
use axum::routing::get;
use flate2::Compression;
use flate2::write::GzEncoder;
use stonefly_domain::probe::FailureKind;
use stonefly_infra_http::{FetchRequest, Limits, RequestKind};
use tokio::io::AsyncWriteExt;

use crate::support::{
    FakeResolver, TOTAL, closed_port, failure, fetcher, fetcher_with, kind, named, no_dns,
    playlist, serve, serve_raw, short_limits, url,
};

const KIB: usize = 1024;

fn segment(url: url::Url) -> FetchRequest {
    FetchRequest::new(url, RequestKind::Segment, TOTAL).unwrap()
}

#[tokio::test]
async fn a_declared_oversize_body_is_refused_before_reading() {
    let server =
        serve(Router::new().route("/big.m3u8", get(|| async { vec![b'#'; 100 * KIB] }))).await;
    let fetch = fetcher(&no_dns())
        .fetch(&playlist(url(server, "/big.m3u8")))
        .await;
    assert_eq!(kind(&fetch), FailureKind::TooLarge, "{fetch:?}");
    assert_eq!(
        failure(&fetch).detail,
        "the server declared 102400 bytes, over the 65536-byte limit for a playlist"
    );
    let response = fetch.record.response.unwrap();
    assert_eq!((response.status, response.bytes), (200, 0));
}

#[tokio::test]
async fn an_undeclared_oversize_body_is_cut_while_reading() {
    // No Content-Length: the body runs until the server closes the connection.
    let server = serve_raw(|mut stream| async move {
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n")
            .await;
        for _ in 0..64 {
            if stream.write_all(&[0_u8; 64 * KIB]).await.is_err() {
                return;
            }
        }
    })
    .await;
    let limits = short_limits();
    for (request, cap) in [
        (playlist(url(server, "/a.m3u8")), limits.playlist_bytes),
        (segment(url(server, "/a.ts")), limits.segment_bytes),
    ] {
        let fetch = fetcher(&no_dns()).fetch(&request).await;
        assert_eq!(kind(&fetch), FailureKind::TooLarge, "{fetch:?}");
        let bytes = fetch.record.response.as_ref().unwrap().bytes;
        assert!(bytes > cap && bytes < 4 * 1024 * 1024, "{bytes}");
        assert!(
            failure(&fetch)
                .detail
                .contains(&format!("{cap}-byte limit"))
        );
    }
}

#[tokio::test]
async fn a_compression_bomb_is_cut_at_the_cap_after_decompression() {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    for _ in 0..256 {
        encoder.write_all(&[0_u8; 64 * KIB]).unwrap();
    }
    let bomb = encoder.finish().unwrap();
    // 16 MiB of zeros in under 64 KiB on the wire: the declared length passes the cap.
    assert!(bomb.len() < 64 * KIB, "{}", bomb.len());
    let server = serve(Router::new().route(
        "/bomb.m3u8",
        get(move || {
            let bomb = bomb.clone();
            async move { ([(header::CONTENT_ENCODING, "gzip")], bomb) }
        }),
    ))
    .await;
    let fetch = fetcher(&no_dns())
        .fetch(&playlist(url(server, "/bomb.m3u8")))
        .await;
    assert_eq!(kind(&fetch), FailureKind::TooLarge, "{fetch:?}");
    let bytes = fetch.record.response.unwrap().bytes;
    // Counted after decompression, and stopped soon after the cap, not at 16 MiB.
    assert!(bytes > 64 * 1024 && bytes < 1024 * 1024, "{bytes}");
}

#[tokio::test]
async fn a_trickled_body_is_cut_by_the_total_limit() {
    let server = serve_raw(|mut stream| async move {
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 60000\r\n\r\n")
            .await;
        for _ in 0..600 {
            if stream.write_all(&[b'#'; 100]).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let started = Instant::now();
    let request = FetchRequest::new(
        url(server, "/slow.ts"),
        RequestKind::Segment,
        Duration::from_millis(500),
    )
    .unwrap();
    let fetch = fetcher(&no_dns()).fetch(&request).await;
    let took = started.elapsed();
    assert_eq!(kind(&fetch), FailureKind::Timeout, "{fetch:?}");
    assert!(failure(&fetch).detail.contains("500ms"), "{fetch:?}");
    let response = fetch.record.response.as_ref().unwrap();
    assert_eq!(response.status, 200);
    assert!(
        response.bytes > 0 && response.bytes < 60_000,
        "{}",
        response.bytes
    );
    assert!(
        took >= Duration::from_millis(500) && took < Duration::from_secs(2),
        "{took:?}"
    );
    assert!(fetch.record.elapsed >= jiff::SignedDuration::from_millis(500));
}

#[tokio::test]
async fn the_total_limit_is_capped_at_the_fetcher_maximum() {
    let server = serve(Router::new().route(
        "/hang.m3u8",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            "late"
        }),
    ))
    .await;
    let limits = Limits {
        first_byte: Duration::from_secs(5),
        max_total: Duration::from_millis(300),
        ..short_limits()
    };
    let request = FetchRequest::new(
        url(server, "/hang.m3u8"),
        RequestKind::Playlist,
        Duration::from_secs(3600),
    )
    .unwrap();
    let started = Instant::now();
    let fetch = fetcher_with(&no_dns(), limits).fetch(&request).await;
    assert_eq!(kind(&fetch), FailureKind::Timeout, "{fetch:?}");
    assert!(failure(&fetch).detail.contains("300ms"), "{fetch:?}");
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn no_response_headers_within_the_first_byte_limit_is_a_timeout() {
    let server = serve(Router::new().route(
        "/hang.m3u8",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            "late"
        }),
    ))
    .await;
    let started = Instant::now();
    let fetch = fetcher(&no_dns())
        .fetch(&playlist(url(server, "/hang.m3u8")))
        .await;
    let took = started.elapsed();
    assert_eq!(kind(&fetch), FailureKind::Timeout, "{fetch:?}");
    assert_eq!(failure(&fetch).detail, "no response headers within 400ms");
    assert_eq!(fetch.record.response, None);
    assert!(
        took >= Duration::from_millis(400) && took < Duration::from_secs(2),
        "{took:?}"
    );
}

#[tokio::test]
async fn a_slow_dns_answer_is_a_timeout() {
    let resolver = Arc::new(FakeResolver::default());
    let fetch = fetcher(&resolver)
        .fetch(&playlist(named("slow.test", closed_port(), "/live.m3u8")))
        .await;
    assert_eq!(kind(&fetch), FailureKind::Timeout, "{fetch:?}");
    assert_eq!(
        failure(&fetch).detail,
        "DNS lookup of slow.test took longer than 200ms"
    );
}

#[tokio::test]
async fn a_resolver_with_too_many_lookups_in_flight_is_a_timeout() {
    let fetch = fetcher(&no_dns())
        .fetch(&playlist(named("busy.test", closed_port(), "/live.m3u8")))
        .await;
    assert_eq!(kind(&fetch), FailureKind::Timeout, "{fetch:?}");
    assert_eq!(
        failure(&fetch).detail,
        "DNS lookup of busy.test timed out: too many DNS lookups in flight"
    );
}

#[tokio::test]
async fn an_unknown_host_and_a_closed_port_are_network_failures() {
    let fetcher = fetcher(&no_dns());
    let unknown = fetcher
        .fetch(&playlist(named("missing.test", closed_port(), "/a.m3u8")))
        .await;
    assert_eq!(kind(&unknown), FailureKind::Network, "{unknown:?}");
    assert!(
        failure(&unknown)
            .detail
            .contains("DNS lookup of missing.test failed")
    );
    let refused = fetcher
        .fetch(&playlist(url(closed_port(), "/a.m3u8")))
        .await;
    assert_eq!(kind(&refused), FailureKind::Network, "{refused:?}");
    assert!(!failure(&refused).detail.is_empty());
    assert_eq!(refused.record.response, None);
}

#[tokio::test]
async fn a_body_cut_short_is_a_network_failure_with_what_arrived() {
    let server = serve_raw(|mut stream| async move {
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1000\r\n\r\n")
            .await;
        let _ = stream.write_all(&[b'#'; 100]).await;
        // Dropping the stream closes the connection 900 bytes early.
    })
    .await;
    let fetch = fetcher(&no_dns())
        .fetch(&playlist(url(server, "/cut.m3u8")))
        .await;
    assert_eq!(kind(&fetch), FailureKind::Network, "{fetch:?}");
    assert_eq!(fetch.record.response.as_ref().unwrap().bytes, 100);
}

#[tokio::test]
async fn a_tls_handshake_that_never_finishes_is_a_connect_timeout() {
    // The server accepts the connection and never answers the TLS ClientHello. The connect
    // limit covers TCP and TLS together, so it fires before the first-byte limit.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = silent.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = silent.accept().await {
            held.push(stream);
        }
    });
    let limits = Limits {
        connect: Duration::from_millis(200),
        first_byte: Duration::from_secs(1),
        ..short_limits()
    };
    let https = url::Url::parse(&format!("https://{address}/live.m3u8")).unwrap();
    let started = Instant::now();
    let fetch = fetcher_with(&no_dns(), limits)
        .fetch(&playlist(https))
        .await;
    assert_eq!(kind(&fetch), FailureKind::Timeout, "{fetch:?}");
    assert_eq!(failure(&fetch).detail, "could not connect within 200ms");
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn a_segment_is_counted_and_dropped() {
    let server =
        serve(Router::new().route("/seg.ts", get(|| async { vec![0x47_u8; 200 * KIB] }))).await;
    let fetch = fetcher(&no_dns())
        .fetch(&segment(url(server, "/seg.ts")))
        .await;
    assert_eq!(fetch.outcome.as_deref(), Ok(b"".as_slice()), "{fetch:?}");
    assert_eq!(fetch.record.response.unwrap().bytes, 200 * 1024);
}

#[test]
fn a_fetcher_with_a_zero_limit_or_a_bad_user_agent_is_not_built() {
    let zero = Limits {
        first_byte: Duration::ZERO,
        ..Limits::default()
    };
    let error = stonefly_infra_http::Fetcher::builder(crate::support::loopback_policy())
        .limits(zero)
        .build()
        .err()
        .unwrap();
    assert_eq!(
        error.to_string(),
        "the fetch limit first_byte must be greater than zero"
    );
    let error = stonefly_infra_http::Fetcher::builder(crate::support::loopback_policy())
        .user_agent("bad\nagent")
        .build()
        .err()
        .unwrap();
    assert!(error.to_string().contains("user agent"), "{error}");
    let built = stonefly_infra_http::Fetcher::builder(crate::support::loopback_policy())
        .limits(short_limits())
        .user_agent("stonefly-agent/test")
        .build()
        .unwrap();
    assert_eq!(*built.limits(), short_limits());
    assert_eq!(built.policy(), &crate::support::loopback_policy());
    let request = segment(url::Url::parse("https://cdn.example.com/a.ts").unwrap());
    assert_eq!(request.url().as_str(), "https://cdn.example.com/a.ts");
    assert_eq!(
        (request.kind(), request.total()),
        (RequestKind::Segment, TOTAL)
    );
}

#[test]
fn a_request_with_no_time_at_all_is_refused() {
    let refused = FetchRequest::new(
        url::Url::parse("https://cdn.example.com/a.ts").unwrap(),
        RequestKind::Segment,
        Duration::ZERO,
    );
    assert_eq!(
        refused.err().map(|error| error.to_string()).as_deref(),
        Some("the fetch limit total must be greater than zero")
    );
}
