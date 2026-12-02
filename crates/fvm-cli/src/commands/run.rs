//! `fvm run`: boot a VM, run one command in it, remove the VM.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use fvm_core::agent::PROTOCOL_VERSION;
use fvm_core::cmdline::{KernelCmdline, key};
use fvm_core::driver::{Disk, DiskFormat, Driver, LaunchSpec, Machine};
use fvm_core::network::{GuestAddressing, NetworkMode};
use fvm_core::paths::{Paths, asset};
use fvm_core::vm::{VmId, VmName};
use fvm_proto::agent::v1::agent_client::AgentClient;
use fvm_proto::agent::v1::{HelloRequest, ShutdownRequest};
use fvm_transport::TransportError;
use tokio::time::{Instant, timeout};
use tonic::transport::Channel;

use crate::cli::RunArgs;
use crate::commands::images::local_images;
use crate::error::CliError;
use crate::session::{self, ExecOptions};

/// How long the guest may take to boot and answer.
const AGENT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the agent may take to acknowledge a shutdown request.
const SHUTDOWN_REQUEST_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the VM may take to power off before it is killed.
const POWER_OFF_TIMEOUT: Duration = Duration::from_secs(3);
/// Lines per log shown when a boot fails.
const LOG_TAIL_LINES: usize = 20;

pub(crate) async fn run(args: RunArgs) -> Result<ExitCode, CliError> {
    let paths = Paths::discover()?;
    let driver = host_driver(&paths)?;
    let kernel = paths.runtime_assets().join(asset::KERNEL);
    let initramfs = paths.runtime_assets().join(asset::INITRAMFS);
    require_files(&[&kernel, &initramfs])?;
    let disk = image_disk(&paths, &args.image)?;
    let options = exec_options(&args)?;
    let mode = NetworkMode::from(args.net);
    if mode == NetworkMode::None && (!args.publish.is_empty() || args.capture.is_some()) {
        return Err(CliError::InvalidArgs(
            "--publish and --capture need a network; drop --net none".to_owned(),
        ));
    }

    let id = VmId::generate();
    let name = args.name.clone().unwrap_or_else(|| VmName::for_id(&id));
    let mut cmdline = KernelCmdline::new();
    cmdline
        .set(key::ROOT, "/dev/vda")?
        .set(key::ROOT_FS, "ext4")?
        .set(key::HOSTNAME, name.as_str())?;
    let state_dir = StateDir(paths.vm_runtime_dir(&id));

    let mut timings = Timings::start();
    let addressing = GuestAddressing::default();
    let network = host_network::start(&paths, &args, mode, addressing, &state_dir.0).await?;
    if network.is_some() {
        addressing.write_to(&mut cmdline)?;
    }
    let spec = LaunchSpec {
        id,
        cpus: args.cpus,
        memory: args.mem,
        kernel,
        initramfs,
        cmdline,
        disks: vec![Disk {
            path: disk,
            format: DiskFormat::Raw,
            read_only: true,
        }],
        network: network.as_ref().map(|network| network.attachment.clone()),
        state_dir: state_dir.0.clone(),
    };

    let mut machine = driver.launch(spec).await?;
    let mut agent = connect(machine.as_mut()).await?;
    let hello = agent
        .hello(HelloRequest {
            protocol_version: PROTOCOL_VERSION,
            host_version: env!("CARGO_PKG_VERSION").to_owned(),
        })
        .await
        .map_err(CliError::agent("answer the greeting"))?
        .into_inner();
    if hello.protocol_version != PROTOCOL_VERSION {
        return Err(CliError::ProtocolMismatch {
            agent: hello.protocol_version,
            host: PROTOCOL_VERSION,
        });
    }
    timings.agent_ready(hello.uptime_ms);
    tracing::info!(kernel = %hello.kernel_release, agent = %hello.agent_version, %name, "agent ready");

    let outcome = session::exec(&mut agent, options).await;
    timings.command_done();
    shut_down(&mut agent, machine.as_mut()).await;
    timings.stopped();
    drop(network);
    drop(state_dir);

    if args.timings {
        eprintln!("{timings}");
    }
    outcome.map(session::GuestExit::exit_code)
}

