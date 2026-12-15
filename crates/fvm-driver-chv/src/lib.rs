//! Cloud Hypervisor driver.
//!
//! Each VM is one `cloud-hypervisor` process started with direct kernel boot,
//! plus one `virtiofsd` per shared folder. Everything runs as the calling
//! user and needs only access to `/dev/kvm`.

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use fvm_core::agent::VSOCK_PORT;
use fvm_core::driver::{
    AgentEndpoint, DiskFormat, Driver, DriverError, LaunchSpec, Machine, MachineExit,
};
use fvm_core::network::{NetworkAttachment, format_mac};
use fvm_core::share::Share;
use tokio::process::{Child, Command};

/// Guest CID of every VM. Each VM has its own vsock device, so the CID only
/// has to be unique inside that VM.
const GUEST_CID: u32 = 3;

/// File names inside the VM's state directory.
mod file {
    pub(super) const API_SOCKET: &str = "api.sock";
    pub(super) const VSOCK_SOCKET: &str = "vsock.sock";
    pub(super) const CONSOLE_LOG: &str = "console.log";
    pub(super) const VMM_LOG: &str = "vmm.log";
    /// The snapshot a restored VM starts from, adapted to its devices.
    pub(super) const RESTORE_DIR: &str = "restore";
    /// Files of a Cloud Hypervisor snapshot.
    pub(super) const SNAPSHOT_CONFIG: &str = "config.json";
    pub(super) const SNAPSHOT_STATE: &str = "state.json";
    pub(super) const SNAPSHOT_MEMORY: &str = "memory-ranges";

    /// Socket of the virtiofsd serving the `index`th share.
    pub(super) fn share_socket(index: usize) -> String {
        format!("fs{index}.sock")
    }

    /// Log of the virtiofsd serving the `index`th share.
    pub(super) fn share_log(index: usize) -> String {
        format!("virtiofsd-{index}.log")
    }
}

/// How long a virtiofsd may take to create its socket.
const SHARE_START_TIMEOUT: Duration = Duration::from_secs(5);
/// How long an API request may take; a snapshot writes all guest memory.
#[cfg(unix)]
const API_TIMEOUT: Duration = Duration::from_secs(120);

/// Kernel parameters this driver adds to every boot.
const KERNEL_PARAMS: &[&str] = &["console=ttyS0", "quiet", "panic=-1"];

/// File name of the Cloud Hypervisor binary among fvm's runtime assets.
pub const BINARY_NAME: &str = "cloud-hypervisor";

/// Where distributions install virtiofsd: Debian and Ubuntu, Fedora, Arch;
/// then anything on `PATH`.
const VIRTIOFSD_PATHS: [&str; 3] = [
    "/usr/libexec/virtiofsd",
    "/usr/lib/virtiofsd",
    "/usr/lib/qemu/virtiofsd",
];

/// Why guests cannot run KVM on this host, and how to change that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedOff {
    /// What is missing.
    pub reason: String,
    /// What to run about it.
    pub fix: String,
}

impl std::fmt::Display for NestedOff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; {}", self.reason, self.fix)
    }
}

/// Checks that this host's KVM lets guests run KVM themselves: the `nested`
/// parameter of kvm_intel or kvm_amd. Returns the module that allows it.
pub fn host_allows_nested() -> Result<&'static str, NestedOff> {
    for module in ["kvm_intel", "kvm_amd"] {
        let Ok(value) = std::fs::read_to_string(format!("/sys/module/{module}/parameters/nested"))
        else {
            continue;
        };
        return if matches!(value.trim(), "Y" | "y" | "1") {
            Ok(module)
        } else {
            Err(NestedOff {
                reason: format!("{module} has nested virtualization off"),
                fix: format!(
                    "echo 'options {module} nested=1' | sudo tee /etc/modprobe.d/kvm-nested.conf, \
                     then reboot (or, with no VM running: sudo modprobe -r {module} && sudo modprobe {module})"
                ),
            })
        };
    }
    Err(NestedOff {
        reason: "neither kvm_intel nor kvm_amd is loaded".to_owned(),
        fix: "load the one for your processor: sudo modprobe kvm_intel (or kvm_amd)".to_owned(),
    })
}

