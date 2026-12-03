# 0011: fvm on Windows

- Status: accepted
- Date: 2026-12-03
- Supersedes ADR 0009

## Context

Windows 11 is the second host (plan, phase 2). Its only documented way to
run a VM without the full Hyper-V role is the Host Compute Service (HCS),
which WSL2 and Windows containers use; it comes with the Virtual Machine
Platform feature, so it works on Home editions too. HCS answers only
administrators (checked: an unelevated call fails with `0x8037011B`), HCN
(its networking) as well, and Hyper-V attaches only VHD and VHDX disks.

## Decision

Same daemon, same agent, same CLI as on Linux; four pieces differ.

**The broker.** A Windows service (`fvm`, LocalSystem) owns every HCS call
and nothing else. `fvm service install` asks for administrator rights once
(UAC), copies fvm to `Program Files\fvm` where only administrators can
replace it, and registers `fvm.exe __broker --service`. The user's daemon
calls it over the pipe `\.\pipe\fvm-broker`: one streaming `Run` call per
VM, which lives exactly as long as the call. What the broker does with its
rights is narrow:

- It builds the VM document itself from cpus, memory, kernel, initramfs,
  command line and disks; callers never send HCS JSON.
- It opens every file while impersonating the caller (found from the pipe
  client's process), with the access the VM needs, so a user can attach
  only files they could open. A read handle without delete sharing stays
  open until the VM is gone, so the file cannot be renamed or deleted
  under it (a handle with attribute access only would not count: Windows
  leaves such handles out of sharing checks).
- It grants the VM access to each file (`HcsGrantVmAccess`, which edits
  the file's ACL) while impersonating the caller too: whatever a path
  points at, only a file the caller may change can be granted.
- The VM's Hyper-V sockets admit only SYSTEM and the caller.
- Clients accept the broker pipe only when its server runs in session 0,
  where services run and no signed-in user can start a process: write
  access to a pipe includes creating instances of it, so another user
  could otherwise answer in the broker's name.
- COM1 goes to a pipe the VM worker creates; the broker reads it and
  streams it to the caller, who writes `console.log`.

**Transport.** The guest agent listens on vsock 1024 as before; the host
reaches it as a Hyper-V socket (`AF_HYPERV`, the VM's runtime id, service
GUID `00000400-FACB-11E6-BD58-64006A7986D3`). Tokio cannot poll those
sockets, so two threads per connection bridge blocking I/O to an in-memory
duplex stream. The daemon listens on a named pipe only its user may open,
created first-instance so nobody can squat the name.

**Disks.** Dynamic VHDs written by fvm-disk (ADR 0010): images and
writable layers alike. SCSI disks appear late in the guest, so the agent
waits for `/dev/sda` and `/dev/sdb`.

**Network.** No NIC without HCN, so no administrator-free virtual switch.
Instead:

- The agent creates a TAP interface (`eth0`) when the command line says
  `fvm.net=vsock`, and moves its frames over vsock port 1025, each a 16-bit
  little-endian length and the frame.
- The daemon runs one gvproxy (gvisor-tap-vsock, pinned v0.9.1) per VM in
  its `stdio` mode, which speaks exactly that framing, and relays between
  the two. gvproxy terminates the guest's connections in its own network
  stack and opens sockets on the host as the user.
- In `nat`, the relay drops guest frames to internal destinations: the
  same policy as the Linux seccomp filter (ADR 0008), applied to packets.
  gvproxy's gateway gets DNS (and ping) only; its HTTP API on port 80 would
  let a guest open ports on the host. IPv6 is dropped.
- Published ports listen on the host's loopback.
- gvproxy runs in a kill-on-close job: it dies with the daemon.

**Distribution.** `cargo xtask dist` on Windows builds `fvm.exe` with the
agent initramfs embedded; the agent is pure Rust and links for musl with
`rust-lld`, so no cross toolchain is needed. The release workflow builds
both platforms. `install.ps1` installs `fvm.exe` into the user's profile,
then the service, then runs `fvm setup` (gvproxy and fvm's kernel, which
has the Hyper-V drivers).

## Consequences

- One elevation at install time; none afterwards.
- A VM never outlives the broker or the daemon: the broker holds the only
  HCS handle (`ShouldTerminateOnLastHandleClosed`), and the daemon's `Run`
  call ends when it does.
- Network traffic crosses one extra process (the relay) and gvproxy's
  user-mode TCP stack; fine for tools and downloads, slower than passt.
- Still to do on Windows: shares (Plan 9, hot-added after start),
  snapshots, and signing the binaries.

## Verified so far

- The workspace builds, lints and tests clean on Windows (MSVC), and CI
  runs the same on `windows-latest`.
- On Windows 11 Pro: `fvm setup` downloads gvproxy; `fvm doctor` reports
  the Host Compute Service, assets and network; `fvm pull alpine` writes a
  dynamic VHD in 5 s, which `qemu-img` reads back as an ext4 file system
  that `e2fsck -fn` finds clean; the daemon serves the CLI over its pipe.
- `fvm service install` takes one UAC confirmation; the service then runs
  in session 0 and `fvm doctor` reports it.
- Through the broker, alpine and Ubuntu 26.04 reach a ready agent in
  1.1 s; `--cpus`, `--mem` and `--disk` apply (a 20 GiB disk is a 4 MiB
  VHD); three VMs run side by side.
- `nat`: DNS, HTTP(S) and ICMP reach the internet, while ports open from
  the host itself (the router's web interface, the host's SMB and RPC, its
  Tailscale and WSL addresses) are refused to the guest. Published TCP and
  UDP ports answer on `127.0.0.1`, and attempts to open flows from a
  published port to the gateway are dropped. `open` reaches a server on the
  host's loopback at `10.0.2.2` and `10.0.2.254`; `none` leaves only `lo`.
- Persistent VMs keep files and installed packages across stop and start;
  `fvm cp` both ways and `fvm diff` work.
- Found and fixed on the way: published ports timed out (the filter
  dropped the guest's answers to gvproxy), `open` did not reach the host,
  and every stop took 5 s because HCS reports a powered-off VM as running
  until its exit event. With the exit event, `fvm run alpine -- true` takes
  1.2 s in all, shutdown 60 ms.
- `fvm shell` in a Windows terminal: bash's prompt, Ctrl+C, and apt's
  redrawn progress lines behave as on Linux.
- Throughput through gvproxy and the relay, from a server on the host's
  loopback: 320 MB/s; downloads from the internet run at the host's speed.
