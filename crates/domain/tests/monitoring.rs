//! Table tests for the monitoring configuration rules: names, labels and selectors, playback
//! URLs, endpoint sources, credentials, and the entities' version bookkeeping.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use jiff::Timestamp;
use secrecy::{ExposeSecret, SecretString};
use stonefly_domain::alerting::ScheduleId;
use stonefly_domain::identity::{Permission, Role, TenantId};
use stonefly_domain::monitoring::{
    AllowedHosts, AuthProfile, AuthProfileChanges, AuthProfileId, AuthProfileName, Channel,
    ChannelChanges, ChannelId, ChannelName, Credential, CredentialKind, CredentialSummary,
    Endpoint, EndpointChanges, EndpointId, EndpointName, EndpointSource, LabelSelector, Labels,
    NamedProbeProfile, NewAuthProfile, NewChannel, NewEndpoint, PlaybackUrl, ProbeProfileId,
    SourceKind, StaticCredential, StoredAuthProfile, StoredChannel, StoredEndpoint, StreamFormat,
    UrlDifferences,
};
use stonefly_domain::probe::{ProbeProfile, ProfileKind};
use uuid::Uuid;

fn secret(value: &str) -> SecretString {
    SecretString::from(value)
}

fn pairs(raw: &[(&str, &str)]) -> Vec<(String, String)> {
    raw.iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn secret_pairs(raw: &[(&str, &str)]) -> Vec<(String, SecretString)> {
    raw.iter()
        .map(|(k, v)| ((*k).to_owned(), secret(v)))
        .collect()
}

fn t(seconds: i64) -> Timestamp {
    Timestamp::constant(1_800_000_000 + seconds, 0)
}

// --- names --------------------------------------------------------------------------------

#[test]
fn names_are_trimmed_and_bounded() {
    assert_eq!(
        ChannelName::parse("  Sports 1 ").unwrap().as_str(),
        "Sports 1"
    );
    assert!(ChannelName::parse(&"c".repeat(200)).is_ok());
    assert_eq!(
        EndpointName::parse(" primary ").unwrap().as_str(),
        "primary"
    );
    assert_eq!(
        AuthProfileName::parse("CDN token").unwrap().as_str(),
        "CDN token"
    );
    for bad in ["", "   ", "tab\there", "new\nline", "nul\0"] {
        assert!(ChannelName::parse(bad).is_err(), "channel accepted {bad:?}");
        assert!(
            EndpointName::parse(bad).is_err(),
            "endpoint accepted {bad:?}"
        );
        assert!(
            AuthProfileName::parse(bad).is_err(),
            "auth profile accepted {bad:?}"
        );
    }
    assert!(ChannelName::parse(&"c".repeat(201)).is_err());
    assert!(EndpointName::parse(&"e".repeat(101)).is_err());
    assert!(AuthProfileName::parse(&"a".repeat(101)).is_err());
    assert_eq!(ChannelName::parse("").unwrap_err().field, "name");
}

// --- labels -------------------------------------------------------------------------------

#[test]
fn labels_accept_lowercase_keys_and_free_text_values() {
    let labels = Labels::parse(pairs(&[
        ("customer", " Example Sports "),
        ("tier", "premium"),
        ("example.com/job-id", "a1b2"),
        ("flag", ""),
    ]))
    .unwrap();
    let got: Vec<_> = labels.iter().collect();
    assert_eq!(
        got,
        [
            ("customer", "Example Sports"),
            ("example.com/job-id", "a1b2"),
            ("flag", ""),
            ("tier", "premium"),
        ]
    );
    assert_eq!(labels.len(), 4);
    assert!(!labels.is_empty());
    assert!(Labels::default().is_empty());
}

#[test]
fn label_rules_reject_each_bad_shape() {
    let long_key = "k".repeat(64);
    let long_value = "v".repeat(129);
    let cases: Vec<(Vec<(String, String)>, &str)> = vec![
        (pairs(&[("", "x")]), "key must be 1 to 63"),
        (pairs(&[(&long_key, "x")]), "key must be 1 to 63"),
        (pairs(&[("Customer", "x")]), "lowercase"),
        (pairs(&[("-lead", "x")]), "start and end"),
        (pairs(&[("trail.", "x")]), "start and end"),
        (pairs(&[("has space", "x")]), "lowercase"),
        (pairs(&[("k", "a,b")]), "',' or '='"),
        (pairs(&[("k", "a=b")]), "',' or '='"),
        (pairs(&[("k", "line\nbreak")]), "control"),
        (pairs(&[("k", &long_value)]), "at most 128"),
        (pairs(&[("k", "a"), (" k ", "b")]), "more than once"),
    ];
    for (input, expected) in cases {
        let err = Labels::parse(input.clone()).unwrap_err();
        assert_eq!(err.field, "labels", "{input:?}");
        assert!(err.reason.contains(expected), "{input:?}: {}", err.reason);
    }
    let too_many: Vec<_> = (0..=Labels::MAX)
        .map(|i| (format!("k{i}"), "v".to_owned()))
        .collect();
    assert!(
        Labels::parse(too_many)
            .unwrap_err()
            .reason
            .contains("at most 32")
    );
}

#[test]
fn a_label_error_never_echoes_a_long_value() {
    let err = Labels::parse(pairs(&[("k", &"secretish".repeat(40))])).unwrap_err();
    assert!(!err.reason.contains("secretish"), "{}", err.reason);
}

#[test]
fn selectors_are_anded_equality_terms() {
    let labels = Labels::parse(pairs(&[
        ("customer", "Example Sports"),
        ("tier", "premium"),
        ("cdn", "a"),
    ]))
    .unwrap();
    let cases = [
        ("", true),
        ("   ", true),
        ("customer=Example Sports", true),
        (" customer = Example Sports , tier=premium ", true),
        ("customer=Example Sports,tier=basic", false),
        ("region=eu", false),
        ("cdn=", false),
    ];
    for (raw, matches) in cases {
        let selector = LabelSelector::parse(raw).unwrap();
        assert_eq!(labels.matches(&selector), matches, "{raw:?}");
    }
    let empty_value = Labels::parse(pairs(&[("flag", "")])).unwrap();
    assert!(empty_value.matches(&LabelSelector::parse("flag=").unwrap()));
    assert!(LabelSelector::parse("").unwrap().is_empty());
    let selector = LabelSelector::parse("b=2,a=1").unwrap();
    let terms: Vec<_> = selector.terms().collect();
    assert_eq!(terms, [("a", "1"), ("b", "2")]);
}

#[test]
fn selector_syntax_errors_name_the_labels_field() {
    for bad in [
        "customer",
        "=x",
        "Customer=x",
        "a=1,,b=2",
        "a=1,a=2",
        "a=b=c",
        "k=line\nbreak",
    ] {
        let err = LabelSelector::parse(bad).unwrap_err();
        assert_eq!(err.field, "labels", "{bad:?}");
    }
}

// --- playback URLs ------------------------------------------------------------------------

#[test]
fn playback_urls_keep_their_host_and_path() {
    let url = PlaybackUrl::parse(
        " https://CDN.example.com:8443/job/us-east-1/acct/eyJhbGciOiJIUzI1NiJ9.e30.sig/playlist.m3u8?x=1 ",
    )
    .unwrap();
    assert_eq!(
        url.as_str(),
        "https://cdn.example.com:8443/job/us-east-1/acct/eyJhbGciOiJIUzI1NiJ9.e30.sig/playlist.m3u8?x=1"
    );
    assert_eq!(url.host(), "cdn.example.com");
    // The parsed form is what the fetcher sends: the same text, pieces and all.
    assert_eq!(url.as_url().as_str(), url.as_str());
    assert_eq!(url.as_url().port(), Some(8443));
    assert!(PlaybackUrl::parse("http://203.0.113.7/live.m3u8").is_ok());
    assert!(PlaybackUrl::parse("http://[2001:db8::1]/live.m3u8").is_ok());
}

#[test]
fn playback_url_rules_reject_each_bad_shape() {
    let too_long = format!("https://example.com/{}", "a".repeat(PlaybackUrl::MAX_LEN));
    let cases = [
        ("", "must not be empty"),
        ("not a url", "spaces or control characters"),
        (
            "https://exa\tmple.com/a.m3u8",
            "spaces or control characters",
        ),
        ("example.com/live.m3u8", "not a valid URL"),
        ("ftp://example.com/live.m3u8", "http or https"),
        ("file:///etc/passwd", "http or https"),
        ("rtmp://example.com/live", "http or https"),
        ("https://user:pass@example.com/a.m3u8", "auth profile"),
        ("https://user@example.com/a.m3u8", "auth profile"),
        ("https://example.com/a.m3u8#frag", "fragment"),
        (too_long.as_str(), "at most"),
    ];
    for (raw, expected) in cases {
        let err = PlaybackUrl::parse(raw).unwrap_err();
        assert_eq!(err.field, "source.url", "{raw:?}");
        assert!(err.reason.contains(expected), "{raw:?}: {}", err.reason);
    }
}

#[test]
fn a_url_error_never_echoes_the_url() {
    let err = PlaybackUrl::parse("https://user:hunter2@example.com/a.m3u8").unwrap_err();
    assert!(!err.reason.contains("hunter2"), "{}", err.reason);
}

// --- kinds --------------------------------------------------------------------------------

#[test]
fn kinds_round_trip_through_their_names() {
    for kind in SourceKind::ALL {
        assert_eq!(SourceKind::parse(kind.as_str()).unwrap(), kind);
        assert_eq!(kind.to_string(), kind.as_str());
    }
    for kind in CredentialKind::ALL {
        assert_eq!(CredentialKind::parse(kind.as_str()).unwrap(), kind);
        assert_eq!(kind.to_string(), kind.as_str());
    }
    for format in StreamFormat::ALL {
        assert_eq!(StreamFormat::parse(format.as_str()).unwrap(), format);
        assert_eq!(format.to_string(), format.as_str());
    }
    assert_eq!(
        SourceKind::parse("brightcove_playback").unwrap_err().field,
        "source.kind"
    );
    assert_eq!(
        CredentialKind::parse("akamai").unwrap_err().field,
        "credential.kind"
    );
    assert_eq!(StreamFormat::parse("dash").unwrap_err().field, "format");
}

#[test]
fn a_static_source_is_its_url() {
    let source = EndpointSource::Static {
        url: PlaybackUrl::parse("https://cdn.example.com/live.m3u8").unwrap(),
    };
    assert_eq!(source.kind(), SourceKind::Static);
    let EndpointSource::Static { url } = &source;
    assert_eq!(url.host(), "cdn.example.com");
}

// --- credentials --------------------------------------------------------------------------

#[test]
fn a_static_credential_normalises_names_and_summarises_without_values() {
    let credential = StaticCredential::new(
        secret_pairs(&[("X-Token", "header-secret"), ("x-request-source", "noc")]),
        secret_pairs(&[("token", "query-secret")]),
        secret_pairs(&[("session", "cookie-secret")]),
        Some(secret("eyJhbGciOiJIUzI1NiJ9.e30.c2ln")),
    )
    .unwrap();
    let headers: Vec<_> = credential
        .headers()
        .map(|(name, value)| (name.to_owned(), value.expose_secret().to_owned()))
        .collect();
    assert_eq!(
        headers,
        [
            ("x-request-source".to_owned(), "noc".to_owned()),
            ("x-token".to_owned(), "header-secret".to_owned()),
        ]
    );
    assert_eq!(credential.query_parameters().count(), 1);
    assert_eq!(credential.cookies().count(), 1);
    assert!(credential.bearer_token().is_some());

    let credential = Credential::Static(credential);
    assert_eq!(credential.kind(), CredentialKind::Static);
    let summary = credential.summary();
    assert_eq!(summary.kind(), CredentialKind::Static);
    let CredentialSummary::Static {
        header_names,
        query_parameter_names,
        cookie_names,
        bearer_token_set,
    } = &summary;
    assert_eq!(header_names, &["x-request-source", "x-token"]);
    assert_eq!(query_parameter_names, &["token"]);
    assert_eq!(cookie_names, &["session"]);
    assert!(bearer_token_set);
    let debug = format!("{credential:?} {summary:?}");
    for value in ["header-secret", "query-secret", "cookie-secret", "c2ln"] {
        assert!(!debug.contains(value), "{debug}");
    }
}

#[test]
fn static_credential_rules_reject_each_bad_part_and_never_echo_a_value() {
    let none = Vec::new;
    let cases: Vec<(StaticCredentialInput, &str, &str)> = vec![
        ((none(), none(), none(), None), "credential", "at least one"),
        (
            (secret_pairs(&[("Bad Header", "v")]), none(), none(), None),
            "credential.headers",
            "token",
        ),
        (
            (
                secret_pairs(&[("host", "other.example.com")]),
                none(),
                none(),
                None,
            ),
            "credential.headers",
            "managed by the prober",
        ),
        (
            (secret_pairs(&[("Cookie", "a=b")]), none(), none(), None),
            "credential.headers",
            "cookies",
        ),
        (
            (
                secret_pairs(&[("x-a", "v"), ("X-A", "w")]),
                none(),
                none(),
                None,
            ),
            "credential.headers",
            "header 2 has the same name as header 1",
        ),
        (
            (
                secret_pairs(&[("x-a", "SECRET\r\nInjected: 1")]),
                none(),
                none(),
                None,
            ),
            "credential.headers",
            "control characters",
        ),
        (
            (secret_pairs(&[("x-a", "")]), none(), none(), None),
            "credential.headers",
            "must not be empty",
        ),
        (
            (
                secret_pairs(&[("Authorization", "Basic abc")]),
                none(),
                none(),
                Some(secret("abc")),
            ),
            "credential.bearer_token",
            "Authorization header",
        ),
        (
            (none(), secret_pairs(&[("", "SECRET")]), none(), None),
            "credential.query_parameters",
            "1 to 128",
        ),
        (
            (none(), secret_pairs(&[("a&b", "SECRET")]), none(), None),
            "credential.query_parameters",
            "'&', '=' or '#'",
        ),
        (
            (none(), secret_pairs(&[("t", "SECRET\n")]), none(), None),
            "credential.query_parameters",
            "control characters",
        ),
        (
            (
                none(),
                none(),
                secret_pairs(&[("se ssion", "SECRET")]),
                None,
            ),
            "credential.cookies",
            "token",
        ),
        (
            (none(), none(), secret_pairs(&[("sid", "SECRET;x=1")]), None),
            "credential.cookies",
            "cookie value",
        ),
        (
            (none(), none(), none(), Some(secret("SECRET with space"))),
            "credential.bearer_token",
            "RFC 6750",
        ),
        (
            (none(), none(), none(), Some(secret(""))),
            "credential.bearer_token",
            "must not be empty",
        ),
    ];
    for ((headers, query, cookies, bearer), field, expected) in cases {
        let errors = StaticCredential::new(headers, query, cookies, bearer).unwrap_err();
        let error = &errors.as_slice()[0];
        assert_eq!(error.field, field, "{errors}");
        assert!(error.reason.contains(expected), "{field}: {}", error.reason);
        assert!(!errors.to_string().contains("SECRET"), "{errors}");
    }
}

#[test]
fn credential_names_follow_one_grammar_judged_without_quoting_them() {
    // The fetcher's request setters apply these same functions, so what a saved auth profile
    // may name, every credential scheme may set, and nothing more.
    use stonefly_domain::monitoring::{
        MAX_NAME_LEN, NameError, check_cookie_name, check_header_name, check_query_name,
    };
    for check in [check_header_name, check_cookie_name] {
        for name in ["x-token", "X_Token.v2", "!#$%&'*+-.^_`|~"] {
            assert_eq!(check(name), Ok(()), "{name}");
        }
        assert_eq!(check(&"n".repeat(MAX_NAME_LEN)), Ok(()));
        assert_eq!(check(&"n".repeat(MAX_NAME_LEN + 1)), Err(NameError::Length));
        assert_eq!(check(""), Err(NameError::Length));
        for name in [
            "a b", "a=b;", "a;b", "a,b", "a:b", "\u{fc}", "a\tb", "a\u{0}b",
        ] {
            assert_eq!(check(name), Err(NameError::Character), "{name:?}");
        }
    }
    // Query names count characters, and take anything but what would end the name.
    for name in ["token", "a b", "a;b", "a/b?c", "\u{fc}"] {
        assert_eq!(check_query_name(name), Ok(()), "{name}");
    }
    assert_eq!(check_query_name(&"\u{fc}".repeat(MAX_NAME_LEN)), Ok(()));
    assert_eq!(
        check_query_name(&"\u{fc}".repeat(MAX_NAME_LEN + 1)),
        Err(NameError::Length)
    );
    assert_eq!(check_query_name(""), Err(NameError::Length));
    for name in [
        "a&b", "a=b", "a#b", "a\u{0}b", "a\tb", "a\u{7f}b", "a\u{85}b",
    ] {
        assert_eq!(
            check_query_name(name),
            Err(NameError::Character),
            "{name:?}"
        );
    }
}

#[test]
fn routing_and_method_override_headers_are_refused() {
    // Headers some CDNs and origins honour to pick the site, path or method: a credential that
    // set one could send its request, and its secrets, somewhere its URL does not name.
    for name in [
        "Forwarded",
        "X-Forwarded-Host",
        "X-Forwarded-For",
        "X-Original-URL",
        "X-Rewrite-URL",
        "X-Host",
        "X-HTTP-Method-Override",
    ] {
        let errors = StaticCredential::new(
            secret_pairs(&[(name, "other.example.com")]),
            Vec::new(),
            Vec::new(),
            None,
        )
        .unwrap_err();
        assert!(
            errors.to_string().contains("cannot be set"),
            "{name}: {errors}"
        );
    }
}

#[test]
fn a_rejected_entry_is_named_by_its_position_and_never_echoed() {
    // A secret pasted where a name belongs ("X-Token: value") must not come back in the error,
    // so an entry that fails is named by its position in the list as sent.
    let none = Vec::new;
    let cases: Vec<(StaticCredentialInput, &str)> = vec![
        (
            (
                secret_pairs(&[("x-ok", "v"), ("X-Token: SUPERSECRET-D", "v")]),
                none(),
                none(),
                None,
            ),
            "header 2:",
        ),
        (
            (
                none(),
                secret_pairs(&[("token=SUPERSECRET-C", "v")]),
                none(),
                None,
            ),
            "query parameter 1:",
        ),
        (
            (
                none(),
                none(),
                secret_pairs(&[("session=SUPERSECRET-E", "v")]),
                None,
            ),
            "cookie 1:",
        ),
        (
            (secret_pairs(&[("SUPERSECRET-F", "")]), none(), none(), None),
            "header 1:",
        ),
        (
            (
                none(),
                secret_pairs(&[("SUPERSECRET-G", "a\nb")]),
                none(),
                None,
            ),
            "query parameter 1:",
        ),
        (
            (
                none(),
                none(),
                secret_pairs(&[("SUPERSECRET-H", "a;b")]),
                None,
            ),
            "cookie 1:",
        ),
        (
            (
                secret_pairs(&[("x-a", "v"), ("SUPERSECRET-I", "v"), ("supersecret-i", "w")]),
                none(),
                none(),
                None,
            ),
            "header 3 has the same name as header 2",
        ),
    ];
    for ((headers, query, cookies, bearer), expected) in cases {
        let errors = StaticCredential::new(headers, query, cookies, bearer).unwrap_err();
        let text = errors.to_string();
        assert!(text.contains(expected), "{expected}: {text}");
        assert!(!text.to_lowercase().contains("supersecret"), "{text}");
    }
}

type StaticCredentialInput = (
    Vec<(String, SecretString)>,
    Vec<(String, SecretString)>,
    Vec<(String, SecretString)>,
    Option<SecretString>,
);

#[test]
fn static_credential_limits_each_list() {
    let many: Vec<_> = (0..=StaticCredential::MAX_ENTRIES)
        .map(|i| (format!("x-h{i}"), secret("v")))
        .collect();
    let errors = StaticCredential::new(many, Vec::new(), Vec::new(), None).unwrap_err();
    assert!(errors.to_string().contains("at most 20"), "{errors}");

    let long = "S".repeat(8193);
    let errors = StaticCredential::new(
        Vec::new(),
        Vec::new(),
        secret_pairs(&[("session", &long)]),
        None,
    )
    .unwrap_err();
    assert_eq!(
        errors.to_string(),
        "credential.cookies: cookie 1: value must be at most 8192 bytes"
    );
}

#[test]
fn static_credential_reports_every_bad_part_at_once() {
    let errors = StaticCredential::new(
        secret_pairs(&[("bad header", "v")]),
        secret_pairs(&[("", "v")]),
        secret_pairs(&[("bad cookie", "v")]),
        Some(secret("bad token")),
    )
    .unwrap_err();
    let fields: Vec<_> = errors.as_slice().iter().map(|e| e.field.as_ref()).collect();
    assert_eq!(
        fields,
        [
            "credential.headers",
            "credential.query_parameters",
            "credential.cookies",
            "credential.bearer_token"
        ]
    );
}

// --- stored values ------------------------------------------------------------------------

#[test]
fn stored_values_are_restored_as_written_even_when_todays_rules_refuse_them() {
    // Validated when written, trusted when read: a rule tightened later must not reject them.
    assert_eq!(ChannelName::restore("a\tb".to_owned()).as_str(), "a\tb");
    assert_eq!(EndpointName::restore(" x ".to_owned()).as_str(), " x ");
    assert_eq!(AuthProfileName::restore(String::new()).as_str(), "");
    let labels = Labels::restore([("Old Key".to_owned(), "a,b".to_owned())]);
    assert_eq!(labels.iter().collect::<Vec<_>>(), [("Old Key", "a,b")]);
    let url = PlaybackUrl::restore("https://user:pw@cdn.example.com/a.m3u8#frag").unwrap();
    assert_eq!(url.host(), "cdn.example.com");
    assert_eq!(
        PlaybackUrl::restore("not a url").unwrap_err().field,
        "source.url"
    );
    let credential = StaticCredential::restore(
        secret_pairs(&[("host", "other.example.com")]),
        secret_pairs(&[("a&b", "v")]),
        Vec::new(),
        Some(secret("bearer")),
    );
    assert_eq!(credential.headers().count(), 1);
    assert_eq!(credential.query_parameters().count(), 1);
    assert!(credential.bearer_token().is_some());
}

#[test]
fn url_differences_name_the_parts_that_changed_and_nothing_else() {
    let url = |raw: &str| PlaybackUrl::parse(raw).unwrap();
    let base = url("https://cdn.example.com/job/token-a/live.m3u8?sig=1");

    assert_eq!(base.differences(&base), UrlDifferences::default());
    assert_eq!(
        base.differences(&url("https://cdn.example.com/job/token-b/live.m3u8?sig=1")),
        UrlDifferences {
            path: true,
            ..UrlDifferences::default()
        }
    );
    assert_eq!(
        base.differences(&url("http://cdn.example.com:8080/job/token-a/live.m3u8")),
        UrlDifferences {
            scheme: true,
            port: true,
            query: true,
            ..UrlDifferences::default()
        }
    );
    assert_eq!(
        base.differences(&url(
            "https://cdn.example.com:443/job/token-a/live.m3u8?sig=1"
        )),
        UrlDifferences::default(),
        "the default port is the same port"
    );
    let source = EndpointSource::Static {
        url: url("https://edge.example.net/a.m3u8"),
    };
    assert_eq!(source.host(), "edge.example.net");
}

// --- allowed hosts ------------------------------------------------------------------------

fn hosts(raw: &[&str]) -> Result<AllowedHosts, stonefly_domain::ValidationErrors> {
    AllowedHosts::parse(raw)
}

#[test]
fn allowed_hosts_are_exact_names_or_wildcards_over_subdomains() {
    let allowed = hosts(&[" CDN.Example.com ", "*.example.net", "203.0.113.10"]).unwrap();

    assert_eq!(
        allowed.to_strings(),
        ["cdn.example.com", "*.example.net", "203.0.113.10"]
    );
    for (host, permitted) in [
        ("cdn.example.com", true),
        ("www.cdn.example.com", false),
        ("example.com", false),
        ("edge.example.net", true),
        ("a.b.example.net", true),
        ("example.net", false),
        ("evil-example.net", false),
        ("example.net.evil.example", false),
        ("203.0.113.10", true),
        ("203.0.113.11", false),
    ] {
        assert_eq!(allowed.permits(host), permitted, "{host}");
    }
    assert_eq!(
        AllowedHosts::restore(allowed.to_strings()),
        allowed,
        "a stored list reads back as written"
    );
}

#[test]
fn allowed_host_rules_reject_each_bad_entry_by_position() {
    let long_host = format!("{}.example.com", vec!["a".repeat(60); 4].join("."));
    for (raw, expected) in [
        (vec![], "1 to 50"),
        (vec![""], "host 1: must not be empty"),
        (vec!["https://cdn.example.com"], "without a scheme"),
        (vec!["cdn.example.com/live"], "without a scheme or a path"),
        (vec!["cdn.example.com:443"], "without a port"),
        (vec!["[2001:db8::1]"], "IPv6"),
        (vec!["cdn.*.example.com"], "only start"),
        (vec!["*"], "at least two labels"),
        (vec!["*.com"], "at least two labels"),
        (vec!["*.113.10"], "at least two labels"),
        (vec!["-cdn.example.com"], "letters, digits"),
        (vec!["cdn..example.com"], "letters, digits"),
        (vec!["cdn.example.com."], "letters, digits"),
        (vec!["cdn_a.example.com"], "letters, digits"),
        (vec!["bücher.example"], "ASCII form"),
        (vec![long_host.as_str()], "at most 253"),
        (
            vec!["ok.example.com", "OK.example.com"],
            "host 2 repeats host 1",
        ),
    ] {
        let errors = hosts(&raw).unwrap_err();
        let text = errors.to_string();
        assert!(text.contains(expected), "{raw:?}: {text}");
        assert!(
            errors.as_slice().iter().all(|e| e.field == "allowed_hosts"),
            "{text}"
        );
    }
    let too_many: Vec<String> = (0..=AllowedHosts::MAX)
        .map(|i| format!("cdn-{i}.example.com"))
        .collect();
    assert!(AllowedHosts::parse(&too_many).is_err());
}

// --- entities -----------------------------------------------------------------------------

fn tenant() -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(1))
}

