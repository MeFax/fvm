# 0008: Egress filter for `nat`

- Status: accepted
- Date: 2026-12-02
- Supersedes: the "Known gap" section of ADR 0003

## Context

passt turns guest traffic into ordinary sockets of the calling user, so in
`nat` mode a guest could reach everything the host can: machines on the
LAN, services on the host through its LAN or public address, and cloud
metadata at 169.254.169.254. The plan's default ("internet yes, host and
LAN no") held only for the host's loopback.

ADR 0003 listed two ways to close the gap: passt inside a user and network
namespace (via pasta) with nftables, or our own user-mode network stack.
The first depends on unprivileged user namespaces, which Ubuntu 24.04+
restricts through AppArmor, on the `nft` tool, and doubles the userspace
copies. The second is a large project of its own.

## Decision

Supervise passt with a **seccomp user-notification filter** installed
between fork and exec:

- The filter pauses `connect`, `sendmsg`, `sendmmsg`, and `sendto` with a
  destination; everything else runs untouched. `io_uring_setup` fails (it
  would bypass the filter), x32 calls fail, and other architectures are
  killed.
- A thread in the daemon reads the destination from passt's memory with
  `process_vm_readv` and answers *continue* or `ENETUNREACH`.
- Refused: loopback, RFC 1918, link-local (cloud metadata), CGNAT
  (100.64/10, used by Tailscale), multicast, broadcast and reserved ranges,
  their IPv6 equivalents (ULA, link-local, site-local, multicast), IPv4
  embedded in IPv6 (mapped, NAT64, compatible), and every address of the
  host's interfaces, public ones included.
- Allowed despite that: the host's resolvers from `/etc/resolv.conf`, on
  port 53 only, so passt's DNS forwarding keeps working.
- passt marks itself non-dumpable, which would forbid reading its memory.
  The filter turns `prctl(PR_SET_DUMPABLE)` into a successful no-op;
  passt's own sandboxing (namespaces, capabilities, its seccomp filter) is
  unchanged.
- The listener fd is created in the child and sent back over a socket pair;
  that one `sendmsg` passes by its fd and flags (`MSG_EOR`, which passt
  never uses).
- If the supervisor ever stopped, filtered calls would fail with `ENOSYS`:
  the filter fails closed. If the kernel cannot install it, `nat` VMs do
  not start; `fvm doctor` reports this as the `filter` check.

## Why it holds

The decision is made on passt's system calls, so it covers TCP, UDP and
ICMP alike and does not depend on parsing guest packets. The guest cannot
influence it: its only path to the host network is passt, and it cannot
touch passt's memory. passt is single-threaded and trusted, so the address
read before *continue* is the one the kernel uses.

## Measurements

WSL2, nested KVM, Linux 6.18:

| | Without filter | With filter |
|---|---|---|
| `sendmsg` on a connected UDP socket | 1.0 µs | 3.1 µs |
| Agent ready, `fvm run alpine -- true` | ~195 ms | ~195 ms |

`SECCOMP_USER_NOTIF_FD_SYNC_WAKE_UP` (Linux 6.6+) is what keeps the cost
low: without it the same call took 24 µs. Older kernels refuse the flag
and run slower but correctly.

## Consequences

- `nat` needs Linux 5.5+ (`SECCOMP_USER_NOTIF_FLAG_CONTINUE`).
- Published **UDP** ports in `nat` answer peers on the internet only. passt
  replies to an inbound UDP peer from a socket `connect()`ed to it, and a
  peer on the LAN or this machine is an internal address. Telling those
  sockets apart from guest-initiated ones would need flow tracking passt
  does not expose; use `--net open` for UDP services reached locally.
  Published TCP ports are unaffected (passt accepts, it never connects).
- The guest can still query the host's resolver addresses directly on port
  53; that is the price of DNS forwarding.
- `--net open` stays unfiltered by design.
- The shared-memory boot cost of vhost-user (ADR 0003 addendum) remains;
  the pasta + TAP route that would avoid it is no longer needed for
  filtering and stays an optimisation to evaluate separately.
