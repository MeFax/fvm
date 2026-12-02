//! Cloud Hypervisor driver.
//!
//! Each VM is one `cloud-hypervisor` process started with direct kernel boot.
//! It runs as the calling user and needs only access to `/dev/kvm`.

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use fvm_core::agent::VSOCK_PORT;
use fvm_core::driver::{
    AgentEndpoint, DiskFormat, Driver, DriverError, LaunchSpec, Machine, MachineExit,
};
use fvm_core::network::NetworkAttachment;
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
}

/// Kernel parameters this driver adds to every boot.
const KERNEL_PARAMS: &[&str] = &["console=ttyS0", "quiet", "panic=-1"];

/// File name of the Cloud Hypervisor binary among fvm's runtime assets.
pub const BINARY_NAME: &str = "cloud-hypervisor";

/// The Cloud Hypervisor backend.
#[derive(Debug, Clone)]
pub struct CloudHypervisor {
    binary: PathBuf,
}

impl CloudHypervisor {
    /// Uses the `cloud-hypervisor` binary at `binary`.
    pub fn new(binary: PathBuf) -> Self {
        Self { binary }
    }
}

#[async_trait]
impl Driver for CloudHypervisor {
    fn name(&self) -> &'static str {
        "cloud-hypervisor"
    }

    async fn launch(&self, spec: LaunchSpec) -> Result<Box<dyn Machine>, DriverError> {
        tokio::fs::create_dir_all(&spec.state_dir).await?;
        tokio::fs::create_dir_all(&spec.log_dir).await?;
        let vmm_log = File::create(spec.log_dir.join(file::VMM_LOG))?;
        let args = arguments(&spec)?;
        tracing::debug!(binary = %self.binary.display(), ?args, "starting cloud-hypervisor");

        let mut command = Command::new(&self.binary);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(vmm_log))
            .kill_on_drop(true);
        die_with_parent(&mut command);
        let child = command.spawn().map_err(|source| DriverError::Spawn {
            program: self.binary.clone(),
            source,
        })?;

        Ok(Box::new(ChvMachine {
            child,
            endpoint: AgentEndpoint::HybridVsock {
                socket: spec.state_dir.join(file::VSOCK_SOCKET),
                port: VSOCK_PORT,
            },
            console_log: spec.log_dir.join(file::CONSOLE_LOG),
            vmm_log: spec.log_dir.join(file::VMM_LOG),
        }))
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
    push("--cpus", format!("boot={}", spec.cpus).into());
    // vhost-user backends work directly on guest memory, so it must be shared.
    let shared = if spec.network.is_some() {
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
    endpoint: AgentEndpoint,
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
        Ok(MachineExit {
            code: status.code(),
        })
    }

    async fn kill(&mut self) -> Result<MachineExit, DriverError> {
        self.child.start_kill()?;
        self.wait().await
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
        assert_eq!(value_of(&args, "--cpus"), Some("boot=2"));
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
    fn rejects_impossible_resources() {
        let mut no_cpu = spec();
        no_cpu.cpus = 0;
        assert!(arguments(&no_cpu).is_err());
        let mut tiny = spec();
        tiny.memory = ByteSize::from_mib(16);
        assert!(arguments(&tiny).is_err());
    }
}
