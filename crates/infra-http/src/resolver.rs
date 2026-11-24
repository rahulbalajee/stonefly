//! DNS for the fetcher: the [`HostResolver`] port and the guard that vets every answer.
//!
//! reqwest connects to whatever its resolver returns, so the guard sits there: it asks the
//! [`HostResolver`] for a host's addresses, drops every address the [`AddressPolicy`] refuses,
//! and hands reqwest only the rest. The connection goes to an address that was checked in the
//! same lookup, so a name that answers public once and private the next time (DNS rebinding)
//! never reaches the inside. When every address is refused, the request fails as blocked.

use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jiff::SignedDuration;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tokio::sync::Semaphore;

use crate::policy::{AddressPolicy, Refused};

/// Turns a hostname into addresses. The system resolver is the first implementation; hickory
/// (for DNS timings and TTLs) or a fixed table (tests, kind) can replace it without touching
/// the guard.
#[async_trait]
pub trait HostResolver: fmt::Debug + Send + Sync {
    /// Every address `host` resolves to, in the resolver's order. A resolver that gives up
    /// without an answer (its own timeout, or too many lookups in flight) returns an error of
    /// kind [`io::ErrorKind::TimedOut`], which the fetcher reports as a DNS timeout.
    async fn lookup(&self, host: &str) -> io::Result<Vec<IpAddr>>;
}

/// The operating system's resolver: `getaddrinfo` on tokio's blocking pool, bounded.
///
/// A lookup cannot be cancelled. When the guard's DNS limit stops waiting for one,
/// `getaddrinfo` keeps its thread until the system resolver's own timeouts end it, which with
/// retries and search domains takes tens of seconds. A DNS server that stops answering would
/// then fill the blocking pool the whole agent shares. So at most `max_in_flight` lookups run
/// at once, each holding its permit until `getaddrinfo` returns, whoever still waits for it.
/// A lookup past the bound fails at once as a DNS timeout, which is what the silent server
/// amounts to.
///
/// A name with a dot is looked up as an absolute name (a trailing dot is added). In a
/// Kubernetes pod, resolv.conf sets `ndots:5` and the cluster's search domains, so
/// `cdn.example.com` would first be tried as `cdn.example.com.<namespace>.svc.cluster.local`
/// and the other cluster suffixes: wasted queries before every real one, and a name such as
/// `postgres.default` would reach the cluster's own service. A single label (`localhost`) is
/// left as written; whatever the search list makes of it, the address policy still applies.
#[derive(Debug, Clone)]
pub struct SystemResolver {
    in_flight: Arc<Semaphore>,
    max_in_flight: NonZeroUsize,
}

impl SystemResolver {
    /// Far above what one agent needs (lookups happen only for new connections) and far below
    /// tokio's 512 blocking threads.
    pub const DEFAULT_MAX_IN_FLIGHT: NonZeroUsize = match NonZeroUsize::new(64) {
        Some(max) => max,
        None => NonZeroUsize::MIN,
    };

    pub fn new(max_in_flight: NonZeroUsize) -> Self {
        Self {
            in_flight: Arc::new(Semaphore::new(max_in_flight.get())),
            max_in_flight,
        }
    }

    /// The most lookups that may run at once.
    pub fn max_in_flight(&self) -> usize {
        self.max_in_flight.get()
    }
}

impl Default for SystemResolver {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MAX_IN_FLIGHT)
    }
}

#[async_trait]
impl HostResolver for SystemResolver {
    async fn lookup(&self, host: &str) -> io::Result<Vec<IpAddr>> {
        let name = query_name(host);
        run_bounded(&self.in_flight, move || {
            let addresses = (name.as_str(), 0).to_socket_addrs()?;
            Ok(addresses.map(|address| address.ip()).collect())
        })
        .await
    }
}

/// `host` as the system resolver is asked for it: absolute when it has a dot.
fn query_name(host: &str) -> String {
    if host.contains('.') && !host.ends_with('.') {
        format!("{host}.")
    } else {
        host.to_owned()
    }
}

/// Runs blocking work on tokio's blocking pool if one of `in_flight`'s permits is free, and
/// fails at once with [`io::ErrorKind::TimedOut`] if none is. The permit moves into the work,
/// so it is held until the work returns, even when the caller has stopped waiting.
async fn run_bounded<T, F>(in_flight: &Arc<Semaphore>, work: F) -> io::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> io::Result<T> + Send + 'static,
{
    let permit = Arc::clone(in_flight)
        .try_acquire_owned()
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "too many DNS lookups in flight"))?;
    tokio::task::spawn_blocking(move || {
        let result = work();
        drop(permit);
        result
    })
    .await
    .map_err(io::Error::other)?
}

