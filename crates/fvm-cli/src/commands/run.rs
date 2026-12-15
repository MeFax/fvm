//! `fvm run`: create a VM, boot it, and either run a command in it or leave
//! it running in the background.

use std::fmt;
use std::process::ExitCode;
use std::time::Duration;

use fvm_core::duration::HumanDuration;
use fvm_core::network::{NetworkMode, Protocol};
use fvm_core::resources::ByteSize;
use fvm_proto::daemon::v1 as api;
use fvm_proto::daemon::v1::{CreateVmRequest, StopVmRequest, VmRef};
use tokio::time::Instant;

use crate::cli::{ResourceArgs, RestartArg, RunArgs};
use crate::client::{self, Daemon};
use crate::commands::exec::exec_options;
use crate::commands::{connect, parse_labels};
use crate::error::CliError;
use crate::output::{self, VmView};
use crate::session::{self, ExecOptions};

/// Persistent disk of a detached VM when `--disk` is not given.
const DEFAULT_DETACHED_DISK: ByteSize = ByteSize::from_mib(8 * 1024);

pub(crate) async fn run(args: RunArgs, json: bool) -> Result<ExitCode, CliError> {
    if args.detach && args.exec.user.is_some() {
        return Err(CliError::InvalidArgs(
            "--user applies to the command; with --detach, pass it to `fvm shell` or `fvm exec`"
                .to_owned(),
        ));
    }
    let mut options = exec_options(&args.exec, args.command.clone())?;
    let ephemeral = !args.detach || args.rm;
    let spec = vm_spec(&args, ephemeral)?;
    crate::commands::images::ensure(&args.image, !json).await?;
    crate::commands::exec::apply_image_defaults(&mut options, &args.image, true);
    let mut daemon = connect().await?;
    let mut timings = Timings::start();

    let vm = daemon
        .create_vm(CreateVmRequest { spec: Some(spec) })
        .await
        .map_err(CliError::daemon("create the VM"))?
        .into_inner();

    if args.detach {
        let vm = start(&mut daemon, &vm).await?;
        if json {
            output::json(&VmView::from(&vm))?;
        } else {
            println!("{}", vm.name);
        }
        return Ok(ExitCode::SUCCESS);
    }

    // While this call is open the daemon keeps the VM; if this process dies,
    // the daemon removes it.
    let hold = daemon
        .hold(VmRef { vm: vm.id.clone() })
        .await
        .map_err(CliError::daemon("hold the VM"))?;
    let vm = start(&mut daemon, &vm).await?;
    timings.agent_ready(vm.boot_ms);

    let outcome = match client::agent(&vm).await {
        Ok(mut agent) => {
            // Without a command this is a login, like `fvm shell`.
            let user = if args.command.is_empty() {
                crate::commands::exec::login_account(&mut agent, &vm.name, options.user, false)
                    .await
            } else {
                Ok(options.user)
            };
            match user {
                Ok(user) => session::exec(&mut agent, ExecOptions { user, ..options }).await,
                Err(err) => Err(err),
            }
        }
        Err(err) => Err(err),
    };
    timings.command_done();
    // Stopping an ephemeral VM removes it.
    if let Err(status) = daemon
        .stop_vm(StopVmRequest {
            vm: vm.id.clone(),
            force: false,
        })
        .await
    {
        tracing::warn!(%status, "stopping the VM failed; the daemon removes it when this exits");
    }
    drop(hold);
    timings.stopped();

    if args.timings {
        eprintln!("{timings}");
    }
    outcome.map(session::GuestExit::exit_code)
}

/// Boots a created VM; a VM that fails to boot is removed if ephemeral.
async fn start(daemon: &mut Daemon, vm: &api::Vm) -> Result<api::Vm, CliError> {
    match daemon.start_vm(VmRef { vm: vm.id.clone() }).await {
        Ok(response) => Ok(response.into_inner()),
        Err(status) => {
            if vm.spec.as_ref().is_some_and(|spec| spec.ephemeral) {
                let _ = daemon
                    .remove_vm(api::RemoveVmRequest {
                        vm: vm.id.clone(),
                        force: true,
                    })
                    .await;
            }
            Err(CliError::daemon("start the VM")(status))
        }
    }
}

