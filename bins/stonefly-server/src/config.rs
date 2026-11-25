//! Command-line and environment configuration. Every setting is a flag with an environment
//! variable fallback, documented by `--help`, and validated before anything starts.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{Args, Parser, Subcommand, ValueEnum};
use secrecy::SecretString;
use stonefly_api::{Environment, LongPoll};
use stonefly_application::identity::ProvisionUser;
use stonefly_application::ports::Cipher;
use stonefly_domain::agents::{AgentName, Region};
use stonefly_domain::identity::{DisplayName, Email, Role, TenantName, TenantSlug};
use stonefly_infra_crypto::{AesGcmCipher, LocalKey, UnconfiguredCipher};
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
    /// Serve the public API, the agent listener and the internal operations endpoints.
    Api(Box<ApiArgs>),
    /// Run the time-driven work: assignment, staleness, rollups, partitions, probe-test expiry.
    Engine(Box<EngineArgs>),
    /// Create, list or revoke the tokens probe agents authenticate with.
    AgentToken(Box<AgentTokenArgs>),
    /// Apply pending database migrations, then exit.
    Migrate(MigrateArgs),
    /// Print the OpenAPI document to stdout, then exit.
    Openapi,
}

impl Command {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Api(_) => "api",
            Self::Engine(_) => "engine",
            Self::AgentToken(_) => "agent-token",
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

/// A path that may be empty. clap's own path parser refuses an empty value; for a list, an
/// empty entry means "nothing here" and is dropped after parsing.
fn parse_path_or_empty(raw: &str) -> Result<PathBuf, String> {
    Ok(PathBuf::from(raw.trim()))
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

/// The key that encrypts auth profile credentials at rest (ADR 0014).
#[derive(Debug, Args)]
pub(crate) struct SecretsArgs {
    /// File holding the active secrets key: 64 hexadecimal characters, as written by
    /// `openssl rand -hex 32`. Required in production. A local server runs without one, but
    /// auth profiles then answer 503. Keep it apart from database backups: losing it loses every
    /// stored credential, and a copy next to a dump defeats the encryption.
    #[arg(long, env = "STONEFLY_SECRETS_KEY_FILE")]
    pub(crate) secrets_key_file: Option<PathBuf>,

    /// Earlier key files, which still open the values they sealed while a rotation re-seals
    /// them. Comma-separated in the environment variable; empty entries, and an empty variable,
    /// mean none (deployment templates often render an unused list that way).
    #[arg(
        long,
        env = "STONEFLY_SECRETS_RETIRED_KEY_FILES",
        value_delimiter = ',',
        value_parser = parse_path_or_empty
    )]
    secrets_retired_key_files: Vec<PathBuf>,
}

impl SecretsArgs {
    /// The retired key files named, without the empty entries.
    fn retired_key_files(&self) -> Vec<&Path> {
        self.secrets_retired_key_files
            .iter()
            .filter(|path| !path.as_os_str().is_empty())
            .map(PathBuf::as_path)
            .collect()
    }

    fn problems(&self, environment: EnvironmentArg) -> Vec<String> {
        let mut problems = Vec::new();
        if self.secrets_key_file.is_none() {
            match environment {
                EnvironmentArg::Production => problems.push(
                    "STONEFLY_SECRETS_KEY_FILE is required when STONEFLY_ENVIRONMENT=production: \
                     auth profile credentials are encrypted with it"
                        .to_owned(),
                ),
                EnvironmentArg::Local => {}
            }
            if !self.retired_key_files().is_empty() {
                problems.push(
                    "STONEFLY_SECRETS_RETIRED_KEY_FILES needs STONEFLY_SECRETS_KEY_FILE: retired \
                     keys only open old values while an active key seals new ones"
                        .to_owned(),
                );
            }
        }
        problems
    }

    /// Loads the keys. A file that cannot be read or is not a key stops the start, naming the
    /// file and never its contents.
    pub(crate) fn cipher(&self) -> anyhow::Result<Arc<dyn Cipher>> {
        let Some(path) = &self.secrets_key_file else {
            tracing::warn!(
                "no secrets key (STONEFLY_SECRETS_KEY_FILE): auth profiles are unavailable; \
                 `just deps-up` creates a development key"
            );
            return Ok(Arc::new(UnconfiguredCipher));
        };
        let retired = self.retired_key_files();
        let mut cipher = AesGcmCipher::new(load_key(path)?);
        for path in &retired {
            cipher = cipher.with_retired(load_key(path)?);
        }
        // Key ids are derived one-way from the key and name it without revealing it.
        tracing::info!(
            key_id = cipher.active_key_id(),
            retired_keys = retired.len(),
            "secrets key loaded"
        );
        Ok(Arc::new(cipher))
    }
}

