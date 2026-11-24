//! Which addresses the fetcher may connect to.
//!
//! Stream URLs come from operators and customers, and the agent runs inside a cluster next to
//! other services and a cloud metadata endpoint. Every address the fetcher would connect to is
//! checked here after DNS resolution, and the connection goes to the checked address, so a
//! hostname cannot be used to reach the inside (server-side request forgery, DNS rebinding).
//!
//! The reserved ranges follow the IANA special-purpose address registries. IPv6 forms that
//! embed an IPv4 address (IPv4-mapped, NAT64, 6to4) are judged by the address they embed.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ipnet::IpNet;

/// An address the policy refuses, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{address} is {reason}")]
pub struct Refused {
    pub address: IpAddr,
    pub reason: &'static str,
}

/// The addresses the fetcher may connect to: every globally routable unicast address, plus an
/// explicit allowlist. The allowlist exists for the fake origin in kind and CI; production
/// leaves it empty.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AddressPolicy {
    allow: Vec<IpNet>,
}

impl fmt::Debug for AddressPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddressPolicy")
            .field(
                "allow",
                &self
                    .allow
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl AddressPolicy {
    pub fn new(allow: Vec<IpNet>) -> Self {
        Self { allow }
    }

    /// The allowlisted networks, for logging at start.
    pub fn allowed(&self) -> &[IpNet] {
        &self.allow
    }

    pub fn check(&self, address: IpAddr) -> Result<(), Refused> {
        if self.allow.iter().any(|network| network.contains(&address)) {
            return Ok(());
        }
        match address {
            IpAddr::V4(v4) => self.check_v4(v4, address),
            IpAddr::V6(v6) => self.check_v6(v6),
        }
    }

    fn check_v4(&self, v4: Ipv4Addr, shown: IpAddr) -> Result<(), Refused> {
        match V4_RESERVED.iter().find(|range| range.contains(v4)) {
            Some(range) => Err(Refused {
                address: shown,
                reason: range.reason,
            }),
            None => Ok(()),
        }
    }

    fn check_v6(&self, v6: Ipv6Addr) -> Result<(), Refused> {
        let shown = IpAddr::V6(v6);
        if let Some(embedded) = embedded_v4(v6) {
            // Judged as the IPv4 address it reaches, allowlist included, but reported as written.
            if self
                .allow
                .iter()
                .any(|network| network.contains(&IpAddr::V4(embedded)))
            {
                return Ok(());
            }
            return self.check_v4(embedded, shown);
        }
        match V6_RESERVED.iter().find(|range| range.contains(v6)) {
            Some(range) => Err(Refused {
                address: shown,
                reason: range.reason,
            }),
            None => Ok(()),
        }
    }
}

/// The IPv4 address an IPv6 address reaches, for the forms that embed one.
fn embedded_v4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let bits = u128::from(v6);
    let low32 = Ipv4Addr::from((bits & 0xffff_ffff) as u32);
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return Some(mapped);
    }
    // NAT64 well-known prefix 64:ff9b::/96 (RFC 6052).
    if bits >> 32 == 0x0064_ff9b_0000_0000_0000_0000 {
        return Some(low32);
    }
    // 6to4 2002::/16 (RFC 3056): the IPv4 address is in bits 16 to 48.
    if bits >> 112 == 0x2002 {
        return Some(Ipv4Addr::from(((bits >> 80) & 0xffff_ffff) as u32));
    }
    None
}

#[derive(Debug, Clone, Copy)]
struct V4Range {
    network: u32,
    prefix: u32,
    reason: &'static str,
}

impl V4Range {
    const fn new(a: u8, b: u8, c: u8, d: u8, prefix: u32, reason: &'static str) -> Self {
        Self {
            network: u32::from_be_bytes([a, b, c, d]),
            prefix,
            reason,
        }
    }

    fn contains(&self, address: Ipv4Addr) -> bool {
        let mask = u32::MAX.checked_shl(32 - self.prefix).unwrap_or(0);
        u32::from(address) & mask == self.network
    }
}

#[derive(Debug, Clone, Copy)]
struct V6Range {
    network: u128,
    prefix: u32,
    reason: &'static str,
}

