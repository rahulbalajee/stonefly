//! Which addresses the fetcher may connect to.
//!
//! Stream URLs come from operators and customers, and the agent runs inside a cluster next to
//! other services and a cloud metadata endpoint. Every address the fetcher would connect to is
//! checked here after DNS resolution, and the connection goes to the checked address, so a
//! hostname cannot be used to reach the inside (server-side request forgery, DNS rebinding).
//!
//! IPv4: the ranges the IANA special-purpose registry marks as not globally reachable are
//! refused, with multicast and the broadcast block. IPv6: only global unicast (2000::/3) is
//! allowed, minus its reserved blocks; an allowlist of everything else would miss forms nobody
//! listed (SIIT, the RFC 9780 dummy prefix). IPv6 forms that embed an IPv4 address
//! (IPv4-mapped, NAT64, 6to4) are judged by the address they embed, before the 2000::/3 rule.
//!
//! Some internal addresses are globally routable all the same: an EKS cluster's IPv6 pod
//! ranges, VPC ranges outside RFC 1918, the cluster's own public addresses. The deny list is
//! for those, and it wins over the allowlist.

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

const DENIED: &str = "on the fetch deny list";

/// The addresses the fetcher may connect to: every globally routable unicast address, minus a
/// deny list, plus an allowlist. The allowlist exists for the fake origin in kind and CI and
/// production leaves it empty; the deny list holds the internal addresses that are globally
/// routable. An address on both lists is refused.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AddressPolicy {
    allow: Vec<IpNet>,
    deny: Vec<IpNet>,
}

impl fmt::Debug for AddressPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shown = |networks: &[IpNet]| -> Vec<String> {
            networks.iter().map(ToString::to_string).collect()
        };
        f.debug_struct("AddressPolicy")
            .field("allow", &shown(&self.allow))
            .field("deny", &shown(&self.deny))
            .finish()
    }
}

impl AddressPolicy {
    /// Every globally routable unicast address; nothing allowlisted, nothing denied.
    pub fn new() -> Self {
        Self::default()
    }

    /// Admits networks the rules would refuse: the fake origin's address in kind and CI.
    #[must_use]
    pub fn allow(mut self, networks: impl IntoIterator<Item = IpNet>) -> Self {
        self.allow.extend(networks);
        self
    }

    /// Refuses networks the rules would admit: internal addresses that are globally routable.
    /// Wins over [`AddressPolicy::allow`].
    #[must_use]
    pub fn deny(mut self, networks: impl IntoIterator<Item = IpNet>) -> Self {
        self.deny.extend(networks);
        self
    }

    /// The allowlisted networks, for logging at start.
    pub fn allowed(&self) -> &[IpNet] {
        &self.allow
    }

    /// The denied networks, for logging at start.
    pub fn denied(&self) -> &[IpNet] {
        &self.deny
    }

    /// Checks one address. An IPv6 address that embeds an IPv4 one is matched against both
    /// lists in either form, and otherwise judged as the IPv4 address it reaches; a refusal
    /// reports the address as written.
    pub fn check(&self, address: IpAddr) -> Result<(), Refused> {
        let embedded = match address {
            IpAddr::V4(_) => None,
            IpAddr::V6(v6) => embedded_v4(v6),
        };
        let listed = |networks: &[IpNet]| {
            [Some(address), embedded.map(IpAddr::V4)]
                .into_iter()
                .flatten()
                .any(|form| networks.iter().any(|network| network.contains(&form)))
        };
        if listed(&self.deny) {
            return Err(Refused {
                address,
                reason: DENIED,
            });
        }
        if listed(&self.allow) {
            return Ok(());
        }
        let reason = match (address, embedded) {
            (IpAddr::V4(v4), _) | (IpAddr::V6(_), Some(v4)) => v4_refusal(v4),
            (IpAddr::V6(v6), None) => v6_refusal(v6),
        };
        match reason {
            Some(reason) => Err(Refused { address, reason }),
            None => Ok(()),
        }
    }
}

fn v4_refusal(v4: Ipv4Addr) -> Option<&'static str> {
    V4_RESERVED
        .iter()
        .find(|range| range.contains(v4))
        .map(|range| range.reason)
}

/// Named ranges first, for a reason that says what the address is; then everything outside
/// global unicast.
fn v6_refusal(v6: Ipv6Addr) -> Option<&'static str> {
    if let Some(range) = V6_RESERVED.iter().find(|range| range.contains(v6)) {
        return Some(range.reason);
    }
    if !GLOBAL_UNICAST.contains(v6) {
        return Some(GLOBAL_UNICAST.reason);
    }
    None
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

