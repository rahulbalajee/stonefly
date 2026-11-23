//! Command-line and environment configuration. Every setting is a flag with an environment
//! variable fallback, documented by `--help`, and validated before anything starts.

use std::net::SocketAddr;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use secrecy::SecretString;
use stonefly_api::Environment;
use stonefly_application::identity::ProvisionUser;
use stonefly_domain::identity::{DisplayName, Email, Role, TenantName, TenantSlug};
use stonefly_infra_postgres::DbConfig;
use stonefly_telemetry::{LogConfig, LogFormat};

#[derive(Debug, Parser)]
#[command(name = "stonefly-server", version = crate::VERSION, about = "Stonefly control plane")]
pub(crate) struct Cli {
    #[command(flatten)]
    pub(crate) log: LogArgs,

    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Serve the public API and the internal operations endpoints.
    Api(Box<ApiArgs>),
    /// Apply pending database migrations, then exit.
    Migrate(MigrateArgs),
    /// Print the OpenAPI document to stdout, then exit.
    Openapi,
}

impl Command {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Api(_) => "api",
            Self::Migrate(_) => "migrate",
            Self::Openapi => "openapi",
        }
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
    #[arg(long, env = "STONEFLY_LOG_FORMAT", value_enum, default_value_t = LogFormatArg::Json, global = true)]
    pub(crate) log_format: LogFormatArg,

    /// Log filter, for example `info` or `info,stonefly_api=debug`.
    #[arg(
        long,
        env = "STONEFLY_LOG",
        default_value = "info,sqlx=warn",
        global = true
    )]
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

/// Accepts jiff's friendly format (`500ms`, `5s`, `2m 30s`) and ISO 8601 (`PT5S`).
///
/// Every duration setting is a timeout or a grace period, and zero is never a safe value for
/// one: a zero request timeout fails every request, and PostgreSQL reads a zero
/// `statement_timeout` as "no limit at all". So zero is rejected along with negatives.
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

#[derive(Debug, Args)]
pub(crate) struct DatabaseArgs {
    /// PostgreSQL connection URL. Treated as a secret: never logged.
    #[arg(long, env = "DATABASE_URL", hide_env_values = true, value_parser = parse_secret)]
    pub(crate) database_url: SecretString,

    /// Maximum connections this process opens.
    #[arg(long, env = "STONEFLY_DB_MAX_CONNECTIONS", default_value_t = 10,
          value_parser = clap::value_parser!(u32).range(1..=500))]
    pub(crate) db_max_connections: u32,

    /// How long a request waits for a free connection.
    #[arg(long, env = "STONEFLY_DB_ACQUIRE_TIMEOUT", default_value = "5s", value_parser = parse_duration)]
    pub(crate) db_acquire_timeout: Duration,

    /// Server-side limit on any single SQL statement.
    #[arg(long, env = "STONEFLY_DB_STATEMENT_TIMEOUT", default_value = "10s", value_parser = parse_duration)]
    pub(crate) db_statement_timeout: Duration,
}

impl DatabaseArgs {
    pub(crate) fn to_config(&self, application_name: &str) -> DbConfig {
        DbConfig {
            max_connections: self.db_max_connections,
            acquire_timeout: self.db_acquire_timeout,
            statement_timeout: self.db_statement_timeout,
            application_name: application_name.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum EnvironmentArg {
    /// A developer machine. Allows development authentication.
    Local,
    /// Any deployed environment, including test clusters.
    Production,
}

impl From<EnvironmentArg> for Environment {
    fn from(arg: EnvironmentArg) -> Self {
        match arg {
            EnvironmentArg::Local => Self::Local,
            EnvironmentArg::Production => Self::Production,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum AuthArg {
    /// Every request is the configured development user. Local only.
    Dev,
}

#[derive(Debug, Args)]
pub(crate) struct DevUserArgs {
    /// Email of the development user.
    #[arg(long, env = "STONEFLY_DEV_USER_EMAIL", default_value = "dev@stonefly.local",
          value_parser = |s: &str| Email::parse(s).map_err(|e| e.to_string()))]
    pub(crate) dev_user_email: Email,

    /// Display name of the development user.
    #[arg(long, env = "STONEFLY_DEV_USER_NAME", default_value = "Developer",
          value_parser = |s: &str| DisplayName::parse(s).map_err(|e| e.to_string()))]
    pub(crate) dev_user_name: DisplayName,

    /// Tenant the development user belongs to.
    #[arg(long, env = "STONEFLY_DEV_TENANT", default_value = "default",
          value_parser = |s: &str| TenantSlug::parse(s).map_err(|e| e.to_string()))]
    pub(crate) dev_tenant: TenantSlug,
}

