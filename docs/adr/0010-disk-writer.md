# 0010: ext4 disks written in-process

- Status: accepted
- Date: 2026-12-03
- Supersedes the `mke2fs -d` part of ADR 0006

## Context

Image disks were built with `mke2fs -d <tarball>` (ADR 0006). That needs
e2fsprogs 1.47.1+ built with libarchive, which older distributions lack and
which `fvm doctor` had to probe for. Windows has no `mke2fs` at all, and
Hyper-V attaches only VHD and VHDX files, which it refuses when sparse.

## Decision

`fvm-disk` writes the file system itself, the way hcsshim's `tar2ext4`
does:

- **Layout.** File contents are written as the tar stream goes by, right
  after the superblock and group descriptors (space for those is reserved
  from an upper bound on the archive's size). Directories, extent leaves,
  attribute blocks, a journal when wanted, bitmaps and inode tables follow
  once everything is known. `flex_bg` lets group metadata live anywhere and
  `sparse_super2` without backups keeps every other group free of it.
- **Features:** `filetype`, `extents`, `flex_bg`, `ext_attr`, `large_file`,
  `dir_nlink`, `extra_isize`, 256-byte inodes, 4 KiB blocks, no checksums.
  No `dir_index`: linear directories are slower to search but always valid.
- **What is kept:** owners, modes, times (seconds), hard links, symlinks
  (inline when short), device nodes, FIFOs, extended attributes (inline when
  they fit, else one block), file capabilities included. POSIX ACLs are
  skipped and counted: tar carries them in the VFS format, ext4 stores
  another.
- **Writable layers** are the same writer with no archive, a fixed size and
  an empty jbd2 journal. Unwritten space is never touched.
- **Output** goes to a `Sink`: a raw sparse file on Linux, a dynamic VHD on
  Windows (only the 2 MiB blocks that were written exist in the file).

## Verified

- Every pulled image (Alpine, Ubuntu 24.04 and 26.04, Debian 13, Fedora,
  Arch, Kali, BusyBox) rebuilt from its tar: `e2fsck -fn` clean, the same
  file list with modes, owners and link targets, the same file contents
  (checksums) and the same capabilities (`getcap -r`) as the `mke2fs`
  disk. Disks came out 25 to 88% smaller (`mke2fs` had to guess a size).
- Empty 64 MiB, 8 GiB and 100 GiB disks, raw and VHD (converted back with
  `qemu-img`): `e2fsck -fn` clean; mounted, written and checked again.
  A 100 GiB VHD is 6.6 MB.
- Booting, `nat`, and a persistent VM keeping a file across stop and start.

## Consequences

- No host tool to install or check; `fvm doctor` lost its `mkfs` check.
- The writer is fvm's to maintain. Its output is checked against `e2fsck`
  by hand today; a CI job doing the same on a few archives would guard it.
- Large directories are searched linearly by the guest. If that ever shows
  up in measurements, `dir_index` (an htree per large directory) is the
  next step.