fn vm_spec(args: &RunArgs, ephemeral: bool) -> Result<api::VmSpec, CliError> {
    let disk = match args.resources.disk {
        Some(disk) => disk,
        None if args.detach && !args.rm => DEFAULT_DETACHED_DISK,
        None => ByteSize::from_bytes(0),
    };
    let mut spec = resource_spec(&args.resources)?;
    spec.name = args
        .name
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    spec.image.clone_from(&args.image);
    spec.ephemeral = ephemeral;
    spec.disk_bytes = disk.bytes();
    spec.ttl_seconds = args.ttl.map_or(0, HumanDuration::as_secs);
    spec.idle_stop_seconds = args.idle_stop.map_or(0, HumanDuration::as_secs);
    spec.restart = match args.restart {
        RestartArg::No => api::RestartPolicy::Unspecified,
        RestartArg::OnFailure => api::RestartPolicy::OnFailure,
        RestartArg::Always => api::RestartPolicy::Always,
    }
    .into();
    Ok(spec)
}

fn resource_spec(resources: &ResourceArgs) -> Result<api::VmSpec, CliError> {
    let mode = match (&resources.bridge, NetworkMode::from(resources.net)) {
        // `--bridge br0` alone means `--net bridge --bridge br0`.
        (Some(_), NetworkMode::Nat) => NetworkMode::Bridge,
        (_, mode) => mode,
    };
    let capture = resources
        .capture
        .as_deref()
        .map(std::path::absolute)
        .transpose()?
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    Ok(api::VmSpec {
        cpus: resources.cpus,
        memory_bytes: resources.mem.bytes(),
        network: match mode {
            NetworkMode::Nat => api::NetworkMode::Nat,
            NetworkMode::Open => api::NetworkMode::Open,
            NetworkMode::None => api::NetworkMode::None,
            NetworkMode::Bridge => api::NetworkMode::Bridge,
        }
        .into(),
        bridge: resources.bridge.clone().unwrap_or_default(),
        systemd: resources.systemd,
        nested: resources.nested,
        ports: resources
            .publish
            .iter()
            .map(|port| api::PortForward {
                protocol: match port.protocol {
                    Protocol::Tcp => api::Protocol::Tcp,
                    Protocol::Udp => api::Protocol::Udp,
                }
                .into(),
                host_port: port.host.into(),
                guest_port: port.guest.into(),
            })
            .collect(),
        capture_path: capture,
        labels: parse_labels(&resources.labels)?,
        shares: resources
            .volumes
            .iter()
            .map(|share| {
                Ok(api::Share {
                    host: std::path::absolute(&share.host)?.display().to_string(),
                    guest: share.guest.clone(),
                    read_only: share.read_only,
                })
            })
            .collect::<Result<_, std::io::Error>>()?,
        ..Default::default()
    })
}

/// Wall-clock milestones of one run, for `--timings`.
#[derive(Debug)]
struct Timings {
    start: Instant,
    agent_ready: Option<Duration>,
    boot: Option<Duration>,
    command_done: Option<Duration>,
    stopped: Option<Duration>,
}

impl Timings {
    fn start() -> Self {
        Self {
            start: Instant::now(),
            agent_ready: None,
            boot: None,
            command_done: None,
            stopped: None,
        }
    }

    fn agent_ready(&mut self, boot_ms: u64) {
        self.agent_ready = Some(self.start.elapsed());
        self.boot = Some(Duration::from_millis(boot_ms));
    }

    fn command_done(&mut self) {
        self.command_done = Some(self.start.elapsed());
    }

    fn stopped(&mut self) {
        self.stopped = Some(self.start.elapsed());
    }
}

impl fmt::Display for Timings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ms = |d: Option<Duration>| {
            d.map_or_else(|| "-".to_owned(), |d| format!("{}ms", d.as_millis()))
        };
        let between = |a: Option<Duration>, b: Option<Duration>| match (a, b) {
            (Some(a), Some(b)) => Some(b.saturating_sub(a)),
            _ => None,
        };
        write!(
            f,
            "timings: agent ready {} (boot {}) | command {} | shutdown {} | total {}",
            ms(self.agent_ready),
            ms(self.boot),
            ms(between(self.agent_ready, self.command_done)),
            ms(between(self.command_done, self.stopped)),
            ms(self.stopped),
        )
    }
}
