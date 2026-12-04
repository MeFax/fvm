//! Host side of guest networking.
//!
//! - **Linux:** [passt](https://passt.top) in vhost-user mode. The guest gets
//!   a real virtio-net device, and passt turns its traffic into ordinary
//!   sockets of the calling user: no root, no TAP device, no bridge. In
//!   `nat`, a seccomp supervisor refuses passt's connections to internal
//!   addresses (see `egress`).
//! - **Windows:** [gvproxy](https://github.com/containers/gvisor-tap-vsock),
//!   a user-mode network stack, one per VM. Hyper-V VMs get no network
//!   device without administrator rights, so the agent bridges a TAP device
//!   in the guest to a Hyper-V socket, and fvm relays the frames to gvproxy,
//!   dropping those a `nat` guest may not send (see `frames`).
//!
//! Both give the guest a real interface, so tools that need one (ping,
//! nmap's connect scans, VPN clients) work unchanged, and both refuse the
//! same destinations in `nat` (see `policy`).

// The frame filter serves gvproxy, the Windows backend; it is plain
// parsing, tested everywhere.
#[cfg_attr(not(windows), allow(dead_code))]
mod frames;
mod policy;
mod taps;

#[cfg(target_os = "linux")]
pub mod bridge;
#[cfg(unix)]
mod egress;
#[cfg(windows)]
mod gvproxy;
#[cfg(unix)]
mod passt;

use std::path::PathBuf;

use fvm_core::network::{GuestAddressing, NetworkMode, PortForward};
use thiserror::Error;

pub use crate::taps::{Frame, Taps};

#[cfg(windows)]
pub use crate::gvproxy::{GvProxy as Backend, GvProxyNetwork as Network};
#[cfg(unix)]
pub use crate::passt::{Passt as Backend, PasstNetwork, probe_egress_filter};

/// A VM's running network.
#[cfg(unix)]
#[derive(Debug)]
pub enum Network {
    /// passt, for `nat` and `open`.
    Passt(PasstNetwork),
    /// A TAP device on a bridge, for `bridge`.
    #[cfg(target_os = "linux")]
    Bridge(bridge::BridgeNetwork),
}

#[cfg(unix)]
impl Network {
    /// What the VMM attaches the guest's network device to.
    pub fn attachment(&self) -> Option<&fvm_core::network::NetworkAttachment> {
        match self {
            Self::Passt(network) => network.attachment(),
            #[cfg(target_os = "linux")]
            Self::Bridge(network) => network.attachment(),
        }
    }

    /// Live copies of the guest's frames, where the host relays them; both
    /// backends here carry frames without fvm in the path.
    pub fn taps(&self) -> Option<Taps> {
        match self {
            Self::Passt(network) => network.taps(),
            #[cfg(target_os = "linux")]
            Self::Bridge(_) => None,
        }
    }

    /// Resolves when the backend process exits; never for a TAP device,
    /// which has none.
    pub async fn exited(&mut self) {
        match self {
            Self::Passt(network) => network.exited().await,
            #[cfg(target_os = "linux")]
            Self::Bridge(_) => std::future::pending().await,
        }
    }

    /// Finishes the connection once the guest's agent answers.
    pub async fn attach_guest(
        &mut self,
        agent: &fvm_core::driver::AgentEndpoint,
    ) -> Result<(), NetworkError> {
        match self {
            Self::Passt(network) => network.attach_guest(agent).await,
            #[cfg(target_os = "linux")]
            Self::Bridge(network) => network.attach_guest(agent).await,
        }
    }
}

/// The network a VM should get.
#[derive(Debug, Clone)]
pub struct NetworkSpec {
    /// What the guest may reach. Must not be [`NetworkMode::None`].
    pub mode: NetworkMode,
    /// Guest-side addressing; take it from `Backend::addressing`.
    pub addressing: GuestAddressing,
    /// Host ports forwarded into the guest.
    pub forwards: Vec<PortForward>,
    /// Record the guest's traffic to this pcap file.
    pub capture: Option<PathBuf>,
    /// The VM's private directory, for the socket and log.
    pub state_dir: PathBuf,
}

/// Network backend failure.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum NetworkError {
    /// The spec asks for no network; there is nothing to start.
    #[error("network mode `none` needs no backend")]
    NothingToStart,
    /// The backend could not be started.
    #[error("cannot start {program}")]
    Spawn {
        /// Program that failed to start.
        program: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The backend started but did not become ready.
    #[error("the network backend did not start: {log}")]
    Startup {
        /// Tail of the backend's log.
        log: String,
    },
    /// The filter that keeps `nat` guests off internal networks could not
    /// be set up.
    #[error("cannot filter the guest's traffic")]
    Egress(#[source] std::io::Error),
    /// No TAP device could be had for `bridge` mode.
    #[error("{0}")]
    Bridge(String),
    /// Any other I/O failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
