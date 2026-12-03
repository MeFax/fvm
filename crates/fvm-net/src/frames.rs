//! Deciding on the guest's Ethernet frames, for backends that see them
//! (gvproxy on Windows).
//!
//! The frame carries the real destination: gvproxy terminates the guest's
//! connections in its own network stack and opens matching sockets on the
//! host, so a frame that never reaches gvproxy never reaches the network. In
//! `nat`, frames to internal destinations are dropped, as passt's calls to
//! them fail on Linux. gvproxy's own gateway gets DNS only: it also serves an
//! HTTP API on port 80 that would let the guest open ports on the host.
//!
//! Published ports are the one exception. gvproxy opens each forwarded
//! connection from the gateway's address and an ephemeral port, so the
//! guest's answers go to the gateway, from the published port. Answers are
//! all the guest may send that way, never a new flow, or the guest could use
//! a published port to reach whatever gvproxy reaches:
//!
//! - TCP: anything but a connection request (SYN without ACK) to an
//!   unprivileged port. gvproxy's own services all listen on privileged
//!   ports, and only a connection request makes it open a socket.
//! - UDP has no connections: only to a gateway port gvproxy recently sent
//!   that published port a datagram from.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use fvm_core::network::{NetworkMode, PortForward, Protocol};

use crate::policy::EgressPolicy;

const ETHER_HEADER: usize = 14;
const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_ARP: u16 = 0x0806;
const PROTO_ICMP: u8 = 1;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;
const DNS_PORT: u16 = 53;
const TCP_SYN: u8 = 0x02;
const TCP_ACK: u8 = 0x10;
/// The first port no gvproxy service listens on: the gateway's DNS, DHCP
/// and API ports are all below it.
const FIRST_UNPRIVILEGED_PORT: u16 = 1024;
/// How long a guest may answer a forwarded UDP flow after gvproxy's last
/// datagram on it.
const UDP_ANSWER_WINDOW: Duration = Duration::from_secs(180);
/// Forwarded UDP flows remembered before expired ones are dropped.
const UDP_FLOWS: usize = 1024;

/// What a guest may send.
#[derive(Debug, Clone)]
pub(crate) struct FrameFilter {
    mode: NetworkMode,
    gateway: Ipv4Addr,
    policy: EgressPolicy,
    /// Guest ports published on the host, as (IP protocol, port).
    published: Vec<(u8, u16)>,
    /// Forwarded UDP flows, (guest port, gateway port), and when gvproxy
    /// last sent on each; shared by both directions of the relay.
    udp_flows: Arc<Mutex<HashMap<(u16, u16), Instant>>>,
}

/// The parts of an IPv4 packet the filter judges.
struct Packet {
    protocol: u8,
    source: Ipv4Addr,
    destination: Ipv4Addr,
    /// Source and destination ports, on the first fragment of TCP and UDP.
    ports: Option<(u16, u16)>,
    tcp_flags: Option<u8>,
}

impl Packet {
    /// The IPv4 packet in an Ethernet frame; `None` for anything else.
    fn parse(frame: &[u8]) -> Option<Self> {
        let ethertype = frame.get(12..14)?;
        if u16::from_be_bytes([ethertype[0], ethertype[1]]) != ETHERTYPE_IPV4 {
            return None;
        }
        let packet = frame.get(ETHER_HEADER..)?;
        if packet.len() < 20 || packet[0] >> 4 != 4 {
            return None;
        }
        let header = usize::from(packet[0] & 0x0f) * 4;
        let protocol = packet[9];
        // Later fragments carry no ports; only the first one is judged.
        let first_fragment = u16::from_be_bytes([packet[6], packet[7]]) & 0x1fff == 0;
        let transport = if first_fragment && matches!(protocol, PROTO_TCP | PROTO_UDP) {
            packet.get(header..)
        } else {
            None
        };
        Some(Self {
            protocol,
            source: Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]),
            destination: Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]),
            ports: transport.and_then(|segment| {
                let ports = segment.get(..4)?;
                Some((
                    u16::from_be_bytes([ports[0], ports[1]]),
                    u16::from_be_bytes([ports[2], ports[3]]),
                ))
            }),
            tcp_flags: transport
                .filter(|_| protocol == PROTO_TCP)
                .and_then(|segment| segment.get(13).copied()),
        })
    }
}