const V6_RESERVED: [V6Range; 13] = [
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
];

/// The only IPv6 space the fetcher connects to. Its reserved blocks are in [`V6_RESERVED`];
/// 64:ff9b::/96 and 2002::/16 never get here, because they are judged by the IPv4 address
/// they embed.
const GLOBAL_UNICAST: V6Range = V6Range::new(
    0x2000 << 112,
    3,
    "not a global unicast address (outside 2000::/3)",
);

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
    fn ipv6_is_allowed_only_inside_global_unicast() {
        let policy = AddressPolicy::default();
        // Each of these slipped past a list of reserved ranges: SIIT (::ffff:0:0:0/96), the
        // RFC 9780 dummy prefix, and the unassigned space outside 2000::/3.
        for raw in [
            "::ffff:0:a9fe:a9fe",
            "::ffff:0:7f00:1",
            "100:0:0:1::1",
            "::1:0:0:1",
            "4000::1",
            "1::1",
            "e000::1",
        ] {
            let refused = policy.check(ip(raw)).err();
            assert!(
                refused.is_some_and(|refused| refused.reason.contains("global unicast")),
                "{raw}: {refused:?}"
            );
        }
        // Inside 2000::/3 the reserved blocks stay refused, and the embedded forms are judged
        // by the IPv4 address they reach before the 2000::/3 rule applies.
        for (raw, allowed) in [
            ("2a00:1450:4001::200e", true),
            ("3ffe::1", true),
            ("2001:db8::1", false),
            ("2001:1::1", false),
            ("3fff:fff::1", false),
            ("2002:808:808::1", true),
            ("2002:a00:1::", false),
            ("64:ff9b::808:808", true),
            ("::ffff:8.8.8.8", true),
        ] {
            assert_eq!(policy.check(ip(raw)).is_ok(), allowed, "{raw}");
        }
    }

    fn nets(raw: &[&str]) -> Vec<IpNet> {
        raw.iter().map(|raw| raw.parse().unwrap()).collect()
    }

    #[test]
    fn the_allowlist_admits_its_networks_and_their_mapped_forms_only() {
        // kind allowlists the fake origin's own address, never the whole Service range.
        let policy = AddressPolicy::new().allow(nets(&["127.0.0.1/32", "10.96.12.4/32"]));
        for raw in ["127.0.0.1", "::ffff:127.0.0.1", "10.96.12.4"] {
            assert_eq!(policy.check(ip(raw)), Ok(()), "{raw}");
        }
        for raw in [
            "127.0.0.2",
            "::1",
            "10.96.12.5",
            "10.0.0.1",
            "169.254.169.254",
        ] {
            assert!(policy.check(ip(raw)).is_err(), "{raw}");
        }
        assert_eq!(policy.allowed().len(), 2);
        assert_eq!(
            format!("{policy:?}"),
            "AddressPolicy { allow: [\"127.0.0.1/32\", \"10.96.12.4/32\"], deny: [] }"
        );
    }

    #[test]
    fn the_deny_list_refuses_internal_global_addresses_and_wins_over_the_allowlist() {
        // Globally routable addresses that are inside all the same: an EKS IPv6 pod range, a
        // VPC range outside RFC 1918, the cluster's own public address.
        let policy = AddressPolicy::new()
            .allow(nets(&["52.0.0.0/16", "127.0.0.1/32"]))
            .deny(nets(&[
                "52.0.7.0/24",
                "2600:1f18:aaaa::/48",
                "127.0.0.1/32",
            ]));
        for raw in [
            "52.0.7.9",
            "::ffff:52.0.7.9",
            "64:ff9b::3400:709",
            "2002:3400:709::1",
            "2600:1f18:aaaa::1",
            "127.0.0.1",
        ] {
            assert_eq!(
                policy.check(ip(raw)).map_err(|refused| refused.to_string()),
                Err(format!("{raw} is on the fetch deny list")),
                "{raw}"
            );
        }
        for raw in ["52.0.8.1", "2600:1f18:bbbb::1", "8.8.8.8"] {
            assert_eq!(policy.check(ip(raw)), Ok(()), "{raw}");
        }
        assert_eq!(policy.denied().len(), 3);
        assert!(format!("{policy:?}").contains("deny: [\"52.0.7.0/24\""));
    }
}
