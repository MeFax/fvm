# 0002: Phase 0 results

- Status: accepted
- Date: 2026-12-02

## What was validated

Host: Windows 11, WSL2 (kernel 6.18), Ubuntu 26.04 distribution, nested KVM;
Intel Core i9-14900KF. Cloud Hypervisor v55.0, guest kernel 7.2.8 from the
Cloud Hypervisor project, release build of fvm.

| Check | Result |
|---|---|
| Boot via Cloud Hypervisor inside WSL2 | Works, no extra configuration |
| Agent as PID 1, switch into overlay root | Works; image stays read-only |
| gRPC over hybrid vsock: `Hello`, `Exec`, `Shutdown` | Works |
| Exit codes | Guest code, `127` not found, `128+n` signal |
| stdin pipe, separate stderr | Works |
| PTY: initial size, live resize, `TERM`/`COLORTERM`, truecolor | Works |
| htop and vim in Ubuntu 24.04 | Render and exit cleanly |
| 64 MB of output through the channel | 640 ms including boot |
| Overlay upper layer shows writes and deletions | Yes, ready for `fvm diff` |

## Timings

Median of 10 runs of `fvm run -T --timings <image> -- true`:

| Image | Agent ready | Guest uptime at ready | Shutdown | Whole run (wall clock) |
|---|---|---|---|---|
| Alpine 3.24 | 69 ms | 40 ms | 53 ms | 136 ms |
| Ubuntu 24.04 | 65 ms | 40 ms | 57 ms | 135 ms |

The guest reaches the agent 40 ms after the kernel starts; the rest is VMM
start-up and the first connection. The plan's target was under one second.

## Findings

- Cloud Hypervisor v55 requires `image_type=` on every disk.
- Its guest kernel lacks erofs. Phase 0 uses ext4 images; our own kernel
  build (phase 1) adds erofs for compressed, shared base images.
- Cloud Hypervisor reads raw, qcow2, VHD, VHDX and VMDK, so a VHD base image
  could serve both Linux and the future HCS driver.
- `mke2fs -d <tarball>` (e2fsprogs 1.47.1+ with libarchive) builds images
  without root; `mmdebstrap --mode=unshare` builds Ubuntu rootless in ~35 s.

## Still open in phase 0

- Networking with pasta (rootless), including the default "internet yes,
  host and LAN no" policy.
- Snapshot/restore timing in Cloud Hypervisor.
- A real interactive session from Windows Terminal (raw mode and resize on a
  human-driven terminal; automated tests used `script(1)`).