impl FrameFilter {
    pub(crate) fn new(
        mode: NetworkMode,
        gateway: Ipv4Addr,
        policy: EgressPolicy,
        forwards: &[PortForward],
    ) -> Self {
        let published = forwards
            .iter()
            .map(|forward| {
                let protocol = match forward.protocol {
                    Protocol::Tcp => PROTO_TCP,
                    Protocol::Udp => PROTO_UDP,
                };
                (protocol, forward.guest)
            })
            .collect();
        Self {
            mode,
            gateway,
            policy,
            published,
            udp_flows: Arc::default(),
        }
    }

    /// Whether `frame`, sent by the guest, may go on.
    pub(crate) fn permits(&self, frame: &[u8]) -> bool {
        match self.mode {
            NetworkMode::Open | NetworkMode::Bridge => true,
            NetworkMode::None => false,
            NetworkMode::Nat => self.permits_nat(frame),
        }
    }

    /// Notes `frame`, sent by gvproxy to the guest: datagrams from the
    /// gateway to a published UDP port open a window for the answers.
    pub(crate) fn observe(&self, frame: &[u8]) {
        if self.mode != NetworkMode::Nat || !self.published.iter().any(|(p, _)| *p == PROTO_UDP) {
            return;
        }
        let Some(packet) = Packet::parse(frame) else {
            return;
        };
        let Some((gateway_port, guest_port)) = packet.ports else {
            return;
        };
        if packet.protocol != PROTO_UDP
            || packet.source != self.gateway
            || !self.published.contains(&(PROTO_UDP, guest_port))
        {
            return;
        }
        let now = Instant::now();
        let mut flows = self
            .udp_flows
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if flows.len() >= UDP_FLOWS {
            flows.retain(|_, seen| now.duration_since(*seen) < UDP_ANSWER_WINDOW);
        }
        if flows.len() < UDP_FLOWS {
            flows.insert((guest_port, gateway_port), now);
        }
    }

    fn permits_nat(&self, frame: &[u8]) -> bool {
        let Some(ethertype) = frame.get(12..14) else {
            return false;
        };
        match u16::from_be_bytes([ethertype[0], ethertype[1]]) {
            // Address resolution stays on the virtual link.
            ETHERTYPE_ARP => true,
            ETHERTYPE_IPV4 => Packet::parse(frame).is_some_and(|packet| self.permits_ipv4(&packet)),
            // gvproxy is set up for IPv4 only; anything else has no business
            // leaving the guest.
            _ => false,
        }
    }

    fn permits_ipv4(&self, packet: &Packet) -> bool {
        let port = packet.ports.map(|(_, destination)| destination);
        if packet.destination == self.gateway {
            return packet.protocol == PROTO_ICMP
                || port == Some(DNS_PORT)
                || self.answers_a_forward(packet);
        }
        self.policy.permits(SocketAddr::new(
            IpAddr::V4(packet.destination),
            port.unwrap_or(0),
        ))
    }

    /// Whether `packet`, to the gateway, answers a connection gvproxy
    /// forwarded to a published port.
    fn answers_a_forward(&self, packet: &Packet) -> bool {
        let Some((source, destination)) = packet.ports else {
            return false;
        };
        if !self.published.contains(&(packet.protocol, source)) {
            return false;
        }
        match packet.protocol {
            PROTO_TCP => {
                let opens = packet
                    .tcp_flags
                    .is_none_or(|flags| flags & TCP_SYN != 0 && flags & TCP_ACK == 0);
                destination >= FIRST_UNPRIVILEGED_PORT && !opens
            }
            PROTO_UDP => self
                .udp_flows
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&(source, destination))
                .is_some_and(|seen| seen.elapsed() < UDP_ANSWER_WINDOW),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);

    fn filter(mode: NetworkMode) -> FrameFilter {
        let host = vec!["203.0.113.7".parse().expect("valid")];
        let forwards = [
            "8080:8000".parse().expect("valid"),
            "5353:5353/udp".parse().expect("valid"),
        ];
        FrameFilter::new(
            mode,
            GATEWAY,
            EgressPolicy::new(Vec::new(), host),
            &forwards,
        )
    }

