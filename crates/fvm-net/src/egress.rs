//! Keeps `nat` guests off internal networks.
//!
//! passt turns guest traffic into sockets of the calling user, so on its own
//! it lets a guest reach whatever the host can: other machines on the LAN,
//! services on the host's own addresses, cloud metadata at 169.254.169.254.
//! fvm closes that without root by supervising passt with a seccomp
//! user-notification filter: every system call that names a destination
//! (`connect`, and the `send*` calls that carry an address) waits while fvm
//! reads the address from passt's memory, then either continues or fails
//! with `ENETUNREACH`.
//!
//! Deciding on passt's system calls rather than on guest packets covers TCP,
//! UDP and ICMP alike, and the guest has no way around it: it never touches
//! the host's network stack except through passt.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod filter;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(crate) use filter::{Filter, Supervisor, probe};
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub(crate) use unsupported::{Filter, Supervisor, probe};

/// Where the filter cannot run, `nat` refuses to start rather than run open.
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod unsupported {
    use std::io;
    use std::process::Command;

    use super::EgressPolicy;

    #[derive(Debug)]
    pub(crate) struct Filter;

    #[derive(Debug)]
    pub(crate) struct Supervisor;

    pub(crate) fn probe() -> io::Result<()> {
        Filter::new().map(drop)
    }

    impl Filter {
        pub(crate) fn new() -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "egress filtering needs Linux on x86_64 or aarch64",
            ))
        }

        pub(crate) fn attach(&self, _command: &mut Command) {}

        pub(crate) fn supervise(
            self,
            _policy: EgressPolicy,
            _name: &str,
        ) -> io::Result<Supervisor> {
            Ok(Supervisor)
        }
    }
}

/// Where the host's resolvers are listed; passt reads the same file.
const RESOLV_CONF: &str = "/etc/resolv.conf";
/// The one port internal resolvers stay reachable on.
const DNS_PORT: u16 = 53;

/// Which destinations a `nat` guest may reach.
#[derive(Debug, Clone, Default)]
pub(crate) struct EgressPolicy {
    /// Internal destinations that stay reachable: the host's resolvers on
    /// port 53, so that passt's DNS forwarding keeps working.
    exceptions: Vec<SocketAddr>,
    /// Every address of this machine, public ones included.
    host: Vec<IpAddr>,
}

impl EgressPolicy {
    pub(crate) fn new(exceptions: Vec<SocketAddr>, host: Vec<IpAddr>) -> Self {
        Self {
            exceptions: exceptions
                .into_iter()
                .map(|allowed| SocketAddr::new(canonical(allowed.ip()), allowed.port()))
                .collect(),
            host: host.into_iter().map(canonical).collect(),
        }
    }

    /// The policy for this machine: its resolvers and its own addresses.
    pub(crate) fn for_host() -> Self {
        let resolvers = std::fs::read_to_string(RESOLV_CONF)
            .map(|text| nameservers(&text))
            .unwrap_or_default();
        Self::new(
            resolvers
                .into_iter()
                .map(|ip| SocketAddr::new(ip, DNS_PORT))
                .collect(),
            host_addresses(),
        )
    }

    /// Whether the guest may reach `destination`.
    pub(crate) fn permits(&self, destination: SocketAddr) -> bool {
        let ip = canonical(destination.ip());
        let excepted = self
            .exceptions
            .iter()
            .any(|allowed| allowed.ip() == ip && allowed.port() == destination.port());
        excepted || !(is_internal(ip) || self.host.contains(&ip))
    }
}

/// Addresses that lead to this machine or to networks behind it rather than
/// to the internet.
pub(crate) fn is_internal(ip: IpAddr) -> bool {
    match canonical(ip) {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_multicast()
                || a == 0
                // Carrier-grade NAT, also used by Tailscale and similar VPNs.
                || (a == 100 && (b & 0xc0) == 64)
                // IETF protocol assignments.
                || (a == 192 && b == 0 && c == 0)
                // Benchmarking, used on some internal networks.
                || (a == 198 && (b & 0xfe) == 18)
                // Reserved, including the limited broadcast address.
                || a >= 240
        }
        IpAddr::V6(ip) => {
            let first = ip.segments()[0];
            ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_multicast()
                // Unique local.
                || (first & 0xfe00) == 0xfc00
                // Link-local and the deprecated site-local.
                || (first & 0xffc0) == 0xfe80
                || (first & 0xffc0) == 0xfec0
        }
    }
}