fn channel() -> Channel {
    Channel::new(NewChannel {
        id: ChannelId::from_uuid(Uuid::from_u128(10)),
        tenant_id: tenant(),
        name: ChannelName::parse("Sports 1").unwrap(),
        labels: Labels::parse(pairs(&[("tier", "premium")])).unwrap(),
        schedule_id: None,
        now: t(0),
    })
}

#[test]
fn a_channel_change_bumps_the_version_and_a_no_op_does_not() {
    let original = channel();
    assert_eq!(original.version(), 1);
    assert_eq!(original.created_at(), original.updated_at());

    let unchanged = original.apply(
        ChannelChanges {
            name: Some(ChannelName::parse("Sports 1").unwrap()),
            schedule_id: Some(None),
            ..ChannelChanges::default()
        },
        t(5),
    );
    assert_eq!(unchanged, None);

    let renamed = original
        .apply(
            ChannelChanges {
                name: Some(ChannelName::parse("Sports One").unwrap()),
                labels: Some(Labels::default()),
                schedule_id: None,
            },
            t(5),
        )
        .unwrap();
    assert_eq!(renamed.version(), 2);
    assert_eq!(renamed.name().as_str(), "Sports One");
    assert!(renamed.labels().is_empty());
    assert_eq!(renamed.updated_at(), t(5));
    assert_eq!(renamed.created_at(), t(0));
    assert_eq!(renamed.id(), original.id());
    assert_eq!(renamed.tenant_id(), tenant());

    let restored = Channel::restore(StoredChannel {
        id: renamed.id(),
        tenant_id: renamed.tenant_id(),
        name: renamed.name().clone(),
        labels: renamed.labels().clone(),
        schedule_id: renamed.schedule_id(),
        created_at: renamed.created_at(),
        updated_at: renamed.updated_at(),
        version: renamed.version(),
    });
    assert_eq!(restored, renamed);
}

