//! `deceneo-dashboard`: reads the options, serves the page and stops when
//! systemd asks. Or it sets the password of the page.

use std::io::Write;
use std::process::ExitCode;

use anyhow::Context;
use deceneo_dashboard::cli::{Arguments, Task};
use deceneo_dashboard::{Dashboard, password};
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing::level_filters::LevelFilter;

fn main() -> ExitCode {
    match Task::parse() {
        Task::Serve(arguments) => serve(&arguments),
        Task::SetPassword { file, stdin } => match password::set(&file, stdin) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                // Read by whoever is at the terminal, not by a log. `eprintln!`
                // would panic if it cannot write.
                let _ = writeln!(std::io::stderr(), "error: {error:#}");
                ExitCode::FAILURE
            }
        },
    }
}

fn serve(arguments: &Arguments) -> ExitCode {
    tracing_subscriber::fmt()
        .json()
        .with_max_level(LevelFilter::INFO)
        .with_writer(std::io::stderr)
        .init();
    match start(arguments) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = format!("{error:#}"), "the dashboard cannot go on");
            ExitCode::FAILURE
        }
    }
}

fn start(arguments: &Arguments) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("cannot start the runtime")?;
    runtime.block_on(async {
        let shutdown = stop_on_signal()?;
        Dashboard::start(arguments).await?.run(shutdown).await
    })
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