/// The IPv4 address an IPv6 address stands for, if it embeds one: mapped
/// (`::ffff:a.b.c.d`), the NAT64 well-known prefix (`64:ff9b::/96`) and the
/// deprecated compatible form (`::a.b.c.d`).
fn canonical(ip: IpAddr) -> IpAddr {
    let IpAddr::V6(v6) = ip else { return ip };
    if let Some(v4) = v6.to_ipv4_mapped() {
        return IpAddr::V4(v4);
    }
    let segments = v6.segments();
    let embedded = || {
        let [.., hi, lo] = segments;
        Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo))
    };
    if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return IpAddr::V4(embedded());
    }
    if segments[..6] == [0; 6] && !v6.is_unspecified() && !v6.is_loopback() {
        return IpAddr::V4(embedded());
    }
    IpAddr::V6(v6)
}

/// `nameserver` entries of a resolv.conf, without IPv6 zone suffixes.
fn nameservers(resolv_conf: &str) -> Vec<IpAddr> {
    resolv_conf
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            if words.next()? != "nameserver" {
                return None;
            }
            words.next()?.split('%').next()?.parse().ok()
        })
        .collect()
}

/// A socket address as the kernel lays it out (`struct sockaddr_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SockAddr {
    /// An IPv4 or IPv6 destination.
    Ip(SocketAddr),
    /// Another family (Unix, netlink, `AF_UNSPEC`): not network egress.
    Other,
    /// Too short for its family; the kernel would reject it.
    Invalid,
}

impl SockAddr {
    /// Parses a `struct sockaddr` of `bytes.len()` bytes.
    pub(crate) fn parse(bytes: &[u8]) -> Self {
        const INET: u16 = 2; // AF_INET
        const INET6: u16 = 10; // AF_INET6
        // IPv6 addresses may omit the scope id (SIN6_LEN_RFC2133).
        const INET6_MIN: usize = 24;
        let Some(family) = bytes.get(..2) else {
            return Self::Invalid;
        };
        let port = || u16::from_be_bytes([bytes[2], bytes[3]]);
        match u16::from_ne_bytes([family[0], family[1]]) {
            INET if bytes.len() >= 16 => {
                let octets: [u8; 4] = bytes[4..8].try_into().expect("four bytes");
                Self::Ip(SocketAddr::new(Ipv4Addr::from(octets).into(), port()))
            }
            INET6 if bytes.len() >= INET6_MIN => {
                let octets: [u8; 16] = bytes[8..24].try_into().expect("sixteen bytes");
                Self::Ip(SocketAddr::new(Ipv6Addr::from(octets).into(), port()))
            }
            INET | INET6 => Self::Invalid,
            _ => Self::Other,
        }
    }
}

/// The addresses of this machine's interfaces.
#[cfg(target_os = "linux")]
fn host_addresses() -> Vec<IpAddr> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs only writes the list head; it is freed below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Vec::new();
    }
    let mut addresses = Vec::new();
    let mut cursor = list;
    while !cursor.is_null() {
        // SAFETY: `cursor` is a node of the list getifaddrs returned, which
        // stays valid until freeifaddrs.
        let entry = unsafe { &*cursor };
        if !entry.ifa_addr.is_null() {
            // SAFETY: `ifa_addr` points to a socket address whose size
            // matches its family; only that many bytes are read.
            let bytes = unsafe {
                let len = match i32::from((*entry.ifa_addr).sa_family) {
                    libc::AF_INET => size_of::<libc::sockaddr_in>(),
                    libc::AF_INET6 => size_of::<libc::sockaddr_in6>(),
                    _ => 0,
                };
                std::slice::from_raw_parts(entry.ifa_addr.cast::<u8>(), len)
            };
            if let SockAddr::Ip(address) = SockAddr::parse(bytes) {
                addresses.push(canonical(address.ip()));
            }
        }
        cursor = entry.ifa_next;
    }
    // SAFETY: `list` came from getifaddrs and is freed exactly once.
    unsafe { libc::freeifaddrs(list) };
    addresses
}