/// Whether the virtiofsd at `binary` can share a folder read-only
/// (`--readonly`, virtiofsd 1.11 and newer).
pub fn virtiofsd_shares_read_only(binary: &Path) -> bool {
    std::process::Command::new(binary)
        .arg("--help")
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|output| {
            let text = [output.stdout, output.stderr].concat();
            String::from_utf8_lossy(&text).contains("--readonly")
        })
}

/// The installed virtiofsd, if any: the first that can share read-only,
/// else the first found, so a newer one on `PATH` (`cargo install`) wins
/// over an old one from the distribution.
pub fn locate_virtiofsd() -> Option<PathBuf> {
    let found: Vec<PathBuf> = VIRTIOFSD_PATHS
        .iter()
        .map(PathBuf::from)
        .chain(std::env::var_os("PATH").into_iter().flat_map(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join("virtiofsd"))
                .collect::<Vec<_>>()
        }))
        .filter(|path| path.is_file())
        .collect();
    found
        .iter()
        .find(|path| virtiofsd_shares_read_only(path))
        .or_else(|| found.first())
        .cloned()
}

/// The Cloud Hypervisor backend.
#[derive(Debug, Clone)]
pub struct CloudHypervisor {
    binary: PathBuf,
    virtiofsd: Option<PathBuf>,
    /// Whether that virtiofsd has `--readonly` (1.11 and newer).
    virtiofsd_read_only: bool,
}

impl CloudHypervisor {
    /// Uses the `cloud-hypervisor` binary at `binary`.
    pub fn new(binary: PathBuf) -> Self {
        Self {
            binary,
            virtiofsd: None,
            virtiofsd_read_only: false,
        }
    }

    /// Serves shared folders with the `virtiofsd` at `path`.
    #[must_use]
    pub fn with_virtiofsd(mut self, path: Option<PathBuf>) -> Self {
        self.virtiofsd_read_only = path.as_deref().is_some_and(virtiofsd_shares_read_only);
        self.virtiofsd = path;
        self
    }

    /// Starts one virtiofsd per share and waits for their sockets.
    async fn start_shares(&self, spec: &LaunchSpec) -> Result<Vec<Child>, DriverError> {
        if spec.shares.is_empty() {
            return Ok(Vec::new());
        }
        let virtiofsd = self.virtiofsd.as_ref().ok_or_else(|| {
            DriverError::InvalidSpec(
                "sharing folders needs virtiofsd; install it (apt/dnf/pacman install virtiofsd)"
                    .to_owned(),
            )
        })?;
        // Read-only is the host's promise: a guest's root could undo a
        // read-only mount inside the guest, so there is no fallback.
        if !self.virtiofsd_read_only && spec.shares.iter().any(|share| share.read_only) {
            return Err(DriverError::InvalidSpec(format!(
                "{} is older than 1.11 and cannot share a folder read-only; \
                 install a newer virtiofsd, or share it read-write (without :ro)",
                virtiofsd.display()
            )));
        }
        let mut helpers = Vec::new();
        for (index, share) in spec.shares.iter().enumerate() {
            let socket = spec.state_dir.join(file::share_socket(index));
            let log = spec.log_dir.join(file::share_log(index));
            // A user namespace keeps virtiofsd away from everything but the
            // folder; some systems forbid unprivileged ones, so fall back.
            let mut started = None;
            for sandbox in ["namespace", "none"] {
                let mut child = spawn_virtiofsd(virtiofsd, share, &socket, &log, sandbox)?;
                if wait_for_socket(&mut child, &socket).await {
                    if sandbox == "none" {
                        tracing::warn!(
                            "virtiofsd cannot use a user namespace here; it runs without one"
                        );
                    }
                    started = Some(child);
                    break;
                }
            }
            let child = started.ok_or_else(|| {
                let detail = std::fs::read_to_string(&log).unwrap_or_default();
                DriverError::InvalidSpec(format!(
                    "virtiofsd did not start for {}: {}",
                    share.host.display(),
                    detail.trim()
                ))
            })?;
            helpers.push(child);
        }
        Ok(helpers)
    }
}

