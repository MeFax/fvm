//! A small DHCP client (RFC 2131) for `bridge` mode, where the guest's
//! address comes from the network it joins rather than from fvm.
//!
//! Plain UDP on the interface: requests ask for broadcast replies, so they
//! arrive before the interface has an address, and no raw sockets are
//! needed.

use std::collections::HashMap;
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

const CLIENT_PORT: u16 = 68;
const SERVER_PORT: u16 = 67;
const MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];
/// Fixed BOOTP header before the options.
const HEADER: usize = 236;
/// Some servers ignore requests shorter than a BOOTP packet.
const MIN_PACKET: usize = 300;
/// Lease assumed when the server names none.
const DEFAULT_LEASE: Duration = Duration::from_secs(3600);

/// DHCP message types (option 53).
mod kind {
    pub(super) const DISCOVER: u8 = 1;
    pub(super) const OFFER: u8 = 2;
    pub(super) const REQUEST: u8 = 3;
    pub(super) const ACK: u8 = 5;
    pub(super) const NAK: u8 = 6;
}

/// Option codes.
mod option {
    pub(super) const PAD: u8 = 0;
    pub(super) const SUBNET_MASK: u8 = 1;
    pub(super) const ROUTER: u8 = 3;
    pub(super) const DNS: u8 = 6;
    pub(super) const HOSTNAME: u8 = 12;
    pub(super) const REQUESTED_IP: u8 = 50;
    pub(super) const LEASE_TIME: u8 = 51;
    pub(super) const MESSAGE_TYPE: u8 = 53;
    pub(super) const SERVER_ID: u8 = 54;
    pub(super) const PARAMETERS: u8 = 55;
    pub(super) const RENEWAL_TIME: u8 = 58;
    pub(super) const CLIENT_ID: u8 = 61;
    pub(super) const END: u8 = 255;
}

/// What the server granted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lease {
    pub(crate) address: Ipv4Addr,
    pub(crate) prefix: u8,
    pub(crate) router: Option<Ipv4Addr>,
    pub(crate) dns: Vec<Ipv4Addr>,
    pub(crate) server: Ipv4Addr,
    pub(crate) duration: Duration,
    /// When to renew, from the moment it was granted.
    pub(crate) renew: Duration,
}

/// A DHCP client bound to one interface.
pub(crate) struct Client {
    socket: UdpSocket,
    mac: [u8; 6],
    hostname: Option<String>,
}

impl Client {
    pub(crate) fn new(interface: &str, mac: [u8; 6], hostname: Option<&str>) -> io::Result<Self> {
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, CLIENT_PORT))?;
        socket.set_broadcast(true)?;
        bind_to_device(&socket, interface)?;
        Ok(Self {
            socket,
            mac,
            hostname: hostname.map(str::to_owned),
        })
    }

    /// DISCOVER, OFFER, REQUEST, ACK; retried until `timeout`.
    pub(crate) fn acquire(&mut self, timeout: Duration) -> io::Result<Lease> {
        let deadline = Instant::now() + timeout;
        'discover: while Instant::now() < deadline {
            let xid = transaction_id(self.mac);
            let discover = self.message(kind::DISCOVER, xid, Ipv4Addr::UNSPECIFIED, &[]);
            let Some(offer) = self.exchange(&discover, xid, &[kind::OFFER], deadline)? else {
                break;
            };
            let Some(server) = offer.server() else {
                continue;
            };
            let request = self.message(
                kind::REQUEST,
                xid,
                Ipv4Addr::UNSPECIFIED,
                &[
                    (option::REQUESTED_IP, offer.yiaddr.octets().to_vec()),
                    (option::SERVER_ID, server.octets().to_vec()),
                ],
            );
            match self.exchange(&request, xid, &[kind::ACK, kind::NAK], deadline)? {
                Some(reply) if reply.kind == kind::ACK => return Ok(reply.lease(server)),
                Some(_) => continue 'discover,
                None => break,
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "no DHCP server answered",
        ))
    }

    /// Asks to extend `lease`. `Ok(None)` when the server refused it.
    pub(crate) fn renew(&mut self, lease: &Lease, timeout: Duration) -> io::Result<Option<Lease>> {
        let deadline = Instant::now() + timeout;
        let xid = transaction_id(self.mac);
        let request = self.message(kind::REQUEST, xid, lease.address, &[]);
        match self.exchange(&request, xid, &[kind::ACK, kind::NAK], deadline)? {
            Some(reply) if reply.kind == kind::ACK => Ok(Some(reply.lease(lease.server))),
            Some(_) => Ok(None),
            None => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the DHCP server did not answer",
            )),
        }
    }

    /// Sends `packet` until a reply of one of `kinds` to `xid` arrives,
    /// backing off from one second; `None` at the deadline.
    fn exchange(
        &mut self,
        packet: &[u8],
        xid: u32,
        kinds: &[u8],
        deadline: Instant,
    ) -> io::Result<Option<Reply>> {
        let mut wait = Duration::from_secs(1);
        let destination = SocketAddrV4::new(Ipv4Addr::BROADCAST, SERVER_PORT);
        while Instant::now() < deadline {
            self.socket.send_to(packet, destination)?;
            let resend_at = (Instant::now() + wait).min(deadline);
            while let Some(left) = resend_at.checked_duration_since(Instant::now()) {
                if left.is_zero() {
                    break;
                }
                self.socket.set_read_timeout(Some(left))?;
                let mut buffer = [0u8; 1500];
                let len = match self.socket.recv(&mut buffer) {
                    Ok(len) => len,
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        break;
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                };
                if let Some(reply) = Reply::parse(&buffer[..len])
                    && reply.xid == xid
                    && reply.chaddr == self.mac
                    && kinds.contains(&reply.kind)
                {
                    return Ok(Some(reply));
                }
            }
            wait = (wait * 2).min(Duration::from_secs(8));
        }
        Ok(None)
    }

    fn message(&self, kind: u8, xid: u32, client: Ipv4Addr, extra: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut options = vec![(option::MESSAGE_TYPE, vec![kind])];
        let mut client_id = vec![1];
        client_id.extend_from_slice(&self.mac);
        options.push((option::CLIENT_ID, client_id));
        if let Some(hostname) = &self.hostname {
            options.push((option::HOSTNAME, hostname.as_bytes().to_vec()));
        }
        options.extend(extra.iter().cloned());
        options.push((
            option::PARAMETERS,
            vec![
                option::SUBNET_MASK,
                option::ROUTER,
                option::DNS,
                option::LEASE_TIME,
                option::SERVER_ID,
                option::RENEWAL_TIME,
            ],
        ));
        build(xid, self.mac, client, &options)
    }
}