#[test]
fn a_channel_follows_a_schedule_until_it_is_taken_away() {
    let schedule = ScheduleId::from_uuid(Uuid::from_u128(30));
    let original = channel();
    assert_eq!(original.schedule_id(), None);
    let scheduled = original
        .apply(
            ChannelChanges {
                schedule_id: Some(Some(schedule)),
                ..ChannelChanges::default()
            },
            t(5),
        )
        .unwrap();
    assert_eq!(scheduled.schedule_id(), Some(schedule));
    assert_eq!(scheduled.version(), 2);
    let same = ChannelChanges {
        schedule_id: Some(Some(schedule)),
        ..ChannelChanges::default()
    };
    assert_eq!(
        scheduled.apply(same, t(6)),
        None,
        "the same schedule is no change"
    );
    let left_alone = scheduled
        .apply(
            ChannelChanges {
                name: Some(ChannelName::parse("Sports One").unwrap()),
                ..ChannelChanges::default()
            },
            t(6),
        )
        .unwrap();
    assert_eq!(left_alone.schedule_id(), Some(schedule));
    let unscheduled = left_alone
        .apply(
            ChannelChanges {
                schedule_id: Some(None),
                ..ChannelChanges::default()
            },
            t(7),
        )
        .unwrap();
    assert_eq!(unscheduled.schedule_id(), None);
    assert_eq!(unscheduled.version(), 4);
}

