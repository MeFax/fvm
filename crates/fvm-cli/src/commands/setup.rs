//! `fvm setup` and `fvm doctor`: install runtime assets, check the host.

use std::fs::OpenOptions;
use std::path::Path;
use std::process::ExitCode;

use fvm_assets::Fetched;
use fvm_core::host::find_program;
use fvm_core::paths::{Paths, asset};
use fvm_core::resources::ByteSize;
use serde::Serialize;

use crate::client;
use crate::embedded;
use crate::error::CliError;
use crate::output;

/// Free space below which `doctor` warns.
const LOW_SPACE: u64 = 5 * 1024 * 1024 * 1024;

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Status {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Serialize)]
struct Check {
    name: &'static str,
    status: Status,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

impl Check {
    fn new(name: &'static str, status: Status, detail: impl Into<String>) -> Self {
        Self {
            name,
            status,
            detail: detail.into(),
            fix: None,
        }
    }

    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

pub(crate) async fn setup(json: bool) -> Result<ExitCode, CliError> {
    let paths = Paths::discover()?;
    let dir = paths.runtime_assets();
    for pinned in fvm_assets::PINNED {
        if !json {
            eprintln!("Checking {}", pinned.file);
        }
        let outcome = fvm_assets::fetch(&pinned, &dir).await?;
        if !json {
            let note = match outcome {
                Fetched::Present => "up to date",
                Fetched::KeptCustom => "kept your own build",
                Fetched::Downloaded => "downloaded",
            };
            eprintln!("  {note}");
        }
    }
    let changed = embedded::install_initramfs(&paths)?;
    if !json && changed {
        eprintln!("Installed the agent initramfs");
    }
    if !json {
        eprintln!();
    }
    doctor(json).await
}

pub(crate) async fn doctor(json: bool) -> Result<ExitCode, CliError> {
    let paths = Paths::discover()?;
    let checks = vec![
        check_platform(),
        check_kvm(),
        check_assets(&paths),
        check_passt(&paths),
        check_egress(),
        check_space(&paths),
        check_daemon(&paths).await,
    ];
    let failed = checks.iter().any(|check| check.status == Status::Fail);
    if json {
        output::json(&checks)?;
    } else {
        for check in &checks {
            let mark = match check.status {
                Status::Ok => "ok  ",
                Status::Warn => "warn",
                Status::Fail => "FAIL",
            };
            println!("{mark}  {:<9} {}", check.name, check.detail);
            if let Some(fix) = &check.fix {
                println!("            fix: {fix}");
            }
        }
        if !failed {
            println!("\nReady. Try: fvm run alpine -- uname -a");
        }
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn check_platform() -> Check {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    if os == "linux" && arch == "x86_64" {
        Check::new("platform", Status::Ok, format!("{os} {arch}"))
    } else {
        Check::new(
            "platform",
            Status::Fail,
            format!("{os} {arch} is not supported yet"),
        )
        .fix("fvm runs on x86_64 Linux today; on Windows use WSL2")
    }
}

fn check_kvm() -> Check {
    let kvm = Path::new("/dev/kvm");
    if !kvm.exists() {
        return Check::new("kvm", Status::Fail, "/dev/kvm does not exist").fix(
            "enable virtualization (VT-x/AMD-V) in the firmware; inside a VM or VDS, \
             nested virtualization must be on",
        );
    }
    match OpenOptions::new().read(true).write(true).open(kvm) {
        Ok(_) => Check::new("kvm", Status::Ok, "/dev/kvm is usable"),
        Err(err) => Check::new("kvm", Status::Fail, format!("/dev/kvm: {err}"))
            .fix("sudo usermod -aG kvm $USER, then log in again"),
    }
}

fn check_assets(paths: &Paths) -> Check {
    let dir = paths.runtime_assets();
    let missing: Vec<&str> = [
        fvm_assets::CLOUD_HYPERVISOR.file,
        asset::KERNEL,
        asset::INITRAMFS,
    ]
    .into_iter()
    .filter(|file| !dir.join(file).is_file())
    .collect();
    if missing.is_empty() {
        Check::new(
            "assets",
            Status::Ok,
            format!("VMM, kernel and agent in {}", dir.display()),
        )
    } else {
        let fix = if missing.contains(&asset::INITRAMFS) && embedded::initramfs().is_none() {
            "fvm setup; this development build has no embedded agent, so also run \
             `cargo xtask initramfs`"
        } else {
            "fvm setup"
        };
        Check::new(
            "assets",
            Status::Fail,
            format!("missing: {}", missing.join(", ")),
        )
        .fix(fix)
    }
}

fn check_passt(paths: &Paths) -> Check {
    let bundled = paths.runtime_assets().join("passt");
    match find_program("passt").or_else(|| bundled.is_file().then_some(bundled)) {
        Some(path) => Check::new("passt", Status::Ok, path.display().to_string()),
        None => Check::new(
            "passt",
            Status::Warn,
            "not installed: VMs can only use --net none",
        )
        .fix("install passt: apt/dnf/pacman install passt"),
    }
}

/// `--net nat` runs passt under a seccomp filter; without it nat VMs fail
/// to start rather than run unfiltered.
#[cfg(target_os = "linux")]
fn check_egress() -> Check {
    match fvm_net::probe_egress_filter() {
        Ok(()) => Check::new(
            "filter",
            Status::Ok,
            "nat keeps guests off LAN and host addresses",
        ),
        Err(err) => Check::new(
            "filter",
            Status::Warn,
            format!("--net nat is unavailable: {err}"),
        )
        .fix("needs Linux 5.5 or newer with seccomp; meanwhile use --net open or --net none"),
    }
}

#[cfg(not(target_os = "linux"))]
fn check_egress() -> Check {
    Check::new("filter", Status::Warn, "--net nat needs Linux")
}

fn check_space(paths: &Paths) -> Check {
    let dir = paths.data_dir();
    let probe = if dir.exists() {
        dir.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    match free_bytes(&probe) {
        Some(free) if free < LOW_SPACE => Check::new(
            "space",
            Status::Warn,
            format!(
                "only {} free for images and VM disks",
                ByteSize::from_bytes(free).human()
            ),
        ),
        Some(free) => Check::new(
            "space",
            Status::Ok,
            format!("{} free", ByteSize::from_bytes(free).human()),
        ),
        None => Check::new("space", Status::Warn, "cannot read free space"),
    }
}

async fn check_daemon(paths: &Paths) -> Check {
    if client::running_daemon(paths).await.is_some() {
        Check::new("daemon", Status::Ok, "running")
    } else {
        Check::new(
            "daemon",
            Status::Ok,
            "not running; starts with the first command",
        )
    }
}

fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `statvfs` is plain data; the call fills it for a valid path.
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid NUL-terminated path and a writable struct.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stats) } != 0 {
        return None;
    }
    #[allow(clippy::useless_conversion)]
    Some(u64::from(stats.f_bavail) * u64::from(stats.f_frsize))
}
