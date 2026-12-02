//! Guest network configuration from the boot settings.
//!
//! Plain ioctls, no netlink library and no DHCP client: the host already
//! knows the addressing, so the interface is up before the server starts.

use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// IPv4 settings for the guest's network interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ipv4Config {
    pub(crate) address: Ipv4Addr,
    pub(crate) prefix: u8,
    pub(crate) gateway: Option<Ipv4Addr>,
    pub(crate) dns: Option<Ipv4Addr>,
}

/// Brings up loopback and, when the host sent addressing, the first network
/// interface. Problems are logged, not fatal: a VM without network is still
/// useful, and `--net none` VMs have no interface at all.
pub(crate) fn configure(config: Option<&Ipv4Config>) {
    let socket = match ControlSocket::open() {
        Ok(socket) => socket,
        Err(err) => {
            eprintln!("fvm-agent: cannot configure the network: {err}");
            return;
        }
    };
    if let Err(err) = socket.set_up("lo") {
        eprintln!("fvm-agent: cannot bring up lo: {err}");
    }
    let Some(config) = config else { return };
    let Some(interface) = first_interface() else {
        eprintln!("fvm-agent: network settings given but no network interface found");
        return;
    };
    if let Err(err) = socket.configure(&interface, config) {
        eprintln!("fvm-agent: cannot configure {interface}: {err}");
    }
    if let Some(gateway) = config.gateway {
        announce(config.address, gateway);
    }
    if let Some(dns) = config.dns
        && let Err(err) = write_resolv_conf(dns)
    {
        eprintln!("fvm-agent: cannot write /etc/resolv.conf: {err}");
    }
}

/// Makes the guest's MAC address known to the host side.
///
/// A user-mode backend such as passt learns the guest's MAC from the first
/// frame the guest sends. A guest that only listens (a server behind a
/// published port) would otherwise never be reachable. Sending one datagram
/// to the gateway's discard port makes the kernel ARP for the gateway, which
/// is enough.
fn announce(address: Ipv4Addr, gateway: Ipv4Addr) {
    const DISCARD_PORT: u16 = 9;
    let sent = std::net::UdpSocket::bind((address, 0))
        .and_then(|socket| socket.send_to(&[], (gateway, DISCARD_PORT)));
    if let Err(err) = sent {
        eprintln!("fvm-agent: cannot announce the guest on the network: {err}");
    }
}

/// Parses `10.0.2.15/24`.
pub(crate) fn parse_cidr(text: &str) -> Option<(Ipv4Addr, u8)> {
    let (address, prefix) = text.split_once('/')?;
    let prefix = prefix.parse().ok().filter(|prefix| *prefix <= 32)?;
    Some((address.parse().ok()?, prefix))
}

/// The first interface other than loopback, by name.
fn first_interface() -> Option<String> {
    let mut names: Vec<String> = fs::read_dir("/sys/class/net")
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name != "lo")
        .collect();
    names.sort();
    names.into_iter().next()
}