#[cfg(target_os = "linux")]
fn host_driver(paths: &Paths) -> Result<Box<dyn Driver>, CliError> {
    let binary = paths.runtime_assets().join(fvm_driver_chv::BINARY_NAME);
    require_files(&[&binary])?;
    Ok(Box::new(fvm_driver_chv::CloudHypervisor::new(binary)))
}

#[cfg(not(target_os = "linux"))]
fn host_driver(_paths: &Paths) -> Result<Box<dyn Driver>, CliError> {
    Err(CliError::Unsupported("running VMs"))
}

/// The host side of the guest's network.
mod host_network {
    use std::path::Path;

    use fvm_core::network::{GuestAddressing, NetworkAttachment, NetworkMode};
    use fvm_core::paths::Paths;

    use crate::cli::RunArgs;
    use crate::error::CliError;

    /// Keeps the network backend running while alive.
    #[derive(Debug)]
    pub(super) struct HostNetwork {
        pub(super) attachment: NetworkAttachment,
        #[cfg(target_os = "linux")]
        _passt: fvm_net::PasstNetwork,
    }

    /// Starts the backend for `mode`; `None` for a VM without network.
    #[cfg(target_os = "linux")]
    pub(super) async fn start(
        paths: &Paths,
        args: &RunArgs,
        mode: NetworkMode,
        addressing: GuestAddressing,
        state_dir: &Path,
    ) -> Result<Option<HostNetwork>, CliError> {
        if mode == NetworkMode::None {
            return Ok(None);
        }
        let passt =
            fvm_net::Passt::locate(&paths.runtime_assets()).ok_or(CliError::PasstMissing)?;
        let capture = args
            .capture
            .as_deref()
            .map(std::path::absolute)
            .transpose()?;
        let spec = fvm_net::NetworkSpec {
            mode,
            addressing,
            forwards: args.publish.clone(),
            capture,
            state_dir: state_dir.to_path_buf(),
        };
        let passt = passt.start(&spec).await?;
        Ok(Some(HostNetwork {
            attachment: passt.attachment().clone(),
            _passt: passt,
        }))
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) async fn start(
        _paths: &Paths,
        _args: &RunArgs,
        mode: NetworkMode,
        _addressing: GuestAddressing,
        _state_dir: &Path,
    ) -> Result<Option<HostNetwork>, CliError> {
        match mode {
            NetworkMode::None => Ok(None),
            _ => Err(CliError::Unsupported("guest networking")),
        }
    }
}

/// Waits for the agent, failing early if the VM stops while booting.
async fn connect(machine: &mut dyn Machine) -> Result<AgentClient<Channel>, CliError> {
    let endpoint = machine.agent_endpoint().clone();
    let logs = BootLogs {
        vmm: machine.vmm_log().map(Path::to_path_buf),
        console: machine.console_log().map(Path::to_path_buf),
    };
    let deadline = Instant::now() + AGENT_TIMEOUT;
    tokio::select! {
        connected = fvm_transport::host::connect(&endpoint, deadline) => match connected {
            Ok(channel) => Ok(AgentClient::new(channel)),
            Err(TransportError::Timeout(_)) => Err(CliError::AgentTimeout {
                seconds: AGENT_TIMEOUT.as_secs(),
                logs: logs.tail(),
            }),
            Err(err) => Err(err.into()),
        },
        exited = machine.wait() => {
            exited?;
            Err(CliError::BootFailed { logs: logs.tail() })
        }
    }
}

/// Logs worth showing when a boot fails.
#[derive(Debug)]
struct BootLogs {
    vmm: Option<PathBuf>,
    console: Option<PathBuf>,
}

