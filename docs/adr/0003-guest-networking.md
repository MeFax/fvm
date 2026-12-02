# 0003: Guest networking with passt in vhost-user mode

- Status: accepted
- Date: 2026-12-02

## Context

VMs need network access without root on the host, and pentest work needs a
real network interface in the guest: ICMP, connect scans and VPN clients
must work. The default must keep the guest away from services on the host.

## Decision

Each VM with networking gets its own `passt --vhost-user` process.

- Cloud Hypervisor attaches a virtio-net device to passt's socket
  (`vhost_user=true,vhost_mode=client`). vhost-user needs shared guest
  memory (`--memory shared=on`).
- The guest always sees `10.0.2.15/24`, gateway `10.0.2.2`, DNS `10.0.2.3`.
  The agent configures the interface from boot settings with ioctls; no DHCP
  client runs in the guest. passt forwards DNS sent to `10.0.2.3` to the
  host's resolver.
- Modes:
  - `nat` (default): `--no-map-gw`, so the gateway address does not lead to
    the host's loopback.
  - `open`: `--map-host-loopback 10.0.2.2`; the guest reaches the host's
    local services.
  - `none`: no network device at all.
- Port forwards map to `--tcp-ports` / `--udp-ports`; `--capture` maps to
  passt's `--pcap`.
- After configuring the interface, the agent sends one datagram to the
  gateway. passt learns the guest's MAC address from the first frame it
  sees; without this, a guest that only listens is unreachable through a
  published port.

## Measured

| Check | Result |
|---|---|
| ping, DNS, HTTPS from the guest | Work in `nat` and `open` |
| Host loopback service from the guest | Blocked in `nat`, reachable in `open` |
| `--net none` | Only `lo`; no traffic |
| TCP and UDP port forwards | Work (after the MAC announcement) |
| `--capture` | Valid pcap file |
| Boot cost of the network device | About +80 to +100 ms to agent ready |

## Known gap: LAN and host addresses are not filtered yet

passt opens ordinary sockets as the user, so in `nat` mode the guest can
reach anything the host can reach: hosts on the LAN, and services on the
host itself through its LAN address when they listen on all interfaces.
Only the loopback mapping is closed. The plan's default ("internet yes,
host and LAN no") therefore holds only partly.

Options for closing it, to decide in phase 1:

1. Run passt inside a user and network namespace connected through pasta,
   and enforce egress rules (RFC 1918, link-local, host addresses) with
   nftables inside that namespace. Kernel-enforced, no passt changes.
2. Our own user-mode network stack (smoltcp) with policy built in; also
   needed later for domain allow-lists and for parity on Windows.

## Consequences

- Networking needs the `passt` binary (packaged by Debian, Ubuntu, Fedora
  and Arch). fvm looks for it in its runtime assets first, then on `PATH`.
- Shared guest memory is on whenever networking is.
- The extra boot time of the network device is worth investigating
  (virtio-net probe or shared memory set-up).

## Addendum: the cost of shared memory

vhost-user needs `--memory shared=on`, and shared (memfd) guest memory makes
the guest kernel boot slower: with a 1 GB guest, `/init` runs after ~125 ms
instead of ~70 ms, with no network device at all; smaller guests pay less
(~100 ms at 256 MB). passt itself starts in ~7 ms. Huge pages would avoid
the cost but need root to reserve.

The alternative that avoids shared memory is to run the VMM inside a user
and network namespace connected by pasta, with an ordinary TAP device. The
same namespace is where nftables can enforce the LAN filter, so both are
evaluated together.
