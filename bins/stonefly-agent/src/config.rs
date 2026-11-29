//! Command-line and environment configuration. Every setting is a flag with an environment
//! variable fallback, documented by `--help`, and validated before anything starts. The
//! agent's own settings are `STONEFLY_AGENT_*`; logging shares `STONEFLY_LOG` and
//! `STONEFLY_LOG_FORMAT` with the other binaries.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use clap::{Args, Parser, ValueEnum};
use ipnet::IpNet;
use secrecy::SecretString;
use stonefly_agent_core::control::AgentToken;
use stonefly_infra_http::{AddressPolicy, Nat64Prefix};
use stonefly_telemetry::{LogConfig, LogFormat};
use url::{Host, Url};

#[derive(Debug, Parser)]
#[command(
    name = "stonefly-agent",
    version = crate::VERSION,
    about = "Stonefly probe agent: probes the live streams the control plane assigns it",
    long_about = "Stonefly probe agent: probes the live streams the control plane assigns it \
                  and reports what it sees.\n\n\
                  It registers with the control plane's agent listener, long polls for its \
                  assignments (each poll is its heartbeat), reads each assigned stream like a \
                  careful player and uploads the observations. Every stream request goes through \
                  the outbound fetch policy (ADR 0016).\n\n\
                  Operations: GET /livez, /readyz and /metrics on the operations address."
)]
pub(crate) struct Cli {
    #[command(flatten)]
    pub(crate) log: LogArgs,

    /// The control plane's agent listener, for example `http://stonefly-agent-api:8081`. Keep
    /// it on the cluster network: assignments carry opened credentials.
    #[arg(long, env = "STONEFLY_AGENT_CONTROL_PLANE_URL", value_parser = parse_control_plane_url)]
    pub(crate) control_plane_url: Url,

    /// File holding the agent token (`sfa_` and 64 hexadecimal characters, as
    /// `stonefly-server agent-token create` prints it). Preferred: a mounted secret.
    #[arg(long, env = "STONEFLY_AGENT_TOKEN_FILE", conflicts_with = "token")]
    pub(crate) token_file: Option<PathBuf>,

    /// The agent token itself, when no file holds it. Never logged. Prefer the environment
    /// variable or the file: a flag shows in the process list.
    #[arg(long, env = "STONEFLY_AGENT_TOKEN", hide_env_values = true, value_parser = parse_secret)]
    pub(crate) token: Option<SecretString>,

    /// The name the console shows for this agent. Defaults to the host name (`HOSTNAME`, the pod
    /// name in Kubernetes).
    #[arg(long, env = "STONEFLY_AGENT_NAME")]
    pub(crate) name: Option<String>,