impl V6Range {
    const fn new(network: u128, prefix: u32, reason: &'static str) -> Self {
        Self {
            network,
            prefix,
            reason,
        }
    }

    fn contains(&self, address: Ipv6Addr) -> bool {
        let mask = u128::MAX.checked_shl(128 - self.prefix).unwrap_or(0);
        u128::from(address) & mask == self.network
    }
}

const V4_RESERVED: [V4Range; 15] = [
    V4Range::new(0, 0, 0, 0, 8, "in \"this network\" (0.0.0.0/8)"),
    V4Range::new(10, 0, 0, 0, 8, "a private address (10.0.0.0/8)"),
    V4Range::new(
        100,
        64,
        0,
        0,
        10,
        "a carrier-grade NAT address (100.64.0.0/10)",
    ),
    V4Range::new(127, 0, 0, 0, 8, "a loopback address (127.0.0.0/8)"),
    V4Range::new(
        169,
        254,
        0,
        0,
        16,
        "a link-local address, where cloud metadata lives (169.254.0.0/16)",
    ),
    V4Range::new(172, 16, 0, 0, 12, "a private address (172.16.0.0/12)"),
    V4Range::new(
        192,
        0,
        0,
        0,
        24,
        "reserved for protocol assignments (192.0.0.0/24)",
    ),
    V4Range::new(192, 0, 2, 0, 24, "a documentation address (192.0.2.0/24)"),
    V4Range::new(
        192,
        88,
        99,
        0,
        24,
        "a deprecated 6to4 relay address (192.88.99.0/24)",
    ),
    V4Range::new(192, 168, 0, 0, 16, "a private address (192.168.0.0/16)"),
    V4Range::new(198, 18, 0, 0, 15, "a benchmarking address (198.18.0.0/15)"),
    V4Range::new(
        198,
        51,
        100,
        0,
        24,
        "a documentation address (198.51.100.0/24)",
    ),
    V4Range::new(
        203,
        0,
        113,
        0,
        24,
        "a documentation address (203.0.113.0/24)",
    ),
    V4Range::new(224, 0, 0, 0, 4, "a multicast address (224.0.0.0/4)"),
    V4Range::new(
        240,
        0,
        0,
        0,
        4,
        "a reserved or broadcast address (240.0.0.0/4)",
    ),
];

