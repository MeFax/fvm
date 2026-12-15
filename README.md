# fvm

Fast, hardware-isolated Linux VMs from the command line.

```sh
fvm run ubuntu                      # a shell in a fresh VM, gone when you exit
fvm run alpine -- uname -a          # one command, then the VM is removed
fvm run kalilinux/kali-rolling      # any OCI image boots as a VM (pulled on demand)
echo hi | fvm run alpine -- tr a-z A-Z
fvm run --net none ubuntu -- ./suspicious   # no network device at all
fvm run -p 8080:80 --capture out.pcap ubuntu # publish a port, record traffic

fvm run -d --name lab debian                 # a persistent VM, like a VDS
fvm run -d --name vds ubuntu-server          # a real server: systemd, SSH, services
fvm run -d --nested --mem 8G ubuntu-server   # VMs in the VM: /dev/kvm for emulators, QEMU
fvm shell lab                                # log in
fvm exec lab -- apt-get install -y nmap      # run one command
fvm cp ./sample lab:/root                    # copy in (and `lab:/path .` out)
fvm diff lab                                 # what changed vs. the image
fvm stop lab && fvm start lab                # changes survive restarts
fvm ls --json                                # every command speaks JSON
fvm rm -f lab

fvm run -d -v ./src:/src:ro --ttl 2h debian  # share a folder; gone in two hours
fvm snapshot lab clean && fvm fork lab lab2  # disk snapshots and forks
fvm port lab 8080:80 && fvm ssh-config lab   # forward later; ssh/scp/VS Code
fvm build -t tools . && fvm push tools ghcr.io/me/tools   # Dockerfile to VM image
fvm run --bridge br0 debian                  # one more machine on your LAN (Linux)
fvm update                                   # the latest release, in place
```

Python and TypeScript programs can drive it through the SDKs in
[`sdk/`](sdk), and `fvm plugin install` adds commands.

fvm boots a real virtual machine (KVM on Linux, Hyper-V on Windows 11) for
every run, so untrusted programs, pentest tools and experiments never touch the
host kernel. A full `fvm run alpine -- true` cycle (boot, run, power off, clean
up) takes about 175 ms on Linux, about 115 ms once a memory template of that
kind of VM exists, and 1.2 s on Windows.

> Status: early development. x86_64 Linux and Windows 11 hosts.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/MeFax/fvm/main/scripts/install.sh | sh
```

One static binary for x86_64 Linux, installed to `~/.local/bin`, followed by
`fvm setup` (VMM and kernel download) and `fvm doctor` (host checks with fixes).
Needs `/dev/kvm`, and passt for networking.
On Windows 11:

```powershell
irm https://raw.githubusercontent.com/MeFax/fvm/main/scripts/install.ps1 | iex
```

`install.ps1` installs `fvm.exe` into your profile and the fvm service, which
makes the Hyper-V calls that need an administrator (one UAC prompt), then runs
`fvm setup`. Hyper-V comes from the Virtual Machine Platform feature WSL2 uses.

## How it works

```
fvm (CLI) ──gRPC over hybrid vsock──► fvm-agent (PID 1 in the guest)
    │                                     │
    └─ Cloud Hypervisor (KVM) ────────────┘  kernel + initramfs, image as a read-only disk,
                                              tmpfs overlay on top
```

- **fvm-agent** is a static binary in the initramfs. It mounts the image
  read-only, puts a writable overlay on top, and serves exec/terminal/shutdown
  over vsock. No cloud-init, no SSH, no serial console for interactive use.
- **Terminals** are real pseudo-terminals in the guest. Size and resizes are
  forwarded, `TERM`/`COLORTERM` are passed through, and bytes are never
  interpreted, so colours and full-screen programs work.
- **systemd** runs when asked (`--systemd`, or images labelled
  `fvm.init=systemd` such as `ubuntu-server`): the agent hands PID 1 over to
  it once it is up and keeps serving beside it, so services start by
  themselves, as on a server.
- **Exit codes** are the guest's: `127` when the command does not exist,
  `128 + n` when it is killed by signal `n`, `125` when fvm itself fails.

See [docs/plan.md](docs/plan.md) for the full plan (Turkish) and
[docs/adr](docs/adr) for decisions.

## Layout

| Crate | Purpose |
|---|---|
| `fvm-core` | Domain types, names, the `Driver`/`Machine` ports. No platform code. |
| `fvm-proto` | gRPC code generated from [`proto/`](proto). |
| `fvm-transport` | Agent channel: hybrid vsock (host), vsock listener (guest). |
| `fvm-driver-chv` | Cloud Hypervisor driver. |
| `fvm-net` | Guest networking: rootless passt on Linux, gvproxy on Windows, TAP devices for `bridge`. |
| `fvm-daemon` | Owns VMs: lifecycle, state, cleanup (`fvm daemon run`). |
| `fvm-image` | Image store: pull OCI images, flatten layers, build disks. |
| `fvm-term` | Raw mode, terminal size, resize events. |
| `fvm-agent` | Guest init and agent. |
| `fvm-cli` | The `fvm` binary. |
| `fvm-disk` | ext4 and VHD writers, sparse disk copies. |
| `fvm-9p` | 9P2000.L server for shared folders on Windows. |
| `fvm-driver-hcs`, `fvm-windows` | Hyper-V driver and Windows plumbing. |
| `sdk/` | Python and TypeScript SDKs over the CLI. |
| `xtask` | Dev tasks: pinned downloads, initramfs, dev images. |

## Development

Needs a Linux host with `/dev/kvm` (WSL2 with nested virtualization works).
See [docs/dev-setup.md](docs/dev-setup.md).

```sh
cargo xtask setup            # Cloud Hypervisor, kernel, initramfs, alpine image
cargo xtask image ubuntu     # optional: Ubuntu 24.04 with htop, vim, strace
cargo run -p fvm-cli -- run alpine
```

## License

No license is granted: all rights reserved. The source is public to read;
using, changing or redistributing it needs the author's permission.
