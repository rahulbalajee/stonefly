//! Command-line and environment configuration. Every setting is a flag with an environment
//! variable fallback, documented by `--help`, and validated before anything listens.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser, ValueEnum};
use stonefly_telemetry::{LogConfig, LogFormat};

#[derive(Debug, Parser)]
#[command(
    name = "stonefly-testorigin",
    version = crate::VERSION,
    about = "Synthetic live HLS origin with fault injection, for tests, kind, demos and the soak test",
    long_about = "Synthetic live HLS origin with fault injection, for tests, kind, demos and the \
                  soak test.\n\n\
                  Media: GET /live/{stream}/master.m3u8, /live/{stream}/{rendition}/index.m3u8, \
                  /live/{stream}/{rendition}/{sequence}.ts, and /healthz.\n\
                  Control (its own listener): GET /control/streams, GET, POST (a JSON fault) or \
                  DELETE /control/streams/{stream}/faults, and DELETE \
                  /control/streams/{stream}/faults/{kind}.\n\n\
                  Faults live in this process's memory: run one replica."
)]
pub(crate) struct Cli {
    #[command(flatten)]
    pub(crate) log: LogArgs,

    /// Address for the media routes (playlists and segments) and /healthz.
    #[arg(
        long,
        env = "STONEFLY_TESTORIGIN_LISTEN",
        default_value = "0.0.0.0:8080"
    )]
    pub(crate) listen: SocketAddr,

    /// Address for the fault-injection control API. Loopback by default: whoever reaches it
    /// can break the stream, so exposing it is a deliberate choice (in a container, set
    /// 0.0.0.0:8081 and keep the port away from anything a probe or a player can reach).
    #[arg(
        long,
        env = "STONEFLY_TESTORIGIN_CONTROL_LISTEN",
        default_value = "127.0.0.1:8081"
    )]
    pub(crate) control_listen: SocketAddr,

    /// JSON file describing the streams. Without it, the built-in configuration: one stream,
    /// `demo`, with renditions 720p, 540p and 360p and 4 s segments.
    #[arg(long, env = "STONEFLY_TESTORIGIN_CONFIG")]
    pub(crate) config: Option<PathBuf>,

    /// Directory of rendered MPEG-TS segments, one subdirectory per rendition, served in a
    /// loop. They must have been rendered at the configured segment duration. Without it,
    /// segments are synthetic null packets of the size each rendition's bandwidth gives.
    #[arg(long, env = "STONEFLY_TESTORIGIN_MEDIA_DIR")]
    pub(crate) media_dir: Option<PathBuf>,

    /// After a shutdown signal, how long open requests (a slow segment, say) may finish.
    #[arg(long, env = "STONEFLY_TESTORIGIN_SHUTDOWN_GRACE", default_value = "5s", value_parser = parse_duration)]
    pub(crate) shutdown_grace: Duration,
}

impl Cli {
    /// Cross-field rules clap cannot express. Port 0 asks the system for a free port, so two
    /// listeners on port 0 do not clash.
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.listen == self.control_listen && self.listen.port() != 0 {
            return Err(format!(
                "STONEFLY_TESTORIGIN_LISTEN and STONEFLY_TESTORIGIN_CONTROL_LISTEN must differ \
                 (both are {})",
                self.listen
            ));
        }
        Ok(())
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

    /// Log filter, for example `info` or `info,stonefly_testkit=debug` (one line per request).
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

/// Accepts jiff's friendly format (`500ms`, `5s`) and ISO 8601 (`PT5S`). Zero is refused: a
/// zero grace would cut every request in flight at shutdown.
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

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let mut argv = vec!["stonefly-testorigin"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv)
    }

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn defaults_serve_the_builtin_stream_with_synthetic_segments() {
        let cli = parse(&[]).unwrap();
        assert_eq!(cli.listen, "0.0.0.0:8080".parse().unwrap());
        // Loopback by default: whoever reaches the control API can break the stream. The
        // chart sets 0.0.0.0 and a NetworkPolicy that admits only the test runner.
        assert_eq!(cli.control_listen, "127.0.0.1:8081".parse().unwrap());
        assert_eq!(cli.config, None);
        assert_eq!(cli.media_dir, None);
        assert_eq!(cli.shutdown_grace, Duration::from_secs(5));
        assert_eq!(cli.validate(), Ok(()));
    }

    #[test]
    fn the_two_listeners_must_differ_unless_the_system_picks_both_ports() {
        let same = parse(&[
            "--listen",
            "127.0.0.1:9000",
            "--control-listen",
            "127.0.0.1:9000",
        ])
        .unwrap();
        assert!(same.validate().unwrap_err().contains("must differ"));
        let any = parse(&["--listen", "127.0.0.1:0", "--control-listen", "127.0.0.1:0"]).unwrap();
        assert_eq!(any.validate(), Ok(()));
    }

    #[test]
    fn malformed_values_fail_at_parse_time() {
        for args in [
            &["--listen", "localhost"][..],
            &["--shutdown-grace", "0s"],
            &["--shutdown-grace", "-1s"],
            &["--shutdown-grace", "soon"],
            &["--log-format", "xml"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
        let cli = parse(&["--shutdown-grace", "PT2S"]).unwrap();
        assert_eq!(cli.shutdown_grace, Duration::from_secs(2));
    }
}