fn spawn_virtiofsd(
    binary: &Path,
    share: &Share,
    socket: &Path,
    log: &Path,
    sandbox: &str,
) -> Result<Child, DriverError> {
    let mut command = Command::new(binary);
    command
        .arg("--shared-dir")
        .arg(&share.host)
        .arg("--socket-path")
        .arg(socket)
        .args([
            "--sandbox",
            sandbox,
            "--cache",
            "auto",
            "--log-level",
            "error",
        ]);
    if share.read_only {
        command.arg("--readonly");
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(File::create(log)?))
        .kill_on_drop(true);
    die_with_parent(&mut command);
    command.spawn().map_err(|source| DriverError::Spawn {
        program: binary.to_owned(),
        source,
    })
}

/// Whether `child` created `socket` before exiting or timing out.
async fn wait_for_socket(child: &mut Child, socket: &Path) -> bool {
    let deadline = tokio::time::Instant::now() + SHARE_START_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if socket.exists() {
            return true;
        }
        if let Ok(Some(_)) = child.try_wait() {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let _ = child.start_kill();
    false
}

#[async_trait]
impl Driver for CloudHypervisor {
    fn name(&self) -> &'static str {
        "cloud-hypervisor"
    }

    async fn launch(&self, spec: LaunchSpec) -> Result<Box<dyn Machine>, DriverError> {
        tokio::fs::create_dir_all(&spec.state_dir).await?;
        tokio::fs::create_dir_all(&spec.log_dir).await?;
        if spec.nested {
            host_allows_nested()
                .map_err(|why| DriverError::InvalidSpec(format!("--nested: {why}")))?;
        }
        let vmm_log = File::create(spec.log_dir.join(file::VMM_LOG))?;
        let args = arguments(&spec)?;
        let helpers = self.start_shares(&spec).await?;
        tracing::debug!(binary = %self.binary.display(), ?args, "starting cloud-hypervisor");

        self.spawn(&spec, args, vmm_log, helpers)
    }

    fn can_snapshot(&self) -> bool {
        cfg!(target_os = "linux")
    }

    async fn restore(
        &self,
        spec: LaunchSpec,
        snapshot: &Path,
    ) -> Result<Box<dyn Machine>, DriverError> {
        if !spec.shares.is_empty() {
            return Err(DriverError::InvalidSpec(
                "a VM with shared folders cannot start from a snapshot".to_owned(),
            ));
        }
        tokio::fs::create_dir_all(&spec.state_dir).await?;
        tokio::fs::create_dir_all(&spec.log_dir).await?;
        let restore_dir = spec.state_dir.join(file::RESTORE_DIR);
        prepare_restore(&spec, snapshot, &restore_dir)?;
        let vmm_log = File::create(spec.log_dir.join(file::VMM_LOG))?;
        let mut source = OsString::from("source_url=file://");
        source.push(&restore_dir);
        // Copy-on-write: the memory file is mapped privately, pages load on
        // first touch, and VMs from one snapshot share what they do not
        // change (ADR 0004).
        source.push(",memory_restore_mode=copyonwrite,resume=true");
        let args = vec![
            "--api-socket".into(),
            key_path("path", &spec.state_dir.join(file::API_SOCKET)),
            "--restore".into(),
            source,
        ];
        tracing::debug!(binary = %self.binary.display(), ?args, "restoring cloud-hypervisor");
        self.spawn(&spec, args, vmm_log, Vec::new())
    }
}

