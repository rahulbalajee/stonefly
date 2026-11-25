//! The URL rules every request and every redirect hop must pass before anything is sent.
//!
//! reqwest only calls the custom resolver for hostnames, never for a URL whose host is an IP
//! literal, so literals are checked here against the same [`AddressPolicy`]. The url crate has
//! already normalised the IPv4 spellings browsers accept (`2130706433`, `0x7f000001`,
//! `0177.0.0.1`) into plain addresses by the time a URL reaches this module.

use url::{Host, Url};

use crate::policy::{AddressPolicy, Refused};

/// The longest URL the fetcher requests or follows, in bytes. CloudFront refuses URLs over
/// 8,192 bytes, as most servers do; a longer one in a playlist or a Location is garbage or
/// abuse, and each URL is kept in records for days. Stream URLs with their tokens run to a
/// kilobyte or two.
pub const MAX_URL_BYTES: usize = 8 * 1024;

/// The most redirects one fetch follows. Browsers allow 20; a stream URL that needs more than
/// a CDN hop and a token hop is misconfigured, and every hop costs the probe time.
pub(crate) const MAX_REDIRECTS: usize = 5;

/// Why a URL or a redirect was not followed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Rejection {
    #[error("the scheme {0} is not allowed, only http and https")]
    Scheme(String),
    #[error("credentials in the URL are not allowed, they belong in an auth profile")]
    Userinfo,
    #[error("the URL has no host")]
    NoHost,
    #[error("the URL is {0} bytes, over the {MAX_URL_BYTES}-byte limit")]
    TooLong(usize),
    #[error(transparent)]
    Address(#[from] Refused),
    #[error("a redirect from https to http is not allowed")]
    Downgrade,
    #[error("more than {MAX_REDIRECTS} redirects")]
    TooManyRedirects,
    #[error("the redirects loop back to a URL already requested")]
    Loop,
}

/// Checks a URL the fetcher is about to request: the first one and every redirect target.
pub(crate) fn check_target(url: &Url, policy: &AddressPolicy) -> Result<(), Rejection> {
    let length = url.as_str().len();
    if length > MAX_URL_BYTES {
        return Err(Rejection::TooLong(length));
    }
    match url.scheme() {
        "http" | "https" => {}
        other => return Err(Rejection::Scheme(other.to_owned())),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Rejection::Userinfo);
    }
    match url.host() {
        None => Err(Rejection::NoHost),
        // Checked after resolution, by the guarded resolver, on every address returned.
        Some(Host::Domain(_)) => Ok(()),
        Some(Host::Ipv4(address)) => Ok(policy.check(address.into())?),
        Some(Host::Ipv6(address)) => Ok(policy.check(address.into())?),
    }
}

/// Checks the step from one URL to the next. A redirect may stay on https or move up to it,
/// never down: the request would leave TLS, and with it the guarantee that the answer came
/// from the host the operator configured.
pub(crate) fn check_redirect(from: &Url, to: &Url) -> Result<(), Rejection> {
    if from.scheme() == "https" && to.scheme() != "https" {
        return Err(Rejection::Downgrade);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use ipnet::IpNet;

    use super::*;

    fn url(raw: &str) -> Url {
        Url::parse(raw).unwrap()
    }

    fn loopback_allowed() -> AddressPolicy {
        AddressPolicy::new().allow(["127.0.0.1/32".parse::<IpNet>().unwrap()])
    }

    #[test]
    fn http_and_https_hostnames_and_public_literals_pass() {
        let policy = AddressPolicy::default();
        for raw in [
            "http://example.com/live.m3u8",
            "https://cdn.example.com:8443/a/b.ts?x=1",
            "https://8.8.8.8/index.m3u8",
            "https://[2606:4700:4700::1111]/index.m3u8",
        ] {
            assert_eq!(check_target(&url(raw), &policy), Ok(()), "{raw}");
        }
    }

    #[test]
    fn other_schemes_userinfo_and_hostless_urls_are_refused() {
        let policy = AddressPolicy::default();
        assert_eq!(
            check_target(&url("ftp://example.com/a"), &policy),
            Err(Rejection::Scheme("ftp".to_owned()))
        );
        assert_eq!(
            check_target(&url("file:///etc/passwd"), &policy),
            Err(Rejection::Scheme("file".to_owned()))
        );
        assert_eq!(
            check_target(&url("data:text/plain,hi"), &policy),
            Err(Rejection::Scheme("data".to_owned()))
        );
        assert_eq!(
            check_target(&url("https://user@example.com/"), &policy),
            Err(Rejection::Userinfo)
        );
        assert_eq!(
            check_target(&url("https://:secret@example.com/"), &policy),
            Err(Rejection::Userinfo)
        );
        assert_eq!(
            Rejection::Scheme("ftp".to_owned()).to_string(),
            "the scheme ftp is not allowed, only http and https"
        );
    }

    #[test]
    fn internal_literals_are_refused_before_any_connection() {
        let policy = loopback_allowed();
        assert_eq!(check_target(&url("http://127.0.0.1:9/"), &policy), Ok(()));
        for (raw, words) in [
            ("http://127.0.0.2/", "loopback"),
            ("http://[::1]/", "loopback"),
            ("http://[::ffff:127.0.0.2]/", "loopback"),
            ("http://169.254.169.254/latest/meta-data/", "cloud metadata"),
            ("http://10.0.0.1/", "private"),
            ("http://0.0.0.0/", "this network"),
        ] {
            let refused = check_target(&url(raw), &policy);
            assert!(
                matches!(&refused, Err(Rejection::Address(r)) if r.reason.contains(words)),
                "{raw}: {refused:?}"
            );
        }
    }

    #[test]
    fn the_url_crate_normalises_every_ipv4_spelling_before_the_check() {
        let policy = loopback_allowed();
        let metadata = Ipv4Addr::new(169, 254, 169, 254);
        let other_loopback = Ipv4Addr::new(127, 0, 0, 2);
        for (raw, address) in [
            ("http://2852039166/", metadata),
            ("http://0xa9fea9fe/", metadata),
            ("http://0251.0376.0251.0376/", metadata),
            ("http://169.254.43518/", metadata),
            ("http://2130706434/", other_loopback),
            ("http://0x7f000002/", other_loopback),
            ("http://0177.0.0.2/", other_loopback),
            ("http://127.2/", other_loopback),
        ] {
            let parsed = url(raw);
            assert_eq!(parsed.host(), Some(Host::Ipv4(address)), "{raw}");
            assert_eq!(
                check_target(&parsed, &policy),
                Err(Rejection::Address(Refused {
                    address: IpAddr::V4(address),
                    reason: AddressPolicy::default()
                        .check(IpAddr::V4(address))
                        .err()
                        .map_or("", |refused| refused.reason),
                })),
                "{raw}"
            );
        }
    }

    #[test]
    fn redirects_never_go_from_https_to_http() {
        let cases = [
            ("https://a.example.com/", "http://a.example.com/", false),
            ("https://a.example.com/", "http://b.example.com/x", false),
            ("https://a.example.com/", "https://b.example.com/", true),
            ("http://a.example.com/", "https://a.example.com/", true),
            ("http://a.example.com/", "http://b.example.com/", true),
        ];
        for (from, to, allowed) in cases {
            let result = check_redirect(&url(from), &url(to));
            let expected = if allowed {
                Ok(())
            } else {
                Err(Rejection::Downgrade)
            };
            assert_eq!(result, expected, "{from} -> {to}");
        }
    }
}