/// A BOOTREQUEST asking for broadcast replies.
fn build(xid: u32, mac: [u8; 6], client: Ipv4Addr, options: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut packet = vec![0u8; HEADER];
    packet[0] = 1; // BOOTREQUEST
    packet[1] = 1; // Ethernet
    packet[2] = 6; // hardware address length
    packet[4..8].copy_from_slice(&xid.to_be_bytes());
    // Broadcast flag: the guest cannot take unicast before it has an
    // address. Renewals come from a configured address and need not ask.
    if client.is_unspecified() {
        packet[10] = 0x80;
    }
    packet[12..16].copy_from_slice(&client.octets());
    packet[28..34].copy_from_slice(&mac);
    packet.extend_from_slice(&MAGIC_COOKIE);
    for (code, value) in options {
        let len = u8::try_from(value.len()).unwrap_or(u8::MAX);
        packet.push(*code);
        packet.push(len);
        packet.extend_from_slice(&value[..usize::from(len)]);
    }
    packet.push(option::END);
    packet.resize(packet.len().max(MIN_PACKET), option::PAD);
    packet
}

/// A server's reply.
#[derive(Debug)]
struct Reply {
    kind: u8,
    xid: u32,
    yiaddr: Ipv4Addr,
    chaddr: [u8; 6],
    options: HashMap<u8, Vec<u8>>,
}

impl Reply {
    fn parse(packet: &[u8]) -> Option<Self> {
        if packet.len() < HEADER + 4 || packet[0] != 2 || packet[HEADER..HEADER + 4] != MAGIC_COOKIE
        {
            return None;
        }
        let mut options = HashMap::new();
        let mut rest = &packet[HEADER + 4..];
        while let Some((&code, tail)) = rest.split_first() {
            match code {
                option::PAD => rest = tail,
                option::END => break,
                _ => {
                    let (&len, tail) = tail.split_first()?;
                    let value = tail.get(..usize::from(len))?;
                    options
                        .entry(code)
                        .or_insert_with(Vec::new)
                        .extend_from_slice(value);
                    rest = &tail[usize::from(len)..];
                }
            }
        }
        Some(Self {
            kind: *options.get(&option::MESSAGE_TYPE)?.first()?,
            xid: u32::from_be_bytes(packet[4..8].try_into().ok()?),
            yiaddr: Ipv4Addr::from(<[u8; 4]>::try_from(&packet[16..20]).ok()?),
            chaddr: packet[28..34].try_into().ok()?,
            options,
        })
    }

    fn address(&self, code: u8) -> Option<Ipv4Addr> {
        let bytes: [u8; 4] = self.options.get(&code)?.get(..4)?.try_into().ok()?;
        Some(Ipv4Addr::from(bytes))
    }

    fn seconds(&self, code: u8) -> Option<Duration> {
        let bytes: [u8; 4] = self.options.get(&code)?.get(..4)?.try_into().ok()?;
        Some(Duration::from_secs(u64::from(u32::from_be_bytes(bytes))))
    }

    fn server(&self) -> Option<Ipv4Addr> {
        self.address(option::SERVER_ID)
    }

