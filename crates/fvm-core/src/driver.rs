//! The hypervisor port.
//!
//! A driver turns a [`LaunchSpec`] into a running [`Machine`]. Everything
//! hypervisor-specific (process management, device syntax, sockets) stays
//! behind these traits; Cloud Hypervisor on Linux and HCS on Windows are two
//! implementations of the same contract.

use std::fmt::Debug;
use std::io;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use thiserror::Error;

use crate::cmdline::KernelCmdline;
use crate::network::NetworkAttachment;
use crate::resources::ByteSize;
use crate::vm::VmId;

/// Everything a driver needs to boot a VM.
#[derive(Debug, Clone)]
pub struct LaunchSpec {
    /// Identity of the VM.
    pub id: VmId,
    /// Number of virtual CPUs.
    pub cpus: u32,
    /// Guest memory.
    pub memory: ByteSize,
    /// Guest kernel image.
    pub kernel: PathBuf,
    /// Initramfs carrying the agent.
    pub initramfs: PathBuf,
    /// fvm boot settings. Drivers add their own console parameters.
    pub cmdline: KernelCmdline,
    /// Disks in attach order; the guest sees the first one as the root disk.
    pub disks: Vec<Disk>,
    /// Network device; `None` means the guest has no network interface.
    pub network: Option<NetworkAttachment>,
    /// Show the guest the CPU's virtualization extensions (VT-x or AMD-V),
    /// so it can run KVM itself.
    pub nested: bool,
    /// Host folders to share, in order; the `n`th one has the device tag
    /// [`Share::tag(n)`](crate::share::Share::tag).
    pub shares: Vec<crate::share::Share>,
    /// Private directory for sockets. The driver creates it; the caller
    /// removes it once the machine is gone.
    pub state_dir: PathBuf,
    /// Directory for the console and hypervisor logs, which outlive the
    /// machine. The driver creates it.
    pub log_dir: PathBuf,
}

/// A disk image attached to the VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disk {
    /// Image file on the host.
    pub path: PathBuf,
    /// Container format of the file.
    pub format: DiskFormat,
    /// Attach read-only; the guest cannot change the file.
    pub read_only: bool,
}

/// Container format of a disk image file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DiskFormat {
    /// The file holds the disk's bytes as they are.
    Raw,
}

/// How the host reaches the agent of a running machine.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentEndpoint {
    /// A unix socket that speaks the "hybrid vsock" handshake of Cloud
    /// Hypervisor and Firecracker: send `CONNECT <port>\n`, read `OK <n>\n`.
    HybridVsock {
        /// Socket created by the VMM.
        socket: PathBuf,
        /// Guest vsock port.
        port: u32,
    },
    /// A Hyper-V socket (`AF_HYPERV`) on Windows. A Linux guest's vsock port
    /// appears to the host as a service GUID.
    HvSocket {
        /// Runtime id of the compute system, a GUID.
        vm_id: String,
        /// Guest vsock port; the host addresses it as a service GUID.
        port: u32,
    },
}

/// How a machine ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MachineExit {
    /// Exit code of the VMM process; `None` when it was killed by a signal.
    pub code: Option<i32>,
}

/// Driver failure.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DriverError {
    /// The hypervisor process could not be started.
    #[error("cannot start {program}")]
    Spawn {
        /// Program that failed to start.
        program: PathBuf,
        /// Underlying error.
        #[source]
        source: io::Error,
    },
    /// The spec asks for something the driver cannot do.
    #[error("invalid VM configuration: {0}")]
    InvalidSpec(String),
    /// This driver cannot do that.
    #[error("{0} is not supported by this hypervisor")]
    Unsupported(&'static str),
    /// The hypervisor refused a request.
    #[error("the hypervisor refused: {0}")]
    Refused(String),
    /// Any other I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// A hypervisor backend.
#[async_trait]
pub trait Driver: Send + Sync + Debug {
    /// Short name for logs, e.g. `cloud-hypervisor`.
    fn name(&self) -> &'static str;

    /// Boots a VM. Returns once the hypervisor is running; the agent may
    /// still be starting.
    async fn launch(&self, spec: LaunchSpec) -> Result<Box<dyn Machine>, DriverError>;

    /// Whether [`Machine::snapshot`] and [`Driver::restore`] work: templates.
    fn can_snapshot(&self) -> bool {
        false
    }

    /// Starts a VM from a snapshot in `snapshot` ([`Machine::snapshot`]),
    /// running at once, with the devices of `spec` in place of the
    /// snapshot's: its sockets, disks and logs. `spec` must have the same
    /// devices the snapshot's machine had.
    async fn restore(
        &self,
        _spec: LaunchSpec,
        _snapshot: &Path,
    ) -> Result<Box<dyn Machine>, DriverError> {
        Err(DriverError::Unsupported("restoring snapshots"))
    }
}

/// A VM started by a [`Driver`].
#[async_trait]
pub trait Machine: Send + Debug {
    /// Where the agent can be reached.
    fn agent_endpoint(&self) -> &AgentEndpoint;

    /// The guest console log, when the driver records one.
    fn console_log(&self) -> Option<&Path>;

    /// The hypervisor's own log, when the driver records one. Start-up
    /// errors such as a rejected configuration end up here, not on the
    /// console.
    fn vmm_log(&self) -> Option<&Path>;

    /// Waits for the machine to stop.
    async fn wait(&mut self) -> Result<MachineExit, DriverError>;

    /// Stops the machine immediately, without a guest shutdown.
    async fn kill(&mut self) -> Result<MachineExit, DriverError>;

    /// Pauses the machine and writes its memory and device state to the
    /// new directory `dir`. The machine stays paused.
    async fn snapshot(&mut self, _dir: &Path) -> Result<(), DriverError> {
        Err(DriverError::Unsupported("snapshots"))
    }
}