#[test]
fn a_selector_from_labels_matches_what_they_name_and_restores_as_stored() {
    let selector = LabelSelector::from(Labels::parse(pairs(&[("tier", "premium")])).unwrap());
    assert_eq!(selector, LabelSelector::parse("tier=premium").unwrap());
    assert!(channel().labels().matches(&selector));
    let restored = LabelSelector::restore(vec![("tier".to_owned(), "premium".to_owned())]);
    assert_eq!(restored, selector);
    assert!(LabelSelector::from(Labels::default()).is_empty());
}

fn endpoint() -> Endpoint {
    Endpoint::new(NewEndpoint {
        id: EndpointId::from_uuid(Uuid::from_u128(20)),
        tenant_id: tenant(),
        channel_id: ChannelId::from_uuid(Uuid::from_u128(10)),
        name: EndpointName::parse("primary").unwrap(),
        labels: Labels::default(),
        format: StreamFormat::Hls,
        source: EndpointSource::Static {
            url: PlaybackUrl::parse("https://cdn.example.com/live.m3u8").unwrap(),
        },
        auth_profile_id: None,
        probe_profile_id: ProbeProfileId::STANDARD,
        enabled: true,
        now: t(0),
    })
}

#[test]
fn an_endpoint_change_bumps_the_version_and_a_no_op_does_not() {
    let original = endpoint();
    assert_eq!(original.version(), 1);
    assert_eq!(original.format(), StreamFormat::Hls);
    assert!(original.enabled());
    assert_eq!(original.auth_profile_id(), None);
    assert_eq!(original.probe_profile_id(), ProbeProfileId::STANDARD);
    assert_eq!(
        original.channel_id(),
        ChannelId::from_uuid(Uuid::from_u128(10))
    );

    assert_eq!(
        original.apply(
            EndpointChanges {
                enabled: Some(true),
                auth_profile_id: Some(None),
                ..EndpointChanges::default()
            },
            t(1)
        ),
        None
    );

    let profile = AuthProfileId::from_uuid(Uuid::from_u128(30));
    let changed = original
        .apply(
            EndpointChanges {
                name: Some(EndpointName::parse("backup").unwrap()),
                labels: Some(Labels::parse(pairs(&[("cdn", "b")])).unwrap()),
                source: Some(EndpointSource::Static {
                    url: PlaybackUrl::parse("https://cdn-b.example.com/live.m3u8").unwrap(),
                }),
                auth_profile_id: Some(Some(profile)),
                probe_profile_id: Some(ProbeProfileId::FULL),
                enabled: Some(false),
            },
            t(9),
        )
        .unwrap();
    assert_eq!(changed.version(), 2);
    assert_eq!(changed.name().as_str(), "backup");
    assert_eq!(changed.labels().len(), 1);
    let EndpointSource::Static { url } = changed.source();
    assert_eq!(url.host(), "cdn-b.example.com");
    assert_eq!(changed.auth_profile_id(), Some(profile));
    assert_eq!(changed.probe_profile_id(), ProbeProfileId::FULL);
    assert!(!changed.enabled());
    assert_eq!(changed.updated_at(), t(9));
    assert_eq!(changed.created_at(), t(0));

    let restored = Endpoint::restore(StoredEndpoint {
        id: changed.id(),
        tenant_id: changed.tenant_id(),
        channel_id: changed.channel_id(),
        name: changed.name().clone(),
        labels: changed.labels().clone(),
        format: changed.format(),
        source: changed.source().clone(),
        auth_profile_id: changed.auth_profile_id(),
        probe_profile_id: changed.probe_profile_id(),
        enabled: changed.enabled(),
        created_at: changed.created_at(),
        updated_at: changed.updated_at(),
        version: changed.version(),
    });
    assert_eq!(restored, changed);
}

