//! The kernel command line fvm hands to the guest.
//!
//! The host writes boot settings as `fvm.<key>=<value>` parameters and the
//! agent reads them back before anything else is available. Only settings
//! that are safe to expose belong here: the command line is world-readable
//! inside the guest (`/proc/cmdline`). Secrets travel over the agent channel.

use std::fmt;

use thiserror::Error;

use crate::brand::CMDLINE_PREFIX;

/// Keys the agent understands, without the `fvm.` prefix.
pub mod key {
    /// Block device holding the root file system, e.g. `/dev/vda`.
    pub const ROOT: &str = "root";
    /// File system type of the root device, e.g. `ext4`.
    pub const ROOT_FS: &str = "rootfs";
    /// Hostname of the guest.
    pub const HOSTNAME: &str = "hostname";
    /// Block device (ext4) holding the writable layer, e.g. `/dev/vdb`.
    pub const RW: &str = "rw";
    /// IPv4 address and prefix of the guest's network interface, e.g.
    /// `10.0.2.15/24`, or `dhcp` to ask the network it is bridged to.
    pub const IP: &str = "ip";
    /// IPv4 default gateway.
    pub const GATEWAY: &str = "gateway";
    /// IPv4 DNS server.
    pub const DNS: &str = "dns";
    /// How the network reaches the guest when it is not a virtio-net device:
    /// `vsock` makes the agent bridge a TAP device to
    /// [`crate::agent::NET_VSOCK_PORT`].
    pub const NET: &str = "net";
    /// `1` on the first boot of a fork: give the guest a machine id and SSH
    /// host keys of its own instead of its source's.
    pub const REIDENTIFY: &str = "reidentify";
    /// `systemd`: hand PID 1 to the image's systemd once the agent is up.
    pub const INIT: &str = "init";
}

/// A kernel command line under construction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KernelCmdline {
    params: Vec<String>,
}

/// A parameter that cannot be put on a kernel command line.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("kernel command line parameter `{0}` must be non-empty and contain no whitespace")]
pub struct InvalidParam(pub String);

impl KernelCmdline {
    /// Creates an empty command line.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a raw kernel parameter such as `console=ttyS0`.
    pub fn push(&mut self, param: impl Into<String>) -> Result<&mut Self, InvalidParam> {
        let param = param.into();
        if param.is_empty() || param.chars().any(char::is_whitespace) {
            return Err(InvalidParam(param));
        }
        self.params.push(param);
        Ok(self)
    }

    /// Appends an fvm boot setting, written as `fvm.<key>=<value>`.
    pub fn set(&mut self, key: &str, value: &str) -> Result<&mut Self, InvalidParam> {
        if value.is_empty() {
            return Err(InvalidParam(format!("{CMDLINE_PREFIX}{key}=")));
        }
        self.push(format!("{CMDLINE_PREFIX}{key}={value}"))
    }

    /// Iterates over the parameters in order.
    pub fn params(&self) -> impl Iterator<Item = &str> {
        self.params.iter().map(String::as_str)
    }
}

impl fmt::Display for KernelCmdline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.params.join(" "))
    }
}

/// Reads the fvm boot settings back from a command line, in the guest.
///
/// Unknown parameters are ignored; a repeated key keeps its last value,
/// matching how the kernel treats its own parameters.
pub fn parse(cmdline: &str) -> impl Iterator<Item = (&str, &str)> {
    cmdline.split_whitespace().filter_map(|param| {
        let setting = param.strip_prefix(CMDLINE_PREFIX)?;
        setting.split_once('=')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_renders_in_order() -> Result<(), InvalidParam> {
        let mut cmdline = KernelCmdline::new();
        cmdline.push("console=ttyS0")?.set(key::ROOT, "/dev/vda")?;
        assert_eq!(cmdline.to_string(), "console=ttyS0 fvm.root=/dev/vda");
        Ok(())
    }

    #[test]
    fn rejects_whitespace_and_empty_values() {
        let mut cmdline = KernelCmdline::new();
        assert!(cmdline.push("a b").is_err());
        assert!(cmdline.set(key::HOSTNAME, "").is_err());
        assert!(cmdline.set(key::HOSTNAME, "my host").is_err());
    }

    #[test]
    fn parse_reads_only_fvm_settings() {
        let found: Vec<_> =
            parse("quiet fvm.root=/dev/vda console=ttyS0 fvm.hostname=lab fvm.broken").collect();
        assert_eq!(found, vec![("root", "/dev/vda"), ("hostname", "lab")]);
    }
}
