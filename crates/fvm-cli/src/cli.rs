//! Command line syntax.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use fvm_core::duration::HumanDuration;
use fvm_core::network::{NetworkMode, PortForward};
use fvm_core::resources::ByteSize;
use fvm_core::share::Share;
use fvm_core::vm::VmName;

/// Fast, isolated Linux VMs.
#[derive(Debug, Parser)]
#[command(
    name = fvm_core::brand::NAME,
    version,
    propagate_version = true,
    after_help = "Any program named fvm-NAME on PATH runs as `fvm NAME`."
)]
pub(crate) struct Cli {
    /// More log output; repeat for more detail. `FVM_LOG` overrides it.
    #[arg(short, long, action = ArgAction::Count, global = true)]
    pub(crate) verbose: u8,

    /// Machine-readable JSON output.
    #[arg(long, global = true)]
    pub(crate) json: bool,

    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Boot a VM from an image and run a command in it. Without --detach the
    /// VM is removed when the command exits.
    Run(RunArgs),
    /// Open a shell in a running VM.
    Shell(ShellArgs),
    /// Run a command in a running VM.
    Exec(ExecArgs),
    /// Copy files between this machine and a VM: `fvm cp ./f vm:/tmp`,
    /// `fvm cp vm:/etc/hosts .`
    Cp(CpArgs),
    /// List a VM's ports, or forward more to a running one:
    /// `fvm port lab 8080:80`.
    Port(PortArgs),
    /// Connect stdin and stdout to a TCP port in a VM, e.g. as ssh's
    /// ProxyCommand.
    Connect(ConnectArgs),
    /// Print ssh settings that reach VMs as NAME.fvm through fvm.
    SshConfig(SshConfigArgs),
    /// Network tools: `fvm net capture lab -o traffic.pcap`.
    #[command(subcommand)]
    Net(NetCommand),
    /// List VMs.
    #[command(visible_alias = "ps")]
    Ls(LsArgs),
    /// Change a VM's CPUs, memory, disk, policies or labels:
    /// `fvm set lab --mem 8G --disk 40G`.
    Set(SetArgs),
    /// Take a snapshot of a VM's disk (`fvm snapshot lab clean`), list them
    /// (`fvm snapshot lab`), or remove one (`--rm`).
    Snapshot(SnapshotArgs),
    /// Put a snapshot back as a stopped VM's disk: `fvm restore lab clean`.
    Restore(RestoreArgs),
    /// Create a VM from a copy of another's disk, or of one of its
    /// snapshots: `fvm fork lab lab2`.
    Fork(ForkArgs),
    /// Start stopped VMs.
    Start(VmsArgs),
    /// Stop running VMs.
    Stop(StopArgs),
    /// Remove VMs and their disks.
    Rm(RmArgs),
    /// Show what changed in a VM's file system compared with its image.
    Diff(VmArg),
    /// Show a VM's console log; `-f` follows it.
    Logs(LogsArgs),
    /// Follow a running VM's console live, from its last lines, until it
    /// stops or Ctrl-C.
    Attach(VmArg),
    /// Show what happens to VMs as it happens; `--vm` for one VM.
    Events(EventsArgs),
    /// Show everything fvm knows about a VM, as JSON.
    Inspect(VmArg),
    /// List local images; with --library, the distributions fvm offers.
    Images(ImagesListArgs),
    /// Find images on Docker Hub (and in fvm's library): `fvm search nmap`.
    Search(SearchArgs),
    /// Build an image from a Dockerfile, in a VM: `fvm build -t tools .`
    Build(BuildArgs),
    /// Upload an image to a registry: `fvm push tools ghcr.io/me/tools:1`.
    Push(PushArgs),
    /// Pull an image from a registry: `alpine`, `debian:13`, `kali`,
    /// `kalilinux/kali-rolling`, `ghcr.io/owner/image:tag`.
    Pull(ImageArg),
    /// Remove local images.
    Rmi(ImagesArgs),
    /// Download the VMM and kernel, install the agent, then run `doctor`.
    Setup,
    /// Check that this host can run VMs, and say how to fix what is missing.
    Doctor,
    /// Show or change settings, e.g. `fvm config set login user`.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Manage the background daemon.
    #[command(subcommand)]
    Daemon(DaemonCommand),
    /// Manage the Windows service that boots VMs for every user.
    #[cfg(windows)]
    #[command(subcommand)]
    Service(ServiceCommand),
    /// Serve the Windows broker; what the service runs.
    #[cfg(windows)]
    #[command(name = "__broker", hide = true)]
    Broker(BrokerArgs),
    /// Add, list or remove community image sources: after `fvm source add
    /// pentest ghcr.io/someone/fvm`, `fvm run pentest/kali-full` pulls
    /// `ghcr.io/someone/fvm/kali-full`.
    #[command(subcommand)]
    Source(SourceCommand),
    /// Install, list or remove external commands (`fvm NAME`).
    #[command(subcommand)]
    Plugin(PluginCommand),
    /// Update fvm to the latest release, or to VERSION; on Windows, the
    /// service too.
    Update(UpdateArgs),
    /// Show version information.
    Version,
    /// An external command: `fvm NAME ARGS...` runs `fvm-NAME ARGS...`.
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

#[derive(Debug, Args)]
pub(crate) struct RunArgs {
    /// Image to boot, e.g. `ubuntu`.
    pub(crate) image: String,

