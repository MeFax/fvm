//! Deciding on the guest's Ethernet frames, for backends that see them
//! (gvproxy on Windows).
//!
//! The frame carries the real destination: gvproxy terminates the guest's
//! connections in its own network stack and opens matching sockets on the
//! host, so a frame that never reaches gvproxy never reaches the network. In
//! `nat`, frames to internal destinations are dropped, as passt's calls to
//! them fail on Linux. gvproxy's own gateway gets DNS only: it also serves an
//! HTTP API on port 80 that would let the guest open ports on the host.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use fvm_core::network::NetworkMode;

use crate::policy::EgressPolicy;

const ETHER_HEADER: usize = 14;
const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_ARP: u16 = 0x0806;
const PROTO_ICMP: u8 = 1;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;
const DNS_PORT: u16 = 53;

/// What a guest may send.
#[derive(Debug, Clone)]
pub(crate) struct FrameFilter {
    mode: NetworkMode,
    gateway: Ipv4Addr,
    policy: EgressPolicy,
}

impl FrameFilter {
    pub(crate) fn new(mode: NetworkMode, gateway: Ipv4Addr, policy: EgressPolicy) -> Self {
        Self {
            mode,
            gateway,
            policy,
        }
    }

    /// Whether `frame`, sent by the guest, may go on.
    pub(crate) fn permits(&self, frame: &[u8]) -> bool {
        match self.mode {
            NetworkMode::Open => true,
            NetworkMode::None => false,
            NetworkMode::Nat => self.permits_nat(frame),
        }
    }

    fn permits_nat(&self, frame: &[u8]) -> bool {
        let Some(ethertype) = frame.get(12..14) else {
            return false;
        };
        match u16::from_be_bytes([ethertype[0], ethertype[1]]) {
            // Address resolution stays on the virtual link.
            ETHERTYPE_ARP => true,
            ETHERTYPE_IPV4 => self.permits_ipv4(&frame[ETHER_HEADER..]),
            // gvproxy is set up for IPv4 only; anything else has no business
            // leaving the guest.
            _ => false,
        }
    }

    fn permits_ipv4(&self, packet: &[u8]) -> bool {
        if packet.len() < 20 || packet[0] >> 4 != 4 {
            return false;
        }
        let header = usize::from(packet[0] & 0x0f) * 4;
        let protocol = packet[9];
        let destination = Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]);
        // Later fragments carry no ports; only the first one is judged.
        let first_fragment = u16::from_be_bytes([packet[6], packet[7]]) & 0x1fff == 0;
        let port = match (protocol, first_fragment) {
            (PROTO_TCP | PROTO_UDP, true) => packet
                .get(header + 2..header + 4)
                .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]])),
            _ => None,
        };
        if destination == self.gateway {
            return protocol == PROTO_ICMP || port == Some(DNS_PORT);
        }
        self.policy
            .permits(SocketAddr::new(IpAddr::V4(destination), port.unwrap_or(0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);

    fn filter(mode: NetworkMode) -> FrameFilter {
        let host = vec!["203.0.113.7".parse().expect("valid")];
        FrameFilter::new(mode, GATEWAY, EgressPolicy::new(Vec::new(), host))
    }

    /// An Ethernet frame with an IPv4 packet to `destination:port`.
    fn ipv4(protocol: u8, destination: [u8; 4], port: u16) -> Vec<u8> {
        let mut frame = vec![0u8; ETHER_HEADER + 20 + 8];
        frame[12..14].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        let ip = &mut frame[ETHER_HEADER..];
        ip[0] = 0x45;
        ip[9] = protocol;
        ip[12..16].copy_from_slice(&[10, 0, 2, 15]);
        ip[16..20].copy_from_slice(&destination);
        ip[22..24].copy_from_slice(&port.to_be_bytes());
        frame
    }

    #[test]
    fn nat_reaches_the_internet_and_the_gateway_resolver_only() {
        let nat = filter(NetworkMode::Nat);
        assert!(nat.permits(&ipv4(PROTO_TCP, [1, 1, 1, 1], 443)));
        assert!(nat.permits(&ipv4(PROTO_UDP, [8, 8, 8, 8], 53)));
        assert!(nat.permits(&ipv4(PROTO_UDP, [10, 0, 2, 2], 53)));
        assert!(nat.permits(&ipv4(PROTO_ICMP, [10, 0, 2, 2], 0)));
        // gvproxy's HTTP API on the gateway.
        assert!(!nat.permits(&ipv4(PROTO_TCP, [10, 0, 2, 2], 80)));
        // The host's loopback behind gvproxy, the LAN, cloud metadata, the
        // host's own public address.
        assert!(!nat.permits(&ipv4(PROTO_TCP, [10, 0, 2, 254], 22)));
        assert!(!nat.permits(&ipv4(PROTO_TCP, [192, 168, 1, 1], 80)));
        assert!(!nat.permits(&ipv4(PROTO_TCP, [169, 254, 169, 254], 80)));
        assert!(!nat.permits(&ipv4(PROTO_TCP, [203, 0, 113, 7], 22)));
    }

    #[test]
    fn nat_keeps_arp_and_drops_everything_else() {
        let nat = filter(NetworkMode::Nat);
        let mut arp = vec![0u8; 42];
        arp[12..14].copy_from_slice(&ETHERTYPE_ARP.to_be_bytes());
        assert!(nat.permits(&arp));
        let mut ipv6 = vec![0u8; 60];
        ipv6[12..14].copy_from_slice(&0x86ddu16.to_be_bytes());
        assert!(!nat.permits(&ipv6));
        assert!(!nat.permits(&[0u8; 10]));
        let mut truncated = ipv4(PROTO_TCP, [1, 1, 1, 1], 443);
        truncated.truncate(ETHER_HEADER + 10);
        assert!(!nat.permits(&truncated));
    }

    #[test]
    fn open_lets_everything_through() {
        let open = filter(NetworkMode::Open);
        assert!(open.permits(&ipv4(PROTO_TCP, [192, 168, 1, 1], 80)));
        assert!(open.permits(&ipv4(PROTO_TCP, [10, 0, 2, 2], 80)));
    }
}
