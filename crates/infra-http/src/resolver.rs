//! DNS for the fetcher: the [`HostResolver`] port and the guard that vets every answer.
//!
//! reqwest connects to whatever its resolver returns, so the guard sits there: it asks the
//! [`HostResolver`] for a host's addresses, drops every address the [`AddressPolicy`] refuses,
//! and hands reqwest only the rest. The connection goes to an address that was checked in the
//! same lookup, so a name that answers public once and private the next time (DNS rebinding)
//! never reaches the inside. When every address is refused, the request fails as blocked.

use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jiff::SignedDuration;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

use crate::policy::{AddressPolicy, Refused};

/// Turns a hostname into addresses. The system resolver is the first implementation; hickory
/// (for DNS timings and TTLs) or a fixed table (tests, kind) can replace it without touching
/// the guard.
#[async_trait]
pub trait HostResolver: fmt::Debug + Send + Sync {
    /// Every address `host` resolves to, in the resolver's order.
    async fn lookup(&self, host: &str) -> io::Result<Vec<IpAddr>>;
}

/// The operating system's resolver (`getaddrinfo` on a blocking thread, through tokio).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemResolver;

#[async_trait]
impl HostResolver for SystemResolver {
    async fn lookup(&self, host: &str) -> io::Result<Vec<IpAddr>> {
        let addresses = tokio::net::lookup_host((host, 0)).await?;
        Ok(addresses.map(|address| address.ip()).collect())
    }
}

/// Why a hostname gave no address to connect to. Travels inside reqwest's connect error; the
/// fetcher finds it again by walking the error's sources.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ResolveError {
    #[error("DNS lookup of {host} took longer than {limit:#}")]
    TimedOut { host: String, limit: SignedDuration },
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
    use std::str::FromStr;
    use std::time::Instant;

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
        let addresses = SystemResolver.lookup("localhost").await.unwrap();
        assert!(!addresses.is_empty());
        assert!(addresses.iter().all(IpAddr::is_loopback), "{addresses:?}");
        assert!(
            SystemResolver
                .lookup("does-not-exist.invalid")
                .await
                .is_err()
        );
    }
}