    /// Address for /livez, /readyz and /metrics. Keep it off any public network.
    #[arg(
        long,
        env = "STONEFLY_AGENT_OPS_LISTEN",
        default_value = "0.0.0.0:9090"
    )]
    pub(crate) ops_listen: SocketAddr,

    /// Longest a control-plane call other than the assignments poll may take.
    #[arg(long, env = "STONEFLY_AGENT_REQUEST_TIMEOUT", default_value = "10s", value_parser = parse_duration)]
    pub(crate) request_timeout: Duration,

    /// Longest an assignments poll may take. Unset, the agent derives it from the liveness
    /// timeout the control plane states at registration: the server holds a poll at most that
    /// less 5 s, and the agent allows 10 s more (20 s for the default 15 s). A value leaving
    /// under 2 s past the server's longest hold is replaced by the derived one, with a warning.
    #[arg(long, env = "STONEFLY_AGENT_POLL_TIMEOUT", value_parser = parse_duration)]
    pub(crate) poll_timeout: Option<Duration>,

    /// Networks the fetch policy admits although its rules refuse them, comma-separated CIDRs.
    /// Only for a fake origin in kind or CI, as a /32 of its own address; empty in production.
    #[arg(long, env = "STONEFLY_AGENT_FETCH_ALLOW_CIDR", value_delimiter = ',', value_parser = parse_cidr_or_empty)]
    pub(crate) fetch_allow_cidr: Vec<Option<IpNet>>,

    /// Networks the fetch policy refuses although its rules admit them, comma-separated CIDRs:
    /// internal addresses that are globally routable, such as the cluster's IPv6 pod and
    /// Service ranges and its own public addresses. Deny wins over allow.
    #[arg(long, env = "STONEFLY_AGENT_FETCH_DENY_CIDR", value_delimiter = ',', value_parser = parse_cidr_or_empty)]
    pub(crate) fetch_deny_cidr: Vec<Option<IpNet>>,

    /// NAT64 prefixes the agent's resolver synthesizes under, other than the well-known
    /// 64:ff9b::/96, comma-separated: addresses under them are judged by the IPv4 address
    /// they embed.
    #[arg(long, env = "STONEFLY_AGENT_FETCH_NAT64_PREFIX", value_delimiter = ',', value_parser = parse_cidr_or_empty)]
    pub(crate) fetch_nat64_prefix: Vec<Option<IpNet>>,

    /// The most observations held while the control plane cannot take them; past it the oldest
    /// are dropped and counted. Observations older than 5 minutes are dropped anyway: ingestion
    /// refuses them. Those that have waited 10 s are held compressed. The default holds 5
    /// minutes of the worst case, 300 busy endpoints at 1,250 a second (375,000 observations),
    /// in about 50 MiB of buffer and 83 to 94 MiB more resident memory on Linux with glibc, on
    /// 4 to 16 CPUs.
    #[arg(long, env = "STONEFLY_AGENT_UPLOAD_BUFFER", default_value_t = 400_000,
          value_parser = clap::value_parser!(u32).range(1_000..=10_000_000))]
    pub(crate) upload_buffer: u32,

    /// The most bytes of observations held while the control plane cannot take them, as they
    /// are held: the JSON of those still plain, the compressed blocks of the rest. Past it the
    /// oldest are dropped and counted. An observation is about 1 KB of JSON and 100 to 170 B
    /// compressed, so the default binds only when observations are several times larger than
    /// that; 5 minutes of the worst case is 50 to 75 MiB.
    #[arg(long, env = "STONEFLY_AGENT_UPLOAD_BUFFER_BYTES", default_value_t = 128 * 1024 * 1024,
          value_parser = clap::value_parser!(u64).range(16 * 1024 * 1024..=4 * 1024 * 1024 * 1024))]
    pub(crate) upload_buffer_bytes: u64,

    /// The most renditions of one ladder the agent reads, in ladder order. A ladder that lists
    /// more is probed as far as this and its endpoint reads degraded, saying how many were
    /// left out. Real ladders list about 30 at most; raise it only for one that lists more.
    #[arg(long, env = "STONEFLY_AGENT_MAX_RENDITIONS", default_value_t = 64,
          value_parser = clap::value_parser!(u32).range(8..=256))]
    pub(crate) max_renditions: u32,

    /// Playlist fetches the agent runs at once, its sessions and probe tests together; more
    /// wait their turn. Bounds the memory playlist bodies take (each up to 5 MiB) and the
    /// requests open on stream hosts. Raise it for an agent probing over about a thousand
    /// playlists.
    #[arg(long, env = "STONEFLY_AGENT_PLAYLIST_FETCHES_AT_ONCE", default_value_t = 256,
          value_parser = clap::value_parser!(u32).range(16..=4096))]
    pub(crate) playlist_fetches_at_once: u32,

    /// Probe tests (the console's Test button) run at once; more wait their turn.
    #[arg(long, env = "STONEFLY_AGENT_PROBE_TESTS_AT_ONCE", default_value_t = 4,
          value_parser = clap::value_parser!(u32).range(1..=64))]
    pub(crate) probe_tests_at_once: u32,

    /// After a shutdown signal, how long the agent may take to stop its sessions, send the
    /// observations it holds and deregister (so its streams move to other agents at once). The
    /// last 3 s are kept for deregistration; the earlier stages are cut short to leave them. A
    /// stop still running 2 s after the grace is cut short and logged, and the process exits as
    /// failed: give the process at least this plus 2 s before it is killed.
    #[arg(long, env = "STONEFLY_AGENT_SHUTDOWN_GRACE", default_value = "10s", value_parser = parse_duration)]
    pub(crate) shutdown_grace: Duration,
}

