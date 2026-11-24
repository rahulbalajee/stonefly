//! Proxy variables in the environment are ignored. reqwest reads `HTTP_PROXY`, `HTTPS_PROXY`
//! and `ALL_PROXY` unless told not to, and a proxy would make the connection, and so the
//! address check, someone else's.
//!
//! Setting those variables inside this process would need `std::env::set_var`, which is unsafe
//! while other test threads run. So the test runs one test of this same binary again in a
//! child process with the variables set, and counts what reaches the proxy.

use std::net::TcpListener;
use std::process::Command;
use std::sync::Arc;

use axum::Router;
use axum::routing::get;

use crate::support::{FakeResolver, fetcher, named, playlist, serve};

/// Set only in the child process, so the child's half runs only there.
const CHILD: &str = "STONEFLY_PROXY_TEST_CHILD";

const PROXY_VARIABLES: [&str; 6] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
];

#[test]
fn proxy_variables_in_the_environment_are_ignored() {
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "proxy::fetch_with_proxy_variables_set",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, "1")
        // Anything that would exempt the request or disable the variables goes.
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env_remove("REQUEST_METHOD");
    for variable in PROXY_VARIABLES {
        child.env(variable, &proxy_url);
    }
    let output = child.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    // The filter matched the child's test: a filter that matched nothing would also succeed.
    assert!(stdout.contains("1 passed"), "{stdout}");
    let mut connections = 0;
    while proxy.accept().is_ok() {
        connections += 1;
    }
    assert_eq!(connections, 0, "the fetcher connected to the proxy");
}

/// The child's half of the test above; it does nothing unless that test started it. It fetches
/// a hostname through the fake resolver: a direct connection asks the resolver, a proxied one
/// would leave the name to the proxy.
#[tokio::test]
async fn fetch_with_proxy_variables_set() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let server = serve(Router::new().route("/live.m3u8", get(|| async { "#EXTM3U\n" }))).await;
    let resolver = Arc::new(FakeResolver::default().host("origin.test", &["127.0.0.1"]));
    let fetch = fetcher(&resolver)
        .fetch(&playlist(named("origin.test", server, "/live.m3u8")))
        .await;
    assert_eq!(
        fetch.outcome.as_deref(),
        Ok(b"#EXTM3U\n".as_slice()),
        "{fetch:?}"
    );
    assert_eq!(resolver.lookups(), 1);
}