    /// Command and arguments; defaults to a login shell.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "COMMAND"
    )]
    pub(crate) command: Vec<String>,

    /// VM name, also used as the guest hostname.
    #[arg(long)]
    pub(crate) name: Option<VmName>,

    /// Keep the VM running in the background and print its name.
    #[arg(short, long)]
    pub(crate) detach: bool,

    /// With --detach: remove the VM when it stops.
    #[arg(long, requires = "detach")]
    pub(crate) rm: bool,

    /// Remove the VM, with its disk, this long after it is created, e.g.
    /// 30m or 2h.
    #[arg(long, value_name = "DURATION")]
    pub(crate) ttl: Option<HumanDuration>,

    /// Stop the VM after this long with no sessions and an idle CPU;
    /// `fvm shell` and `fvm exec` start it again.
    #[arg(long, value_name = "DURATION", requires = "detach")]
    pub(crate) idle_stop: Option<HumanDuration>,

    /// Start the VM again when it stops on its own: on-failure after an
    /// error, always whatever the reason (and when the daemon starts).
    #[arg(long, value_enum, default_value_t = RestartArg::No, requires = "detach")]
    pub(crate) restart: RestartArg,

    #[command(flatten)]
    pub(crate) resources: ResourceArgs,

    #[command(flatten)]
    pub(crate) exec: ExecOptionsArgs,

    /// Print boot and run timings to stderr when done.
    #[arg(long)]
    pub(crate) timings: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ResourceArgs {
    /// Number of virtual CPUs.
    #[arg(long, default_value_t = 2)]
    pub(crate) cpus: u32,

    /// Guest memory, e.g. 512M or 2G.
    #[arg(long, default_value = "1G")]
    pub(crate) mem: ByteSize,

    /// Persistent writable disk. Default: 8G for detached VMs, none (writes
    /// stay in memory) for one-shot runs.
    #[arg(long)]
    pub(crate) disk: Option<ByteSize>,

    /// Network access.
    #[arg(long, value_enum, default_value_t = NetArg::Nat)]
    pub(crate) net: NetArg,

    /// With `--net bridge`, the bridge to join (implies it); default: any
    /// bridge that has a TAP device of yours (`sudo fvm net bridge`).
    #[arg(long, value_name = "BRIDGE")]
    pub(crate) bridge: Option<String>,

    /// Forward a host port into the VM. Repeatable.
    #[arg(short = 'p', long = "publish", value_name = "HOST:GUEST[/udp]")]
    pub(crate) publish: Vec<PortForward>,

    /// Record the VM's network traffic to a pcap file.
    #[arg(long, value_name = "FILE")]
    pub(crate) capture: Option<PathBuf>,

    /// Share a folder of this machine: HOST:GUEST, or HOST:GUEST:ro so the
    /// VM cannot change it. Repeatable.
    #[arg(short = 'v', long = "volume", value_name = "HOST:GUEST[:ro]")]
    pub(crate) volumes: Vec<Share>,

    /// Attach a label (KEY=VALUE), e.g. to clean up VMs by owner. Repeatable.
    #[arg(short, long = "label", value_name = "KEY=VALUE")]
    pub(crate) labels: Vec<String>,

    /// Boot the image's systemd, like a server: services start by
    /// themselves and `systemctl` works. Needs an image with systemd, such
    /// as ubuntu-server.
    #[arg(long)]
    pub(crate) systemd: bool,

    /// Let the VM run VMs itself: it sees the CPU's VT-x or AMD-V and gets
    /// /dev/kvm, for Android emulators, QEMU or Waydroid. Needs a host that
    /// allows nested virtualization (`fvm doctor` says).
    #[arg(long)]
    pub(crate) nested: bool,
}

