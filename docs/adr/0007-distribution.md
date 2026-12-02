# 0007: Kernel, assets and distribution

- Status: accepted
- Date: 2026-12-02

## Decisions

1. **One static binary.** Releases are `x86_64-unknown-linux-musl`
   (static-pie, ~17 MB): one file runs on any distribution. It contains the
   CLI, the daemon and the guest agent's initramfs (`FVM_EMBED_INITRAMFS`
   at build time). The agent can never be older or newer than the CLI that
   talks to it.
2. **`fvm setup`** downloads the VMM and the kernel from pinned URLs with
   pinned SHA-256 digests, writes the embedded initramfs, then runs
   `fvm doctor`. A kernel the user replaced is kept (`replace: false`); the
   VMM is always the pinned one. The daemon also writes the embedded
   initramfs when it starts, so an upgraded binary upgrades the agent.
3. **`fvm doctor`** checks what actually breaks VMs: `/dev/kvm` access,
   assets, passt, e2fsprogs 1.47.1+ *and* that `mke2fs -d` really reads a
   tarball (libarchive is a runtime dlopen, so only a real probe tells), free
   space and the daemon. Each failure comes with the command that fixes it.
4. **Installers are thin.** `scripts/install.sh` downloads a release binary
   from GitHub Releases, checks `SHA256SUMS`, installs to `~/.local/bin` and
   runs `fvm setup`; all logic is in `main()` so a truncated download never
   runs. `install.ps1` installs into WSL2 until native Windows support
   ships. No domain is baked in; the website will serve copies.
5. **Our own kernel** lives in `fvm-images`: Linux 6.18 LTS, everything
   built in, virtio and Hyper-V drivers, erofs, overlayfs, 9p, namespaces
   and cgroups, tun, WireGuard, nftables and legacy iptables, BPF and
   kprobes with BTF (debug info stripped afterwards). The build fails if
   any requested option does not take effect. Until fvm-images releases are
   public, `fvm setup` installs Cloud Hypervisor's kernel and developers use
   `cargo xtask kernel`.
6. **CI** (fmt, clippy for host and musl, tests) runs on pushes to `main`
   with older runs cancelled; releases build on `v*` tags.

## Measured

| | Cloud Hypervisor kernel 7.2.8 | fvm kernel 6.18.66 |
|---|---|---|
| Kernel to `/init` | ~45 ms | ~79 ms (unused hardware drivers removed) |
| Agent ready, `--net none` | - | ~125 ms |
| Agent ready, `--net nat` | ~150 ms | ~210 ms |
| Features | no erofs, no BTF, few netfilter options | see above |

A fresh install (`install.sh` with a local binary, `fvm setup` downloading
the VMM and kernel, `fvm run alpine` pulling the image) took 30 s.
