//! One module per subcommand.

mod bridge;
mod build;
mod capture;
mod config;
mod cp;
mod daemon;
mod diff;
mod exec;
mod images;
mod plugins;
mod port;
mod run;
#[cfg(windows)]
mod service;
mod setup;
mod snapshot;
mod source;
mod ssh;
mod update;
mod vm;

use std::process::ExitCode;

use fvm_core::paths::Paths;
use serde::Serialize;

use crate::cli::Command;
use crate::client;
use crate::error::CliError;
use crate::output;

pub(crate) async fn dispatch(command: Command, json: bool) -> Result<ExitCode, CliError> {
    match command {
        Command::Run(mut args) => {
            args.image = crate::sources::resolve(&args.image)?;
            run::run(args, json).await
        }
        Command::Shell(args) => exec::shell(args).await,
        Command::Exec(args) => exec::exec(args).await,
        Command::Cp(args) => cp::cp(args, json).await,
        Command::Port(args) => port::port(args, json).await,
        Command::Connect(args) => port::connect_stdio(args).await,
        Command::SshConfig(args) => ssh::ssh_config(args, json).await,
        Command::Net(crate::cli::NetCommand::Capture(args)) => capture::capture(args, json).await,
        Command::Net(crate::cli::NetCommand::Bridge(args)) => bridge::bridge(args, json),
        Command::Ls(args) => vm::list(args, json).await,
        Command::Set(args) => vm::set(args, json).await,
        Command::Snapshot(args) => snapshot::snapshot(args, json).await,
        Command::Restore(args) => snapshot::restore(args, json).await,
        Command::Fork(args) => snapshot::fork(args, json).await,
        Command::Start(args) => vm::start(args, json).await,
        Command::Stop(args) => vm::stop(args, json).await,
        Command::Rm(args) => vm::remove(args, json).await,
        Command::Diff(args) => diff::diff(args, json).await,
        Command::Logs(args) => vm::logs(args).await,
        Command::Attach(args) => vm::attach(args).await,
        Command::Events(args) => vm::events(args, json).await,
        Command::Inspect(args) => vm::inspect(args).await,
        Command::Images(args) => images::list(&args, json),
        Command::Search(args) => images::search(args, json).await,
        Command::Build(mut args) => {
            args.tag = crate::sources::resolve(&args.tag)?;
            build::build(args, json).await
        }
        Command::Push(mut args) => {
            args.image = crate::sources::resolve(&args.image)?;
            if let Some(target) = &mut args.target {
                *target = crate::sources::resolve(target)?;
            }
            build::push(args, json).await
        }
        Command::Pull(mut args) => {
            args.image = crate::sources::resolve(&args.image)?;
            images::pull(args, json).await
        }
        Command::Rmi(mut args) => {
            for image in &mut args.images {
                *image = crate::sources::resolve(image)?;
            }
            images::remove(args, json)
        }
        Command::Setup => setup::setup(json).await,
        Command::Doctor => setup::doctor(json).await,
        Command::Config(command) => config::config(command, json),
        Command::Daemon(command) => daemon::daemon(command, json).await,
        #[cfg(windows)]
        Command::Service(command) => service::service(command, json),
        // Handled in `main`, before any runtime exists.
        #[cfg(windows)]
        Command::Broker(_) => Ok(ExitCode::SUCCESS),
        Command::Source(command) => source::source(command, json),
        Command::Plugin(command) => plugins::plugin(command, json).await,
        Command::Update(args) => update::update(args, json).await,
        Command::Version => version(json),
        Command::External(args) => crate::plugin::run(args, json, 0),
    }
}

#[cfg(windows)]
pub(crate) use service::broker;

/// Deletes the executable a previous `fvm update` moved aside, once nothing
/// runs it any more (Windows cannot delete a running executable).
#[cfg(windows)]
pub(crate) fn remove_replaced_exe() {
    if let Ok(exe) = std::env::current_exe() {
        let old = update::old_copy(&exe);
        if old.exists() {
            let _ = std::fs::remove_file(old);
        }
    }
}

/// Connects to the daemon, starting it if needed.
async fn connect() -> Result<client::Daemon, CliError> {
    client::daemon(&Paths::discover()?).await
}

/// Parses `KEY=VALUE` labels.
fn parse_labels(labels: &[String]) -> Result<std::collections::HashMap<String, String>, CliError> {
    labels
        .iter()
        .map(|label| match label.split_once('=') {
            Some((key, value)) if !key.is_empty() => Ok((key.to_owned(), value.to_owned())),
            _ => Err(CliError::InvalidArgs(format!(
                "invalid label `{label}`: use KEY=VALUE"
            ))),
        })
        .collect()
}

#[derive(Serialize)]
struct VersionView {
    name: &'static str,
    version: &'static str,
    agent_protocol: u32,
    daemon_api: u32,
    arch: &'static str,
}

fn version(json: bool) -> Result<ExitCode, CliError> {
    let view = VersionView {
        name: fvm_core::brand::NAME,
        version: env!("CARGO_PKG_VERSION"),
        agent_protocol: fvm_core::agent::PROTOCOL_VERSION,
        daemon_api: fvm_daemon::API_VERSION,
        arch: std::env::consts::ARCH,
    };
    if json {
        output::json(&view)?;
    } else {
        println!(
            "{} {} (agent protocol v{}, daemon API v{}, {})",
            view.name, view.version, view.agent_protocol, view.daemon_api, view.arch
        );
    }
    Ok(ExitCode::SUCCESS)
}