#[derive(Debug, Default, Args)]
pub(crate) struct ExecOptionsArgs {
    /// Allocate a terminal. On by default when stdin and stdout are terminals.
    #[arg(short = 't', long, conflicts_with = "no_tty")]
    pub(crate) tty: bool,

    /// Never allocate a terminal.
    #[arg(short = 'T', long)]
    pub(crate) no_tty: bool,

    /// Set an environment variable: KEY=VALUE, or KEY to copy it from here.
    #[arg(short, long = "env", value_name = "KEY[=VALUE]")]
    pub(crate) env: Vec<String>,

    /// Working directory inside the VM.
    #[arg(short, long)]
    pub(crate) workdir: Option<String>,

    /// Run as this account instead of root: NAME, UID, NAME:GROUP or
    /// UID:GID, as the VM's /etc/passwd and /etc/group know them.
    #[arg(short, long, value_name = "USER[:GROUP]")]
    pub(crate) user: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct ShellArgs {
    /// VM name or id.
    pub(crate) vm: String,

    /// Log in as this account: NAME, UID, NAME:GROUP or UID:GID, as the
    /// VM's /etc/passwd and /etc/group know them. Default: the `login`
    /// setting (`fvm config`), root unless changed.
    #[arg(short, long, value_name = "USER[:GROUP]")]
    pub(crate) user: Option<String>,

    /// Log in as root, whatever the `login` setting says.
    #[arg(long, conflicts_with = "user")]
    pub(crate) root: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ExecArgs {
    /// VM name or id.
    pub(crate) vm: String,

    /// Command and arguments.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
    pub(crate) command: Vec<String>,

    #[command(flatten)]
    pub(crate) exec: ExecOptionsArgs,
}

#[derive(Debug, Args)]
pub(crate) struct CpArgs {
    /// Source: a local path or VM:PATH.
    pub(crate) source: String,
    /// Destination: a local path or VM:PATH. An existing directory, or a
    /// path ending in `/`, receives the copy; any other path becomes it.
    pub(crate) destination: String,
}

#[derive(Debug, Args)]
pub(crate) struct SnapshotArgs {
    /// VM name or id.
    pub(crate) vm: String,
    /// Snapshot name; without one, list the VM's snapshots.
    pub(crate) name: Option<String>,
    /// Remove the named snapshot.
    #[arg(long, requires = "name")]
    pub(crate) rm: bool,
}

#[derive(Debug, Args)]
pub(crate) struct RestoreArgs {
    /// VM name or id; it must be stopped.
    pub(crate) vm: String,
    /// Snapshot name.
    pub(crate) name: String,
}

#[derive(Debug, Args)]
pub(crate) struct ForkArgs {
    /// VM to copy.
    pub(crate) vm: String,
    /// Name of the new VM; generated when left out.
    pub(crate) name: Option<String>,
    /// Copy this snapshot instead of the current disk.
    #[arg(long, value_name = "SNAPSHOT")]
    pub(crate) from: Option<String>,
    /// Start the new VM right away.
    #[arg(long)]
    pub(crate) start: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SetArgs {
    /// VM name or id.
    pub(crate) vm: String,
    /// Virtual CPUs; a running VM gets them at its next start.
    #[arg(long)]
    pub(crate) cpus: Option<u32>,
    /// Memory, e.g. 4G; a running VM gets it at its next start.
    #[arg(long)]
    pub(crate) mem: Option<ByteSize>,
    /// Grow the writable disk to this size, e.g. 40G; the VM must be
    /// stopped, and the file system grows at its next start.
    #[arg(long)]
    pub(crate) disk: Option<ByteSize>,
    /// Remove the VM this long from now, or `none` to keep it.
    #[arg(long, value_name = "DURATION|none")]
    pub(crate) ttl: Option<Lifetime>,
    /// Stop the VM after idling this long, or `none`.
    #[arg(long, value_name = "DURATION|none")]
    pub(crate) idle_stop: Option<Lifetime>,
    /// When the daemon starts the VM again by itself.
    #[arg(long, value_enum)]
    pub(crate) restart: Option<RestartArg>,
    /// Add or change a label (KEY=VALUE). Repeatable.
    #[arg(short, long = "label", value_name = "KEY=VALUE")]
    pub(crate) labels: Vec<String>,
    /// Remove a label. Repeatable.
    #[arg(long = "unlabel", value_name = "KEY")]
    pub(crate) unlabels: Vec<String>,

    /// Nested virtualization (see `fvm run --nested`), from the next start.
    #[arg(long, value_name = "on|off", value_parser = clap::builder::BoolishValueParser::new())]
    pub(crate) nested: Option<bool>,
}

/// A duration, or `none` (0) to switch a timer off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Lifetime(pub(crate) u64);

impl std::str::FromStr for Lifetime {
    type Err = fvm_core::duration::InvalidDuration;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "none" | "0" => Ok(Self(0)),
            text => text.parse::<HumanDuration>().map(|d| Self(d.as_secs())),
        }
    }
}

#[derive(Debug, Args)]
pub(crate) struct PortArgs {
    /// VM name or id.
    pub(crate) vm: String,
    /// Forward HOST:GUEST (TCP) through the VM's agent: now, and at every
    /// start. Works without a guest network. Repeatable.
    #[arg(value_name = "HOST:GUEST")]
    pub(crate) forwards: Vec<String>,
    /// Stop forwarding this host port. Repeatable.
    #[arg(long = "rm", value_name = "HOST")]
    pub(crate) remove: Vec<u16>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum NetCommand {
    /// Record a running VM's traffic to a pcap file until Ctrl-C.
    Capture(CaptureArgs),
    /// Give a user TAP devices on a bridge for `--net bridge` (Linux; run
    /// with sudo): `sudo fvm net bridge br0`.
    Bridge(BridgeArgs),
}

#[derive(Debug, Args)]
pub(crate) struct BridgeArgs {
    /// The bridge, e.g. `br0` or libvirt's `virbr0`.
    pub(crate) bridge: String,
    /// How many VMs can be on it at once.
    #[arg(long, default_value_t = 4)]
    pub(crate) taps: usize,
    /// Whose VMs; default: the user who ran sudo.
    #[arg(long)]
    pub(crate) user: Option<String>,
    /// Delete that user's TAP devices on the bridge instead.
    #[arg(long)]
    pub(crate) remove: bool,
}

#[derive(Debug, Args)]
pub(crate) struct CaptureArgs {
    /// VM name or id.
    pub(crate) vm: String,
    /// pcap file to write; `-` writes to stdout, e.g. into
    /// `wireshark -k -i -`.
    #[arg(short, long, value_name = "FILE")]
    pub(crate) output: PathBuf,
    /// Stop after this many frames.
    #[arg(long, value_name = "N")]
    pub(crate) count: Option<u64>,
    /// Stop after this long, e.g. 30s.
    #[arg(long, value_name = "DURATION")]
    pub(crate) duration: Option<HumanDuration>,
}

#[derive(Debug, Args)]
pub(crate) struct ConnectArgs {
    /// VM name or id.
    pub(crate) vm: String,
    /// TCP port in the VM.
    pub(crate) port: u16,
}

#[derive(Debug, Args)]
pub(crate) struct SshConfigArgs {
    /// VMs to configure; default: every VM that is kept when it stops.
    pub(crate) vms: Vec<String>,
    /// Write the settings to fvm's own file and include it from
    /// ~/.ssh/config, so `ssh NAME.fvm` just works.
    #[arg(long)]
    pub(crate) install: bool,
    /// Add your public keys from ~/.ssh to the login account in each VM.
    #[arg(long)]
    pub(crate) authorize: bool,
}

#[derive(Debug, Args)]
pub(crate) struct LsArgs {
    /// Only VMs with this label (KEY=VALUE). Repeatable.
    #[arg(short, long = "label", value_name = "KEY=VALUE")]
    pub(crate) labels: Vec<String>,
}

#[derive(Debug, Args)]
pub(crate) struct ImageArg {
    /// Image reference.
    pub(crate) image: String,
}

#[derive(Debug, Args)]
pub(crate) struct BuildArgs {
    /// Name for the image, e.g. `tools` or `ghcr.io/me/tools:1`.
    #[arg(short, long)]
    pub(crate) tag: String,
    /// The Dockerfile; default: `Dockerfile` in the context.
    #[arg(short, long)]
    pub(crate) file: Option<PathBuf>,
    /// Set a build argument (ARG): KEY=VALUE, or KEY to copy it from here.
    /// Repeatable.
    #[arg(long = "build-arg", value_name = "KEY[=VALUE]")]
    pub(crate) build_args: Vec<String>,
    /// CPUs of the build VM.
    #[arg(long, default_value_t = 2)]
    pub(crate) cpus: u32,
    /// Memory of the build VM.
    #[arg(long, default_value = "2G")]
    pub(crate) mem: ByteSize,
    /// Network of the build VM.
    #[arg(long, value_enum, default_value_t = NetArg::Nat)]
    pub(crate) net: NetArg,
    /// The build context: the folder COPY reads from.
    pub(crate) context: PathBuf,
}

#[derive(Debug, Args)]
pub(crate) struct PushArgs {
    /// Local image name.
    pub(crate) image: String,
    /// Where to push it; default: the image's own name. Credentials come
    /// from FVM_REGISTRY_USER and FVM_REGISTRY_PASSWORD, or `docker login`.
    pub(crate) target: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct SearchArgs {
    /// What to look for.
    pub(crate) query: String,
    /// Most Docker Hub results to show.
    #[arg(long, default_value_t = 25)]
    pub(crate) limit: usize,
}

#[derive(Debug, Args)]
pub(crate) struct ImagesListArgs {
    /// Show fvm's image library instead: the distributions fvm is tested
    /// with, their short names, and which are already pulled.
    #[arg(long)]
    pub(crate) library: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ImagesArgs {
    /// Image names.
    #[arg(required = true)]
    pub(crate) images: Vec<String>,
}

#[derive(Debug, Args)]
pub(crate) struct LogsArgs {
    /// VM name or id.
    pub(crate) vm: String,
    /// Keep printing what the console writes, until the VM stops or Ctrl-C.
    #[arg(short, long)]
    pub(crate) follow: bool,
}

#[derive(Debug, Args)]
pub(crate) struct EventsArgs {
    /// Only events of this VM (name or id).
    #[arg(long)]
    pub(crate) vm: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct VmArg {
    /// VM name or id.
    pub(crate) vm: String,
}

#[derive(Debug, Args)]
pub(crate) struct VmsArgs {
    /// VM names or ids.
    #[arg(required = true)]
    pub(crate) vms: Vec<String>,
}

#[derive(Debug, Args)]
pub(crate) struct StopArgs {
    /// VM names or ids.
    #[arg(required = true)]
    pub(crate) vms: Vec<String>,
    /// Kill without asking the guest to power off.
    #[arg(short, long)]
    pub(crate) force: bool,
}

#[derive(Debug, Args)]
pub(crate) struct RmArgs {
    /// VM names or ids.
    #[arg(required_unless_present = "labels")]
    pub(crate) vms: Vec<String>,
    /// Stop running VMs first.
    #[arg(short, long)]
    pub(crate) force: bool,
    /// Remove every VM with this label (KEY=VALUE). Repeatable.
    #[arg(short, long = "label", value_name = "KEY=VALUE")]
    pub(crate) labels: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum SourceCommand {
    /// Make NAME/IMAGE stand for PREFIX/IMAGE.
    Add {
        /// Short name, e.g. `pentest`.
        name: String,
        /// Registry path, e.g. `ghcr.io/someone/fvm`.
        prefix: String,
    },
    /// List sources.
    Ls,
    /// Remove a source.
    Rm {
        /// Source name.
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum PluginCommand {
    /// Install a plugin from a file, an https:// URL, or a GitHub release
    /// (`github:OWNER/REPO[@TAG]`).
    Install(PluginInstallArgs),
    /// List installed plugins and those on PATH.
    Ls,
    /// Remove an installed plugin.
    Rm {
        /// Plugin name, as in `fvm NAME`.
        name: String,
    },
}

#[derive(Debug, Args)]
pub(crate) struct PluginInstallArgs {
    /// A file, an https:// URL, or github:OWNER/REPO[@TAG].
    pub(crate) source: String,
    /// Name to run it as; default: from the file name (`fvm-NAME...`).
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// The download's expected SHA-256; refused when it differs.
    #[arg(long, value_name = "HEX")]
    pub(crate) sha256: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct UpdateArgs {
    /// Install this version instead of the latest, e.g. 0.2.0; an older one
    /// rolls back.
    pub(crate) version: Option<String>,
    /// Only say whether a newer release exists.
    #[arg(long)]
    pub(crate) check: bool,
    /// Reinstall even when this version is the one installed.
    #[arg(long)]
    pub(crate) force: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ConfigCommand {
    /// Show every setting and its value.
    List,
    /// Show one setting.
    Get {
        /// Setting name, e.g. `login`.
        key: String,
    },
    /// Change a setting.
    Set {
        /// Setting name, e.g. `login`.
        key: String,
        /// New value, e.g. `user`.
        value: String,
    },
    /// Put a setting back to its default.
    Unset {
        /// Setting name.
        key: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum DaemonCommand {
    /// Run the daemon in the foreground.
    Run,
    /// Start the daemon in the background, if it is not running.
    Start,
    /// Stop the daemon and every VM it runs.
    Stop,
    /// Show whether the daemon runs.
    Status,
}

/// `fvm service` subcommands.
#[cfg(windows)]
#[derive(Debug, Subcommand)]
pub(crate) enum ServiceCommand {
    /// Install (or update) and start the service; asks for administrator
    /// rights.
    Install,
    /// Stop and remove the service; asks for administrator rights.
    Uninstall,
    /// Show whether the service is installed and running.
    Status,
}

/// `fvm __broker` options.
#[cfg(windows)]
#[derive(Debug, Args)]
pub(crate) struct BrokerArgs {
    /// Run under the Windows service manager.
    #[arg(long)]
    pub(crate) service: bool,
    /// Append the log to this file instead of standard error.
    #[arg(long)]
    pub(crate) log: Option<std::path::PathBuf>,
}

/// `--restart` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum RestartArg {
    /// Never.
    No,
    /// When it stops with an error.
    OnFailure,
    /// Whenever it stops on its own, and when the daemon starts.
    Always,
}

/// `--net` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum NetArg {
    /// Internet only; this machine and its LAN are refused.
    Nat,
    /// Unfiltered, and 10.0.2.2 reaches services on this machine.
    Open,
    /// No network interface at all.
    None,
    /// One more machine on a bridge of this host (Linux), addressed by that
    /// network's DHCP server.
    Bridge,
}

impl From<NetArg> for NetworkMode {
    fn from(arg: NetArg) -> Self {
        match arg {
            NetArg::Nat => Self::Nat,
            NetArg::Open => Self::Open,
            NetArg::None => Self::None,
            NetArg::Bridge => Self::Bridge,
        }
    }
}
