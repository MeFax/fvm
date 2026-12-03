//! Domain types, names and ports shared by every fvm component.
//!
//! This crate knows nothing about a particular hypervisor or host OS. Drivers
//! and transports live in their own crates and implement the traits defined
//! here, so the rest of fvm never needs `#[cfg(target_os)]`.

pub mod agent;
pub mod brand;
pub mod cmdline;
pub mod driver;
pub mod duration;
pub mod host;
pub mod network;
pub mod paths;
pub mod resources;
pub mod share;
pub mod vm;