impl CloudHypervisor {
    fn spawn(
        &self,
        spec: &LaunchSpec,
        args: Vec<OsString>,
        vmm_log: File,
        helpers: Vec<Child>,
    ) -> Result<Box<dyn Machine>, DriverError> {
        let mut command = Command::new(&self.binary);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(vmm_log))
            .kill_on_drop(true);
        die_with_parent(&mut command);
        if let Some(NetworkAttachment::TapFd { fd, .. }) = &spec.network {
            inherit(&mut command, *fd);
        }
        let child = command.spawn().map_err(|source| DriverError::Spawn {
            program: self.binary.clone(),
            source,
        })?;

        Ok(Box::new(ChvMachine {
            child,
            helpers,
            endpoint: AgentEndpoint::HybridVsock {
                socket: spec.state_dir.join(file::VSOCK_SOCKET),
                port: VSOCK_PORT,
            },
            api_socket: spec.state_dir.join(file::API_SOCKET),
            console_log: spec.log_dir.join(file::CONSOLE_LOG),
            vmm_log: spec.log_dir.join(file::VMM_LOG),
        }))
    }
}

/// Writes, in `dir`, the snapshot in `snapshot` with the devices of `spec`:
/// its disks, network socket, vsock socket and console log. The memory and
/// device state stay where they are, linked.
fn prepare_restore(spec: &LaunchSpec, snapshot: &Path, dir: &Path) -> Result<(), DriverError> {
    use serde_json::Value;

    let invalid = |message: String| DriverError::InvalidSpec(message);
    let text = std::fs::read_to_string(snapshot.join(file::SNAPSHOT_CONFIG))?;
    let mut config: Value = serde_json::from_str(&text)
        .map_err(|err| invalid(format!("the snapshot's configuration: {err}")))?;
    let utf8 = |path: &Path| -> Result<Value, DriverError> {
        path.to_str()
            .map(|text| Value::String(text.to_owned()))
            .ok_or_else(|| invalid(format!("{} is not UTF-8", path.display())))
    };

    let disks = config
        .get_mut("disks")
        .and_then(Value::as_array_mut)
        .map_or(&mut [][..], Vec::as_mut_slice);
    if disks.len() != spec.disks.len() {
        return Err(invalid(format!(
            "the snapshot has {} disks, the VM {}",
            disks.len(),
            spec.disks.len()
        )));
    }
    for (entry, disk) in disks.iter_mut().zip(&spec.disks) {
        entry["path"] = utf8(&disk.path)?;
    }

    let has_net = config
        .get("net")
        .and_then(Value::as_array)
        .is_some_and(|net| !net.is_empty());
    match (&spec.network, has_net) {
        (None, false) => {}
        (Some(NetworkAttachment::VhostUser { socket }), true) => {
            config["net"][0]["vhost_socket"] = utf8(socket)?;
        }
        _ => {
            return Err(invalid(
                "the snapshot's network device differs from the VM's".to_owned(),
            ));
        }
    }
    if config
        .get("fs")
        .and_then(Value::as_array)
        .is_some_and(|fs| !fs.is_empty())
    {
        return Err(invalid("the snapshot has shared folders".to_owned()));
    }
    config["vsock"]["socket"] = utf8(&spec.state_dir.join(file::VSOCK_SOCKET))?;
    config["serial"]["file"] = utf8(&spec.log_dir.join(file::CONSOLE_LOG))?;

    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    std::fs::create_dir_all(dir)?;
    let text = serde_json::to_string(&config)
        .map_err(|err| invalid(format!("the snapshot's configuration: {err}")))?;
    std::fs::write(dir.join(file::SNAPSHOT_CONFIG), text)?;
    for name in [file::SNAPSHOT_STATE, file::SNAPSHOT_MEMORY] {
        link(&snapshot.join(name), &dir.join(name))?;
    }
    Ok(())
}

