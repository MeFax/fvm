//! VM disks without host tools.
//!
//! [`ext4`] writes an ext4 file system straight from a tar archive, or an
//! empty one, the way `mkfs.ext4 -d` would but in-process and on any host.
//! The result goes to a [`Sink`]: a raw image file ([`RawFile`]) for Cloud
//! Hypervisor, or a dynamic VHD ([`vhd::DynamicVhd`]) for Hyper-V, which
//! attaches nothing else.

mod copy;
pub mod ext4;
mod sink;
pub mod vhd;

pub use crate::copy::copy_disk;
pub use crate::sink::{MemoryDisk, RawFile, Sink};