fn load_key(path: &Path) -> anyhow::Result<LocalKey> {
    LocalKey::from_file(path)
        .with_context(|| format!("cannot load the secrets key file {}", path.display()))
}

#[derive(Debug, Args)]
pub(crate) struct ApiArgs {
    #[command(flatten)]
    pub(crate) db: DatabaseArgs,

    #[command(flatten)]
    pub(crate) secrets: SecretsArgs,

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
    #[command(flatten)]
    pub(crate) agent: AgentListenerArgs,
    #[command(flatten)]
    pub(crate) ingest: IngestArgs,
}

/// Connections ingestion leaves to everything else the API process does with the database
/// (the public API, the agents' polls and heartbeats, probe tests), however busy it is.
pub(crate) const INGEST_RESERVE: u32 = 2;

/// How ingestion shares the database pool (ADR 0015, "Ingestion's throughput").
#[derive(Debug, Args)]
pub(crate) struct IngestArgs {
    /// Database connections ingestion may hold at once, across every agent's batches: each
    /// endpoint report is one transaction on one connection. At least 2 below
    /// STONEFLY_DB_MAX_CONNECTIONS (refused otherwise), which keeps connections for the public
    /// API and the agents' polls however large a backlog is; a report that waits longer than
    /// STONEFLY_DB_ACQUIRE_TIMEOUT for one is refused with 503, and its agent sends it again.
    #[arg(long, env = "STONEFLY_INGEST_CONNECTIONS", default_value_t = 6,
          value_parser = clap::value_parser!(u32).range(1..=500))]
    pub(crate) ingest_connections: u32,
    /// Reports of one batch ingested at once, each on its own endpoint, in its own transaction.
    /// At most STONEFLY_INGEST_CONNECTIONS (refused otherwise); below it, one agent's backlog
    /// cannot take every connection from the others.
    #[arg(long, env = "STONEFLY_INGEST_BATCH_CONCURRENCY", default_value_t = 6,
          value_parser = clap::value_parser!(u32).range(1..=500))]
    pub(crate) ingest_batch_concurrency: u32,
}

impl IngestArgs {
    fn problems(&self, db: &DatabaseArgs) -> Vec<String> {
        let mut problems = Vec::new();
        if self.ingest_connections.saturating_add(INGEST_RESERVE) > db.db_max_connections {
            problems.push(format!(
                "STONEFLY_INGEST_CONNECTIONS ({}) must leave at least {INGEST_RESERVE} of \
                 STONEFLY_DB_MAX_CONNECTIONS ({}) to the public API and the agents' polls: \
                 lower it or raise the pool",
                self.ingest_connections, db.db_max_connections
            ));
        }
        if self.ingest_batch_concurrency > self.ingest_connections {
            problems.push(format!(
                "STONEFLY_INGEST_BATCH_CONCURRENCY ({}) must be at most \
                 STONEFLY_INGEST_CONNECTIONS ({})",
                self.ingest_batch_concurrency, self.ingest_connections
            ));
        }
        problems
    }
}

