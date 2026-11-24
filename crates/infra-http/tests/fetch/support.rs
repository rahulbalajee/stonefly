//! Shared test servers, the fake resolver and short limits.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use ipnet::IpNet;
use stonefly_domain::probe::{FailureKind, FetchFailure};
use stonefly_infra_http::{
    AddressPolicy, Fetch, FetchRequest, Fetcher, HostResolver, Limits, RequestKind,
};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use url::Url;

/// The total budget most tests give a request: long enough never to fire by accident.
pub(crate) const TOTAL: Duration = Duration::from_secs(2);

/// Short limits so failures arrive fast. Body caps are small so oversize bodies stay cheap.
pub(crate) fn short_limits() -> Limits {
    Limits {
        dns: Duration::from_millis(200),
        connect: Duration::from_secs(1),
        first_byte: Duration::from_millis(400),
        max_total: Duration::from_secs(3),
        playlist_bytes: 64 * 1024,
        segment_bytes: 256 * 1024,
    }
}

/// Only 127.0.0.1 is allowed, standing in for the public internet. 127.0.0.2 and every other
/// loopback, private or link-local address stays refused.
pub(crate) fn loopback_policy() -> AddressPolicy {
    AddressPolicy::new().allow(["127.0.0.1/32".parse::<IpNet>().unwrap()])
}

/// Scripted DNS. Each host has a queue of answers, one per lookup; the last one repeats.
/// `slow.test` never answers, `busy.test` is refused as the bounded system resolver refuses a
/// lookup past its limit, and unknown hosts fail like NXDOMAIN.
#[derive(Debug, Default)]
pub(crate) struct FakeResolver {
    answers: Mutex<HashMap<String, VecDeque<Vec<IpAddr>>>>,
    lookups: AtomicUsize,
}

impl FakeResolver {
    /// Adds the next answer for `host`.
    pub(crate) fn host(self, host: &str, addresses: &[&str]) -> Self {
        let answer = addresses.iter().map(|raw| raw.parse().unwrap()).collect();
        self.answers
            .lock()
            .unwrap()
            .entry(host.to_owned())
            .or_default()
            .push_back(answer);
        self
    }

    pub(crate) fn lookups(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl HostResolver for FakeResolver {
    async fn lookup(&self, host: &str) -> io::Result<Vec<IpAddr>> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        if host == "slow.test" {
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
        if host == "busy.test" {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "too many DNS lookups in flight",
            ));
        }
        let mut answers = self.answers.lock().unwrap();
        let queue = answers
            .get_mut(host)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such host"))?;
        if queue.len() > 1 {
            Ok(queue.pop_front().unwrap_or_default())
        } else {
            Ok(queue.front().cloned().unwrap_or_default())
        }
    }
}

pub(crate) fn fetcher(resolver: &Arc<FakeResolver>) -> Fetcher {
    fetcher_with(resolver, short_limits())
}

pub(crate) fn fetcher_with(resolver: &Arc<FakeResolver>, limits: Limits) -> Fetcher {
    let resolver: Arc<dyn HostResolver> = resolver.clone();
    Fetcher::builder(loopback_policy())
        .resolver(resolver)
        .limits(limits)
        .build()
        .unwrap()
}

pub(crate) fn no_dns() -> Arc<FakeResolver> {
    Arc::new(FakeResolver::default())
}

/// An axum app on 127.0.0.1 and a free port.
pub(crate) async fn serve(router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    address
}

/// A server that reads each request's head and then lets `respond` write raw bytes, for
/// responses no well-behaved framework would produce.
pub(crate) async fn serve_raw<F, Fut>(respond: F) -> SocketAddr
where
    F: Fn(TcpStream) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let respond = Arc::new(respond);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let respond = Arc::clone(&respond);
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buffer = [0_u8; 1024];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => head.extend_from_slice(&buffer[..read]),
                    }
                }
                respond(stream).await;
            });
        }
    });
    address
}

/// An address nothing listens on.
pub(crate) fn closed_port() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

pub(crate) fn url(address: SocketAddr, path: &str) -> Url {
    Url::parse(&format!("http://{address}{path}")).unwrap()
}

/// A URL with a hostname for the fake resolver, on the given server's port.
pub(crate) fn named(host: &str, address: SocketAddr, path: &str) -> Url {
    Url::parse(&format!("http://{host}:{}{path}", address.port())).unwrap()
}

pub(crate) fn playlist(url: Url) -> FetchRequest {
    FetchRequest::new(url, RequestKind::Playlist, TOTAL).unwrap()
}

pub(crate) fn failure(fetch: &Fetch) -> &FetchFailure {
    match &fetch.outcome {
        Err(failure) => failure,
        Ok(body) => panic!("expected a failure, got {} bytes: {fetch:?}", body.len()),
    }
}

pub(crate) fn kind(fetch: &Fetch) -> FailureKind {
    failure(fetch).kind
}
