# 0009: Windows driver on the Host Compute Service

- Status: experimental (compiles, never booted)
- Date: 2026-12-02

## Context

Windows is the second host platform (plan, phase 2). WSL2 and Windows
containers run on the Host Compute Service (HCS), which can boot a Linux
kernel directly. It is the only documented way to run a VM without the
full Hyper-V role, and it works with just the Virtual Machine Platform
feature, so on Windows Home too. HCS needs an elevated caller.

## Decision

`fvm-driver-hcs` implements the same `Driver` contract as Cloud
Hypervisor:

- **Boot:** schema 2.2 `LinuxKernelDirect` with fvm's own `vmlinux` and
  agent initramfs; no firmware, no bootloader. Memory is rounded up to an
  even number of MiB, as HCS requires. `StopOnReset` and `panic=-1` turn a
  guest panic into a stop.
- **Lifetime:** `ShouldTerminateOnLastHandleClosed`: the daemon holds the
  only handle, so its VMs die with it, as with `PR_SET_PDEATHSIG` on Linux.
- **Disks:** SCSI `VirtualDisk` attachments. HCS accepts only VHD/VHDX, and
  a fixed VHD is a raw image plus a 512-byte footer, so fvm's raw ext4
  image disks convert by appending a footer (`vhd::append_footer`) instead
  of copying gigabytes. Each file is granted to the VM with
  `HcsGrantVmAccess`.
- **Agent:** the guest listens on vsock port 1024; the host reaches it as a
  Hyper-V socket with the VM's runtime id and service GUID
  `00000400-FACB-11E6-BD58-64006A7986D3`. `HvSocketConfig` SDDL admits only
  SYSTEM and the calling user. A new `AgentEndpoint::HvSocket` carries this.
- **Console:** COM1 on a named pipe, copied into the VM's `console.log`.
- **Networking:** not wired. HCN needs administrator rights; the plan is
  gvproxy over hvsock. Until then `launch` refuses a network device.

The document builder, the VHD footer and the hvsock mapping are plain Rust
and tested on Linux. The HCS calls go through `windows-sys` and are
type-checked in CI with `--target x86_64-pc-windows-gnu`.

## Not done yet

- Boot a VM: needs an elevated process, i.e. the privileged `fvmd` Windows
  service that will own HCS calls for unprivileged users.
- Connect to `AF_HYPERV` sockets in `fvm-transport`.
- Unverified assumption: HCS serves COM1's named pipe and fvm connects as a
  client after start. If HCS expects a server instead, `record_console`
  must listen before start.
- Networking (gvproxy over hvsock), shares (Plan 9, hot-added after start
  so snapshots stay possible), image conversion in the Windows image store.
