//! Booting a VM: network backend, hypervisor, agent handshake.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use fvm_core::agent::PROTOCOL_VERSION;
use fvm_core::cmdline::{KernelCmdline, key};
use fvm_core::driver::{AgentEndpoint, Disk, DiskFormat, Driver, LaunchSpec, Machine};
use fvm_core::network::{GuestAddressing, NetworkAttachment, NetworkMode};
use fvm_core::paths::{Paths, asset};
use fvm_core::resources::ByteSize;
use fvm_core::share::Share;
use fvm_core::vm::VmId;
use fvm_proto::agent::v1::agent_client::AgentClient;
use fvm_proto::agent::v1::{
    HelloRequest, HelloResponse, MountRequest, RestoredRequest, mount_request,
};
use fvm_transport::TransportError;
use tokio::time::Instant;

use crate::error::DaemonError;
use crate::record::{ShareRecord, VmRecord};
use crate::templates;

/// How long the guest may take to boot and answer.
const AGENT_TIMEOUT: Duration = Duration::from_secs(15);
/// Lines per log quoted when a boot fails.
const LOG_TAIL_LINES: usize = 15;
/// File name of a VM's writable disk.
pub(crate) const RW_DISK: &str = if cfg!(windows) { "rw.vhd" } else { "rw.ext4" };

/// The host side of a VM's network, kept alive while the VM runs.
#[cfg(any(target_os = "linux", windows))]
pub(crate) type NetworkHandle = fvm_net::Network;
#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) type NetworkHandle = ();

/// Where the guest finds its disks: virtio-blk under Cloud Hypervisor, SCSI
/// under Hyper-V.
#[cfg(not(windows))]
pub(crate) const DEVICES: [&str; 2] = ["/dev/vda", "/dev/vdb"];
#[cfg(windows)]
pub(crate) const DEVICES: [&str; 2] = ["/dev/sda", "/dev/sdb"];

/// What booting needs, resolved once at daemon start.
#[derive(Debug)]
pub(crate) struct BootEnv {
    driver: Arc<dyn Driver>,
    #[cfg(any(target_os = "linux", windows))]
    net: Option<fvm_net::Backend>,
    kernel: PathBuf,
    initramfs: PathBuf,
    /// The hypervisor binary, when the driver runs one; part of a
    /// template's identity.
    vmm: Option<PathBuf>,
    images: fvm_image::ImageStore,
}

impl BootEnv {
    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn discover(paths: &Paths) -> Result<Self, DaemonError> {
        let assets = paths.runtime_assets();
        let kernel = assets.join(asset::KERNEL);
        let initramfs = assets.join(asset::INITRAMFS);
        #[cfg(target_os = "linux")]
        let (driver, vmm): (Arc<dyn Driver>, Option<PathBuf>) = {
            let vmm = assets.join(fvm_driver_chv::BINARY_NAME);
            (
                Arc::new(
                    fvm_driver_chv::CloudHypervisor::new(vmm.clone())
                        .with_virtiofsd(fvm_driver_chv::locate_virtiofsd()),
                ),
                Some(vmm),
            )
        };
        #[cfg(windows)]
        let (driver, vmm): (Arc<dyn Driver>, Option<PathBuf>) =
            (Arc::new(fvm_driver_hcs::HcsDriver), None);
        let missing: Vec<_> = [Some(&kernel), Some(&initramfs), vmm.as_ref()]
            .into_iter()
            .flatten()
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
            driver,
            net: fvm_net::Backend::locate(&assets),
            kernel,
            initramfs,
            vmm,
            images: fvm_image::ImageStore::new(paths),
        })
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    pub(crate) fn discover(_paths: &Paths) -> Result<Self, DaemonError> {
        Err(DaemonError::Unsupported("running VMs"))
    }
}

impl BootEnv {
    /// The disk of a local image.
    pub(crate) fn resolve_image(&self, name: &str) -> Option<PathBuf> {
        self.images.resolve(name)
    }

    /// Whether the image asks to boot systemd (`LABEL fvm.init=systemd`).
    pub(crate) fn image_wants_systemd(&self, name: &str) -> bool {
        self.images
            .label(name, fvm_core::brand::INIT_LABEL)
            .is_some_and(|init| init == "systemd")
    }

    /// What templates are made with.
    fn template_inputs(&self) -> templates::Inputs {
        templates::Inputs {
            driver: Arc::clone(&self.driver),
            #[cfg(any(target_os = "linux", windows))]
            net: self.net.clone(),
            kernel: self.kernel.clone(),
            initramfs: self.initramfs.clone(),
            vmm: self.vmm.clone(),
        }
    }
}

