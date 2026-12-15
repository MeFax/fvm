//! Host Compute Service driver: Linux VMs on Windows, through the same
//! hypervisor platform WSL2 uses.
//!
//! HCS answers only administrators. The [`broker`] is the privileged half:
//! a Windows service that makes HCS calls for unprivileged users and nothing
//! else. [`HcsDriver`] is the half in the user's daemon: each VM is one call
//! to the broker.
//!
//! The VM boots like it does under Cloud Hypervisor: `LinuxKernelDirect`
//! with fvm's kernel and agent initramfs, image disks over SCSI (dynamic
//! VHDs), the console on COM1 through a named pipe, and the agent on vsock
//! port [`fvm_core::agent::VSOCK_PORT`], which the host reaches as a Hyper-V
//! socket.

pub mod schema;

#[cfg(windows)]
pub mod broker;
#[cfg(windows)]
mod driver;
#[cfg(windows)]
mod system;

#[cfg(windows)]
pub use driver::{HcsDriver, ServiceInfo};
