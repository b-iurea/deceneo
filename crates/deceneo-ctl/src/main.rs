//! `deceneo-ctl`: see the library.

use std::io::Write;
use std::process::ExitCode;

use clap::Parser;
use deceneo_ctl::cli::Arguments;

fn main() -> ExitCode {
    let arguments = Arguments::parse();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let result = match runtime {
        Ok(runtime) => runtime.block_on(deceneo_ctl::run(arguments, &mut std::io::stdout().lock())),
        Err(error) => Err(anyhow::Error::new(error).into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            // `eprintln!` would panic if it cannot write, and the exit code
            // would be lost with the message.
            let _ = writeln!(std::io::stderr(), "error: {failure}");
            ExitCode::from(failure.exit_code())
        }
    }
}