#[cfg(unix)]
fn link(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn link(target: &Path, link: &Path) -> std::io::Result<()> {
    std::fs::copy(target, link).map(|_| ())
}

/// Cloud Hypervisor only runs on Linux; there is no API to reach elsewhere.
#[cfg(not(unix))]
async fn api(_socket: &Path, _endpoint: &str, _body: Option<&str>) -> Result<(), DriverError> {
    Err(DriverError::Unsupported("the cloud-hypervisor API"))
}

/// One request to Cloud Hypervisor's REST API on `socket`: `PUT
/// /api/v1/ENDPOINT`. Succeeds on a 2xx answer.
#[cfg(unix)]
async fn api(socket: &Path, endpoint: &str, body: Option<&str>) -> Result<(), DriverError> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let exchange = async {
        let mut stream = tokio::net::UnixStream::connect(socket).await?;
        let body = body.unwrap_or("");
        let request = format!(
            "PUT /api/v1/{endpoint} HTTP/1.1\r\nHost: localhost\r\nAccept: */*\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await?;
        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        reader.read_line(&mut status).await?;
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await? == 0 || line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap_or(0);
            }
        }
        let mut answer = vec![0; length.min(64 * 1024)];
        reader.read_exact(&mut answer).await?;
        Ok::<_, std::io::Error>((status, String::from_utf8_lossy(&answer).into_owned()))
    };
    let (status, answer) = tokio::time::timeout(API_TIMEOUT, exchange)
        .await
        .map_err(|_| DriverError::Refused(format!("{endpoint}: no answer")))??;
    let code: u16 = status
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    if (200..300).contains(&code) {
        Ok(())
    } else {
        Err(DriverError::Refused(format!(
            "{endpoint}: {} {}",
            status.trim(),
            answer.trim()
        )))
    }
}

