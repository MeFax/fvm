//! Booting a VM: network backend, hypervisor, agent handshake.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use fvm_core::agent::PROTOCOL_VERSION;
use fvm_core::cmdline::{KernelCmdline, key};
use fvm_core::driver::{AgentEndpoint, Disk, DiskFormat, Driver, LaunchSpec, Machine};
use fvm_core::network::{GuestAddressing, NetworkMode};
use fvm_core::paths::{Paths, asset};
use fvm_core::resources::ByteSize;
use fvm_core::vm::VmId;
use fvm_proto::agent::v1::HelloRequest;
use fvm_proto::agent::v1::agent_client::AgentClient;
use fvm_transport::TransportError;
use tokio::time::Instant;

use crate::error::DaemonError;
use crate::record::VmRecord;

/// How long the guest may take to boot and answer.
const AGENT_TIMEOUT: Duration = Duration::from_secs(15);
/// Lines per log quoted when a boot fails.
const LOG_TAIL_LINES: usize = 15;
/// File name of a VM's writable disk.
pub(crate) const RW_DISK: &str = "rw.ext4";

/// The host side of a VM's network, kept alive while the VM runs.
#[cfg(target_os = "linux")]
pub(crate) type NetworkHandle = fvm_net::PasstNetwork;
#[cfg(not(target_os = "linux"))]
pub(crate) type NetworkHandle = ();

/// What booting needs, resolved once at daemon start.
#[derive(Debug)]
pub(crate) struct BootEnv {
    driver: Arc<dyn Driver>,
    #[cfg(target_os = "linux")]
    passt: Option<fvm_net::Passt>,
    kernel: PathBuf,
    initramfs: PathBuf,
    images: fvm_image::ImageStore,
}