/// Only what decides which stream is read and how it is judged makes an update start the
/// endpoint's measurements afresh: the source (its URL) and the probe profile (the format is
/// fixed at creation). A new name, labels, `enabled` or auth profile keeps them.
#[test]
fn only_a_new_source_or_probe_profile_probes_an_endpoint_differently() {
    let original = endpoint();
    assert!(!original.probes_differently(&original));
    let after = |changes: EndpointChanges| original.apply(changes, t(5)).unwrap();
    let kept = [
        EndpointChanges {
            name: Some(EndpointName::parse("backup").unwrap()),
            ..EndpointChanges::default()
        },
        EndpointChanges {
            labels: Some(Labels::parse(pairs(&[("cdn", "b")])).unwrap()),
            ..EndpointChanges::default()
        },
        EndpointChanges {
            enabled: Some(false),
            ..EndpointChanges::default()
        },
        EndpointChanges {
            auth_profile_id: Some(Some(AuthProfileId::from_uuid(Uuid::from_u128(30)))),
            ..EndpointChanges::default()
        },
    ];
    for changes in kept {
        let next = after(changes.clone());
        assert!(!original.probes_differently(&next), "{changes:?}");
    }
    let afresh = [
        EndpointChanges {
            source: Some(EndpointSource::Static {
                url: PlaybackUrl::parse("https://cdn.example.com/live.m3u8?token=new").unwrap(),
            }),
            ..EndpointChanges::default()
        },
        EndpointChanges {
            probe_profile_id: Some(ProbeProfileId::FULL),
            ..EndpointChanges::default()
        },
    ];
    for changes in afresh {
        let next = after(changes.clone());
        assert!(original.probes_differently(&next), "{changes:?}");
        // A rename in the same update does not hide it.
        let renamed = after(EndpointChanges {
            name: Some(EndpointName::parse("backup").unwrap()),
            ..changes
        });
        assert!(original.probes_differently(&renamed));
    }
}