/// Resolves when the network backend of a VM exits; never for a VM
/// without one, or one whose network has no process of its own.
pub(crate) async fn network_exited(network: Option<&mut NetworkHandle>) {
    #[cfg(any(target_os = "linux", windows))]
    if let Some(network) = network {
        network.exited().await;
        return;
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = network;
    std::future::pending::<()>().await;
}

/// Live copies of a running VM's frames, where the host carries them.
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn taps_of(network: Option<&NetworkHandle>) -> Option<fvm_net::Taps> {
    network.and_then(NetworkHandle::taps)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) fn taps_of(_network: Option<&NetworkHandle>) -> Option<fvm_net::Taps> {
    None
}

/// Serves a running VM's shared folders where the daemon does it itself
/// (Windows: a 9P server per connection on a Hyper-V socket). Stops when
/// dropped.
#[derive(Debug, Default)]
pub(crate) struct ShareServer {
    #[cfg(windows)]
    listener: Option<Arc<fvm_windows::socket::Listener>>,
}

impl Drop for ShareServer {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(listener) = &self.listener {
            listener.stop();
        }
    }
}

/// Starts serving `shares` to the guest of the VM at `endpoint`.
#[cfg(windows)]
fn serve_shares(
    endpoint: &AgentEndpoint,
    shares: &[ShareRecord],
) -> Result<ShareServer, DaemonError> {
    if shares.is_empty() {
        return Ok(ShareServer::default());
    }
    let AgentEndpoint::HvSocket { vm_id, .. } = endpoint else {
        return Err(DaemonError::Boot("shares need a Hyper-V VM".into()));
    };
    let listener = fvm_windows::socket::Listener::vsock(vm_id, fvm_core::share::PLAN9_PORT)
        .map_err(|err| DaemonError::Boot(format!("cannot serve shared folders: {err}")))?;
    let listener = Arc::new(listener);
    let exports: Vec<fvm_9p::Export> = shares
        .iter()
        .enumerate()
        .map(|(index, share)| fvm_9p::Export {
            name: Share::tag(index),
            root: share.host.clone(),
            read_only: share.read_only,
        })
        .collect();
    let accepting = Arc::clone(&listener);
    std::thread::spawn(move || {
        // Each mount is one connection; `stop` ends the loop.
        while let Ok(connection) = accepting.accept() {
            let exports = exports.clone();
            std::thread::spawn(move || {
                if let Err(err) = fvm_9p::serve(&connection, &exports) {
                    tracing::debug!(%err, "a share connection ended");
                }
            });
        }
    });
    Ok(ShareServer {
        listener: Some(listener),
    })
}

/// Linux shares are virtiofsd processes the driver runs.
#[cfg(not(windows))]
fn serve_shares(
    _endpoint: &AgentEndpoint,
    _shares: &[ShareRecord],
) -> Result<ShareServer, DaemonError> {
    Ok(ShareServer::default())
}

/// A VM that booted and answered.
#[derive(Debug)]
pub(crate) struct Booted {
    pub(crate) machine: Box<dyn Machine>,
    /// Keeps the shared folders served while the VM runs.
    pub(crate) shares: ShareServer,
    pub(crate) network: Option<NetworkHandle>,
    pub(crate) endpoint: AgentEndpoint,
    pub(crate) boot_ms: u64,
    pub(crate) address: Option<String>,
    /// Restored from a template rather than booted.
    pub(crate) from_template: bool,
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

