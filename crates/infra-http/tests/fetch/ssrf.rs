//! Server-side request forgery: internal addresses refused as literals, behind redirects and
//! behind DNS, before any connection is made; redirect loops and chains cut.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use stonefly_domain::probe::FailureKind;
use url::Url;

use stonefly_infra_http::{Fetcher, HostResolver};

use crate::support::{
    FakeResolver, failure, fetcher, kind, loopback_policy, named, no_dns, playlist, serve,
    short_limits, url,
};

fn redirect(to: &str) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, to.to_owned())]).into_response()
}

/// `/to/{n}` redirects to the n-th target; `/ok` answers 200.
async fn redirector(targets: Vec<String>) -> std::net::SocketAddr {
    let router = Router::new()
        .route(
            "/to/{n}",
            get(
                |State(targets): State<Arc<Vec<String>>>, Path(n): Path<usize>| async move {
                    redirect(&targets[n])
                },
            ),
        )
        .route("/ok", get(|| async { "#EXTM3U\n" }))
        .with_state(Arc::new(targets));
    serve(router).await
}

#[tokio::test]
async fn redirects_to_internal_addresses_are_refused_before_connecting() {
    // Every target spells an address the policy refuses. The decimal, hex and octal spellings
    // reach the policy as 127.0.0.2 because the url crate normalises them; the record shows it.
    let targets = [
        (
            "http://127.0.0.2:8080/x",
            "http://127.0.0.2:8080/x",
            "loopback",
        ),
        ("http://[::1]:8080/x", "http://[::1]:8080/x", "loopback"),
        (
            "http://[::ffff:127.0.0.2]:8080/x",
            "http://[::ffff:7f00:2]:8080/x",
            "loopback",
        ),
        (
            "http://169.254.169.254/latest/meta-data/",
            "http://169.254.169.254/latest/meta-data/",
            "cloud metadata",
        ),
        (
            "http://2130706434:8080/x",
            "http://127.0.0.2:8080/x",
            "loopback",
        ),
        (
            "http://0x7f000002:8080/x",
            "http://127.0.0.2:8080/x",
            "loopback",
        ),
        (
            "http://0177.0.0.2:8080/x",
            "http://127.0.0.2:8080/x",
            "loopback",
        ),
        (
            "http://0xa9fea9fe/",
            "http://169.254.169.254/",
            "cloud metadata",
        ),
    ];
    let server = redirector(
        targets
            .iter()
            .map(|(raw, _, _)| (*raw).to_owned())
            .collect(),
    )
    .await;
    let fetcher = fetcher(&no_dns());
    for (n, (target, shown, reason)) in targets.iter().enumerate() {
        let fetch = fetcher
            .fetch(&playlist(url(server, &format!("/to/{n}"))))
            .await;
        assert_eq!(kind(&fetch), FailureKind::Blocked, "{target}: {fetch:?}");
        let detail = &failure(&fetch).detail;
        assert!(detail.contains(reason), "{target}: {detail}");
        assert!(detail.contains(shown), "{target}: {detail}");
        assert_eq!(fetch.record.redirects.len(), 1, "{target}");
        assert_eq!(fetch.record.redirects[0].status, 302);
        assert_eq!(fetch.record.redirects[0].to.as_str(), *shown, "{target}");
        // The response recorded is the redirect that was refused, from the allowed server.
        let response = fetch.record.response.as_ref().unwrap();
        assert_eq!(response.status, 302);
        assert_eq!(response.server_ip, Some(server.ip()));
    }
    // The same server still answers a request it may serve.
    let fine = fetcher.fetch(&playlist(url(server, "/ok"))).await;
    assert_eq!(fine.outcome.as_deref(), Ok(b"#EXTM3U\n".as_slice()));
}

#[tokio::test]
async fn internal_literals_are_refused_without_a_request() {
    let fetcher = fetcher(&no_dns());
    for (raw, shown) in [
        (
            "http://169.254.169.254/latest/meta-data/",
            "http://169.254.169.254/latest/meta-data/",
        ),
        ("http://[::1]:9/", "http://[::1]:9/"),
        ("http://[::ffff:127.0.0.2]:9/", "http://[::ffff:7f00:2]:9/"),
        ("http://2852039166/", "http://169.254.169.254/"),
        ("http://0x7f000002:9/", "http://127.0.0.2:9/"),
        ("http://0177.0.0.2:9/", "http://127.0.0.2:9/"),
        ("http://10.0.0.1/", "http://10.0.0.1/"),
    ] {
        let fetch = fetcher.fetch(&playlist(Url::parse(raw).unwrap())).await;
        assert_eq!(kind(&fetch), FailureKind::Blocked, "{raw}");
        assert_eq!(fetch.record.url.as_str(), shown, "{raw}");
        assert_eq!(fetch.record.response, None, "{raw}");
        assert!(fetch.record.redirects.is_empty(), "{raw}");
    }
}