#[test]
fn an_auth_profile_change_bumps_the_version_and_a_no_op_does_not() {
    let summary = CredentialSummary::Static {
        header_names: vec!["x-token".to_owned()],
        query_parameter_names: Vec::new(),
        cookie_names: Vec::new(),
        bearer_token_set: false,
    };
    let original = AuthProfile::new(NewAuthProfile {
        id: AuthProfileId::from_uuid(Uuid::from_u128(30)),
        tenant_id: tenant(),
        name: AuthProfileName::parse("CDN token").unwrap(),
        allowed_hosts: hosts(&["cdn.example.com"]).unwrap(),
        summary: summary.clone(),
        now: t(0),
    });
    assert_eq!(original.version(), 1);
    assert_eq!(original.credential_kind(), CredentialKind::Static);

    let same_name = original.apply(
        AuthProfileChanges {
            name: Some(AuthProfileName::parse("CDN token").unwrap()),
            allowed_hosts: Some(hosts(&["CDN.example.com"]).unwrap()),
            summary: None,
        },
        t(1),
    );
    assert_eq!(same_name, None);
    let widened = original
        .apply(
            AuthProfileChanges {
                allowed_hosts: Some(hosts(&["cdn.example.com", "*.example.net"]).unwrap()),
                ..AuthProfileChanges::default()
            },
            t(1),
        )
        .unwrap();
    assert_eq!(widened.version(), 2);
    assert!(widened.allowed_hosts().permits("edge.example.net"));
    assert_eq!(
        widened.credential_generation(),
        1,
        "hosts are not the credential"
    );

    // A replaced credential is a change even when its summary looks the same: the values,
    // which the summary does not show, may differ.
    let rotated = original
        .apply(
            AuthProfileChanges {
                summary: Some(summary.clone()),
                ..AuthProfileChanges::default()
            },
            t(2),
        )
        .unwrap();
    assert_eq!(rotated.version(), 2);
    assert_eq!(rotated.summary(), &summary);
    assert_eq!(rotated.updated_at(), t(2));

    assert_eq!(original.credential_generation(), 1);
    assert_eq!(
        rotated.credential_generation(),
        2,
        "a replaced credential takes the new version as its generation"
    );
    let renamed = rotated
        .apply(
            AuthProfileChanges {
                name: Some(AuthProfileName::parse("CDN token v2").unwrap()),
                ..AuthProfileChanges::default()
            },
            t(3),
        )
        .unwrap();
    assert_eq!(renamed.version(), 3);
    assert_eq!(renamed.credential_generation(), 2, "a rename keeps it");

    let restored = AuthProfile::restore(StoredAuthProfile {
        id: rotated.id(),
        tenant_id: rotated.tenant_id(),
        name: rotated.name().clone(),
        allowed_hosts: rotated.allowed_hosts().clone(),
        summary: rotated.summary().clone(),
        credential_generation: rotated.credential_generation(),
        created_at: rotated.created_at(),
        updated_at: rotated.updated_at(),
        version: rotated.version(),
    });
    assert_eq!(restored, rotated);
}