impl DevUserArgs {
    pub(crate) fn profile(&self) -> anyhow::Result<ProvisionUser> {
        Ok(ProvisionUser {
            tenant_slug: self.dev_tenant.clone(),
            tenant_name: TenantName::parse(self.dev_tenant.as_str())?,
            email: self.dev_user_email.clone(),
            display_name: self.dev_user_name.clone(),
            role: Role::Admin,
        })
    }
}

#[derive(Debug, Args)]
pub(crate) struct ApiArgs {
    #[command(flatten)]
    pub(crate) db: DatabaseArgs,

    /// Where this process runs. Required, so no deployment picks local shortcuts by accident.
    #[arg(long, env = "STONEFLY_ENVIRONMENT", value_enum)]
    pub(crate) environment: EnvironmentArg,

    /// How callers are authenticated.
    #[arg(long, env = "STONEFLY_AUTH", value_enum)]
    pub(crate) auth: AuthArg,

    #[command(flatten)]
    pub(crate) dev_user: DevUserArgs,

    /// Address for the public API.
    #[arg(long, env = "STONEFLY_LISTEN", default_value = "0.0.0.0:8080")]
    pub(crate) listen: SocketAddr,

    /// Address for /livez, /readyz and /metrics. Keep it off the public gateway.
    #[arg(long, env = "STONEFLY_OPS_LISTEN", default_value = "0.0.0.0:9090")]
    pub(crate) ops_listen: SocketAddr,

    /// Longest a request may take before the caller gets a 503.
    #[arg(long, env = "STONEFLY_REQUEST_TIMEOUT", default_value = "30s", value_parser = parse_duration)]
    pub(crate) request_timeout: Duration,

    /// Largest accepted request body, in bytes.
    #[arg(long, env = "STONEFLY_BODY_LIMIT_BYTES", default_value_t = 1_048_576,
          value_parser = clap::value_parser!(u64).range(1024..=67_108_864))]
    pub(crate) body_limit_bytes: u64,

    /// Longest a readiness dependency check may take.
    #[arg(long, env = "STONEFLY_READINESS_TIMEOUT", default_value = "2s", value_parser = parse_duration)]
    pub(crate) readiness_timeout: Duration,

    /// After a shutdown signal, how long in-flight requests may finish before the process exits.
    #[arg(long, env = "STONEFLY_SHUTDOWN_GRACE", default_value = "25s", value_parser = parse_duration)]
    pub(crate) shutdown_grace: Duration,
}

