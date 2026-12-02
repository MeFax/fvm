//! `fvm exec` and `fvm shell`: commands in a running VM.

use std::collections::HashMap;
use std::process::ExitCode;

use fvm_proto::daemon::v1::VmRef;

use crate::cli::{ExecArgs, ExecOptionsArgs, ShellArgs};
use crate::client;
use crate::commands::connect;
use crate::error::CliError;
use crate::session::{self, ExecOptions};

pub(crate) async fn exec(args: ExecArgs) -> Result<ExitCode, CliError> {
    let options = exec_options(&args.exec, args.command)?;
    run_in(&args.vm, options).await
}

pub(crate) async fn shell(args: ShellArgs) -> Result<ExitCode, CliError> {
    let options = ExecOptions {
        tty: fvm_term::is_interactive(),
        user: args.user,
        ..exec_options(&ExecOptionsArgs::default(), Vec::new())?
    };
    run_in(&args.vm, options).await
}

async fn run_in(vm: &str, options: ExecOptions) -> Result<ExitCode, CliError> {
    let mut daemon = connect().await?;
    let vm = daemon
        .get_vm(VmRef { vm: vm.to_owned() })
        .await
        .map_err(CliError::daemon("find the VM"))?
        .into_inner();
    let mut agent = client::agent(&vm).await?;
    session::exec(&mut agent, options)
        .await
        .map(session::GuestExit::exit_code)
}

/// Builds exec options: terminal choice, environment, working directory.
pub(crate) fn exec_options(
    args: &ExecOptionsArgs,
    argv: Vec<String>,
) -> Result<ExecOptions, CliError> {
    let tty = !args.no_tty && (args.tty || fvm_term::is_interactive());
    let mut env = HashMap::new();
    if tty {
        // Let programs in the guest use what this terminal supports.
        for var in ["TERM", "COLORTERM"] {
            if let Ok(value) = std::env::var(var) {
                env.insert(var.to_owned(), value);
            }
        }
    }
    for entry in &args.env {
        let (key, value) = match entry.split_once('=') {
            Some((key, value)) => (key.to_owned(), value.to_owned()),
            None => {
                let value =
                    std::env::var(entry).map_err(|_| CliError::InvalidEnv(entry.clone()))?;
                (entry.clone(), value)
            }
        };
        if key.is_empty() {
            return Err(CliError::InvalidEnv(entry.clone()));
        }
        env.insert(key, value);
    }
    Ok(ExecOptions {
        argv,
        env,
        cwd: args.workdir.clone(),
        user: args.user.clone(),
        tty,
    })
}
