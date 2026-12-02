# 0001: Core architecture

- Status: accepted
- Date: 2026-12-02

## Context

fvm boots throwaway and long-lived Linux VMs for untrusted programs, pentest
work and AI agents, on Linux first and Windows 11 next. It must start fast,
run without root or admin rights in daily use, and give interactive sessions
that behave like a local terminal. Earlier attempts that drove the guest over
a serial console were slow and broke full-screen programs.

## Decisions

1. **Rust** for every component, including the guest agent (static musl
   binary). The hypervisor ecosystem (Cloud Hypervisor, Firecracker, rust-vmm)
   is Rust, and Microsoft's `windows` crate covers the HCS API.
2. **Hypervisors behind a port.** `fvm-core` defines `Driver` and `Machine`;
   Cloud Hypervisor implements them on Linux, HCS will on Windows.
   Platform-specific code lives only in driver and transport crates.
3. **Cloud Hypervisor** on Linux: direct kernel boot, vsock, virtio-fs,
   snapshot/restore, runs as the user with only `/dev/kvm` access.
4. **Our own init as PID 1.** The agent is the initramfs `/init`. It mounts
   the image read-only, adds a tmpfs overlay, and serves the host. No
   cloud-init, no SSH, no serial console for sessions. Boot settings travel
   on the kernel command line (`fvm.*`); secrets never do.
5. **gRPC over vsock** between host and agent, defined in `proto/`. HTTP/2
   flow control bounds memory on both ends; a `Hello` handshake carries a
   protocol version the host checks.
6. **Real pseudo-terminals.** The agent allocates a PTY per interactive exec,
   applies the host's size and resizes, and forwards bytes untouched.
7. **Names in one module** (`fvm_core::brand`), because the product name may
   change.

## Consequences

- One agent binary serves every image, including images without a shell.
- The agent is untrusted from the host's view (guest root can replace it);
  the host bounds what it accepts.
- A daemon (`fvmd`) is still to come for persistent VMs and Windows, where
  HCS needs a privileged service. Phase 0 runs everything from the CLI.
