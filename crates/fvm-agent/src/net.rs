//! Guest network configuration from the boot settings.
//!
//! Plain ioctls, no netlink library. fvm usually knows the addressing, so
//! the interface is up before the server starts; a bridged guest asks the
//! network's DHCP server instead (see `dhcp`).

use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use crate::dhcp;

/// How long boot waits for a DHCP lease before going on without one; the
/// agent keeps asking in the background.
const DHCP_AT_BOOT: Duration = Duration::from_secs(8);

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
        && let Err(err) = write_resolv_conf(&[dns])
    {
        eprintln!("fvm-agent: cannot write /etc/resolv.conf: {err}");
    }
}

/// Brings up loopback and the first interface, and takes its address from
/// the network's DHCP server: waits for a lease up to `DHCP_AT_BOOT`, then
/// keeps it renewed (or keeps asking) in the background.
pub(crate) fn configure_dhcp(hostname: Option<&str>) {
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
    let Some(interface) = first_interface() else {
        eprintln!("fvm-agent: bridged, but no network interface found");
        return;
    };
    if let Err(err) = socket.set_up(&interface) {
        eprintln!("fvm-agent: cannot bring up {interface}: {err}");
        return;
    }
    // Replies come from a server the routing table knows nothing of yet.
    let _ = fs::write(
        format!("/proc/sys/net/ipv4/conf/{interface}/rp_filter"),
        "0",
    );
    let Some(mac) = mac_address(&interface) else {
        eprintln!("fvm-agent: {interface} has no MAC address");
        return;
    };
    let mut client = match dhcp::Client::new(&interface, mac, hostname) {
        Ok(client) => client,
        Err(err) => {
            eprintln!("fvm-agent: cannot start DHCP on {interface}: {err}");
            return;
        }
    };
    let lease = match client.acquire(DHCP_AT_BOOT) {
        Ok(lease) => {
            apply(&socket, &interface, &lease);
            Some(lease)
        }
        Err(err) => {
            eprintln!("fvm-agent: no address for {interface} yet: {err}; still asking");
            None
        }
    };
    let spawned = std::thread::Builder::new()
        .name("dhcp".to_owned())
        .spawn(move || keep_leased(&mut client, &socket, &interface, lease));
    if let Err(err) = spawned {
        eprintln!("fvm-agent: cannot keep the DHCP lease: {err}");
    }
}

/// Renews the lease when it is due, and takes a new one if it ends.
fn keep_leased(
    client: &mut dhcp::Client,
    socket: &ControlSocket,
    interface: &str,
    mut lease: Option<dhcp::Lease>,
) {
    loop {
        let Some(current) = lease.take() else {
            match client.acquire(Duration::from_secs(30)) {
                Ok(fresh) => {
                    apply(socket, interface, &fresh);
                    lease = Some(fresh);
                }
                Err(_) => std::thread::sleep(Duration::from_secs(10)),
            }
            continue;
        };
        let granted = Instant::now();
        std::thread::sleep(current.renew);
        let expires = granted + current.duration;
        while Instant::now() < expires {
            match client.renew(&current, Duration::from_secs(10)) {
                Ok(Some(renewed)) => {
                    if (renewed.address, renewed.prefix, renewed.router)
                        != (current.address, current.prefix, current.router)
                    {
                        apply(socket, interface, &renewed);
                    }
                    lease = Some(renewed);
                    break;
                }
                // Refused: start over.
                Ok(None) => break,
                Err(_) => {
                    let left = expires.saturating_duration_since(Instant::now());
                    std::thread::sleep(
                        (left / 2).clamp(Duration::from_secs(1), Duration::from_secs(60)),
                    );
                }
            }
        }
    }
}

fn apply(socket: &ControlSocket, interface: &str, lease: &dhcp::Lease) {
    let config = Ipv4Config {
        address: lease.address,
        prefix: lease.prefix,
        gateway: lease.router,
        dns: None,
    };
    if let Err(err) = socket.configure(interface, &config) {
        eprintln!("fvm-agent: cannot configure {interface}: {err}");
    }
    // Lets the gateway, often the host itself, learn the new address
    // before anything is sent to it.
    if let Some(router) = lease.router {
        announce(lease.address, router);
    }
    if !lease.dns.is_empty()
        && let Err(err) = write_resolv_conf(&lease.dns)
    {
        eprintln!("fvm-agent: cannot write /etc/resolv.conf: {err}");
    }
}

fn mac_address(interface: &str) -> Option<[u8; 6]> {
    let text = fs::read_to_string(format!("/sys/class/net/{interface}/address")).ok()?;
    let bytes: Vec<u8> = text
        .trim()
        .split(':')
        .map(|part| u8::from_str_radix(part, 16).ok())
        .collect::<Option<_>>()?;
    bytes.try_into().ok()
}

/// The IPv4 address of the first interface, if it has one.
pub(crate) fn current_address() -> Option<Ipv4Addr> {
    let interface = first_interface()?;
    let socket = ControlSocket::open().ok()?;
    let mut request = interface_request(&interface).ok()?;
    socket
        .ioctl(libc::SIOCGIFADDR as _, &mut request, "read address")
        .ok()?;
    // SAFETY: SIOCGIFADDR filled `ifru_addr` with an AF_INET address.
    let address = unsafe { request.ifr_ifru.ifru_addr };
    // SAFETY: both types are 16 bytes of plain data.
    let inet = unsafe { std::mem::transmute::<libc::sockaddr, libc::sockaddr_in>(address) };
    Some(Ipv4Addr::from(inet.sin_addr.s_addr.to_ne_bytes()))
}

/// After a restore from a template: tells the new network backend the
/// guest is there, as at boot.
pub(crate) fn announce_again() {
    let params = std::fs::read_to_string("/proc/cmdline")
        .map(|cmdline| crate::boot::BootParams::from_cmdline(&cmdline))
        .ok();
    if let Some(config) = params.and_then(|params| params.network)
        && let Some(gateway) = config.gateway
    {
        announce(config.address, gateway);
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
fn write_resolv_conf(servers: &[Ipv4Addr]) -> io::Result<()> {
    match fs::remove_file("/etc/resolv.conf") {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let text: String = servers
        .iter()
        .map(|server| format!("nameserver {server}\n"))
        .collect();
    fs::write("/etc/resolv.conf", text)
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
