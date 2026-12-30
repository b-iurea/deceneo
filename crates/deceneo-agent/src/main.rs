//! `deceneo-agent`: reads the settings, starts the agent and stops it when
//! systemd asks.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use deceneo_agent::clock::Clocks;
use deceneo_agent::power::SystemdPower;
use deceneo_agent::settings::Settings;
use deceneo_agent::watchdog::Watchdog;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing::level_filters::LevelFilter;

/// The Deceneo agent of an AI node.
#[derive(Parser)]
#[command(version)]
struct Arguments {
    /// The settings of the agent.
    #[arg(long, default_value = "/etc/deceneo/agent.toml")]
    config: PathBuf,
}

/// What still blocks when the agent has stopped: a dead disk, for example.
const LEFTOVERS_LIMIT: Duration = Duration::from_secs(1);

fn main() -> ExitCode {
    let arguments = Arguments::parse();
    tracing_subscriber::fmt()
        .json()
        .with_max_level(LevelFilter::INFO)
        .with_writer(std::io::stderr)
        .init();
    match start(&arguments) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = format!("{error:#}"), "the agent cannot go on");
            ExitCode::FAILURE
        }
    }
}

fn start(arguments: &Arguments) -> anyhow::Result<()> {
    let settings = Settings::load(&arguments.config)?;
    let watchdog = Watchdog::from_env().context("cannot use NOTIFY_SOCKET")?;
    let power = Arc::new(SystemdPower::new(settings.llama_swap_unit.clone()));
    // Little to do, on a machine that has better uses for its processors.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("cannot start the runtime")?;
    let result = runtime.block_on(async {
        let shutdown = stop_on_signal()?;
        deceneo_agent::run(settings, power, Clocks::system(), watchdog, shutdown).await
    });
    runtime.shutdown_timeout(LEFTOVERS_LIMIT);
    result
}

/// Cancelled at the first SIGTERM (systemd) or SIGINT (a terminal).
fn stop_on_signal() -> anyhow::Result<CancellationToken> {
    let mut terminate = signal(SignalKind::terminate()).context("cannot wait for SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("cannot wait for SIGINT")?;
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        stop.cancel();
    });
    Ok(shutdown)
}