impl BootLogs {
    /// The last lines of each non-empty log, labelled.
    fn tail(&self) -> String {
        let sections: Vec<_> = [("hypervisor", &self.vmm), ("console", &self.console)]
            .into_iter()
            .filter_map(|(label, path)| {
                let text = std::fs::read_to_string(path.as_ref()?).ok()?;
                let lines: Vec<_> = text
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .collect();
                let tail = &lines[lines.len().saturating_sub(LOG_TAIL_LINES)..];
                (!tail.is_empty()).then(|| format!("{label} log:\n  {}", tail.join("\n  ")))
            })
            .collect();
        if sections.is_empty() {
            "the hypervisor and console logs are empty".to_owned()
        } else {
            sections.join("\n")
        }
    }
}

/// Asks the guest to power off; kills the VM if it does not.
async fn shut_down(agent: &mut AgentClient<Channel>, machine: &mut dyn Machine) {
    match timeout(SHUTDOWN_REQUEST_TIMEOUT, agent.shutdown(ShutdownRequest {})).await {
        Ok(Ok(_)) => {}
        Ok(Err(status)) => tracing::debug!(%status, "shutdown request failed"),
        Err(_) => tracing::debug!("shutdown request timed out"),
    }
    match timeout(POWER_OFF_TIMEOUT, machine.wait()).await {
        Ok(Ok(exit)) => tracing::debug!(?exit, "VM stopped"),
        Ok(Err(err)) => tracing::warn!(%err, "waiting for the VM failed"),
        Err(_) => {
            tracing::warn!("the VM did not power off in time; killing it");
            if let Err(err) = machine.kill().await {
                tracing::warn!(%err, "killing the VM failed");
            }
        }
    }
}

fn exec_options(args: &RunArgs) -> Result<ExecOptions, CliError> {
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
        argv: args.command.clone(),
        env,
        cwd: args.workdir.clone(),
        tty,
    })
}

fn image_disk(paths: &Paths, image: &str) -> Result<PathBuf, CliError> {
    let valid_name = !image.is_empty()
        && !image.starts_with('.')
        && image
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    let disk = paths.image_disk(image);
    if valid_name && disk.is_file() {
        return Ok(disk);
    }
    let available: Vec<_> = local_images(&paths.images())
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let hint = if available.is_empty() {
        "no images yet; build one with `cargo xtask image alpine`".to_owned()
    } else {
        format!("available: {}", available.join(", "))
    };
    Err(CliError::UnknownImage {
        name: image.to_owned(),
        hint,
    })
}

fn require_files(files: &[&Path]) -> Result<(), CliError> {
    let missing: Vec<_> = files
        .iter()
        .filter(|file| !file.is_file())
        .map(|file| file.display().to_string())
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(CliError::MissingAssets {
            missing: missing.join(", "),
        })
    }
}

/// The VM's runtime directory, removed when the run ends however it ends.
#[derive(Debug)]
struct StateDir(PathBuf);

impl Drop for StateDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(dir = %self.0.display(), %err, "cannot remove the VM directory");
        }
    }
}

/// Wall-clock milestones of one run, for `--timings`.
#[derive(Debug)]
struct Timings {
    start: Instant,
    agent_ready: Option<Duration>,
    guest_uptime: Option<Duration>,
    command_done: Option<Duration>,
    stopped: Option<Duration>,
}

impl Timings {
    fn start() -> Self {
        Self {
            start: Instant::now(),
            agent_ready: None,
            guest_uptime: None,
            command_done: None,
            stopped: None,
        }
    }

    fn agent_ready(&mut self, guest_uptime_ms: u64) {
        self.agent_ready = Some(self.start.elapsed());
        self.guest_uptime = Some(Duration::from_millis(guest_uptime_ms));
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
            "timings: agent ready {} (guest uptime {}) | command {} | shutdown {} | total {}",
            ms(self.agent_ready),
            ms(self.guest_uptime),
            ms(between(self.agent_ready, self.command_done)),
            ms(between(self.command_done, self.stopped)),
            ms(self.stopped),
        )
    }
}
