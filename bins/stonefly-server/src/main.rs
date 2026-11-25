//! `stonefly-server`: the control plane binary. This file is the composition root: it parses
//! configuration, installs telemetry and wires adapters into services. No business logic.

mod agent_token;
mod api;
mod config;
mod engine;
mod migrate;

use std::io::Write;
use std::process::ExitCode;

use clap::Parser;

use crate::config::{Cli, Command};

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Source revision the binary was built from. The container build sets it; local builds say
/// `dev`.
pub(crate) const REVISION: &str = match option_env!("STONEFLY_BUILD_REVISION") {
    Some(revision) => revision,
    None => "dev",
};

fn main() -> ExitCode {
    let cli = Cli::parse();

    if let Err(err) = stonefly_telemetry::init_logging(&cli.log.to_config()) {
        // Logging is not up yet, so stderr is the only channel left.
        let _ = writeln!(std::io::stderr(), "stonefly-server: {err}");
        return ExitCode::from(2);
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(error = %err, "cannot start the async runtime");
            return ExitCode::FAILURE;
        }
    };

    let command = cli.command.name();
    match runtime.block_on(run(cli.command)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(command, error = format!("{err:#}"), "exiting with an error");
            ExitCode::FAILURE
        }
    }
}

async fn run(command: Command) -> anyhow::Result<()> {
    match command {
        Command::Api(args) => {
            log_start("api");
            api::run(*args).await
        }
        Command::Engine(args) => {
            log_start("engine");
            engine::run(*args).await
        }
        Command::AgentToken(args) => agent_token::run(*args).await,
        Command::Migrate(args) => {
            log_start("migrate");
            migrate::run(args).await
        }
        Command::Openapi => print_openapi(),
    }
}

fn log_start(command: &'static str) {
    tracing::info!(
        service = "stonefly-server",
        version = VERSION,
        revision = REVISION,
        command,
        "starting"
    );
}

fn print_openapi() -> anyhow::Result<()> {
    let spec = stonefly_api::openapi().to_pretty_json()?;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(spec.as_bytes())?;
    stdout.write_all(b"\n")?;
    Ok(())
}