impl Cli {
    /// Cross-field rules clap cannot express, all reported at once.
    pub(crate) fn validate(&self) -> Result<(), String> {
        let mut problems = Vec::new();
        if self.token_file.is_none() && self.token.is_none() {
            problems.push(
                "the agent token is missing: set STONEFLY_AGENT_TOKEN_FILE (or STONEFLY_AGENT_TOKEN)"
                    .to_owned(),
            );
        }
        if let Err(error) = self.address_policy() {
            problems.push(format!("{error:#}"));
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    /// The token, from the file or the variable. Errors name the file, never the value.
    pub(crate) fn agent_token(&self) -> anyhow::Result<AgentToken> {
        let raw = match (&self.token_file, &self.token) {
            (Some(path), _) => {
                SecretString::from(std::fs::read_to_string(path).with_context(|| {
                    format!("cannot read the agent token file {}", path.display())
                })?)
            }
            (None, Some(token)) => token.clone(),
            (None, None) => anyhow::bail!("the agent token is missing"),
        };
        AgentToken::parse(&raw).map_err(anyhow::Error::from)
    }

    /// The agent's name: the flag, else the host name, else `stonefly-agent`.
    pub(crate) fn agent_name(&self) -> String {
        self.name
            .clone()
            .or_else(|| std::env::var("HOSTNAME").ok())
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "stonefly-agent".to_owned())
    }

    /// The outbound fetch policy (ADR 0016) with the configured lists.
    pub(crate) fn address_policy(&self) -> anyhow::Result<AddressPolicy> {
        let mut prefixes = Vec::new();
        for network in self.fetch_nat64_prefix.iter().flatten() {
            let IpNet::V6(network) = network else {
                anyhow::bail!("STONEFLY_AGENT_FETCH_NAT64_PREFIX: {network} is not an IPv6 prefix");
            };
            prefixes.push(
                Nat64Prefix::new(*network)
                    .with_context(|| format!("STONEFLY_AGENT_FETCH_NAT64_PREFIX: {network}"))?,
            );
        }
        Ok(AddressPolicy::new()
            .allow(self.fetch_allow_cidr.iter().flatten().copied())
            .deny(self.fetch_deny_cidr.iter().flatten().copied())
            .nat64(prefixes))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum LogFormatArg {
    Json,
    Pretty,
}

#[derive(Debug, Args)]
pub(crate) struct LogArgs {
    /// Log output format.
    #[arg(long, env = "STONEFLY_LOG_FORMAT", value_enum, default_value_t = LogFormatArg::Json)]
    pub(crate) log_format: LogFormatArg,

    /// Log filter, for example `info` or `info,stonefly_agent_core=debug`.
    #[arg(long, env = "STONEFLY_LOG", default_value = "info")]
    pub(crate) log_filter: String,
}

impl LogArgs {
    pub(crate) fn to_config(&self) -> LogConfig {
        LogConfig {
            format: match self.log_format {
                LogFormatArg::Json => LogFormat::Json,
                LogFormatArg::Pretty => LogFormat::Pretty,
            },
            filter: self.log_filter.clone(),
        }
    }
}

/// Accepts jiff's friendly format (`500ms`, `5s`) and ISO 8601 (`PT5S`). Zero is refused: no
/// timeout or grace period is safe at zero.
fn parse_duration(raw: &str) -> Result<Duration, String> {
    let signed: jiff::SignedDuration = raw
        .parse()
        .map_err(|err| format!("{err} (examples: 500ms, 5s, 2m 30s)"))?;
    let duration = Duration::try_from(signed).map_err(|_| "must not be negative".to_owned())?;
    if duration.is_zero() {
        return Err("must be greater than zero".to_owned());
    }
    Ok(duration)
}

fn parse_secret(raw: &str) -> Result<SecretString, String> {
    if raw.trim().is_empty() {
        return Err("must not be empty".to_owned());
    }
    Ok(SecretString::from(raw))
}

/// A CIDR, or nothing for an empty entry: deployment templates often render an unused list as
/// an empty variable.
fn parse_cidr_or_empty(raw: &str) -> Result<Option<IpNet>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    raw.parse::<IpNet>()
        .map(Some)
        .map_err(|_| format!("{raw:?} is not a CIDR such as 192.0.2.10/32 or 2001:db8::/32"))
}

fn parse_control_plane_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|err| format!("{err}"))?;
    let usable = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none();
    if !usable {
        return Err("must be an http or https URL with a host, and no user or query".to_owned());
    }
    Ok(url)
}