/// Makes the VMM die with the process that started it, so a crashed fvm
/// never leaves an unmanaged VM behind.
///
/// The kernel tracks the parent *thread*; callers must spawn from a
/// long-lived thread (an async worker), not from a blocking-pool thread that
/// may exit while the VM runs.
#[cfg(target_os = "linux")]
fn die_with_parent(command: &mut Command) {
    // SAFETY: prctl(2) is async-signal-safe and touches no memory.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn die_with_parent(_command: &mut Command) {}

/// Lets the VMM inherit descriptor `fd` (a TAP device) under the same
/// number.
#[cfg(target_os = "linux")]
fn inherit(command: &mut Command, fd: i32) {
    // SAFETY: fcntl(2) is async-signal-safe and touches no memory.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn inherit(_command: &mut Command, _fd: i32) {}

/// Builds the `cloud-hypervisor` command line for a spec.
fn arguments(spec: &LaunchSpec) -> Result<Vec<OsString>, DriverError> {
    if spec.cpus == 0 {
        return Err(DriverError::InvalidSpec(
            "a VM needs at least one CPU".to_owned(),
        ));
    }
    if spec.memory.mib() < 64 {
        return Err(DriverError::InvalidSpec(format!(
            "{} of memory is too little; use at least 64M",
            spec.memory
        )));
    }

    let mut cmdline = KERNEL_PARAMS.join(" ");
    for param in spec.cmdline.params() {
        cmdline.push(' ');
        cmdline.push_str(param);
    }

    let state = |name: &str| spec.state_dir.join(name);
    let mut args: Vec<OsString> = Vec::new();
    let mut push = |flag: &str, value: OsString| {
        args.push(flag.into());
        args.push(value);
    };
    push("--api-socket", key_path("path", &state(file::API_SOCKET)));
    push("--kernel", spec.kernel.clone().into());
    push("--initramfs", spec.initramfs.clone().into());
    push("--cmdline", cmdline.into());
    // Guests see VT-x or AMD-V only when asked for (--nested).
    let nested = if spec.nested { "on" } else { "off" };
    push(
        "--cpus",
        format!("boot={},nested={nested}", spec.cpus).into(),
    );
    // vhost-user backends (passt, virtiofsd) work directly on guest
    // memory, so it must be shared.
    let vhost_user_net = matches!(spec.network, Some(NetworkAttachment::VhostUser { .. }));
    let shared = if vhost_user_net || !spec.shares.is_empty() {
        ",shared=on"
    } else {
        ""
    };
    push(
        "--memory",
        format!("size={}M{shared}", spec.memory.mib()).into(),
    );
    match &spec.network {
        None => {}
        Some(NetworkAttachment::VhostUser { socket }) => {
            let mut value = OsString::from("vhost_user=true,vhost_mode=client,");
            value.push(key_path("socket", socket));
            push("--net", value);
        }
        Some(NetworkAttachment::TapFd { fd, mac }) => {
            push(
                "--net",
                format!("fd=[{fd}],mac={}", format_mac(*mac)).into(),
            );
        }
        Some(other) => {
            return Err(DriverError::InvalidSpec(format!(
                "cloud-hypervisor cannot attach {other:?}"
            )));
        }
    }
    for disk in &spec.disks {
        let image_type = match disk.format {
            DiskFormat::Raw => "raw",
            other => {
                return Err(DriverError::InvalidSpec(format!(
                    "cloud-hypervisor cannot attach {other:?} disks"
                )));
            }
        };
        let mut value = key_path("path", &disk.path);
        value.push(format!(",image_type={image_type}"));
        if disk.read_only {
            value.push(",readonly=on");
        }
        push("--disk", value);
    }
    for index in 0..spec.shares.len() {
        let mut value = OsString::from(format!(
            "tag={},num_queues=1,queue_size=1024,",
            Share::tag(index)
        ));
        value.push(key_path("socket", &state(&file::share_socket(index))));
        push("--fs", value);
    }
    let mut vsock = OsString::from(format!("cid={GUEST_CID},"));
    vsock.push(key_path("socket", &state(file::VSOCK_SOCKET)));
    push("--vsock", vsock);
    push("--rng", "src=/dev/urandom".into());
    push(
        "--serial",
        key_path("file", &spec.log_dir.join(file::CONSOLE_LOG)),
    );
    push("--console", "off".into());
    Ok(args)
}

/// `key=<path>`, keeping non-UTF-8 paths intact.
fn key_path(key: &str, path: &Path) -> OsString {
    let mut value = OsString::from(format!("{key}="));
    value.push(path);
    value
}

#[derive(Debug)]
struct ChvMachine {
    child: Child,
    /// virtiofsd processes; killed when the machine is dropped.
    helpers: Vec<Child>,
    endpoint: AgentEndpoint,
    api_socket: PathBuf,
    console_log: PathBuf,
    vmm_log: PathBuf,
}

#[async_trait]
impl Machine for ChvMachine {
    fn agent_endpoint(&self) -> &AgentEndpoint {
        &self.endpoint
    }

    fn console_log(&self) -> Option<&Path> {
        Some(&self.console_log)
    }

    fn vmm_log(&self) -> Option<&Path> {
        Some(&self.vmm_log)
    }

    async fn wait(&mut self) -> Result<MachineExit, DriverError> {
        let status = self.child.wait().await?;
        // The shares' servers have no guest left to serve.
        for helper in &mut self.helpers {
            let _ = helper.start_kill();
        }
        Ok(MachineExit {
            code: status.code(),
        })
    }

    async fn kill(&mut self) -> Result<MachineExit, DriverError> {
        self.child.start_kill()?;
        self.wait().await
    }

    async fn snapshot(&mut self, dir: &Path) -> Result<(), DriverError> {
        api(&self.api_socket, "vm.pause", None).await?;
        tokio::fs::create_dir_all(dir).await?;
        let target = dir
            .to_str()
            .ok_or_else(|| DriverError::InvalidSpec(format!("{} is not UTF-8", dir.display())))?;
        let body = serde_json::json!({ "destination_url": format!("file://{target}") }).to_string();
        api(&self.api_socket, "vm.snapshot", Some(&body)).await
    }
}

#[cfg(test)]
mod tests {
    use fvm_core::cmdline::{KernelCmdline, key};
    use fvm_core::driver::{Disk, DiskFormat};
    use fvm_core::resources::ByteSize;
    use fvm_core::vm::VmId;

    use super::*;

    fn spec() -> LaunchSpec {
        let mut cmdline = KernelCmdline::new();
        cmdline.set(key::ROOT, "/dev/vda").expect("valid");
        LaunchSpec {
            id: VmId::generate(),
            cpus: 2,
            memory: ByteSize::from_mib(1024),
            kernel: "/a/vmlinux".into(),
            initramfs: "/a/initramfs.cpio".into(),
            cmdline,
            disks: vec![Disk {
                path: "/img/ubuntu.ext4".into(),
                format: DiskFormat::Raw,
                read_only: true,
            }],
            network: None,
            nested: false,
            shares: Vec::new(),
            state_dir: "/run/vm".into(),
            log_dir: "/data/vm".into(),
        }
    }

    fn value_of<'a>(args: &'a [OsString], flag: &str) -> Option<&'a str> {
        let index = args.iter().position(|arg| arg == flag)?;
        args.get(index + 1)?.to_str()
    }

    // Cloud Hypervisor runs on Linux; the paths in the expectation are
    // Unix paths.
    #[cfg(unix)]
    #[test]
    fn builds_a_direct_boot_command_line() {
        let args = arguments(&spec()).expect("valid spec");
        assert_eq!(value_of(&args, "--cpus"), Some("boot=2,nested=off"));
        assert_eq!(value_of(&args, "--memory"), Some("size=1024M"));
        assert_eq!(
            value_of(&args, "--disk"),
            Some("path=/img/ubuntu.ext4,image_type=raw,readonly=on")
        );
        assert_eq!(
            value_of(&args, "--vsock"),
            Some("cid=3,socket=/run/vm/vsock.sock")
        );
        let cmdline = value_of(&args, "--cmdline").expect("cmdline");
        assert!(cmdline.starts_with("console=ttyS0"));
        assert!(cmdline.ends_with("fvm.root=/dev/vda"));
        assert_eq!(value_of(&args, "--net"), None);
    }

    #[test]
    fn vhost_user_network_shares_guest_memory() {
        let mut spec = spec();
        spec.network = Some(NetworkAttachment::VhostUser {
            socket: "/run/vm/net.sock".into(),
        });
        let args = arguments(&spec).expect("valid spec");
        assert_eq!(value_of(&args, "--memory"), Some("size=1024M,shared=on"));
        assert_eq!(
            value_of(&args, "--net"),
            Some("vhost_user=true,vhost_mode=client,socket=/run/vm/net.sock")
        );
    }

    #[test]
    fn tap_devices_are_passed_by_descriptor() {
        let mut spec = spec();
        spec.network = Some(NetworkAttachment::TapFd {
            fd: 7,
            mac: [2, 0xb2, 0xb1, 0x0b, 0xbb, 0xc9],
        });
        let args = arguments(&spec).expect("valid spec");
        assert_eq!(value_of(&args, "--memory"), Some("size=1024M"));
        assert_eq!(
            value_of(&args, "--net"),
            Some("fd=[7],mac=02:b2:b1:0b:bb:c9")
        );
    }

    #[cfg(unix)]
    #[test]
    fn shares_become_virtio_fs_devices_on_shared_memory() {
        let mut spec = spec();
        spec.shares = vec!["/home/me/src:/src:ro".parse().expect("valid")];
        let args = arguments(&spec).expect("valid spec");
        assert_eq!(value_of(&args, "--memory"), Some("size=1024M,shared=on"));
        assert_eq!(
            value_of(&args, "--fs"),
            Some("tag=fvm0,num_queues=1,queue_size=1024,socket=/run/vm/fs0.sock")
        );
    }

    #[test]
    fn rejects_impossible_resources() {
        let mut no_cpu = spec();
        no_cpu.cpus = 0;
        assert!(arguments(&no_cpu).is_err());
        let mut tiny = spec();
        tiny.memory = ByteSize::from_mib(16);
        assert!(arguments(&tiny).is_err());
    }
}
