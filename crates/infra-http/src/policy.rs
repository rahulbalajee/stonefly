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
//! NAT64 means the well-known prefix 64:ff9b::/96 and every network-specific prefix the
//! operator configures: behind DNS64, a hostname whose A record is private gets an AAAA record
//! under the translator's prefix that embeds the private address, and under a prefix taken
//! from global unicast space it would otherwise pass the 2000::/3 rule.
//!
//! Some internal addresses are globally routable all the same: an EKS cluster's IPv6 pod
//! ranges, VPC ranges outside RFC 1918, the cluster's own public addresses. The deny list is
//! for those, and it wins over the allowlist.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use ipnet::{IpNet, Ipv6Net};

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
/// routable. An address on both lists is refused. NAT64 prefixes the network translates
/// through, besides the well-known one, are configured too, so the addresses under them are
/// judged by the IPv4 address they reach.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AddressPolicy {
    allow: Vec<IpNet>,
    deny: Vec<IpNet>,
    nat64: Vec<Nat64Prefix>,
}

impl fmt::Debug for AddressPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shown = |networks: &[IpNet]| -> Vec<String> {
            networks.iter().map(ToString::to_string).collect()
        };
        f.debug_struct("AddressPolicy")
            .field("allow", &shown(&self.allow))
            .field("deny", &shown(&self.deny))
            .field("nat64", &self.nat64)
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

    /// Network-specific NAT64 prefixes the agent's network translates through. An address
    /// under one is judged by the IPv4 address it embeds, as one under the well-known prefix
    /// 64:ff9b::/96 always is, both lists included.
    #[must_use]
    pub fn nat64(mut self, prefixes: impl IntoIterator<Item = Nat64Prefix>) -> Self {
        self.nat64.extend(prefixes);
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

    /// The configured NAT64 prefixes, for logging at start.
    pub fn nat64_prefixes(&self) -> &[Nat64Prefix] {
        &self.nat64
    }

    /// Checks one address. An IPv6 address that embeds an IPv4 one is matched against both
    /// lists in either form, and otherwise judged as the IPv4 address it reaches; a refusal
    /// reports the address as written.
    pub fn check(&self, address: IpAddr) -> Result<(), Refused> {
        let embedded = match address {
            IpAddr::V4(_) => None,
            IpAddr::V6(v6) => self.embedded_v4(v6),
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

    /// The IPv4 address an IPv6 address reaches, for the forms that embed one. The well-known
    /// NAT64 prefix and the configured ones are read by the same code, so an address under a
    /// configured prefix is judged exactly as one under 64:ff9b::/96.
    fn embedded_v4(&self, v6: Ipv6Addr) -> Option<Ipv4Addr> {
        if let Some(mapped) = v6.to_ipv4_mapped() {
            return Some(mapped);
        }
        if let Some(translated) = [WELL_KNOWN_NAT64]
            .iter()
            .chain(&self.nat64)
            .find_map(|prefix| prefix.embedded(v6))
        {
            return Some(translated);
        }
        // 6to4 2002::/16 (RFC 3056): the IPv4 address is in bits 16 to 48.
        let bits = u128::from(v6);
        if bits >> 112 == 0x2002 {
            return Some(Ipv4Addr::from(((bits >> 80) & 0xffff_ffff) as u32));
        }
        None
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

/// A NAT64 translation prefix (RFC 6052): where DNS64 puts the IPv4 address of a host that has
/// only an A record, and where the translator takes it back out. Holds the prefix lengths RFC
/// 6052 defines and the spaces a translator's prefix can come from, so a typo such as
/// `fe80::/64` cannot turn link-local addresses into ones judged by their low bits.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Nat64Prefix(Ipv6Net);

/// The octet of an IPv4-embedded IPv6 address that never holds IPv4 bits: bits 64 to 71, kept
/// for the interface identifier format of RFC 4291 (RFC 6052 section 2.2).
const U_OCTET: usize = 8;

/// The well-known prefix, 64:ff9b::/96, judged like a configured one.
const WELL_KNOWN_NAT64: Nat64Prefix = Nat64Prefix(Ipv6Net::new_assert(
    Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0),
    96,
));

/// Where a translator's prefix may come from: the operator's global unicast or unique local
/// space, or the NAT64 prefixes of RFC 6052 (well-known) and RFC 8215 (local use).
const NAT64_SPACES: [V6Range; 4] = [
    V6Range::new(0x2000 << 112, 3, "global unicast"),
    V6Range::new(0xfc00 << 112, 7, "unique local"),
    V6Range::new(0x0064_ff9b << 96, 96, "the well-known NAT64 prefix"),
    V6Range::new(0x0064_ff9b_0001 << 80, 48, "the local-use NAT64 prefix"),
];

impl Nat64Prefix {
    /// The prefix lengths RFC 6052 section 2.2 defines.
    pub const LENGTHS: [u8; 6] = [32, 40, 48, 56, 64, 96];

    /// Host bits after the prefix length are ignored, as the allow and deny lists ignore them.
    pub fn new(network: Ipv6Net) -> Result<Self, InvalidNat64Prefix> {
        let network = network.trunc();
        let length = network.prefix_len();
        if !Self::LENGTHS.contains(&length) {
            return Err(InvalidNat64Prefix::Length(network));
        }
        let inside = |space: &V6Range| {
            u32::from(length) >= space.prefix && space.contains(network.network())
        };
        if !NAT64_SPACES.iter().any(inside) {
            return Err(InvalidNat64Prefix::Space(network));
        }
        Ok(Self(network))
    }

    pub fn network(&self) -> Ipv6Net {
        self.0
    }

    /// The IPv4 address embedded in `address`, when it is under this prefix. RFC 6052 section
    /// 2.2: the 32 bits follow the prefix, skipping the u octet, so after a /32 they are
    /// octets 4 to 7, after a /40 octets 5 to 7 and 9, and so on to a /64 (octets 9 to 12);
    /// after a /96 they are the last four octets. The u octet must be zero, but it is not
    /// checked: a translator that honours that drops the packet, and one that does not
    /// reaches the same address judged here. The suffix after the IPv4 bits is ignored, as
    /// translators ignore it.
    fn embedded(&self, address: Ipv6Addr) -> Option<Ipv4Addr> {
        if !self.0.contains(&address) {
            return None;
        }
        let octets: Vec<u8> = address
            .octets()
            .into_iter()
            .enumerate()
            .skip(usize::from(self.0.prefix_len() / 8))
            .filter(|(at, _)| *at != U_OCTET)
            .map(|(_, octet)| octet)
            .take(4)
            .collect();
        <[u8; 4]>::try_from(octets).ok().map(Ipv4Addr::from)
    }
}

impl TryFrom<Ipv6Net> for Nat64Prefix {
    type Error = InvalidNat64Prefix;

    fn try_from(network: Ipv6Net) -> Result<Self, Self::Error> {
        Self::new(network)
    }
}

/// Parses `2001:db8:64::/96`, as the agent's `--fetch-nat64-prefix` will take it.
impl FromStr for Nat64Prefix {
    type Err = InvalidNat64Prefix;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let network = raw
            .parse::<Ipv6Net>()
            .map_err(|_| InvalidNat64Prefix::Syntax(raw.to_owned()))?;
        Self::new(network)
    }
}

impl fmt::Display for Nat64Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl fmt::Debug for Nat64Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{}\"", self.0)
    }
}