    let [root_device, rw_device] = DEVICES;
    let mut cmdline = KernelCmdline::new();
    cmdline
        .set(key::ROOT, root_device)
        .and_then(|c| c.set(key::ROOT_FS, "ext4"))
        .and_then(|c| c.set(key::HOSTNAME, &record.name))
        .map_err(|err| DaemonError::InvalidSpec(err.to_string()))?;
    if record.reidentify {
        cmdline
            .set(key::REIDENTIFY, "1")
            .map_err(|err| DaemonError::InvalidSpec(err.to_string()))?;
    }
    if record.spec.systemd {
        // udev would otherwise rename eth0, which the agent has configured,
        // to a predictable name.
        cmdline
            .set(key::INIT, "systemd")
            .and_then(|c| c.push("net.ifnames=0"))
            .map_err(|err| DaemonError::InvalidSpec(err.to_string()))?;
    }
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
            .set(key::RW, rw_device)
            .map_err(|err| DaemonError::InvalidSpec(err.to_string()))?;
    }

    let started = Instant::now();
    let mut network = start_network(env, record, &runtime_dir).await?;
    let attachment = match &network {
        Some((network, addressing)) => {
            match addressing {
                Some(addressing) => addressing.write_to(&mut cmdline),
                // The network it is bridged to hands out the address.
                None => cmdline.set(key::IP, "dhcp").map(|_| ()),
            }
            .map_err(|err| DaemonError::InvalidSpec(err.to_string()))?;
            let attachment = network.attachment().cloned();
            if attachment.is_none() {
                // No network device: the agent bridges one over vsock.
                cmdline
                    .set(key::NET, "vsock")
                    .map_err(|err| DaemonError::InvalidSpec(err.to_string()))?;
            }
            attachment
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
        nested: record.spec.nested,
        shares: record.spec.shares.iter().map(Share::from).collect(),
        state_dir: runtime_dir,
        log_dir: data_dir,
    };
    let kind = template_kind(env, paths, record, &spec);
    let mut restored = None;
    if let Some(kind) = kind {
        let inputs = env.template_inputs();
        match templates::find(paths, &inputs, &kind) {
            Some(template) => match restore(env, &template, spec.clone(), &record.name).await {
                Ok(done) => {
                    template.touch();
                    restored = Some(done);
                }
                Err(err) => {
                    // The network backend takes the next VMM as it took
                    // this one; booting goes on with it.
                    tracing::warn!(vm = %record.name, %err, "the template did not restore; booting");
                    template.discard();
                    templates::make_later(paths, &inputs, kind);
                }
            },
            None => templates::make_later(paths, &inputs, kind),
        }
    }
    let from_template = restored.is_some();
    let (machine, hello) = match restored {
        Some(done) => done,
        None => {
            let mut machine = env
                .driver
                .launch(spec)
                .await
                .map_err(|err| DaemonError::Boot(err.to_string()))?;
            let endpoint = machine.agent_endpoint().clone();
            let hello = wait_for_agent(machine.as_mut(), &endpoint).await?;
            (machine, hello)
        }
    };
    let endpoint = machine.agent_endpoint().clone();
    if let Some((network, _)) = network.as_mut() {
        network
            .attach_guest(&endpoint)
            .await
            .map_err(|err| DaemonError::Boot(format!("network: {err}")))?;
    }
    let shares = serve_shares(&endpoint, &record.spec.shares)?;
    mount_shares(&endpoint, &record.spec.shares).await?;

    Ok(Booted {
        machine,
        shares,
        address: match &network {
            Some((_, Some(addressing))) => Some(addressing.address.to_string()),
            Some((_, None)) => (!hello.ipv4.is_empty()).then_some(hello.ipv4),
            None => None,
        },
        network: network.map(|(network, _)| network),
        endpoint,
        boot_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        from_template,
    })
}

/// The kind of template `record` can start from: one booting from a
/// blank state (no disk, or a disk never booted), with no shared folders,
/// on a driver that can snapshot. `None` for everything else.
fn template_kind(
    env: &BootEnv,
    paths: &Paths,
    record: &VmRecord,
    spec: &LaunchSpec,
) -> Option<templates::Kind> {
    // A systemd VM is a server that boots once, not a quick run worth a
    // template; its services would also resume mid-flight.
    if !env.driver.can_snapshot()
        || !record.spec.shares.is_empty()
        || record.reidentify
        || record.spec.systemd
        // A nested guest's virtualization state is not worth snapshotting.
        || record.spec.nested
    {
        return None;
    }
    if !templates::enabled(paths) {
        templates::clear(paths);
        return None;
    }
    let network = match &spec.network {
        None => false,
        Some(NetworkAttachment::VhostUser { .. }) => true,
        Some(_) => return None,
    };
    let disk_bytes = match spec.disks.len() {
        1 => 0,
        // A disk that has booted holds the guest's data, not the blank
        // file system a template saw.
        2 if record.started_unix == 0 => record.spec.disk_bytes,
        _ => return None,
    };
    Some(templates::Kind {
        image: spec.disks.first()?.path.clone(),
        cpus: spec.cpus,
        memory_bytes: spec.memory.bytes(),
        network,
        disk_bytes,
    })
}