    /// An Ethernet frame with an IPv4 packet to `destination:port`.
    fn ipv4(protocol: u8, destination: [u8; 4], port: u16) -> Vec<u8> {
        packet(
            protocol,
            ([10, 0, 2, 15], 40000),
            (destination, port),
            TCP_ACK,
        )
    }

    /// As [`ipv4`], from guest port `source`, with these TCP flags.
    fn from_port(protocol: u8, source: u16, destination: [u8; 4], port: u16, flags: u8) -> Vec<u8> {
        packet(
            protocol,
            ([10, 0, 2, 15], source),
            (destination, port),
            flags,
        )
    }

    fn packet(protocol: u8, from: ([u8; 4], u16), to: ([u8; 4], u16), flags: u8) -> Vec<u8> {
        let mut frame = vec![0u8; ETHER_HEADER + 20 + 20];
        frame[12..14].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        let ip = &mut frame[ETHER_HEADER..];
        ip[0] = 0x45;
        ip[9] = protocol;
        ip[12..16].copy_from_slice(&from.0);
        ip[16..20].copy_from_slice(&to.0);
        ip[20..22].copy_from_slice(&from.1.to_be_bytes());
        ip[22..24].copy_from_slice(&to.1.to_be_bytes());
        ip[33] = flags;
        frame
    }

    #[test]
    fn published_tcp_ports_answer_but_never_open_connections() {
        let nat = filter(NetworkMode::Nat);
        let syn_ack = TCP_SYN | TCP_ACK;
        assert!(nat.permits(&from_port(PROTO_TCP, 8000, [10, 0, 2, 2], 34567, syn_ack)));
        assert!(nat.permits(&from_port(PROTO_TCP, 8000, [10, 0, 2, 2], 34567, TCP_ACK)));
        // A connection request from the published port would make gvproxy
        // open a socket wherever the gateway address leads.
        assert!(!nat.permits(&from_port(PROTO_TCP, 8000, [10, 0, 2, 2], 34567, TCP_SYN)));
        // Not from a published port, or to the gateway's own services.
        assert!(!nat.permits(&from_port(PROTO_TCP, 8001, [10, 0, 2, 2], 34567, TCP_ACK)));
        assert!(!nat.permits(&from_port(PROTO_TCP, 8000, [10, 0, 2, 2], 80, TCP_ACK)));
        // Nor anything but the gateway.
        assert!(!nat.permits(&from_port(PROTO_TCP, 8000, [10, 0, 2, 254], 34567, TCP_ACK)));
        assert!(!nat.permits(&from_port(
            PROTO_TCP,
            8000,
            [192, 168, 1, 1],
            34567,
            TCP_ACK
        )));
        // A truncated header cannot show that it is no request.
        let mut truncated = from_port(PROTO_TCP, 8000, [10, 0, 2, 2], 34567, TCP_ACK);
        truncated.truncate(ETHER_HEADER + 20 + 8);
        assert!(!nat.permits(&truncated));
    }

    #[test]
    fn published_udp_ports_answer_only_flows_gvproxy_started() {
        let nat = filter(NetworkMode::Nat);
        let answer = from_port(PROTO_UDP, 5353, [10, 0, 2, 2], 40001, 0);
        assert!(!nat.permits(&answer));
        // gvproxy forwards a datagram from the gateway's port 40001; the
        // relay's other direction sees it through a clone.
        nat.clone().observe(&packet(
            PROTO_UDP,
            ([10, 0, 2, 2], 40001),
            ([10, 0, 2, 15], 5353),
            0,
        ));
        assert!(nat.permits(&answer));
        // Only that flow: another gateway port, or another guest port.
        assert!(!nat.permits(&from_port(PROTO_UDP, 5353, [10, 0, 2, 2], 40002, 0)));
        assert!(!nat.permits(&from_port(PROTO_UDP, 8000, [10, 0, 2, 2], 40001, 0)));
        // Datagrams to unpublished ports open nothing.
        nat.observe(&packet(
            PROTO_UDP,
            ([10, 0, 2, 2], 40003),
            ([10, 0, 2, 15], 9999),
            0,
        ));
        assert!(!nat.permits(&from_port(PROTO_UDP, 9999, [10, 0, 2, 2], 40003, 0)));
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
