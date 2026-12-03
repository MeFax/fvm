//! The `fvm` command line interface.

mod cli;
mod client;
mod commands;
mod config;
mod dockerfile;
mod embedded;
mod error;
mod output;
mod plugin;
mod session;
mod sources;

use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::cli::{Cli, Command, DaemonCommand};
use crate::error::CliError;

fn main() -> ExitCode {
    let cli = Cli::parse();
    // External commands replace this process before anything else starts.
    let command = match cli.command {
        Command::External(args) => {
            return plugin::run(args, cli.json, cli.verbose).unwrap_or_else(report);
        }
        // The broker runs its own runtime, possibly under the service manager.
        #[cfg(windows)]
        Command::Broker(args) => return commands::broker(args),
        command => command,
    };
    #[cfg(windows)]
    commands::remove_replaced_exe();
    // The daemon logs its lifecycle by default; commands stay quiet.
    let is_daemon = matches!(command, Command::Daemon(DaemonCommand::Run));
    init_tracing(cli.verbose, is_daemon);

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => return report(CliError::Runtime(err)),
    };
    let result = runtime.block_on(commands::dispatch(command, cli.json));
    // A read on stdin may still be pending in a blocking thread; a normal
    // shutdown would wait for the user to press a key.
    runtime.shutdown_background();

    result.unwrap_or_else(report)
}

fn report(err: CliError) -> ExitCode {
    let code = err.exit_code();
    eprintln!("{:?}", miette::Report::new(err));
    code
}

fn init_tracing(verbose: u8, is_daemon: bool) {
    let default = match (verbose, is_daemon) {
        (0, false) => "warn",
        (0, true) | (1, _) => "info",
        (2, _) => "debug",
        _ => "trace",
    };
    let filter = EnvFilter::try_from_env(fvm_core::brand::env_var("LOG"))
        .unwrap_or_else(|_| EnvFilter::new(default));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(!is_daemon)
        .with_target(false)
        .init();
}
