//! Boot settings the host passed on the kernel command line.

use std::net::Ipv4Addr;

use fvm_core::cmdline::{self, key};

use crate::net::{self, Ipv4Config};

/// Settings read from `/proc/cmdline`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BootParams {
    /// Root block device; `None` keeps running from the initramfs.
    pub(crate) root: Option<String>,
    /// File system type of the root device.
    pub(crate) root_fs: String,
    /// Hostname to set.
    pub(crate) hostname: Option<String>,
    /// Device for the writable layer; `None` keeps writes in memory.
    pub(crate) rw: Option<String>,
    /// Network addressing; `None` when the VM has no network.
    pub(crate) network: Option<Ipv4Config>,
    /// Take the address from the network's DHCP server (`bridge` mode).
    pub(crate) dhcp: bool,
    /// The VM has no network device: bridge a TAP device over vsock.
    pub(crate) net_over_vsock: bool,
    /// First boot of a fork: new machine id and SSH host keys.
    pub(crate) reidentify: bool,
    /// Hand PID 1 to the image's systemd once the agent is up.
    pub(crate) systemd: bool,
}

impl BootParams {
    pub(crate) fn from_cmdline(cmdline: &str) -> Self {
        let mut params = Self {
            root: None,
            root_fs: "ext4".to_owned(),
            hostname: None,
            rw: None,
            network: None,
            dhcp: false,
            net_over_vsock: false,
            reidentify: false,
            systemd: false,
        };
        let (mut cidr, mut gateway, mut dns) = (None, None, None);
        for (name, value) in cmdline::parse(cmdline) {
            match name {
                key::ROOT => params.root = Some(value.to_owned()),
                key::ROOT_FS => value.clone_into(&mut params.root_fs),
                key::HOSTNAME => params.hostname = Some(value.to_owned()),
                key::RW => params.rw = Some(value.to_owned()),
                key::IP if value == "dhcp" => params.dhcp = true,
                key::IP => cidr = net::parse_cidr(value),
                key::GATEWAY => gateway = value.parse::<Ipv4Addr>().ok(),
                key::DNS => dns = value.parse::<Ipv4Addr>().ok(),
                key::NET => params.net_over_vsock = value == "vsock",
                key::REIDENTIFY => params.reidentify = value == "1",
                key::INIT => params.systemd = value == "systemd",
                _ => {}
            }
        }
        params.network = cidr.map(|(address, prefix)| Ipv4Config {
            address,
            prefix,
            gateway,
            dns,
        });
        params
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_known_settings_and_defaults_the_rest() {
        let params = BootParams::from_cmdline("console=ttyS0 fvm.root=/dev/vda fvm.hostname=lab");
        assert_eq!(params.root.as_deref(), Some("/dev/vda"));
        assert_eq!(params.root_fs, "ext4");
        assert_eq!(params.hostname.as_deref(), Some("lab"));
        assert_eq!(params.network, None);
    }

    #[test]
    fn systemd_is_asked_for_by_name() {
        assert!(BootParams::from_cmdline("fvm.init=systemd net.ifnames=0").systemd);
        assert!(!BootParams::from_cmdline("fvm.init=other").systemd);
        assert!(!BootParams::from_cmdline("fvm.root=/dev/vda").systemd);
    }

    #[test]
    fn empty_cmdline_stays_in_initramfs() {
        assert_eq!(BootParams::from_cmdline("quiet").root, None);
    }

    #[test]
    fn bridged_guests_ask_dhcp() {
        let params = BootParams::from_cmdline("fvm.ip=dhcp fvm.hostname=lab");
        assert!(params.dhcp);
        assert_eq!(params.network, None);
    }

    #[test]
    fn reads_network_settings() {
        let params =
            BootParams::from_cmdline("fvm.ip=10.0.2.15/24 fvm.gateway=10.0.2.2 fvm.dns=10.0.2.3");
        assert_eq!(
            params.network,
            Some(Ipv4Config {
                address: Ipv4Addr::new(10, 0, 2, 15),
                prefix: 24,
                gateway: Some(Ipv4Addr::new(10, 0, 2, 2)),
                dns: Some(Ipv4Addr::new(10, 0, 2, 3)),
            })
        );
    }
}
