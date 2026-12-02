//! Host Compute Service driver: Linux VMs on Windows, through the same
//! hypervisor platform WSL2 uses.
//!
//! **Experimental.** The document builder, the VHD footer and the hvsock
//! mapping are tested on every platform; the HCS calls compile for Windows
//! but have not booted a VM yet, because HCS needs an elevated caller and
//! fvm's privileged Windows service does not exist yet. Networking is not
//! wired: `launch` refuses a network device until gvproxy over hvsock is in
//! place.
//!
//! The VM boots like it does under Cloud Hypervisor: `LinuxKernelDirect`
//! with fvm's kernel and agent initramfs, image disks over SCSI, the console
//! on COM1 through a named pipe, and the agent on vsock port
//! [`fvm_core::agent::VSOCK_PORT`], which the host reaches as a Hyper-V
//! socket.

pub mod hvsock;
pub mod schema;
pub mod vhd;

#[cfg(windows)]
mod driver;
#[cfg(windows)]
mod system;

#[cfg(windows)]
pub use driver::HcsDriver;