const V6_RESERVED: [V6Range; 15] = [
    V6Range::new(0, 128, "the unspecified address (::)"),
    V6Range::new(1, 128, "the loopback address (::1)"),
    V6Range::new(0, 96, "an IPv4-compatible address, deprecated (::/96)"),
    V6Range::new(
        0x0064_ff9b_0001 << 80,
        48,
        "a local-use NAT64 address (64:ff9b:1::/48)",
    ),
    V6Range::new(0x0100 << 112, 64, "a discard-only address (100::/64)"),
    V6Range::new(
        0x2001 << 112,
        23,
        "reserved for protocol assignments, Teredo included (2001::/23)",
    ),
    V6Range::new(
        0x2001_0db8 << 96,
        32,
        "a documentation address (2001:db8::/32)",
    ),
    V6Range::new(0x3fff << 112, 20, "a documentation address (3fff::/20)"),
    V6Range::new(0x5f00 << 112, 16, "a segment-routing address (5f00::/16)"),
    V6Range::new(0xfc00 << 112, 7, "a unique local address (fc00::/7)"),
    V6Range::new(0xfe80 << 112, 10, "a link-local address (fe80::/10)"),
    V6Range::new(
        0xfec0 << 112,
        10,
        "a site-local address, deprecated (fec0::/10)",
    ),
    V6Range::new(0xff00 << 112, 8, "a multicast address (ff00::/8)"),
    V6Range::new(
        0x0064_ff9b << 96,
        96,
        "a NAT64 address of an unknown form (64:ff9b::/96)",
    ),
    V6Range::new(
        0x2002 << 112,
        16,
        "a 6to4 address of an unknown form (2002::/16)",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(raw: &str) -> IpAddr {
        raw.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
    }

    #[test]
    fn global_unicast_addresses_pass() {
        let policy = AddressPolicy::default();
        for raw in [
            "8.8.8.8",
            "1.1.1.1",
            "13.32.0.1",
            "172.15.255.255",
            "172.32.0.0",
            "100.63.255.255",
            "100.128.0.0",
            "192.0.1.255",
            "198.20.0.0",
            "2606:4700:4700::1111",
            "2a00:1450:4001::200e",
            "2001:200::1",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:808:808::1",
        ] {
            assert_eq!(policy.check(ip(raw)), Ok(()), "{raw}");
        }
    }

    #[test]
    fn every_reserved_range_is_refused_with_its_reason() {
        let policy = AddressPolicy::default();
        for (raw, words) in [
            ("0.1.2.3", "this network"),
            ("10.1.2.3", "private"),
            ("100.64.0.1", "carrier-grade NAT"),
            ("127.0.0.1", "loopback"),
            ("127.255.255.254", "loopback"),
            ("169.254.169.254", "cloud metadata"),
            ("172.16.0.1", "private"),
            ("172.31.255.255", "private"),
            ("192.0.0.8", "protocol assignments"),
            ("192.0.2.1", "documentation"),
            ("192.88.99.1", "6to4 relay"),
            ("192.168.1.1", "private"),
            ("198.18.0.1", "benchmarking"),
            ("198.19.255.255", "benchmarking"),
            ("198.51.100.1", "documentation"),
            ("203.0.113.9", "documentation"),
            ("224.0.0.1", "multicast"),
            ("239.255.255.250", "multicast"),
            ("240.0.0.1", "reserved"),
            ("255.255.255.255", "broadcast"),
            ("::", "unspecified"),
            ("::1", "loopback"),
            ("::127.0.0.1", "IPv4-compatible"),
            ("64:ff9b:1::1", "local-use NAT64"),
            ("100::1", "discard"),
            ("2001::1", "Teredo"),
            ("2001:db8::1", "documentation"),
            ("3fff::1", "documentation"),
            ("5f00::1", "segment-routing"),
            ("fd00::1", "unique local"),
            ("fe80::1", "link-local"),
            ("fec0::1", "site-local"),
            ("ff02::1", "multicast"),
        ] {
            let refused = policy.check(ip(raw)).err();
            assert!(
                refused.is_some_and(|refused| refused.reason.contains(words)),
                "{raw}: {refused:?}"
            );
        }
    }

    #[test]
    fn ipv6_forms_of_an_internal_ipv4_address_are_refused_as_written() {
        let policy = AddressPolicy::default();
        for (raw, words) in [
            ("::ffff:127.0.0.1", "loopback"),
            ("::ffff:169.254.169.254", "cloud metadata"),
            ("::ffff:10.0.0.1", "private"),
            ("64:ff9b::a00:1", "private"),
            ("64:ff9b::7f00:1", "loopback"),
            ("2002:a00:1::", "private"),
            ("2002:a9fe:a9fe::1", "cloud metadata"),
        ] {
            let refused = policy.check(ip(raw)).err();
            assert!(
                refused.is_some_and(
                    |refused| refused.reason.contains(words) && refused.address == ip(raw)
                ),
                "{raw}: {refused:?}"
            );
        }
        assert_eq!(
            policy
                .check(ip("::ffff:127.0.0.1"))
                .map_err(|refused| refused.to_string()),
            Err("::ffff:127.0.0.1 is a loopback address (127.0.0.0/8)".to_owned())
        );
    }

    #[test]
    fn the_allowlist_admits_its_networks_and_their_mapped_forms_only() {
        let allow: Vec<IpNet> = ["127.0.0.1/32", "10.96.0.0/12"]
            .iter()
            .filter_map(|raw| raw.parse().ok())
            .collect();
        let policy = AddressPolicy::new(allow);
        for raw in ["127.0.0.1", "::ffff:127.0.0.1", "10.96.12.4"] {
            assert_eq!(policy.check(ip(raw)), Ok(()), "{raw}");
        }
        for raw in ["127.0.0.2", "::1", "10.0.0.1", "169.254.169.254"] {
            assert!(policy.check(ip(raw)).is_err(), "{raw}");
        }
        assert_eq!(policy.allowed().len(), 2);
        assert_eq!(
            format!("{policy:?}"),
            "AddressPolicy { allow: [\"127.0.0.1/32\", \"10.96.0.0/12\"] }"
        );
    }
}