#[test]
fn builtin_probe_profiles_have_fixed_ids_and_follow_the_rule_profiles() {
    let builtins = NamedProbeProfile::builtins();
    let ids: Vec<_> = builtins.iter().map(NamedProbeProfile::id).collect();
    assert_eq!(
        ids,
        [
            ProbeProfileId::LIGHT,
            ProbeProfileId::STANDARD,
            ProbeProfileId::FULL
        ]
    );
    for named in &builtins {
        assert!(named.is_builtin());
        assert_eq!(named.tenant_id(), None);
        assert_eq!(named.name(), named.kind().as_str());
        assert!(!named.description().is_empty());
        assert_eq!(named.profile(), ProbeProfile::builtin(named.kind()));
    }
    assert_eq!(
        NamedProbeProfile::builtin(ProfileKind::Standard).id(),
        ProbeProfileId::STANDARD
    );
}

#[test]
fn ids_display_as_uuids() {
    let uuid = Uuid::from_u128(42);
    assert_eq!(ChannelId::from_uuid(uuid).to_string(), uuid.to_string());
    assert_eq!(EndpointId::from_uuid(uuid).as_uuid(), uuid);
    assert_eq!(AuthProfileId::from_uuid(uuid).to_string(), uuid.to_string());
    assert_eq!(
        ProbeProfileId::from_uuid(uuid).to_string(),
        uuid.to_string()
    );
}