#[tokio::test]
async fn urls_outside_the_rules_are_refused_and_never_echo_a_password() {
    let fetcher = fetcher(&no_dns());
    for (raw, words) in [
        ("ftp://example.com/live.m3u8", "scheme ftp"),
        ("file:///etc/passwd", "scheme file"),
        (
            "https://operator:hunter2@example.com/live.m3u8",
            "auth profile",
        ),
    ] {
        let fetch = fetcher.fetch(&playlist(Url::parse(raw).unwrap())).await;
        assert_eq!(kind(&fetch), FailureKind::Blocked, "{raw}");
        let shown = format!("{fetch:?} {}", failure(&fetch));
        assert!(shown.contains(words), "{raw}: {shown}");
        assert!(!shown.contains("hunter2"), "{raw}: {shown}");
    }
}

#[tokio::test]
async fn a_hostname_resolving_to_private_addresses_is_blocked_without_naming_them() {
    let resolver = Arc::new(
        FakeResolver::default()
            .host("private.test", &["10.96.12.7", "192.168.1.1"])
            .host("metadata.test", &["169.254.169.254"])
            .host("mapped.test", &["::ffff:127.0.0.2"]),
    );
    let fetcher = fetcher(&resolver);
    let server = serve(Router::new()).await;
    for host in ["private.test", "metadata.test", "mapped.test"] {
        let fetch = fetcher
            .fetch(&playlist(named(host, server, "/live.m3u8")))
            .await;
        assert_eq!(kind(&fetch), FailureKind::Blocked, "{host}: {fetch:?}");
        // Naming the addresses or their ranges would let anyone who can add a stream map the
        // cluster's internal names, so the detail says only that the policy refused the host.
        assert_eq!(
            failure(&fetch).detail,
            format!("{host} resolves only to addresses the fetch policy refuses")
        );
        assert_eq!(fetch.record.response, None);
    }
}

#[tokio::test]
async fn a_mixed_answer_connects_only_to_the_allowed_address() {
    let server = serve(Router::new().route("/live.m3u8", get(|| async { "#EXTM3U\n" }))).await;
    let resolver = Arc::new(
        FakeResolver::default().host("mixed.test", &["127.0.0.2", "10.0.0.1", "127.0.0.1"]),
    );
    let fetch = fetcher(&resolver)
        .fetch(&playlist(named("mixed.test", server, "/live.m3u8")))
        .await;
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    assert_eq!(
        fetch
            .record
            .response
            .and_then(|response| response.server_ip),
        Some(server.ip())
    );
}

#[tokio::test]
async fn a_dns_answer_flipping_to_private_is_refused_on_the_next_lookup() {
    // `connection: close` makes the client open a new connection, and so resolve again, for
    // the second request; with a pooled connection it would not ask DNS at all.
    let server = serve(Router::new().route(
        "/live.m3u8",
        get(|| async { ([(header::CONNECTION, "close")], "#EXTM3U\n") }),
    ))
    .await;
    let resolver = Arc::new(
        FakeResolver::default()
            .host("flip.test", &["127.0.0.1"])
            .host("flip.test", &["127.0.0.2"]),
    );
    let fetcher = fetcher(&resolver);
    let request = playlist(named("flip.test", server, "/live.m3u8"));
    let first = fetcher.fetch(&request).await;
    assert!(first.outcome.is_ok(), "{first:?}");
    let second = fetcher.fetch(&request).await;
    assert_eq!(kind(&second), FailureKind::Blocked, "{second:?}");
    assert_eq!(
        failure(&second).detail,
        "flip.test resolves only to addresses the fetch policy refuses"
    );
    assert_eq!(resolver.lookups(), 2);
}

#[tokio::test]
async fn a_redirect_loop_is_cut() {
    let server = serve(
        Router::new()
            .route("/a", get(|| async { redirect("/b") }))
            .route("/b", get(|| async { redirect("/a") })),
    )
    .await;
    let fetch = fetcher(&no_dns()).fetch(&playlist(url(server, "/a"))).await;
    assert_eq!(kind(&fetch), FailureKind::Blocked, "{fetch:?}");
    assert!(failure(&fetch).detail.contains("loop"), "{fetch:?}");
    let hops: Vec<&str> = fetch
        .record
        .redirects
        .iter()
        .map(|hop| hop.to.as_str())
        .collect();
    assert_eq!(
        hops,
        [url(server, "/b").as_str(), url(server, "/a").as_str()]
    );
}