/// A warning when the control plane is reached over plain http across a network: the agent
/// token, the assignments with their opened credentials and every report would cross it in
/// clear. Plain http stays quiet on this host (development, tests) and to a cluster Service
/// name (one label, or under `.svc`), which ADR 0013 accepts inside the cluster behind its
/// NetworkPolicy until the agent path gets TLS (Phase 7). The agent cannot tell kind from
/// another cluster, so the Service name is what it goes by.
pub(crate) fn plain_http_warning(url: &Url) -> Option<String> {
    if url.scheme() != "http" {
        return None;
    }
    let on_this_host = match url.host()? {
        Host::Domain(name) => name.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(address) => address.is_loopback(),
        Host::Ipv6(address) => address.is_loopback(),
    };
    let service = match url.host()? {
        Host::Domain(name) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            !name.contains('.') || name.ends_with(".svc") || name.ends_with(".svc.cluster.local")
        }
        Host::Ipv4(_) | Host::Ipv6(_) => false,
    };
    if on_this_host || service {
        return None;
    }
    Some(format!(
        "the control plane is reached over plain http at {}: the agent token, the opened \
         credentials of every assignment and every report cross the network in clear. Use \
         https, or a cluster Service name behind the agent listener's NetworkPolicy (ADR 0013)",
        url.host_str().unwrap_or_default()
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use clap::CommandFactory;
    use secrecy::ExposeSecret;

    use super::*;

    // Split so a secret scanner looking for agent tokens never matches a test literal.
    const TOKEN: &str = concat!(
        "sfa_",
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    );

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let mut argv = vec!["stonefly-agent", "--control-plane-url", "http://api:8081"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv)
    }

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn defaults_are_plan_4_2s() {
        let cli = parse(&["--token", TOKEN]).unwrap();
        assert_eq!(cli.ops_listen, "0.0.0.0:9090".parse().unwrap());
        assert_eq!(cli.request_timeout, Duration::from_secs(10));
        assert_eq!(cli.poll_timeout, None, "derived from the registration");
        assert_eq!(cli.upload_buffer, 400_000);
        assert_eq!(cli.upload_buffer_bytes, 128 * 1024 * 1024);
        assert_eq!(cli.probe_tests_at_once, 4);
        assert_eq!(cli.max_renditions, 64);
        assert_eq!(cli.playlist_fetches_at_once, 256);
        assert_eq!(cli.shutdown_grace, Duration::from_secs(10));
        assert_eq!(cli.validate(), Ok(()));
        let policy = cli.address_policy().unwrap();
        assert!(policy.allowed().is_empty() && policy.denied().is_empty());
        assert!(cli.agent_token().is_ok());
        assert_eq!(cli.log.to_config().filter, "info");
    }

    #[test]
    fn a_missing_or_malformed_token_is_refused_without_quoting_it() {
        let cli = parse(&[]).unwrap();
        assert!(
            cli.validate()
                .unwrap_err()
                .contains("STONEFLY_AGENT_TOKEN_FILE")
        );
        let cli = parse(&["--token", "sfa_not-a-real-token"]).unwrap();
        let error = format!("{:#}", cli.agent_token().unwrap_err());
        assert!(!error.contains("not-a-real-token"), "{error}");
        assert!(parse(&["--token", " "]).is_err());
        assert!(parse(&["--token", TOKEN, "--token-file", "/run/token"]).is_err());
        let cli = parse(&["--token-file", "/nonexistent/stonefly-token"]).unwrap();
        let error = format!("{:#}", cli.agent_token().unwrap_err());
        assert!(error.contains("/nonexistent/stonefly-token"), "{error}");
    }

    #[test]
    fn a_token_file_ending_in_a_newline_is_read() {
        let dir =
            std::env::temp_dir().join(format!("stonefly-agent-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token");
        std::fs::write(&path, format!("{TOKEN}\n")).unwrap();
        let cli = parse(&["--token-file", path.to_str().unwrap()]).unwrap();
        assert!(cli.agent_token().is_ok());
        std::fs::remove_file(&path).unwrap();
        let secret = SecretString::from(TOKEN);
        assert_eq!(secret.expose_secret(), TOKEN);
    }

    #[test]
    fn the_fetch_lists_take_cidrs_and_skip_empty_entries() {
        let cli = parse(&[
            "--token",
            TOKEN,
            "--fetch-allow-cidr",
            "192.0.2.10/32,",
            "--fetch-deny-cidr",
            " ,2001:db8:1::/48",
            "--fetch-nat64-prefix",
            "64:ff9b:1::/48",
        ])
        .unwrap();
        let policy = cli.address_policy().unwrap();
        assert_eq!(policy.allowed().len(), 1);
        assert_eq!(policy.denied().len(), 1);
        assert_eq!(policy.nat64_prefixes().len(), 1);
        assert!(parse(&["--fetch-allow-cidr", "not-a-cidr"]).is_err());

        let cli = parse(&["--token", TOKEN, "--fetch-nat64-prefix", "192.0.2.0/24"]).unwrap();
        assert!(cli.validate().unwrap_err().contains("not an IPv6 prefix"));
        let cli = parse(&["--token", TOKEN, "--fetch-nat64-prefix", "fe80::/64"]).unwrap();
        assert!(cli.validate().unwrap_err().contains("NAT64"));
    }

    #[test]
    fn settings_that_cannot_work_are_refused() {
        // Any positive poll timeout parses: whether it is long enough depends on the liveness
        // timeout the server states, checked at registration.
        let cli = parse(&["--token", TOKEN, "--poll-timeout", "12s"]).unwrap();
        assert_eq!(cli.poll_timeout, Some(Duration::from_secs(12)));
        assert_eq!(cli.validate(), Ok(()));
        assert!(parse(&["--poll-timeout", "0s"]).is_err());
        assert!(parse(&["--request-timeout", "0s"]).is_err());
        assert!(parse(&["--request-timeout", "-5s"]).is_err());
        assert!(parse(&["--request-timeout", "soon"]).is_err());
        assert!(parse(&["--upload-buffer", "10"]).is_err());
        assert!(parse(&["--upload-buffer-bytes", "1000"]).is_err());
        assert!(parse(&["--max-renditions", "4"]).is_err());
        assert!(parse(&["--max-renditions", "1000"]).is_err());
        assert!(parse(&["--playlist-fetches-at-once", "8"]).is_err());
        for url in [
            "ftp://api:8081",
            "http://user:pass@api:8081",
            "http://api:8081/?x=1",
            "not a url",
        ] {
            assert!(
                Cli::try_parse_from(["stonefly-agent", "--control-plane-url", url]).is_err(),
                "{url}"
            );
        }
    }

    #[test]
    fn the_name_defaults_to_the_host() {
        let cli = parse(&["--token", TOKEN, "--name", " probe-eu-1 "]).unwrap();
        assert_eq!(cli.agent_name(), "probe-eu-1");
        let cli = parse(&["--token", TOKEN]).unwrap();
        assert!(!cli.agent_name().is_empty());
    }

    #[test]
    fn plain_http_is_warned_about_unless_it_stays_on_the_cluster_or_the_host() {
        let warning = |raw: &str| plain_http_warning(&Url::parse(raw).unwrap());
        // On the cluster network behind its NetworkPolicy (ADR 0013), or on this host.
        for quiet in [
            "https://control.example.com",
            "http://stonefly-agent-api:8081",
            "http://stonefly-agent-api.stonefly.svc:8081",
            "http://stonefly-agent-api.stonefly.svc.cluster.local:8081",
            "http://127.0.0.1:8081",
            "http://[::1]:8081",
            "http://localhost:8081",
        ] {
            assert_eq!(warning(quiet), None, "{quiet}");
        }
        // Anywhere else the token and the opened credentials would cross a network in clear.
        for loud in [
            "http://control.example.com:8081",
            "http://192.0.2.10:8081",
            "http://[2001:db8::1]:8081",
        ] {
            let text = warning(loud).unwrap_or_default();
            assert!(text.contains("in clear"), "{loud}: {text}");
            assert!(text.contains("https"), "{loud}: {text}");
        }
    }
}
