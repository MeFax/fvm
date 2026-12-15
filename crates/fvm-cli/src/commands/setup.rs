//! `fvm setup` and `fvm doctor`: install runtime assets, check the host.

#[cfg(not(windows))]
use std::fs::OpenOptions;
use std::path::Path;
use std::process::ExitCode;

use fvm_assets::Fetched;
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
    #[cfg(windows)]
    let service = fvm_driver_hcs::HcsDriver::probe().await;
    let checks = vec![
        check_platform(),
        check_hypervisor(),
        #[cfg(windows)]
        check_service(&service),
        check_assets(&paths),
        check_network(&paths),
        #[cfg(target_os = "linux")]
        check_shares(),
        check_egress(),
        #[cfg(target_os = "linux")]
        check_nested(),
        #[cfg(windows)]
        check_nested(&service),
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
    if matches!(os, "linux" | "windows") && arch == "x86_64" {
        Check::new("platform", Status::Ok, format!("{os} {arch}"))
    } else {
        Check::new(
            "platform",
            Status::Fail,
            format!("{os} {arch} is not supported yet"),
        )
        .fix("fvm runs on x86_64 Linux and Windows")
    }
}

#[cfg(not(windows))]
fn check_hypervisor() -> Check {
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
    #[cfg(not(windows))]
    let wanted = [
        fvm_assets::CLOUD_HYPERVISOR.file,
        asset::KERNEL,
        asset::INITRAMFS,
    ];
    #[cfg(windows)]
    let wanted = [asset::KERNEL, asset::INITRAMFS];
    let missing: Vec<&str> = wanted
        .into_iter()
        .filter(|file| !dir.join(file).is_file())
        .collect();
    if missing.is_empty() {
        Check::new(
            "assets",
            Status::Ok,
            format!(
                "{} in {}",
                if cfg!(windows) {
                    "kernel and agent"
                } else {
                    "VMM, kernel and agent"
                },
                dir.display()
            ),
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

#[cfg(target_os = "linux")]
fn check_network(paths: &Paths) -> Check {
    let bundled = paths.runtime_assets().join("passt");
    match fvm_net::Backend::locate(&paths.runtime_assets()) {
        Some(passt) if passt.serves_vhost_user() => {
            Check::new("passt", Status::Ok, passt.binary().display().to_string())
        }
        Some(passt) => Check::new(
            "passt",
            Status::Fail,
            format!(
                "{} is too old (no --vhost-user, added in passt 2024_11): \
                 VMs can only use --net none",
                passt.binary().display()
            ),
        )
        .fix(format!(
            "get a newer passt from your distribution's backports, or the project's \
             static build: curl -Lo {0} https://passt.top/builds/latest/x86_64/passt \
             && chmod +x {0}",
            bundled.display()
        )),
        None => Check::new(
            "passt",
            Status::Warn,
            "not installed: VMs can only use --net none",
        )
        .fix("install passt: apt/dnf/pacman install passt"),
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn check_network(_paths: &Paths) -> Check {
    Check::new("passt", Status::Warn, "no networking on this platform")
}

/// Shared folders (`-v`) need virtiofsd; nothing else does.
#[cfg(target_os = "linux")]
fn check_shares() -> Check {
    match fvm_driver_chv::locate_virtiofsd() {
        Some(path) if fvm_driver_chv::virtiofsd_shares_read_only(&path) => {
            Check::new("shares", Status::Ok, path.display().to_string())
        }
        Some(path) => Check::new(
            "shares",
            Status::Warn,
            format!(
                "{} is older than 1.11: folders can be shared read-write only, \
                 `-v DIR:PATH:ro` is refused",
                path.display()
            ),
        )
        .fix(
            "install virtiofsd 1.11 or newer: your distribution's backports, \
             or `cargo install virtiofsd` (needs libseccomp-dev and libcap-ng-dev)",
        ),
        None => Check::new(
            "shares",
            Status::Warn,
            "virtiofsd is not installed: VMs cannot share folders (-v)",
        )
        .fix("install virtiofsd: apt/dnf/pacman install virtiofsd"),
    }
}

/// The Host Compute Service comes with the Virtual Machine Platform
/// feature, which WSL2 needs too.
#[cfg(windows)]
fn check_hypervisor() -> Check {
    let system = std::env::var_os("SystemRoot").map_or_else(
        || std::path::PathBuf::from(r"C:\Windows"),
        std::path::PathBuf::from,
    );
    if system.join(r"System32\vmcompute.exe").is_file() {
        Check::new(
            "hyperv",
            Status::Ok,
            "the Host Compute Service is available",
        )
    } else {
        Check::new(
            "hyperv",
            Status::Fail,
            "the Host Compute Service is missing",
        )
        .fix(
            "enable Virtual Machine Platform (an elevated `wsl --install --no-distribution` \
             does it), then restart",
        )
    }
}

/// The broker service boots VMs; without it nothing runs.
#[cfg(windows)]
fn check_service(
    service: &Result<fvm_driver_hcs::ServiceInfo, fvm_core::driver::DriverError>,
) -> Check {
    match service {
        Ok(service) => Check::new(
            "service",
            Status::Ok,
            format!("running (fvm {})", service.version),
        ),
        Err(err) => Check::new("service", Status::Fail, err.to_string())
            .fix("fvm service install (asks for administrator rights once)"),
    }
}

/// `--nested` needs the service to ask Hyper-V for it, and an Intel or AMD
/// processor; whether Hyper-V agrees shows only when a VM starts.
#[cfg(windows)]
fn check_nested(
    service: &Result<fvm_driver_hcs::ServiceInfo, fvm_core::driver::DriverError>,
) -> Check {
    let Ok(service) = service else {
        return Check::new("nested", Status::Warn, "unknown until the service runs");
    };
    if !service.nested {
        return Check::new(
            "nested",
            Status::Warn,
            format!("the service (fvm {}) predates --nested", service.version),
        )
        .fix("fvm service install");
    }
    match cpu_vendor().as_str() {
        "GenuineIntel" => Check::new("nested", Status::Ok, "--nested gives VMs Intel VT-x"),
        "AuthenticAMD" => Check::new("nested", Status::Ok, "--nested gives VMs AMD-V"),
        other => Check::new(
            "nested",
            Status::Warn,
            format!("--nested needs an Intel or AMD processor, not {other}"),
        ),
    }
}

#[cfg(windows)]
fn cpu_vendor() -> String {
    // SAFETY: CPUID leaf 0 exists on every x86_64 processor.
    #[allow(unused_unsafe)]
    let leaf = unsafe { std::arch::x86_64::__cpuid(0) };
    [leaf.ebx, leaf.edx, leaf.ecx]
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .map(char::from)
        .collect()
}

/// `--nested` needs the host's KVM to allow it.
#[cfg(target_os = "linux")]
fn check_nested() -> Check {
    match fvm_driver_chv::host_allows_nested() {
        Ok(module) => Check::new(
            "nested",
            Status::Ok,
            format!("--nested lets VMs run KVM ({module} nested=Y)"),
        ),
        Err(off) => Check::new(
            "nested",
            Status::Warn,
            format!("--nested is unavailable: {}", off.reason),
        )
        .fix(off.fix),
    }
}

#[cfg(windows)]
fn check_network(paths: &Paths) -> Check {
    match fvm_net::Backend::locate(&paths.runtime_assets()) {
        Some(_) => Check::new("gvproxy", Status::Ok, "guest networking is available"),
        None => Check::new(
            "gvproxy",
            Status::Warn,
            "missing: VMs can only use --net none",
        )
        .fix("fvm setup"),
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

/// On Windows fvm filters the guest's frames itself; nothing can be
/// missing.
#[cfg(windows)]
fn check_egress() -> Check {
    Check::new(
        "filter",
        Status::Ok,
        "nat keeps guests off LAN and host addresses",
    )
}

#[cfg(not(any(target_os = "linux", windows)))]
fn check_egress() -> Check {
    Check::new("filter", Status::Warn, "--net nat needs Linux or Windows")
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

#[cfg(windows)]
fn free_bytes(path: &Path) -> Option<u64> {
    fvm_windows::free_bytes(path).ok()
}

#[cfg(unix)]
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