impl ApiArgs {
    /// Cross-field rules clap cannot express. Runs before any resource is created.
    pub(crate) fn validate(&self) -> Result<(), String> {
        match (self.environment, self.auth) {
            (EnvironmentArg::Production, AuthArg::Dev) => Err(
                "STONEFLY_AUTH=dev is refused when STONEFLY_ENVIRONMENT=production: \
                 development authentication would leave the API open"
                    .to_owned(),
            ),
            (EnvironmentArg::Local, AuthArg::Dev) => Ok(()),
        }?;
        if self.listen == self.ops_listen {
            return Err(format!(
                "STONEFLY_LISTEN and STONEFLY_OPS_LISTEN must differ (both are {})",
                self.listen
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Args)]
pub(crate) struct MigrateArgs {
    #[command(flatten)]
    pub(crate) db: DatabaseArgs,

    /// How long to wait for the database to accept connections before giving up.
    #[arg(long, env = "STONEFLY_MIGRATE_WAIT", default_value = "60s", value_parser = parse_duration)]
    pub(crate) wait: Duration,
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    const DB: &str = "postgres://u:p@localhost:5432/db";

    fn api_args(extra: &[&str]) -> Result<Box<ApiArgs>, clap::Error> {
        let mut argv = vec!["stonefly-server", "api", "--database-url", DB];
        argv.extend_from_slice(extra);
        match Cli::try_parse_from(argv)?.command {
            Command::Api(args) => Ok(args),
            Command::Migrate(_) | Command::Openapi => panic!("parsed the wrong command"),
        }
    }

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn local_dev_configuration_is_valid() {
        let args = api_args(&["--environment", "local", "--auth", "dev"]).unwrap();
        assert_eq!(args.validate(), Ok(()));
        assert_eq!(args.request_timeout, Duration::from_secs(30));
    }

    #[test]
    fn dev_auth_in_production_is_refused() {
        let args = api_args(&["--environment", "production", "--auth", "dev"]).unwrap();
        let err = args.validate().unwrap_err();
        assert!(err.contains("STONEFLY_AUTH=dev is refused"), "{err}");
    }

    #[test]
    fn identical_listen_addresses_are_refused() {
        let args = api_args(&[
            "--environment",
            "local",
            "--auth",
            "dev",
            "--listen",
            "127.0.0.1:8080",
            "--ops-listen",
            "127.0.0.1:8080",
        ])
        .unwrap();
        assert!(args.validate().is_err());
    }

    #[test]
    fn malformed_values_fail_at_parse_time_with_the_flag_named() {
        let cases: [&[&str]; 4] = [
            &["--environment", "staging", "--auth", "dev"],
            &[
                "--environment",
                "local",
                "--auth",
                "dev",
                "--request-timeout",
                "soon",
            ],
            &[
                "--environment",
                "local",
                "--auth",
                "dev",
                "--dev-user-email",
                "not-an-email",
            ],
            &[
                "--environment",
                "local",
                "--auth",
                "dev",
                "--db-max-connections",
                "0",
            ],
        ];
        for case in cases {
            let err = api_args(case).unwrap_err();
            assert!(
                matches!(
                    err.kind(),
                    clap::error::ErrorKind::InvalidValue | clap::error::ErrorKind::ValueValidation
                ),
                "{case:?}: {err}"
            );
        }
    }

    #[test]
    fn every_duration_setting_rejects_zero() {
        let api_flags = [
            "--request-timeout",
            "--readiness-timeout",
            "--shutdown-grace",
            "--db-acquire-timeout",
            "--db-statement-timeout",
        ];
        for flag in api_flags {
            for zero in ["0s", "0ms", "PT0S"] {
                let err =
                    api_args(&["--environment", "local", "--auth", "dev", flag, zero]).unwrap_err();
                assert!(
                    err.to_string().contains("must be greater than zero"),
                    "{flag} {zero}: {err}"
                );
            }
        }

        let err = Cli::try_parse_from([
            "stonefly-server",
            "migrate",
            "--database-url",
            DB,
            "--wait",
            "0s",
        ])
        .unwrap_err();
        assert!(
            err.to_string().contains("must be greater than zero"),
            "{err}"
        );
    }

    #[test]
    fn durations_accept_the_documented_formats() {
        let args = api_args(&[
            "--environment",
            "local",
            "--auth",
            "dev",
            "--request-timeout",
            "2m 30s",
            "--readiness-timeout",
            "500ms",
            "--db-statement-timeout",
            "PT5S",
        ])
        .unwrap();
        assert_eq!(args.request_timeout, Duration::from_secs(150));
        assert_eq!(args.readiness_timeout, Duration::from_millis(500));
        assert_eq!(args.db.db_statement_timeout, Duration::from_secs(5));
    }
}
