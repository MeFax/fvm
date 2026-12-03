//! Guest networking: modes, addressing and port forwards.
//!
//! The guest always sees the same private network, like QEMU's user mode:
//! it is `10.0.2.15/24`, the gateway is `10.0.2.2` and DNS is `10.0.2.3`. The
//! host side decides what the guest may actually reach.

use std::fmt;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::str::FromStr;

use thiserror::Error;

use crate::cmdline::{InvalidParam, KernelCmdline, key};

/// What the guest may reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetworkMode {
    /// No network device at all.
    None,
    /// Internet access only: the host, its LAN and other internal
    /// addresses (private, loopback, link-local, CGNAT) are refused, except
    /// the host's DNS resolvers on port 53.
    #[default]
    Nat,
    /// Unfiltered: the guest reaches whatever the host can, and the gateway
    /// address leads to services on the host's loopback.
    Open,
    /// A TAP device on a bridge of the host (Linux): the guest is one more
    /// machine on that network, addressed by its DHCP server.
    Bridge,
}

/// The guest's IPv4 configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestAddressing {
    /// Guest address.
    pub address: Ipv4Addr,
    /// Prefix length of the guest network.
    pub prefix: u8,
    /// Default gateway.
    pub gateway: Ipv4Addr,
    /// DNS server the guest queries; the host forwards it.
    pub dns: Ipv4Addr,
}

impl Default for GuestAddressing {
    fn default() -> Self {
        Self {
            address: Ipv4Addr::new(10, 0, 2, 15),
            prefix: 24,
            gateway: Ipv4Addr::new(10, 0, 2, 2),
            dns: Ipv4Addr::new(10, 0, 2, 3),
        }
    }
}

impl GuestAddressing {
    /// Writes the configuration as boot settings for the agent.
    pub fn write_to(&self, cmdline: &mut KernelCmdline) -> Result<(), InvalidParam> {
        cmdline
            .set(key::IP, &format!("{}/{}", self.address, self.prefix))?
            .set(key::GATEWAY, &self.gateway.to_string())?
            .set(key::DNS, &self.dns.to_string())?;
        Ok(())
    }
}

/// Transport protocol of a port forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// TCP.
    Tcp,
    /// UDP.
    Udp,
}

/// A host port forwarded to a guest port, e.g. `8080:80` or `5353:53/udp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortForward {
    /// Protocol of both ends.
    pub protocol: Protocol,
    /// Port opened on the host.
    pub host: u16,
    /// Port in the guest that receives the traffic.
    pub guest: u16,
}

/// A string that is not a valid port forward.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("invalid port forward `{0}`: expected HOST:GUEST, optionally with /tcp or /udp")]
pub struct InvalidPortForward(String);

impl FromStr for PortForward {
    type Err = InvalidPortForward;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidPortForward(input.to_owned());
        let (ports, protocol) = match input.rsplit_once('/') {
            Some((ports, "tcp")) => (ports, Protocol::Tcp),
            Some((ports, "udp")) => (ports, Protocol::Udp),
            Some(_) => return Err(invalid()),
            None => (input, Protocol::Tcp),
        };
        let (host, guest) = ports.split_once(':').ok_or_else(invalid)?;
        let port = |text: &str| text.parse::<u16>().ok().filter(|port| *port != 0);
        Ok(Self {
            protocol,
            host: port(host).ok_or_else(invalid)?,
            guest: port(guest).ok_or_else(invalid)?,
        })
    }
}

impl fmt::Display for PortForward {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let protocol = match self.protocol {
            Protocol::Tcp => "tcp",
            Protocol::Udp => "udp",
        };
        write!(f, "{}:{}/{protocol}", self.host, self.guest)
    }
}

/// How a VM's network device connects to the host side.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NetworkAttachment {
    /// A vhost-user network backend listening on a unix socket (passt).
    VhostUser {
        /// Socket of the backend.
        socket: PathBuf,
    },
    /// An open TAP device, which the VMM inherits.
    TapFd {
        /// The descriptor, open in this process.
        fd: i32,
        /// The guest's MAC address.
        mac: [u8; 6],
    },
}

/// A MAC address as `02:ab:cd:ef:01:23`.
pub fn format_mac(mac: [u8; 6]) -> String {
    mac.iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// A stable, locally administered MAC address for a VM, from its id, so
/// a DHCP server hands a restarted VM the same address.
pub fn mac_for(id: &str) -> [u8; 6] {
    let mut mac = [0x02, 0, 0, 0, 0, 0];
    let bytes = id.as_bytes();
    for (index, slot) in mac.iter_mut().skip(1).enumerate() {
        let pair = bytes.get(index * 2..index * 2 + 2).unwrap_or(b"00");
        *slot = std::str::from_utf8(pair)
            .ok()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            .unwrap_or_else(|| {
                pair.iter()
                    .fold(0u8, |acc, byte| acc.wrapping_mul(31) ^ byte)
            });
    }
    mac
}

/// Whether `name` can be a Linux network interface: 1 to 15 bytes, none of
/// them `/`, whitespace or `:`.
pub fn valid_interface_name(name: &str) -> bool {
    (1..=15).contains(&name.len())
        && name != "."
        && name != ".."
        && !name
            .bytes()
            .any(|byte| byte == b'/' || byte == b':' || byte.is_ascii_whitespace() || byte < 0x20)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macs_are_local_and_stable() {
        assert_eq!(
            mac_for("b2b10bbbc9b6"),
            [0x02, 0xb2, 0xb1, 0x0b, 0xbb, 0xc9]
        );
        assert_eq!(format_mac(mac_for("b2b10bbbc9b6")), "02:b2:b1:0b:bb:c9");
        assert_eq!(mac_for("zz")[0], 0x02);
        assert!(valid_interface_name("br0"));
        assert!(!valid_interface_name("a/b"));
        assert!(!valid_interface_name("sixteen-chars-xx"));
    }

    #[test]
    fn parses_port_forwards() {
        assert_eq!(
            "8080:80".parse(),
            Ok(PortForward {
                protocol: Protocol::Tcp,
                host: 8080,
                guest: 80
            })
        );
        assert_eq!(
            "5353:53/udp".parse(),
            Ok(PortForward {
                protocol: Protocol::Udp,
                host: 5353,
                guest: 53
            })
        );
        for bad in ["80", "0:80", "80:0", "a:b", "80:80/sctp", "99999:80"] {
            assert!(bad.parse::<PortForward>().is_err(), "{bad}");
        }
    }

    #[test]
    fn addressing_becomes_boot_settings() -> Result<(), InvalidParam> {
        let mut cmdline = KernelCmdline::new();
        GuestAddressing::default().write_to(&mut cmdline)?;
        assert_eq!(
            cmdline.to_string(),
            "fvm.ip=10.0.2.15/24 fvm.gateway=10.0.2.2 fvm.dns=10.0.2.3"
        );
        Ok(())
    }
}