#[tokio::test]
async fn at_most_five_redirects_are_followed() {
    let server = serve(Router::new().route(
        "/hop/{n}",
        get(|Path(n): Path<u32>| async move {
            if n == 0 {
                "#EXTM3U\n".into_response()
            } else {
                redirect(&format!("/hop/{}", n - 1))
            }
        }),
    ))
    .await;
    let fetcher = fetcher(&no_dns());
    let five = fetcher.fetch(&playlist(url(server, "/hop/5"))).await;
    assert!(five.outcome.is_ok(), "{five:?}");
    assert_eq!(five.record.redirects.len(), 5);
    assert_eq!(five.record.status(), Some(200));
    let six = fetcher.fetch(&playlist(url(server, "/hop/6"))).await;
    assert_eq!(kind(&six), FailureKind::Blocked, "{six:?}");
    assert!(failure(&six).detail.contains("more than 5 redirects"));
    assert_eq!(six.record.redirects.len(), 6);
}

#[tokio::test]
async fn a_redirect_without_a_usable_location_is_an_http_status() {
    let server = serve(
        Router::new()
            .route(
                "/bad",
                get(|| async { redirect("http://[not-an-address/") }),
            )
            .route("/empty", get(|| async { redirect("") }))
            .route(
                "/none",
                get(|| async { StatusCode::TEMPORARY_REDIRECT.into_response() }),
            )
            .route(
                "/not-modified",
                get(|| async { StatusCode::NOT_MODIFIED.into_response() }),
            ),
    )
    .await;
    let fetcher = fetcher(&no_dns());
    // An empty Location resolves to the URL itself; it is not a loop the server asked for.
    for (path, status) in [("/bad", 302), ("/empty", 302), ("/none", 307)] {
        let fetch = fetcher.fetch(&playlist(url(server, path))).await;
        assert_eq!(kind(&fetch), FailureKind::HttpStatus(status), "{fetch:?}");
        assert_eq!(
            failure(&fetch).detail,
            "redirect without a usable Location",
            "{path}"
        );
        assert!(fetch.record.redirects.is_empty(), "{path}");
        assert_eq!(fetch.record.status(), Some(status), "{path}");
    }
    let not_modified = fetcher.fetch(&playlist(url(server, "/not-modified"))).await;
    assert_eq!(kind(&not_modified), FailureKind::HttpStatus(304));
}

#[tokio::test]
async fn the_deny_list_wins_over_the_allowlist_for_literals_and_names() {
    let server = serve(Router::new().route("/ok", get(|| async { "#EXTM3U\n" }))).await;
    let resolver: Arc<dyn HostResolver> =
        Arc::new(FakeResolver::default().host("origin.test", &["127.0.0.1"]));
    let fetcher = Fetcher::builder(loopback_policy().deny(["127.0.0.1/32".parse().unwrap()]))
        .resolver(resolver)
        .limits(short_limits())
        .build()
        .unwrap();
    for request in [
        playlist(url(server, "/ok")),
        playlist(named("origin.test", server, "/ok")),
    ] {
        let fetch = fetcher.fetch(&request).await;
        assert_eq!(kind(&fetch), FailureKind::Blocked, "{fetch:?}");
        assert_eq!(fetch.record.response, None);
    }
}

#[tokio::test]
async fn a_url_over_8_kib_is_refused_before_it_is_requested_or_followed() {
    // CloudFront refuses URLs over 8,192 bytes, and so do most servers; a longer one in a
    // playlist is garbage or abuse, and every one of them would be stored in records.
    let served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let long = format!("/{}", "a".repeat(9_000));
    let router = Router::new()
        .route(
            "/long",
            get({
                let long = long.clone();
                move || async move { redirect(&long) }
            }),
        )
        .fallback({
            let served = served.clone();
            move || async move {
                served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                "#EXTM3U\n"
            }
        });
    let server = serve(router).await;
    let fetcher = fetcher(&no_dns());

    let fetch = fetcher.fetch(&playlist(url(server, &long))).await;
    assert_eq!(kind(&fetch), FailureKind::Blocked, "{fetch:?}");
    assert!(
        failure(&fetch).detail.contains("over the 8192-byte limit"),
        "{fetch:?}"
    );
    assert_eq!(fetch.record.response, None);

    let fetch = fetcher.fetch(&playlist(url(server, "/long"))).await;
    assert_eq!(kind(&fetch), FailureKind::Blocked, "{fetch:?}");
    assert!(failure(&fetch).detail.contains("8192"), "{fetch:?}");
    assert_eq!(served.load(std::sync::atomic::Ordering::SeqCst), 0);

    // One at the limit is requested.
    let at_limit = url(server, "/").as_str().len();
    let fits = format!("/{}", "b".repeat(8_192 - at_limit));
    let fetch = fetcher.fetch(&playlist(url(server, &fits))).await;
    assert_eq!(fetch.final_url().as_str().len(), 8_192);
    assert!(fetch.outcome.is_ok(), "{fetch:?}");
    assert_eq!(served.load(std::sync::atomic::Ordering::SeqCst), 1);
}
