# 0006: Images from OCI registries

- Status: accepted; the `mke2fs -d` step is superseded by ADR 0010
- Date: 2026-12-02

## Context

Building every image ourselves would leave fvm with a handful of distros.
Container images exist for nearly everything (Debian, Ubuntu, Kali, Fedora,
Arch, tool images), and the agent already acts as init, so a container
image's root file system is enough to boot a VM.

## Decision

- `fvm pull <ref>` (and `fvm run` on a missing image) fetches the manifest
  for `linux/<host arch>` with `oci-client`, anonymously, from any OCI
  registry. Docker Hub short names work (`alpine`, `kalilinux/kali-rolling`).
- Layers are cached by digest under `images/blobs/sha256/` and verified
  after download. Transient registry failures are retried three times.
- Layers are **flattened without unpacking**: pass 1 reads headers and
  applies whiteouts and opaque directories; pass 2 writes each path's final
  owner in layer order, directories first with their final metadata, hard
  links last. Extended attributes (PAX `SCHILY.xattr.*`, e.g. file
  capabilities) are carried over.
- The flat archive becomes a read-only ext4 disk with `mke2fs -d`, keeping
  owners and device nodes without root. One disk per manifest digest, so two
  names for the same image share it.
- `index.json` maps full references to disks, updated under a lock and
  written atomically. Development images (`<name>.ext4` from
  `cargo xtask image`) still work and go through the same flatten and format
  code.

## Measured (WSL2)

| Image | Compressed | Disk | Boot to agent |
|---|---|---|---|
| alpine:latest | 3.7 MB | 74 MB | ~150 ms |
| debian:13 | 47 MB | 217 MB | ~150 ms |
| ubuntu:24.04 | 28 MB | 162 MB | ~150 ms |
| kalilinux/kali-rolling | 52 MB | 222 MB | ~150 ms |

## Consequences

- Host requirements: e2fsprogs 1.47.1+ with libarchive (for `mke2fs -d`).
  `fvm doctor` must check it.
- Container images are minimal (no `ping`, no systemd). That is expected;
  users install what they need, or use fvm's own images once they exist.
- Disks are larger than the compressed layers; erofs with compression is
  the planned replacement once our own kernel supports it.
- Private registries need credentials; not supported yet.