/// Starts the VM of `spec` from `template` and gives it its identity.
async fn restore(
    env: &BootEnv,
    template: &templates::Template,
    spec: LaunchSpec,
    hostname: &str,
) -> Result<(Box<dyn Machine>, HelloResponse), DaemonError> {
    if let (Some(from), Some(disk)) = (template.rw_disk(), spec.disks.get(1)) {
        let to = disk.path.clone();
        tokio::task::spawn_blocking(move || fvm_disk::copy_disk(&from, &to))
            .await
            .map_err(|err| DaemonError::Boot(err.to_string()))??;
    }
    let mut machine = env
        .driver
        .restore(spec, &template.snapshot())
        .await
        .map_err(|err| DaemonError::Boot(err.to_string()))?;
    let endpoint = machine.agent_endpoint().clone();
    let woke = async {
        let hello = wait_for_agent(machine.as_mut(), &endpoint).await?;
        if !hello
            .capabilities
            .iter()
            .any(|name| name == fvm_core::agent::capability::RESTORED)
        {
            return Err(DaemonError::Boot(
                "the template's agent is too old".to_owned(),
            ));
        }
        let channel = fvm_transport::host::connect(&endpoint, Instant::now() + AGENT_TIMEOUT)
            .await
            .map_err(|err| DaemonError::Boot(err.to_string()))?;
        let unix_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| {
                i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
            });
        AgentClient::new(channel)
            .restored(RestoredRequest {
                hostname: hostname.to_owned(),
                unix_nanos,
                entropy: templates::entropy(),
            })
            .await
            .map_err(|status| DaemonError::Boot(status.message().to_owned()))?;
        Ok(hello)
    }
    .await;
    match woke {
        Ok(hello) => Ok((machine, hello)),
        Err(err) => {
            let _ = machine.kill().await;
            Err(err)
        }
    }
}

/// What to say when the network backend is missing.
#[cfg(target_os = "linux")]
const NO_BACKEND: &str =
    "passt is not installed; install it (apt/dnf/pacman install passt) or use --net none";
#[cfg(windows)]
const NO_BACKEND: &str = "gvproxy is missing; run `fvm setup` or use --net none";

/// The VM's network, and the addressing fvm gives it; `None` addressing
/// when the network it joins hands one out (`bridge`).
type Started = Option<(NetworkHandle, Option<GuestAddressing>)>;

#[cfg(any(target_os = "linux", windows))]
async fn start_network(
    env: &BootEnv,
    record: &VmRecord,
    runtime_dir: &Path,
) -> Result<Started, DaemonError> {
    let mode = NetworkMode::from(record.spec.network);
    if mode == NetworkMode::None {
        return Ok(None);
    }
    #[cfg(target_os = "linux")]
    if mode == NetworkMode::Bridge {
        let mac = fvm_core::network::mac_for(&record.id);
        let network = fvm_net::bridge::claim(record.spec.bridge.as_deref(), mac)
            .map_err(|err| DaemonError::Boot(format!("network: {err}")))?;
        return Ok(Some((fvm_net::Network::Bridge(network), None)));
    }
    let backend = env
        .net
        .as_ref()
        .ok_or_else(|| DaemonError::Missing(NO_BACKEND.to_owned()))?;
    let addressing = backend.addressing();
    let spec = fvm_net::NetworkSpec {
        mode,
        addressing,
        forwards: record.spec.port_forwards(),
        capture: record.spec.capture.clone(),
        state_dir: runtime_dir.to_path_buf(),
    };
    backend
        .start(&spec)
        .await
        .map(|network| Some((network, Some(addressing))))
        .map_err(|err| DaemonError::Boot(format!("network: {err}")))
}

#[cfg(not(any(target_os = "linux", windows)))]
async fn start_network(
    _env: &BootEnv,
    record: &VmRecord,
    _runtime_dir: &Path,
) -> Result<Started, DaemonError> {
    match NetworkMode::from(record.spec.network) {
        NetworkMode::None => Ok(None),
        _ => Err(DaemonError::Unsupported("guest networking")),
    }
}

/// Waits until the agent answers `Hello`, failing early if the VM stops.
pub(crate) async fn wait_for_agent(
    machine: &mut dyn Machine,
    endpoint: &AgentEndpoint,
) -> Result<HelloResponse, DaemonError> {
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
            Ok(hello)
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

/// Has the agent mount every shared folder, in order.
async fn mount_shares(endpoint: &AgentEndpoint, shares: &[ShareRecord]) -> Result<(), DaemonError> {
    if shares.is_empty() {
        return Ok(());
    }
    let channel = fvm_transport::host::connect(endpoint, Instant::now() + AGENT_TIMEOUT)
        .await
        .map_err(|err| DaemonError::Boot(err.to_string()))?;
    let mut agent = AgentClient::new(channel);
    // virtio-fs devices under Cloud Hypervisor, Plan 9 shares under Hyper-V.
    let kind = if cfg!(windows) {
        mount_request::Kind::Plan9
    } else {
        mount_request::Kind::Virtiofs
    };
    for (index, share) in shares.iter().enumerate() {
        agent
            .mount(MountRequest {
                kind: kind.into(),
                tag: Share::tag(index),
                target: share.guest.clone(),
                read_only: share.read_only,
                port: fvm_core::share::PLAN9_PORT,
            })
            .await
            .map_err(|status| {
                DaemonError::Boot(format!(
                    "sharing {}: {}",
                    share.host.display(),
                    status.message()
                ))
            })?;
    }
    Ok(())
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