    fn lease(&self, server: Ipv4Addr) -> Lease {
        let prefix = self
            .address(option::SUBNET_MASK)
            .map_or(24, |mask| u32::from(mask).leading_ones())
            .min(32);
        let duration = self.seconds(option::LEASE_TIME).unwrap_or(DEFAULT_LEASE);
        let renew = self
            .seconds(option::RENEWAL_TIME)
            .filter(|renew| *renew < duration)
            .unwrap_or(duration / 2);
        Lease {
            address: self.yiaddr,
            prefix: u8::try_from(prefix).unwrap_or(24),
            router: self.address(option::ROUTER),
            dns: self
                .options
                .get(&option::DNS)
                .map(|bytes| {
                    bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|chunk| Ipv4Addr::from(*chunk))
                        .collect()
                })
                .unwrap_or_default(),
            server: self.server().unwrap_or(server),
            duration,
            renew,
        }
    }
}

fn transaction_id(mac: [u8; 6]) -> u32 {
    let mut bytes = [0u8; 4];
    let random =
        std::fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes));
    if random.is_ok() {
        return u32::from_ne_bytes(bytes);
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    nanos ^ u32::from_be_bytes([mac[2], mac[3], mac[4], mac[5]])
}

fn bind_to_device(socket: &UdpSocket, interface: &str) -> io::Result<()> {
    let name = interface.as_bytes();
    // SAFETY: the option value is the interface name and its length.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            name.as_ptr().cast(),
            libc::socklen_t::try_from(name.len()).unwrap_or(0),
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [2, 0xb2, 0xb1, 0x0b, 0xbb, 0xc9];

    fn reply(kind: u8, xid: u32, options: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut packet = build(
            xid,
            MAC,
            Ipv4Addr::UNSPECIFIED,
            &[(option::MESSAGE_TYPE, vec![kind])],
        );
        packet.truncate(HEADER + 4 + 3);
        packet[0] = 2;
        packet[16..20].copy_from_slice(&[192, 168, 1, 50]);
        for (code, value) in options {
            packet.push(*code);
            packet.push(u8::try_from(value.len()).expect("short"));
            packet.extend_from_slice(value);
        }
        packet.push(option::END);
        packet
    }

    #[test]
    fn requests_are_well_formed_bootp() {
        let packet = build(
            0xdead_beef,
            MAC,
            Ipv4Addr::UNSPECIFIED,
            &[(option::MESSAGE_TYPE, vec![kind::DISCOVER])],
        );
        assert_eq!(packet.len(), MIN_PACKET);
        assert_eq!(&packet[..3], &[1, 1, 6]);
        assert_eq!(&packet[4..8], &0xdead_beef_u32.to_be_bytes());
        assert_eq!(packet[10], 0x80, "asks for broadcast replies");
        assert_eq!(&packet[28..34], &MAC);
        assert_eq!(&packet[HEADER..HEADER + 4], &MAGIC_COOKIE);
        assert_eq!(&packet[HEADER + 4..HEADER + 7], &[53, 1, kind::DISCOVER]);
        let renewal = build(1, MAC, Ipv4Addr::new(192, 168, 1, 50), &[]);
        assert_eq!(renewal[10], 0);
        assert_eq!(&renewal[12..16], &[192, 168, 1, 50]);
    }

    #[test]
    fn acks_become_leases() {
        let packet = reply(
            kind::ACK,
            7,
            &[
                (option::SUBNET_MASK, vec![255, 255, 255, 0]),
                (option::ROUTER, vec![192, 168, 1, 1]),
                (option::DNS, vec![1, 1, 1, 1, 9, 9, 9, 9]),
                (option::SERVER_ID, vec![192, 168, 1, 1]),
                (option::LEASE_TIME, 600u32.to_be_bytes().to_vec()),
            ],
        );
        let reply = Reply::parse(&packet).expect("valid reply");
        assert_eq!((reply.kind, reply.xid, reply.chaddr), (kind::ACK, 7, MAC));
        let lease = reply.lease(Ipv4Addr::UNSPECIFIED);
        assert_eq!(
            lease,
            Lease {
                address: Ipv4Addr::new(192, 168, 1, 50),
                prefix: 24,
                router: Some(Ipv4Addr::new(192, 168, 1, 1)),
                dns: vec![Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)],
                server: Ipv4Addr::new(192, 168, 1, 1),
                duration: Duration::from_secs(600),
                renew: Duration::from_secs(300),
            }
        );
    }

    #[test]
    fn junk_is_not_a_reply() {
        assert!(Reply::parse(&[0; 100]).is_none());
        let mut truncated = reply(kind::OFFER, 1, &[(option::ROUTER, vec![1, 2, 3, 4])]);
        let len = truncated.len();
        truncated.truncate(len - 3);
        assert!(Reply::parse(&truncated).is_none());
    }
}
