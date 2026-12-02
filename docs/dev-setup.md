# Development setup

fvm runs VMs, so development needs a Linux machine with KVM. A native Linux
install works; so does WSL2 on Windows 11, which exposes nested
virtualization to its distributions.

## WSL2 (Windows 11)

```powershell
wsl --install -d Ubuntu-26.04 --no-launch
```

Then, as root inside the distribution (`wsl -d Ubuntu-26.04 -u root`):

```sh
useradd -m -s /bin/bash -G sudo,kvm <you>
printf '\n[user]\ndefault=<you>\n' >> /etc/wsl.conf
apt-get update
apt-get install -y build-essential pkg-config protobuf-compiler musl-tools \
  mmdebstrap uidmap passt curl git
```

Check that `/dev/kvm` exists and belongs to the `kvm` group. The
`docker-desktop` distribution does not expose it; a regular one does.

As your user:

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
```

`rust-toolchain.toml` pins the toolchain and adds the musl target on first use.

### Keep build output off `/mnt`

If the repository lives on the Windows drive, put cargo's output on the Linux
file system; building through `/mnt/<drive>` is several times slower.

```sh
echo 'export CARGO_TARGET_DIR="$HOME/.cache/fvm/target"' >> ~/.profile
```

## First run

```sh
cargo xtask setup           # downloads pinned assets, builds the initramfs and an alpine image
cargo xtask image ubuntu    # Ubuntu 24.04, about 35 s, rootless via mmdebstrap
cargo run --release -p fvm-cli -- run --timings alpine -- uname -a
```

Everything goes to `~/.local/share/fvm` (or `$FVM_HOME`):

| Path | Content |
|---|---|
| `runtime/cloud-hypervisor` | VMM binary, pinned and checksummed |
| `runtime/vmlinux` | Guest kernel, pinned and checksummed |
| `runtime/initramfs.cpio` | The agent as `/init` |
| `images/<name>.ext4` | Development images |

Per-VM sockets and logs live in `$XDG_RUNTIME_DIR/fvm/vms/<id>` and are
removed when the run ends.

## Logs

- `fvm -v` / `-vv` / `-vvv`, or `FVM_LOG=debug`, for host logs.
- When a boot fails, fvm prints the tail of the hypervisor and console logs.

## The fvm kernel

`fvm setup` installs Cloud Hypervisor's kernel. To develop with fvm's own
kernel (erofs, BTF, full netfilter), clone `fvm-images` next to this
repository and run:

```sh
sudo apt-get install -y bc flex bison libelf-dev libssl-dev dwarves
cargo xtask kernel        # builds Linux from fvm-images, installs runtime/vmlinux
```

`fvm setup` keeps a kernel you installed yourself.

## Release builds

```sh
cargo xtask dist          # target/dist/fvm-<version>-x86_64-linux, static, agent embedded
```

## Windows 11

fvm builds natively with the MSVC toolchain; protoc is bundled, and the
Linux agent links with `rust-lld`, so nothing else is needed:

```powershell
cargo build --release -p fvm-cli   # target\release\fvm.exe
cargo xtask dist                   # target\dist\fvm-<version>-x86_64-windows.exe, agent embedded
```

VMs need the Virtual Machine Platform feature (the one WSL2 uses) and the
fvm service, which makes the Host Compute Service calls that need an
administrator (ADR 0011):

```powershell
.\target\release\fvm.exe service install   # one UAC prompt
.\target\release\fvm.exe setup             # gvproxy and fvm's kernel
```

While working on the broker itself, reinstalling after every build is
slow. `scripts\dev-broker.ps1`, started once from an elevated PowerShell,
runs `fvm __broker` in the foreground instead and restarts it whenever a new
`fvm.exe` lands in `..\.fvm-dev\staged\`. It runs in your session rather
than in session 0 like the service, so start the daemon with
`FVM_DEV_BROKER=1` for it to accept that broker. Anything copied there runs
elevated, so use it on your own machine only.

Everything lives under `%LOCALAPPDATA%\fvm\data` (or `FVM_HOME`); the
service's copy of fvm and its log are in `%ProgramFiles%\fvm` and
`%ProgramData%\fvm\broker.log`.