#[cfg(not(target_os = "linux"))]
fn host_addresses() -> Vec<IpAddr> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("valid address")
    }

    #[test]
    fn internal_ranges() {
        for internal in [
            "0.0.0.0",
            "10.1.2.3",
            "127.0.0.53",
            "100.64.0.1",
            "100.127.255.254",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "198.18.0.1",
            "224.0.0.251",
            "255.255.255.255",
            "::",
            "::1",
            "fd00::1",
            "fe80::1",
            "ff02::1",
            "::ffff:192.168.1.1",
            "64:ff9b::a00:1",
            "::10.0.0.1",
        ] {
            assert!(is_internal(ip(internal)), "{internal} should be internal");
        }
        for external in [
            "1.1.1.1",
            "100.63.255.255",
            "100.128.0.1",
            "172.32.0.1",
            "8.8.8.8",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
            "64:ff9b::808:808",
        ] {
            assert!(!is_internal(ip(external)), "{external} should be external");
        }
    }

    #[test]
    fn resolvers_stay_reachable_on_port_53_only() {
        let policy = EgressPolicy::new(vec!["192.168.1.1:53".parse().expect("valid")], vec![]);
        assert!(policy.permits("192.168.1.1:53".parse().expect("valid")));
        assert!(policy.permits("[::ffff:192.168.1.1]:53".parse().expect("valid")));
        assert!(!policy.permits("192.168.1.1:80".parse().expect("valid")));
        assert!(!policy.permits("192.168.1.2:53".parse().expect("valid")));
        assert!(policy.permits("1.1.1.1:443".parse().expect("valid")));
    }

    #[test]
    fn host_addresses_are_refused_even_when_public() {
        let policy = EgressPolicy::new(vec![], vec![ip("203.0.113.7")]);
        assert!(!policy.permits("203.0.113.7:22".parse().expect("valid")));
        assert!(policy.permits("203.0.113.8:22".parse().expect("valid")));
    }

    #[test]
    fn parses_resolv_conf() {
        let text = "# comment\nnameserver 127.0.0.53\noptions edns0\nnameserver fe80::1%eth0\nsearch lan\n";
        assert_eq!(nameservers(text), vec![ip("127.0.0.53"), ip("fe80::1")]);
    }

    #[test]
    fn parses_socket_addresses() {
        let mut v4 = [0u8; 16];
        v4[..2].copy_from_slice(&2u16.to_ne_bytes());
        v4[2..4].copy_from_slice(&443u16.to_be_bytes());
        v4[4..8].copy_from_slice(&[10, 0, 0, 1]);
        assert_eq!(
            SockAddr::parse(&v4),
            SockAddr::Ip("10.0.0.1:443".parse().expect("valid"))
        );
        assert_eq!(SockAddr::parse(&v4[..8]), SockAddr::Invalid);

        let mut v6 = [0u8; 28];
        v6[..2].copy_from_slice(&10u16.to_ne_bytes());
        v6[2..4].copy_from_slice(&53u16.to_be_bytes());
        v6[8..24].copy_from_slice(&ip_octets("fd00::2"));
        assert_eq!(
            SockAddr::parse(&v6[..24]),
            SockAddr::Ip("[fd00::2]:53".parse().expect("valid"))
        );

        let unix = 1u16.to_ne_bytes();
        assert_eq!(SockAddr::parse(&unix), SockAddr::Other);
        assert_eq!(SockAddr::parse(&[2]), SockAddr::Invalid);
    }

    fn ip_octets(text: &str) -> [u8; 16] {
        text.parse::<Ipv6Addr>().expect("valid").octets()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn finds_loopback_among_host_addresses() {
        assert!(host_addresses().contains(&ip("127.0.0.1")));
    }
}