/// The agent listener (`/agent/v1`): probe agents only, never routed by the public gateway.
#[derive(Debug, Args)]
pub(crate) struct AgentListenerArgs {
    /// Address for the agent protocol. Keep it off the public gateway: assignments carry
    /// opened credentials.
    #[arg(long, env = "STONEFLY_AGENT_LISTEN", default_value = "0.0.0.0:8081")]
    pub(crate) agent_listen: SocketAddr,
    /// The longest an assignments poll is held when nothing changes. Only a request's arrival
    /// is a heartbeat, so the agent's next poll must arrive within the liveness timeout: the
    /// hold must be at least 5 s shorter than STONEFLY_AGENT_LIVENESS_TIMEOUT (refused
    /// otherwise). Unset, it is the liveness timeout less 5 s (10 s for the default 15 s).
    #[arg(long, env = "STONEFLY_AGENT_LONG_POLL", value_parser = parse_duration)]
    pub(crate) agent_long_poll: Option<Duration>,
    /// An agent unseen for longer is dead and its endpoints move. The engine reads the same
    /// setting; keep the two equal.
    #[arg(long, env = "STONEFLY_AGENT_LIVENESS_TIMEOUT", default_value = "15s", value_parser = parse_duration)]
    pub(crate) agent_liveness_timeout: Duration,
    /// Live agents one agent token may have at most. A registration beyond it is refused (429
    /// `too_many_agents`), so a leaked token can field only this many agents; a deployment's
    /// replicas, with restarts, sit well below the default.
    #[arg(long, env = "STONEFLY_AGENT_MAX_PER_TOKEN", default_value_t = 16,
          value_parser = clap::value_parser!(u32).range(1..=1024))]
    pub(crate) agent_max_per_token: u32,
    /// Largest accepted agent request body, in bytes: a batch of 500 observations with their
    /// request records.
    #[arg(long, env = "STONEFLY_AGENT_BODY_LIMIT_BYTES", default_value_t = 8 * 1024 * 1024,
          value_parser = clap::value_parser!(u64).range(65_536..=67_108_864))]
    pub(crate) agent_body_limit_bytes: u64,
}

impl AgentListenerArgs {
    /// How long a poll is held: as configured, or the liveness timeout less the margin.
    pub(crate) fn long_poll_hold(&self) -> Duration {
        self.agent_long_poll
            .unwrap_or_else(|| LongPoll::hold_for(self.agent_liveness_timeout))
    }
}

impl ApiArgs {
    /// Cross-field rules clap cannot express. Runs before any resource is created, and reports
    /// every problem at once so a broken deployment is fixed in one round.
    pub(crate) fn validate(&self) -> Result<(), String> {
        let mut problems = Vec::new();
        match (self.environment, self.auth) {
            (EnvironmentArg::Production, AuthArg::Dev) => problems.push(
                "STONEFLY_AUTH=dev is refused when STONEFLY_ENVIRONMENT=production: \
                 development authentication would leave the API open"
                    .to_owned(),
            ),
            (EnvironmentArg::Local, AuthArg::Dev) => {}
        }
        if self.listen == self.ops_listen {
            problems.push(format!(
                "STONEFLY_LISTEN and STONEFLY_OPS_LISTEN must differ (both are {})",
                self.listen
            ));
        }
        if self.agent.agent_listen == self.listen || self.agent.agent_listen == self.ops_listen {
            problems.push(format!(
                "STONEFLY_AGENT_LISTEN must differ from STONEFLY_LISTEN and STONEFLY_OPS_LISTEN \
                 ({} is taken)",
                self.agent.agent_listen
            ));
        }
        if let Some(hold) = self.agent.agent_long_poll {
            let timeout = self.agent.agent_liveness_timeout;
            if hold.saturating_add(LongPoll::MARGIN) > timeout {
                problems.push(format!(
                    "STONEFLY_AGENT_LONG_POLL must be at least {}s shorter than \
                     STONEFLY_AGENT_LIVENESS_TIMEOUT ({}s), so an agent's next poll arrives \
                     before it is declared dead; it is {}s",
                    LongPoll::MARGIN.as_secs(),
                    timeout.as_secs_f64(),
                    hold.as_secs_f64()
                ));
            }
        }
        if LongPoll::hold_for(self.agent.agent_liveness_timeout).is_zero() {
            problems.push(format!(
                "STONEFLY_AGENT_LIVENESS_TIMEOUT must be above {}s, the time a poll's answer and \
                 the agent's next poll may take",
                LongPoll::MARGIN.as_secs()
            ));
        }
        problems.extend(self.secrets.problems(self.environment));
        problems.extend(self.ingest.problems(&self.db));
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }
}

#[derive(Debug, Args)]
pub(crate) struct EngineArgs {
    #[command(flatten)]
    pub(crate) db: DatabaseArgs,
    /// Address for /livez, /readyz and /metrics.
    #[arg(long, env = "STONEFLY_OPS_LISTEN", default_value = "0.0.0.0:9090")]
    pub(crate) ops_listen: SocketAddr,
    /// An agent unseen for longer is dead and its endpoints move. The API reads the same
    /// setting; keep the two equal.
    #[arg(long, env = "STONEFLY_AGENT_LIVENESS_TIMEOUT", default_value = "15s", value_parser = parse_duration)]
    pub(crate) agent_liveness_timeout: Duration,
    /// Longest a readiness dependency check may take.
    #[arg(long, env = "STONEFLY_READINESS_TIMEOUT", default_value = "2s", value_parser = parse_duration)]
    pub(crate) readiness_timeout: Duration,
    /// After a shutdown signal, how long a running loop may finish its turn.
    #[arg(long, env = "STONEFLY_SHUTDOWN_GRACE", default_value = "25s", value_parser = parse_duration)]
    pub(crate) shutdown_grace: Duration,
}