/// Why a NAT64 prefix was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidNat64Prefix {
    #[error("{0:?} is not an IPv6 network such as 2001:db8:64::/96")]
    Syntax(String),
    #[error("{0} is not a NAT64 prefix: RFC 6052 allows only /32, /40, /48, /56, /64 and /96")]
    Length(Ipv6Net),
    #[error(
        "{0} is not a NAT64 prefix: it must lie in global unicast (2000::/3), unique local \
         (fc00::/7), 64:ff9b::/96 or 64:ff9b:1::/48"
    )]
    Space(Ipv6Net),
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
/// 64:ff9b::/96, 2002::/16 and the configured NAT64 prefixes never get here, because they are
/// judged by the IPv4 address they embed.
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
            "AddressPolicy { allow: [\"127.0.0.1/32\", \"10.96.12.4/32\"], deny: [], nat64: [] }"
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

    fn nat64(raw: &str) -> Nat64Prefix {
        raw.parse().unwrap()
    }

    /// Puts an IPv4 address under a prefix as RFC 6052 section 2.2 lays it out. Written as bit
    /// arithmetic, so it shares nothing with the extraction under test, and checked against
    /// the RFC's own examples below.
    fn embed(prefix: &str, v4: &str) -> IpAddr {
        let network: Ipv6Net = prefix.parse().unwrap();
        let length = u32::from(network.prefix_len());
        let v4 = u128::from(u32::from(v4.parse::<Ipv4Addr>().unwrap()));
        let base = u128::from(network.network());
        let bits = if length == 96 {
            base | v4
        } else {
            // The IPv4 bits run from the prefix to bit 64, then resume after the u octet
            // (bits 64 to 71).
            let after_u = 32 - (64 - length);
            let high = v4 >> after_u;
            let low = v4 & ((1 << after_u) - 1);
            base | (high << 64) | (low << (56 - after_u))
        };
        IpAddr::V6(Ipv6Addr::from(bits))
    }

    /// RFC 6052 section 2.4: 192.0.2.33 under a prefix of each length.
    const RFC_6052_EXAMPLES: [(&str, &str); 6] = [
        ("2001:db8::/32", "2001:db8:c000:221::"),
        ("2001:db8:100::/40", "2001:db8:1c0:2:21::"),
        ("2001:db8:122::/48", "2001:db8:122:c000:2:2100::"),
        ("2001:db8:122:300::/56", "2001:db8:122:3c0:0:221::"),
        ("2001:db8:122:344::/64", "2001:db8:122:344:c0:2:2100:0"),
        ("2001:db8:122:344::/96", "2001:db8:122:344::192.0.2.33"),
    ];

    #[test]
    fn the_embedded_address_is_read_where_rfc_6052_puts_it() {
        for (prefix, written) in RFC_6052_EXAMPLES {
            let address = ip(written);
            assert_eq!(embed(prefix, "192.0.2.33"), address, "{prefix}");
            // 192.0.2.33 is itself a documentation address: refused as that, not as the IPv6
            // documentation prefix the RFC writes it under.
            let refused = AddressPolicy::new()
                .nat64([nat64(prefix)])
                .check(address)
                .err();
            assert!(
                refused.is_some_and(|refused| refused.reason.contains("192.0.2.0/24")),
                "{prefix}: {refused:?}"
            );
        }
    }

    /// A prefix of each length RFC 6052 allows, all in global unicast space, where an address
    /// that embeds a private IPv4 address passes the 2000::/3 rule unless the prefix is known.
    const PREFIXES: [&str; 6] = [
        "2600:1f18::/32",
        "2600:1f18:6400::/40",
        "2600:1f18:6464::/48",
        "2600:1f18:6464:6400::/56",
        "2600:1f18:6464:6464::/64",
        "2600:1f18:6464:6464::/96",
    ];

    #[test]
    fn under_a_configured_prefix_an_address_is_judged_by_the_ipv4_address_it_embeds() {
        for prefix in PREFIXES {
            let unaware = AddressPolicy::new();
            let configured = AddressPolicy::new().nat64([nat64(prefix)]);
            for (v4, words) in [
                ("10.1.2.3", "private"),
                ("172.16.0.1", "private"),
                ("192.168.1.1", "private"),
                ("127.0.0.1", "loopback"),
                ("169.254.169.254", "cloud metadata"),
                ("100.64.0.1", "carrier-grade NAT"),
                ("0.0.0.0", "this network"),
            ] {
                // What DNS64 hands back for a name with a private A record.
                let address = embed(prefix, v4);
                assert_eq!(unaware.check(address), Ok(()), "{prefix} {v4}");
                let refused = configured.check(address).err();
                assert!(
                    refused.is_some_and(
                        |refused| refused.reason.contains(words) && refused.address == address
                    ),
                    "{prefix} {v4}: {refused:?}"
                );
            }
            for v4 in ["8.8.8.8", "13.32.0.1", "1.1.1.1"] {
                assert_eq!(configured.check(embed(prefix, v4)), Ok(()), "{prefix} {v4}");
            }
        }
    }

    #[test]
    fn both_lists_match_the_embedded_address_under_a_configured_prefix() {
        for prefix in PREFIXES {
            let policy = AddressPolicy::new()
                .nat64([nat64(prefix)])
                .allow(nets(&["10.96.12.4/32", "52.0.0.0/16"]))
                .deny(nets(&["52.0.7.0/24"]));
            assert_eq!(
                policy.check(embed(prefix, "10.96.12.4")),
                Ok(()),
                "{prefix}"
            );
            assert!(
                policy.check(embed(prefix, "10.96.12.5")).is_err(),
                "{prefix}"
            );
            assert_eq!(
                policy
                    .check(embed(prefix, "52.0.7.9"))
                    .map_err(|r| r.reason),
                Err(DENIED),
                "{prefix}"
            );
            assert_eq!(policy.check(embed(prefix, "52.0.8.1")), Ok(()), "{prefix}");
        }
    }

    #[test]
    fn the_u_octet_and_the_suffix_do_not_hide_the_embedded_address() {
        // Under a /96 the u octet is part of the prefix, so only shorter prefixes have one.
        for prefix in PREFIXES
            .into_iter()
            .filter(|prefix| !prefix.ends_with("/96"))
        {
            let policy = AddressPolicy::new().nat64([nat64(prefix)]);
            let IpAddr::V6(private) = embed(prefix, "10.1.2.3") else {
                panic!("{prefix}");
            };
            let u_octet = 0xab_u128 << 56;
            let suffix = 0xff_u128;
            for bits in [u_octet, suffix, u_octet | suffix] {
                let address = IpAddr::V6(Ipv6Addr::from(u128::from(private) | bits));
                let refused = policy.check(address).err();
                assert!(
                    refused.is_some_and(|refused| refused.reason.contains("private")),
                    "{address}: {refused:?}"
                );
            }
        }
    }

    #[test]
    fn a_configured_prefix_changes_nothing_outside_it() {
        let policy = AddressPolicy::new().nat64([nat64("2600:1f18:6464::/48")]);
        assert_eq!(policy.check(ip("2600:1f18:6465::a00:1")), Ok(()));
        for raw in [
            "64:ff9b::a00:1",
            "::ffff:10.0.0.1",
            "2002:a00:1::",
            "fd00::1",
        ] {
            assert!(policy.check(ip(raw)).is_err(), "{raw}");
        }
        assert_eq!(policy.check(ip("64:ff9b::808:808")), Ok(()));
    }

    #[test]
    fn local_use_and_unique_local_prefixes_are_judged_by_what_they_embed_once_configured() {
        // RFC 8215 sets 64:ff9b:1::/48 aside for network-specific translators; unconfigured
        // it is refused whole, and so is unique local space.
        for prefix in ["64:ff9b:1::/48", "fd00:64::/96"] {
            let public = embed(prefix, "8.8.8.8");
            let metadata = embed(prefix, "169.254.169.254");
            assert!(AddressPolicy::new().check(public).is_err(), "{prefix}");
            let policy = AddressPolicy::new().nat64([nat64(prefix)]);
            assert_eq!(policy.check(public), Ok(()), "{prefix}");
            let refused = policy.check(metadata).err();
            assert!(
                refused.is_some_and(|refused| refused.reason.contains("cloud metadata")),
                "{prefix}: {refused:?}"
            );
        }
    }

    #[test]
    fn only_rfc_6052_lengths_in_a_translator_space_are_nat64_prefixes() {
        for raw in [
            "2001:db8::/32",
            "64:ff9b::/96",
            "64:ff9b:1::/48",
            "64:ff9b:1:ff00::/56",
            "fd00:64::/96",
        ] {
            assert_eq!(nat64(raw).to_string(), raw);
        }
        // Host bits are dropped, as the allow and deny lists ignore them.
        assert_eq!(
            nat64("2600:1f18:6464::1/48").network().to_string(),
            "2600:1f18:6464::/48"
        );
        for (raw, words) in [
            ("2001:db8::/33", "allows only /32, /40"),
            ("2001:db8::/128", "allows only /32, /40"),
            ("::/0", "allows only /32, /40"),
            ("fe80::/64", "must lie in"),
            ("ff02::/96", "must lie in"),
            ("::ffff:0:0/96", "must lie in"),
            ("::/96", "must lie in"),
            ("64:ff9b::/64", "must lie in"),
            ("10.0.0.0/8", "not an IPv6 network"),
            ("64:ff9b::", "not an IPv6 network"),
        ] {
            let refused = raw
                .parse::<Nat64Prefix>()
                .map_err(|error| error.to_string());
            assert!(
                refused.as_ref().is_err_and(|error| error.contains(words)),
                "{raw}: {refused:?}"
            );
        }
        let network: Ipv6Net = "2001:db8:64::/96".parse().unwrap();
        assert_eq!(
            Nat64Prefix::try_from(network),
            Ok(nat64("2001:db8:64::/96"))
        );
        let policy = AddressPolicy::new().nat64([nat64("2001:db8:64::/96")]);
        assert_eq!(policy.nat64_prefixes(), [nat64("2001:db8:64::/96")]);
        assert_eq!(
            format!("{policy:?}"),
            "AddressPolicy { allow: [], deny: [], nat64: [\"2001:db8:64::/96\"] }"
        );
    }
}
