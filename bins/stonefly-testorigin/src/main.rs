//! `stonefly-testorigin`: a synthetic live HLS origin with fault injection, for tests, kind,
//! demos and the soak test. This file is the composition root: it parses configuration,
//! installs telemetry, and hands the clock and a segment source to the origin library in
//! `stonefly-testkit`. No logic of its own.

mod config;

use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use stonefly_application::system::SystemClock;
use stonefly_testkit::origin::{
    MediaDirectory, Origin, OriginConfig, SegmentSource, SyntheticSegments, serve,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::config::{Cli, Segments};

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Source revision the binary was built from. The container build sets it; local builds say
/// `dev`.
const REVISION: &str = match option_env!("STONEFLY_BUILD_REVISION") {
    Some(revision) => revision,
    None => "dev",
};

fn main() -> ExitCode {
    let cli = Cli::parse();

    if let Err(err) = stonefly_telemetry::init_logging(&cli.log.to_config()) {
        // Logging is not up yet, so stderr is the only channel left.
        let _ = writeln!(std::io::stderr(), "stonefly-testorigin: {err}");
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

    match runtime.block_on(run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = format!("{err:#}"), "exiting with an error");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    tracing::info!(
        service = "stonefly-testorigin",
        version = VERSION,
        revision = REVISION,
        "starting"
    );
    cli.validate().map_err(anyhow::Error::msg)?;

    let config = match &cli.config {
        Some(path) => OriginConfig::from_file(path)?,
        None => OriginConfig::builtin().context("the built-in configuration is invalid")?,
    };
    let choice = cli.segment_source().map_err(anyhow::Error::msg)?;
    let media_dir = match &choice {
        Segments::Media(directory) => directory.display().to_string(),
        Segments::Synthetic => "none".to_owned(),
    };
    let segments: Arc<dyn SegmentSource> = match choice {
        Segments::Media(directory) => {
            // Reading the media is blocking file I/O, kept off the async threads.
            let media = tokio::task::spawn_blocking(move || MediaDirectory::load(&directory))
                .await
                .context("the media loading task failed")??;
            Arc::new(media)
        }
        Segments::Synthetic => {
            if let Some(directory) = &cli.media_dir {
                tracing::info!(
                    media_dir = %directory.display(),
                    "synthetic segments chosen: the media directory is not used"
                );
            }
            Arc::new(SyntheticSegments)
        }
    };
    let origin = Origin::new(config, Arc::new(SystemClock), segments)?;

    let media = TcpListener::bind(cli.listen)
        .await
        .with_context(|| format!("cannot listen on {}", cli.listen))?;
    let control = TcpListener::bind(cli.control_listen)
        .await
        .with_context(|| format!("cannot listen on {}", cli.control_listen))?;
    tracing::info!(
        listen = %media.local_addr()?,
        control_listen = %control.local_addr()?,
        streams = origin.stream_names().join(","),
        segments = origin.segment_source(),
        media_dir,
        "serving"
    );

    let shutdown = CancellationToken::new();
    tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            stonefly_telemetry::shutdown_signal().await;
            shutdown.cancel();
        }
    });
    let grace = async {
        shutdown.cancelled().await;
        tokio::time::sleep(cli.shutdown_grace).await;
    };
    tokio::select! {
        result = serve(origin, media, control, shutdown.clone()) => {
            result.context("the origin stopped with an error")?;
        }
        () = grace => tracing::warn!(
            grace = ?cli.shutdown_grace,
            "shutdown grace period expired with requests still in flight"
        ),
    }
    tracing::info!("stopped");
    Ok(())
}