/// Images often ship `/etc/resolv.conf` as a symlink into a resolver's
/// runtime directory, which does not exist here; replace it with a file.
fn write_resolv_conf(dns: Ipv4Addr) -> io::Result<()> {
    match fs::remove_file("/etc/resolv.conf") {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    fs::write("/etc/resolv.conf", format!("nameserver {dns}\n"))
}

fn netmask(prefix: u8) -> Ipv4Addr {
    let bits = match prefix {
        0 => 0,
        prefix => u32::MAX << (32 - u32::from(prefix.min(32))),
    };
    Ipv4Addr::from(bits)
}

/// A socket used only to issue interface and routing ioctls.
struct ControlSocket(OwnedFd);

impl ControlSocket {
    fn open() -> io::Result<Self> {
        // SAFETY: a plain socket(2) call; the descriptor is owned right away.
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(OwnedFd::from_raw_fd(fd)))
        }
    }

    fn configure(&self, interface: &str, config: &Ipv4Config) -> io::Result<()> {
        let mut request = interface_request(interface)?;
        request.ifr_ifru.ifru_addr = sockaddr(config.address);
        self.ioctl(libc::SIOCSIFADDR as _, &mut request, "set address")?;
        request.ifr_ifru.ifru_netmask = sockaddr(netmask(config.prefix));
        self.ioctl(libc::SIOCSIFNETMASK as _, &mut request, "set netmask")?;
        self.set_up(interface)?;
        if let Some(gateway) = config.gateway {
            self.add_default_route(gateway)?;
        }
        Ok(())
    }

    fn set_up(&self, interface: &str) -> io::Result<()> {
        let mut request = interface_request(interface)?;
        self.ioctl(libc::SIOCGIFFLAGS as _, &mut request, "read flags")?;
        // SAFETY: SIOCGIFFLAGS filled the `ifru_flags` member of the union.
        unsafe {
            request.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
        }
        self.ioctl(libc::SIOCSIFFLAGS as _, &mut request, "set flags")
    }

    fn add_default_route(&self, gateway: Ipv4Addr) -> io::Result<()> {
        // SAFETY: `rtentry` is plain data; all-zero is a valid value.
        let mut route: libc::rtentry = unsafe { std::mem::zeroed() };
        route.rt_dst = sockaddr(Ipv4Addr::UNSPECIFIED);
        route.rt_genmask = sockaddr(Ipv4Addr::UNSPECIFIED);
        route.rt_gateway = sockaddr(gateway);
        route.rt_flags = libc::RTF_UP | libc::RTF_GATEWAY;
        // SAFETY: SIOCADDRT reads a fully initialised `rtentry`.
        let result = unsafe { libc::ioctl(self.0.as_raw_fd(), libc::SIOCADDRT as _, &mut route) };
        check(result, "add default route")
    }

    fn ioctl(&self, request: libc::Ioctl, ifreq: &mut libc::ifreq, what: &str) -> io::Result<()> {
        // SAFETY: every request used here reads or writes one member of a
        // correctly sized `ifreq` whose name is NUL-terminated.
        let result = unsafe { libc::ioctl(self.0.as_raw_fd(), request, ifreq) };
        check(result, what)
    }
}

fn interface_request(name: &str) -> io::Result<libc::ifreq> {
    // SAFETY: `ifreq` is plain data; all-zero is a valid value.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    if name.len() >= request.ifr_name.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "interface name too long",
        ));
    }
    for (slot, byte) in request.ifr_name.iter_mut().zip(name.bytes()) {
        *slot = byte as libc::c_char;
    }
    Ok(request)
}

fn sockaddr(address: Ipv4Addr) -> libc::sockaddr {
    let inet = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(address.octets()),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: both types are 16 bytes of plain data; for AF_INET the kernel
    // reads a `sockaddr` as a `sockaddr_in`.
    unsafe { std::mem::transmute::<libc::sockaddr_in, libc::sockaddr>(inet) }
}

fn check(result: libc::c_int, what: &str) -> io::Result<()> {
    if result < 0 {
        let err = io::Error::last_os_error();
        Err(io::Error::new(err.kind(), format!("{what}: {err}")))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cidr() {
        assert_eq!(
            parse_cidr("10.0.2.15/24"),
            Some((Ipv4Addr::new(10, 0, 2, 15), 24))
        );
        assert_eq!(parse_cidr("10.0.2.15"), None);
        assert_eq!(parse_cidr("10.0.2.15/33"), None);
        assert_eq!(parse_cidr("nope/24"), None);
    }

    #[test]
    fn netmask_from_prefix() {
        assert_eq!(netmask(24), Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(netmask(0), Ipv4Addr::UNSPECIFIED);
        assert_eq!(netmask(32), Ipv4Addr::BROADCAST);
    }
}