impl BootEnv {
    #[cfg(target_os = "linux")]
    pub(crate) fn discover(paths: &Paths) -> Result<Self, DaemonError> {
        let assets = paths.runtime_assets();
        let vmm = assets.join(fvm_driver_chv::BINARY_NAME);
        let kernel = assets.join(asset::KERNEL);
        let initramfs = assets.join(asset::INITRAMFS);
        let missing: Vec<_> = [&vmm, &kernel, &initramfs]
            .into_iter()
            .filter(|path| !path.is_file())
            .map(|path| path.display().to_string())
            .collect();
        if !missing.is_empty() {
            return Err(DaemonError::Missing(format!(
                "runtime assets are missing: {}; run `fvm setup`",
                missing.join(", ")
            )));
        }
        Ok(Self {
            driver: Arc::new(fvm_driver_chv::CloudHypervisor::new(vmm)),
            passt: fvm_net::Passt::locate(&assets),
            kernel,
            initramfs,
            images: fvm_image::ImageStore::new(paths),
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn discover(_paths: &Paths) -> Result<Self, DaemonError> {
        Err(DaemonError::Unsupported("running VMs"))
    }
}

impl BootEnv {
    /// The disk of a local image.
    pub(crate) fn resolve_image(&self, name: &str) -> Option<PathBuf> {
        self.images.resolve(name)
    }
}

/// A VM that booted and answered.
#[derive(Debug)]
pub(crate) struct Booted {
    pub(crate) machine: Box<dyn Machine>,
    pub(crate) network: Option<NetworkHandle>,
    pub(crate) endpoint: AgentEndpoint,
    pub(crate) boot_ms: u64,
    pub(crate) address: Option<String>,
}

/// Boots the VM described by `record` and waits for its agent.
pub(crate) async fn boot(
    env: &BootEnv,
    paths: &Paths,
    record: &VmRecord,
) -> Result<Booted, DaemonError> {
    let id: VmId = record
        .id
        .parse()
        .map_err(|err: fvm_core::vm::InvalidId| DaemonError::InvalidSpec(err.to_string()))?;
    let image = env
        .resolve_image(&record.spec.image)
        .ok_or_else(|| DaemonError::UnknownImage(record.spec.image.clone()))?;
    let data_dir = paths.vm_data_dir(&id);
    let runtime_dir = paths.vm_runtime_dir(&id);
    let rw_disk = data_dir.join(RW_DISK);

    let mut cmdline = KernelCmdline::new();
    cmdline
        .set(key::ROOT, "/dev/vda")
        .and_then(|c| c.set(key::ROOT_FS, "ext4"))
        .and_then(|c| c.set(key::HOSTNAME, &record.name))
        .map_err(|err| DaemonError::InvalidSpec(err.to_string()))?;
    let mut disks = vec![Disk {
        path: image,
        format: DiskFormat::Raw,
        read_only: true,
    }];
    if rw_disk.is_file() {
        disks.push(Disk {
            path: rw_disk,
            format: DiskFormat::Raw,
            read_only: false,
        });
        cmdline
            .set(key::RW, "/dev/vdb")
            .map_err(|err| DaemonError::InvalidSpec(err.to_string()))?;
    }

    let started = Instant::now();
    let addressing = GuestAddressing::default();
    let network = start_network(env, record, addressing, &runtime_dir).await?;
    let attachment = match &network {
        Some(network) => {
            addressing
                .write_to(&mut cmdline)
                .map_err(|err| DaemonError::InvalidSpec(err.to_string()))?;
            Some(attachment_of(network))
        }
        None => None,
    };

    let spec = LaunchSpec {
        id,
        cpus: record.spec.cpus,
        memory: ByteSize::from_bytes(record.spec.memory_bytes),
        kernel: env.kernel.clone(),
        initramfs: env.initramfs.clone(),
        cmdline,
        disks,
        network: attachment,
        state_dir: runtime_dir,
        log_dir: data_dir,
    };
    let mut machine = env
        .driver
        .launch(spec)
        .await
        .map_err(|err| DaemonError::Boot(err.to_string()))?;
    let endpoint = machine.agent_endpoint().clone();
    wait_for_agent(machine.as_mut(), &endpoint).await?;

    Ok(Booted {
        machine,
        address: network.as_ref().map(|_| addressing.address.to_string()),
        network,
        endpoint,
        boot_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

#[cfg(target_os = "linux")]
async fn start_network(
    env: &BootEnv,
    record: &VmRecord,
    addressing: GuestAddressing,
    runtime_dir: &Path,
) -> Result<Option<NetworkHandle>, DaemonError> {
    let mode = NetworkMode::from(record.spec.network);
    if mode == NetworkMode::None {
        return Ok(None);
    }
    let passt = env.passt.as_ref().ok_or_else(|| {
        DaemonError::Missing(
            "passt is not installed; install it (apt/dnf/pacman install passt) or use --net none"
                .to_owned(),
        )
    })?;
    let spec = fvm_net::NetworkSpec {
        mode,
        addressing,
        forwards: record.spec.port_forwards(),
        capture: record.spec.capture.clone(),
        state_dir: runtime_dir.to_path_buf(),
    };
    passt
        .start(&spec)
        .await
        .map(Some)
        .map_err(|err| DaemonError::Boot(format!("network: {err}")))
}

#[cfg(not(target_os = "linux"))]
async fn start_network(
    _env: &BootEnv,
    record: &VmRecord,
    _addressing: GuestAddressing,
    _runtime_dir: &Path,
) -> Result<Option<NetworkHandle>, DaemonError> {
    match NetworkMode::from(record.spec.network) {
        NetworkMode::None => Ok(None),
        _ => Err(DaemonError::Unsupported("guest networking")),
    }
}

#[cfg(target_os = "linux")]
fn attachment_of(network: &NetworkHandle) -> fvm_core::network::NetworkAttachment {
    network.attachment().clone()
}

#[cfg(not(target_os = "linux"))]
fn attachment_of(_network: &NetworkHandle) -> fvm_core::network::NetworkAttachment {
    unreachable!("no network backend exists on this host")
}

/// Waits until the agent answers `Hello`, failing early if the VM stops.
async fn wait_for_agent(
    machine: &mut dyn Machine,
    endpoint: &AgentEndpoint,
) -> Result<(), DaemonError> {
    let logs = [machine.vmm_log(), machine.console_log()].map(|path| path.map(Path::to_path_buf));
    let deadline = Instant::now() + AGENT_TIMEOUT;
    let greeting = async {
        let channel = fvm_transport::host::connect(endpoint, deadline).await?;
        let hello = AgentClient::new(channel)
            .hello(HelloRequest {
                protocol_version: PROTOCOL_VERSION,
                host_version: env!("CARGO_PKG_VERSION").to_owned(),
            })
            .await
            .map_err(|status| TransportError::Handshake(status.message().to_owned()))?
            .into_inner();
        Ok::<_, TransportError>(hello)
    };
    tokio::select! {
        hello = greeting => {
            let hello = hello.map_err(|err| {
                DaemonError::Boot(format!("{err}\n{}", tail(&logs)))
            })?;
            if hello.protocol_version != PROTOCOL_VERSION {
                return Err(DaemonError::Boot(format!(
                    "the agent speaks protocol v{}, the daemon v{PROTOCOL_VERSION}; rebuild the initramfs",
                    hello.protocol_version
                )));
            }
            Ok(())
        }
        exited = machine.wait() => {
            let code = exited.ok().and_then(|exit| exit.code);
            Err(DaemonError::Boot(format!(
                "the VM stopped during boot (exit code {code:?})\n{}",
                tail(&logs)
            )))
        }
    }
}

/// The last lines of each non-empty log, labelled.
fn tail(logs: &[Option<PathBuf>; 2]) -> String {
    ["hypervisor", "console"]
        .into_iter()
        .zip(logs)
        .filter_map(|(label, path)| {
            let text = std::fs::read_to_string(path.as_ref()?).ok()?;
            let lines: Vec<_> = text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .collect();
            let tail = &lines[lines.len().saturating_sub(LOG_TAIL_LINES)..];
            (!tail.is_empty()).then(|| format!("{label} log:\n  {}", tail.join("\n  ")))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Creates a sparse ext4 disk for a VM's writable layer.
pub(crate) async fn create_rw_disk(path: &Path, bytes: u64) -> Result<(), DaemonError> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || fvm_image::ext4::blank(&path, bytes))
        .await
        .map_err(|err| DaemonError::Boot(err.to_string()))?
        .map_err(|err| DaemonError::Missing(format!("cannot create the VM disk: {err}")))
}