/// Why a hostname gave no address to connect to. Travels inside reqwest's connect error; the
/// fetcher finds it again by walking the error's sources.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ResolveError {
    #[error("DNS lookup of {host} took longer than {limit:#}")]
    TimedOut { host: String, limit: SignedDuration },
    #[error("DNS lookup of {host} timed out: {reason}")]
    GaveUp { host: String, reason: String },
    #[error("DNS lookup of {host} failed: {reason}")]
    Failed { host: String, reason: String },
    #[error("{host} has no address")]
    NoAddress { host: String },
    /// Names neither the addresses nor their ranges: the detail reaches whoever added the
    /// stream, and "postgres.default.svc.cluster.local is 10.96.12.7, a private address"
    /// would map the cluster for them. The addresses go to a debug log instead.
    #[error("{host} resolves only to addresses the fetch policy refuses")]
    Refused { host: String },
}

fn join(refused: &[Refused]) -> String {
    refused
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Looks `host` up within `limit` and keeps the addresses the policy allows.
pub(crate) async fn vet(
    resolver: &dyn HostResolver,
    policy: &AddressPolicy,
    limit: Duration,
    host: &str,
) -> Result<Vec<IpAddr>, ResolveError> {
    let answer = match tokio::time::timeout(limit, resolver.lookup(host)).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) if error.kind() == io::ErrorKind::TimedOut => {
            return Err(ResolveError::GaveUp {
                host: host.to_owned(),
                reason: error.to_string(),
            });
        }
        Ok(Err(error)) => {
            return Err(ResolveError::Failed {
                host: host.to_owned(),
                reason: error.to_string(),
            });
        }
        Err(_) => {
            return Err(ResolveError::TimedOut {
                host: host.to_owned(),
                limit: SignedDuration::try_from(limit).unwrap_or(SignedDuration::MAX),
            });
        }
    };
    if answer.is_empty() {
        return Err(ResolveError::NoAddress {
            host: host.to_owned(),
        });
    }
    let mut allowed = Vec::with_capacity(answer.len());
    let mut refused = Vec::new();
    for address in answer {
        match policy.check(address) {
            Ok(()) => allowed.push(address),
            Err(reason) => refused.push(reason),
        }
    }
    if allowed.is_empty() {
        tracing::debug!(
            host,
            refused = join(&refused),
            "every address of the host is refused by the fetch policy"
        );
        return Err(ResolveError::Refused {
            host: host.to_owned(),
        });
    }
    Ok(allowed)
}

/// The resolver reqwest calls: a [`HostResolver`] behind the address policy.
#[derive(Debug)]
pub(crate) struct GuardedResolver {
    resolver: Arc<dyn HostResolver>,
    policy: AddressPolicy,
    limit: Duration,
}

