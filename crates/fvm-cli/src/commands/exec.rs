//! `fvm exec` and `fvm shell`: commands in a running VM.

use std::collections::HashMap;
use std::process::ExitCode;

use fvm_core::paths::Paths;
use fvm_proto::daemon::v1::{self as api, VmRef};

use crate::cli::{ExecArgs, ExecOptionsArgs, ShellArgs};
use crate::client;
use crate::commands::connect;
use crate::config::{self, Config, Login};
use crate::error::CliError;
use crate::session::{self, ExecOptions};

pub(crate) async fn exec(args: ExecArgs) -> Result<ExitCode, CliError> {
    let mut options = exec_options(&args.exec, args.command)?;
    let vm = crate::commands::vm::get(&args.vm).await?;
    if let Some(spec) = &vm.spec {
        apply_image_defaults(&mut options, &spec.image, true);
    }
    run_in(&args.vm, options).await
}

/// Adds what the image's config declares: its environment (under what
/// `-e` set), and its working directory unless `-w` chose one or this is a
/// login shell, which starts at home.
pub(crate) fn apply_image_defaults(options: &mut ExecOptions, image: &str, use_workdir: bool) {
    let Ok(paths) = Paths::discover() else { return };
    let defaults = fvm_image::ImageStore::new(&paths).defaults(image);
    for (key, value) in defaults.env {
        options.env.entry(key).or_insert(value);
    }
    if use_workdir && options.cwd.is_none() && !options.argv.is_empty() {
        options.cwd = defaults.workdir;
    }
}

pub(crate) async fn shell(args: ShellArgs) -> Result<ExitCode, CliError> {
    let mut options = ExecOptions {
        tty: fvm_term::is_interactive(),
        ..exec_options(&ExecOptionsArgs::default(), Vec::new())?
    };
    if let Ok(vm) = crate::commands::vm::get(&args.vm).await
        && let Some(spec) = &vm.spec
    {
        apply_image_defaults(&mut options, &spec.image, false);
    }
    let mut agent = agent_of(&args.vm).await?;
    let user = login_account(&mut agent, &args.vm, args.user, args.root).await?;
    session::exec(&mut agent, ExecOptions { user, ..options })
        .await
        .map(session::GuestExit::exit_code)
}

async fn run_in(vm: &str, options: ExecOptions) -> Result<ExitCode, CliError> {
    let mut agent = agent_of(vm).await?;
    session::exec(&mut agent, options)
        .await
        .map(session::GuestExit::exit_code)
}

/// The agent of `vm`, starting the VM first if it stopped for idling.
pub(crate) async fn agent_of(vm: &str) -> Result<client::Agent, CliError> {
    let mut daemon = connect().await?;
    let mut vm = daemon
        .get_vm(VmRef { vm: vm.to_owned() })
        .await
        .map_err(CliError::daemon("find the VM"))?
        .into_inner();
    // A VM that stops when idle comes back when used.
    let idle_stopped = vm.state == i32::from(api::VmState::Stopped)
        && vm
            .spec
            .as_ref()
            .is_some_and(|spec| spec.idle_stop_seconds > 0);
    if idle_stopped {
        vm = daemon
            .start_vm(VmRef { vm: vm.id.clone() })
            .await
            .map_err(CliError::daemon("start the VM"))?
            .into_inner();
    }
    client::agent(&vm).await
}

/// The account an interactive login uses: `user` when given, root with
/// `root`, else the `login` setting. A personal account is created on
/// first use.
pub(crate) async fn login_account(
    agent: &mut client::Agent,
    vm: &str,
    user: Option<String>,
    root: bool,
) -> Result<Option<String>, CliError> {
    if user.is_some() || root {
        return Ok(user);
    }
    if Config::load(&Paths::discover()?)?.login == Login::Root {
        return Ok(None);
    }
    let name = config::personal_account();
    let ensured = session::ensure_account(agent, &name).await?;
    if ensured.created {
        match ensured.elevation.as_str() {
            "" => eprintln!(
                "created your account `{name}`; this VM has neither sudo nor doas, \
                 so `fvm shell --root {vm}` is the way to root"
            ),
            tool => eprintln!("created your account `{name}`, with password-free {tool}"),
        }
    }
    Ok(Some(name))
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