#[derive(Debug, Args)]
pub(crate) struct AgentTokenArgs {
    #[command(flatten)]
    pub(crate) db: DatabaseArgs,
    #[command(subcommand)]
    pub(crate) action: AgentTokenAction,
}

fn parse_tenant(raw: &str) -> Result<TenantSlug, String> {
    TenantSlug::parse(raw).map_err(|e| e.to_string())
}

#[derive(Debug, Subcommand)]
pub(crate) enum AgentTokenAction {
    /// Create a token and print it once. Only its SHA-256 is stored: it cannot be shown again.
    ///
    /// A token is `sfa_` followed by 64 lowercase hexadecimal characters (256 random bits). The
    /// prefix lets secret scanners, such as a GitHub custom secret scanning pattern
    /// `sfa_[0-9a-f]{64}`, recognise one that leaks.
    Create {
        /// The tenant whose endpoints the token's agents probe, by slug.
        #[arg(long, value_parser = parse_tenant)]
        tenant: TenantSlug,
        /// A name for people, unique among the tenant's live tokens.
        #[arg(long, value_parser = |s: &str| AgentName::parse(s).map_err(|e| e.to_string()))]
        name: AgentName,
        /// The region every agent using the token probes from (`home`, `us-east`).
        #[arg(long, value_parser = |s: &str| Region::parse(s).map_err(|e| e.to_string()))]
        region: Region,
    },
    /// List the tenant's tokens, revoked ones included. Never prints a token.
    List {
        #[arg(long, value_parser = parse_tenant)]
        tenant: TenantSlug,
    },
    /// Revoke a token. Agents presenting it are refused from their next request on.
    Revoke {
        #[arg(long, value_parser = parse_tenant)]
        tenant: TenantSlug,
        /// The token's id, as `list` shows it.
        #[arg(long)]
        id: uuid::Uuid,
    },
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
    use secrecy::ExposeSecret;
    use stonefly_application::ports::{CipherError, SecretContext};
    use stonefly_domain::identity::TenantId;
    use stonefly_domain::monitoring::AuthProfileId;

    use super::*;

    const DB: &str = "postgres://u:p@localhost:5432/db";