impl GuardedResolver {
    pub(crate) fn new(
        resolver: Arc<dyn HostResolver>,
        policy: AddressPolicy,
        limit: Duration,
    ) -> Self {
        Self {
            resolver,
            policy,
            limit,
        }
    }
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let resolver = Arc::clone(&self.resolver);
        let policy = self.policy.clone();
        let limit = self.limit;
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let allowed = vet(resolver.as_ref(), &policy, limit, &host).await?;
            // Port 0 tells reqwest to use the URL's port.
            let addrs: Addrs = Box::new(
                allowed
                    .into_iter()
                    .map(|address| SocketAddr::new(address, 0)),
            );
            Ok(addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::num::NonZeroUsize;
    use std::str::FromStr;
    use std::time::Instant;

    use tokio::sync::Semaphore;

    use ipnet::IpNet;

    use super::*;

    /// Answers from a table; hosts not in it fail like NXDOMAIN; `slow.test` never answers.
    #[derive(Debug, Default)]
    struct Table(HashMap<&'static str, Vec<IpAddr>>);

    #[async_trait]
    impl HostResolver for Table {
        async fn lookup(&self, host: &str) -> io::Result<Vec<IpAddr>> {
            if host == "slow.test" {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            if host == "busy.test" {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "too many DNS lookups in flight",
                ));
            }
            self.0
                .get(host)
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such host"))
        }
    }

    fn ip(raw: &str) -> IpAddr {
        raw.parse().unwrap()
    }

    fn table() -> Table {
        Table(HashMap::from([
            (
                "public.test",
                vec![ip("8.8.8.8"), ip("2606:4700:4700::1111")],
            ),
            ("mixed.test", vec![ip("10.0.0.1"), ip("8.8.4.4"), ip("::1")]),
            ("private.test", vec![ip("10.0.0.1"), ip("169.254.169.254")]),
            ("empty.test", Vec::new()),
            ("loopback.test", vec![ip("127.0.0.1")]),
        ]))
    }

    const LIMIT: Duration = Duration::from_millis(100);

    #[tokio::test]
    async fn refused_addresses_are_dropped_and_the_rest_kept_in_order() {
        let policy = AddressPolicy::default();
        assert_eq!(
            vet(&table(), &policy, LIMIT, "public.test").await,
            Ok(vec![ip("8.8.8.8"), ip("2606:4700:4700::1111")])
        );
        assert_eq!(
            vet(&table(), &policy, LIMIT, "mixed.test").await,
            Ok(vec![ip("8.8.4.4")])
        );
    }

    #[tokio::test]
    async fn a_host_with_only_refused_addresses_is_blocked_without_naming_them() {
        let refused = vet(&table(), &AddressPolicy::default(), LIMIT, "private.test").await;
        assert_eq!(
            refused,
            Err(ResolveError::Refused {
                host: "private.test".to_owned()
            })
        );
        let shown = refused
            .map_err(|error| format!("{error} {error:?}"))
            .err()
            .unwrap_or_default();
        assert!(
            shown.starts_with("private.test resolves only to addresses the fetch policy refuses"),
            "{shown}"
        );
        for internal in ["10.0.0.1", "169.254", "private address", "link-local", "/8"] {
            assert!(!shown.contains(internal), "{internal} in {shown}");
        }
    }

    #[tokio::test]
    async fn the_allowlist_applies_to_resolved_addresses_too() {
        let policy = AddressPolicy::new().allow(["127.0.0.1/32".parse::<IpNet>().unwrap()]);
        assert_eq!(
            vet(&table(), &policy, LIMIT, "loopback.test").await,
            Ok(vec![ip("127.0.0.1")])
        );
        assert!(
            vet(&table(), &AddressPolicy::default(), LIMIT, "loopback.test")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn empty_answers_failures_and_slow_lookups_are_told_apart() {
        let policy = AddressPolicy::default();
        assert_eq!(
            vet(&table(), &policy, LIMIT, "empty.test").await,
            Err(ResolveError::NoAddress {
                host: "empty.test".to_owned()
            })
        );
        assert_eq!(
            vet(&table(), &policy, LIMIT, "missing.test").await,
            Err(ResolveError::Failed {
                host: "missing.test".to_owned(),
                reason: "no such host".to_owned()
            })
        );
        let started = Instant::now();
        let slow = vet(&table(), &policy, LIMIT, "slow.test").await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            slow.map_err(|error| error.to_string()),
            Err("DNS lookup of slow.test took longer than 100ms".to_owned())
        );
    }

    #[tokio::test]
    async fn a_resolver_that_gives_up_is_a_timeout_too() {
        let busy = vet(&table(), &AddressPolicy::default(), LIMIT, "busy.test").await;
        assert_eq!(
            busy.map_err(|error| error.to_string()),
            Err("DNS lookup of busy.test timed out: too many DNS lookups in flight".to_owned())
        );
    }

    #[test]
    fn names_with_a_dot_are_looked_up_as_absolute() {
        assert_eq!(query_name("cdn.example.com"), "cdn.example.com.");
        assert_eq!(query_name("cdn.example.com."), "cdn.example.com.");
        // A single label stays relative: getaddrinfo needs `localhost` as written.
        assert_eq!(query_name("localhost"), "localhost");
    }

    #[tokio::test]
    async fn lookups_past_the_bound_fail_fast_until_a_blocked_one_returns() {
        let in_flight = Arc::new(Semaphore::new(1));
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        // The first lookup blocks its thread, and its caller gives up on it.
        let first = run_bounded(&in_flight, move || {
            let _ = blocked.recv();
            Ok(1)
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), first)
                .await
                .is_err()
        );
        // Its thread is still taken, so the next lookup is refused at once, as a timeout.
        let started = Instant::now();
        let refused = run_bounded(&in_flight, || Ok(2)).await;
        assert_eq!(
            refused.map_err(|error| error.kind()),
            Err(io::ErrorKind::TimedOut)
        );
        assert!(started.elapsed() < Duration::from_millis(50));
        // Once the blocked lookup returns, its permit comes back.
        release.send(()).unwrap();
        let mut answer = Err(io::ErrorKind::TimedOut);
        for _ in 0..200 {
            answer = run_bounded(&in_flight, || Ok(3))
                .await
                .map_err(|error| error.kind());
            if answer.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(answer, Ok(3));
    }

    #[tokio::test]
    async fn reqwest_receives_only_vetted_addresses() {
        let guard = GuardedResolver::new(Arc::new(table()), AddressPolicy::default(), LIMIT);
        let addrs: Vec<SocketAddr> = guard
            .resolve(Name::from_str("mixed.test").unwrap())
            .await
            .unwrap()
            .collect();
        assert_eq!(addrs, vec![SocketAddr::new(ip("8.8.4.4"), 0)]);
        let refused = guard
            .resolve(Name::from_str("private.test").unwrap())
            .await
            .err()
            .unwrap();
        assert!(refused.downcast_ref::<ResolveError>().is_some());
    }

    #[tokio::test]
    async fn the_system_resolver_resolves_localhost() {
        let resolver = SystemResolver::default();
        let addresses = resolver.lookup("localhost").await.unwrap();
        assert!(!addresses.is_empty());
        assert!(addresses.iter().all(IpAddr::is_loopback), "{addresses:?}");
        assert!(resolver.lookup("does-not-exist.invalid").await.is_err());
        assert_eq!(SystemResolver::new(NonZeroUsize::MIN).max_in_flight(), 1);
        assert_eq!(
            resolver.max_in_flight(),
            SystemResolver::DEFAULT_MAX_IN_FLIGHT.get()
        );
    }
}