// --- permissions --------------------------------------------------------------------------

#[test]
fn monitoring_configuration_permissions_follow_the_roles() {
    let reads = [Permission::ChannelsRead, Permission::AuthProfilesRead];
    let writes = [Permission::ChannelsWrite, Permission::AuthProfilesWrite];
    for permission in reads {
        for role in [Role::Viewer, Role::Operator, Role::Admin] {
            assert!(role.grants(permission), "{role} {permission}");
        }
    }
    for permission in writes {
        assert!(!Role::Viewer.grants(permission), "{permission}");
        assert!(Role::Operator.grants(permission), "{permission}");
        assert!(Role::Admin.grants(permission), "{permission}");
    }
    let names: Vec<_> = reads.iter().chain(&writes).map(|p| p.as_str()).collect();
    assert_eq!(
        names,
        [
            "channels:read",
            "auth_profiles:read",
            "channels:write",
            "auth_profiles:write"
        ]
    );
    assert_eq!(Role::Admin.permissions(), Permission::ALL.to_vec());
}

#[test]
fn alerting_and_schedule_permissions_follow_the_roles() {
    let reads = [Permission::AlertingRead, Permission::SchedulesRead];
    let writes = [Permission::AlertingWrite, Permission::SchedulesWrite];
    for permission in reads {
        for role in [Role::Viewer, Role::Operator, Role::Admin] {
            assert!(role.grants(permission), "{role} {permission}");
        }
    }
    for permission in writes {
        assert!(!Role::Viewer.grants(permission), "{permission}");
        assert!(Role::Operator.grants(permission), "{permission}");
        assert!(Role::Admin.grants(permission), "{permission}");
    }
    let names: Vec<_> = reads.iter().chain(&writes).map(|p| p.as_str()).collect();
    assert_eq!(
        names,
        [
            "alerting:read",
            "schedules:read",
            "alerting:write",
            "schedules:write"
        ]
    );
    for permission in reads.iter().chain(&writes) {
        assert!(Permission::ALL.contains(permission), "{permission}");
    }
}