    fn api_args(extra: &[&str]) -> Result<Box<ApiArgs>, clap::Error> {
        let mut argv = vec!["stonefly-server", "api", "--database-url", DB];
        argv.extend_from_slice(extra);
        match Cli::try_parse_from(argv)?.command {
            Command::Api(args) => Ok(args),
            Command::Engine(_)
            | Command::AgentToken(_)
            | Command::Migrate(_)
            | Command::Openapi => panic!("parsed the wrong command"),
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

    // --- the agent listener, the engine and agent tokens ----------------------------------

    #[test]
    fn the_agent_listener_has_its_own_port_and_limits() {
        let args = api_args(&["--environment", "local", "--auth", "dev"]).unwrap();
        assert_eq!(args.agent.agent_listen.port(), 8081);
        assert_eq!(args.agent.agent_long_poll, None);
        assert_eq!(args.agent.long_poll_hold(), Duration::from_secs(10));
        assert_eq!(args.agent.agent_liveness_timeout, Duration::from_secs(15));
        assert_eq!(args.agent.agent_body_limit_bytes, 8 * 1024 * 1024);
        assert_eq!(args.agent.agent_max_per_token, 16);
        args.validate().unwrap();

        let args = api_args(&[
            "--environment",
            "local",
            "--auth",
            "dev",
            "--agent-listen",
            "0.0.0.0:8080",
        ])
        .unwrap();
        let err = args.validate().unwrap_err();
        assert!(err.contains("STONEFLY_AGENT_LISTEN"), "{err}");
    }

    /// Only a request's arrival is a heartbeat, so a hold that leaves the agent's next poll no
    /// time to arrive before the liveness timeout would declare healthy agents dead: refused,
    /// as is a timeout too short to hold at all. The hold follows the timeout when unset.
    #[test]
    fn the_long_poll_hold_stays_below_the_liveness_timeout() {
        let with = |extra: &[&str]| {
            let mut all = vec!["--environment", "local", "--auth", "dev"];
            all.extend_from_slice(extra);
            api_args(&all).unwrap()
        };
        with(&["--agent-long-poll", "10s"]).validate().unwrap();
        let derived = with(&["--agent-liveness-timeout", "30s"]);
        derived.validate().unwrap();
        assert_eq!(derived.agent.long_poll_hold(), Duration::from_secs(25));
        for refused in [
            &["--agent-long-poll", "11s"][..],
            &["--agent-long-poll", "25s"],
            &[
                "--agent-long-poll",
                "20s",
                "--agent-liveness-timeout",
                "20s",
            ],
        ] {
            let err = with(refused).validate().unwrap_err();
            assert!(
                err.contains("STONEFLY_AGENT_LONG_POLL"),
                "{refused:?}: {err}"
            );
        }
        let err = with(&["--agent-liveness-timeout", "5s"])
            .validate()
            .unwrap_err();
        assert!(err.contains("STONEFLY_AGENT_LIVENESS_TIMEOUT"), "{err}");
    }

    #[test]
    fn the_engine_and_agent_token_commands_parse() {
        let engine = Cli::try_parse_from(["stonefly-server", "engine", "--database-url", DB])
            .unwrap()
            .command;
        let Command::Engine(engine) = engine else {
            panic!("not the engine");
        };
        assert_eq!(engine.ops_listen.port(), 9090);
        assert_eq!(engine.agent_liveness_timeout, Duration::from_secs(15));

        let create = Cli::try_parse_from([
            "stonefly-server",
            "agent-token",
            "--database-url",
            DB,
            "create",
            "--tenant",
            "default",
            "--name",
            "home agents",
            "--region",
            "home",
        ])
        .unwrap()
        .command;
        assert_eq!(create.name(), "agent-token");
        let Command::AgentToken(args) = create else {
            panic!("not agent-token");
        };
        assert!(matches!(args.action, AgentTokenAction::Create { .. }));

        // The help says what a token looks like, so an operator can recognise one.
        let mut cli = Cli::command();
        let help = cli
            .find_subcommand_mut("agent-token")
            .and_then(|tokens| tokens.find_subcommand_mut("create"))
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(help.contains("sfa_"), "{help}");

        let bad_region = Cli::try_parse_from([
            "stonefly-server",
            "agent-token",
            "--database-url",
            DB,
            "create",
            "--tenant",
            "default",
            "--name",
            "x",
            "--region",
            "Not A Region",
        ]);
        assert!(bad_region.is_err());
    }

    /// Ingestion takes at most its share of the pool, leaving the reserve to the rest of the
    /// API, and one batch never more than ingestion's share.
    #[test]
    fn ingestion_stays_below_the_pool_and_a_batch_within_ingestion() {
        let with = |extra: &[&str]| {
            let mut all = vec!["--environment", "local", "--auth", "dev"];
            all.extend_from_slice(extra);
            api_args(&all).unwrap()
        };
        let defaults = with(&[]);
        defaults.validate().unwrap();
        assert_eq!(defaults.ingest.ingest_connections, 6);
        assert_eq!(defaults.ingest.ingest_batch_concurrency, 6);
        assert!(
            defaults.ingest.ingest_connections + INGEST_RESERVE <= defaults.db.db_max_connections
        );
        with(&["--db-max-connections", "20", "--ingest-connections", "18"])
            .validate()
            .unwrap();
        let err = with(&["--db-max-connections", "20", "--ingest-connections", "19"])
            .validate()
            .unwrap_err();
        assert!(err.contains("STONEFLY_INGEST_CONNECTIONS (19)"), "{err}");
        let err = with(&[
            "--ingest-connections",
            "4",
            "--ingest-batch-concurrency",
            "5",
        ])
        .validate()
        .unwrap_err();
        assert!(
            err.contains("STONEFLY_INGEST_BATCH_CONCURRENCY (5)"),
            "{err}"
        );
        with(&[
            "--ingest-connections",
            "4",
            "--ingest-batch-concurrency",
            "4",
        ])
        .validate()
        .unwrap();
    }

    // --- the secrets key ----------------------------------------------------------------

    const KEY_A: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    const KEY_B: &str = "1f1e1d1c1b1a191817161514131211100f0e0d0c0b0a09080706050403020100";

    /// A directory of key files for one test, removed when the test ends.
    struct KeyDir(PathBuf);

    impl KeyDir {
        fn new(test: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("stonefly-server-{test}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, name: &str, contents: &str) -> String {
            let path = self.0.join(name);
            std::fs::write(&path, contents).unwrap();
            path.to_str().unwrap().to_owned()
        }
    }

    impl Drop for KeyDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn context() -> SecretContext {
        SecretContext::auth_profile(
            TenantId::from_uuid(uuid::Uuid::from_u128(1)),
            AuthProfileId::from_uuid(uuid::Uuid::from_u128(2)),
            1,
        )
    }

    #[test]
    fn production_without_a_secrets_key_is_refused() {
        let args = api_args(&["--environment", "production", "--auth", "dev"]).unwrap();

        let err = args.validate().unwrap_err();

        assert!(
            err.contains("STONEFLY_SECRETS_KEY_FILE is required"),
            "{err}"
        );
    }

    #[test]
    fn production_with_a_secrets_key_has_no_key_complaint() {
        let args = api_args(&[
            "--environment",
            "production",
            "--auth",
            "dev",
            "--secrets-key-file",
            "/run/secrets/stonefly.key",
        ])
        .unwrap();

        let err = args.validate().unwrap_err();

        assert!(!err.contains("SECRETS"), "{err}");
    }

    #[test]
    fn retired_keys_without_an_active_key_are_refused() {
        let args = api_args(&[
            "--environment",
            "local",
            "--auth",
            "dev",
            "--secrets-retired-key-files",
            "/run/secrets/old.key",
        ])
        .unwrap();

        let err = args.validate().unwrap_err();

        assert!(err.contains("STONEFLY_SECRETS_RETIRED_KEY_FILES"), "{err}");
    }

    #[tokio::test]
    async fn without_a_key_file_a_local_server_runs_without_secrets() {
        let args = api_args(&["--environment", "local", "--auth", "dev"]).unwrap();

        let cipher = args.secrets.cipher().unwrap();

        let err = cipher.seal(b"value", &context()).await.unwrap_err();
        assert!(matches!(err, CipherError::NotConfigured), "{err:?}");
    }

    #[tokio::test]
    async fn the_key_file_seals_and_a_retired_key_still_opens_old_values() {
        let dir = KeyDir::new("rotation");
        let old = dir.file("old.key", &format!("{KEY_A}\n"));
        let new = dir.file("new.key", KEY_B);
        let before = api_args(&[
            "--environment",
            "local",
            "--auth",
            "dev",
            "--secrets-key-file",
            &old,
        ])
        .unwrap()
        .secrets
        .cipher()
        .unwrap();
        let sealed = before.seal(b"value", &context()).await.unwrap();

        let after = api_args(&[
            "--environment",
            "local",
            "--auth",
            "dev",
            "--secrets-key-file",
            &new,
            "--secrets-retired-key-files",
            &old,
        ])
        .unwrap()
        .secrets
        .cipher()
        .unwrap();

        let opened = after.open(&sealed, &context()).await.unwrap();
        assert_eq!(opened.expose_secret(), b"value");
        let resealed = after.seal(b"value", &context()).await.unwrap();
        assert!(resealed.key_id.starts_with("local:"), "{}", resealed.key_id);
        assert_ne!(resealed.key_id, sealed.key_id);
    }

    #[test]
    fn a_bad_key_file_names_the_file_but_never_its_contents() {
        let dir = KeyDir::new("bad");
        let short = dir.file("short.key", "0011223344556677");
        let garbage = dir.file(
            "garbage.key",
            "this-is-not-hex-but-it-is-secret-material-0123456789",
        );
        let missing = dir.0.join("missing.key").to_str().unwrap().to_owned();

        for (path, leaked) in [
            (&short, "0011223344556677"),
            (&garbage, "secret-material"),
            (&missing, "\u{0}"),
        ] {
            let err = api_args(&[
                "--environment",
                "local",
                "--auth",
                "dev",
                "--secrets-key-file",
                path,
            ])
            .unwrap()
            .secrets
            .cipher()
            .map(|_| ())
            .unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains(path.as_str()), "{text}");
            assert!(!text.contains(leaked), "{text}");
        }
    }
}
