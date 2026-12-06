//! PID 1 duties: prepare the system, start the server, reap orphans.

use std::ffi::CStr;
use std::fs;
use std::io;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::mount::{MountFlags, mount, mount_move};

use crate::boot::BootParams;

/// Staging area in the initramfs where the new root is assembled.
mod staging {
    pub(super) const LOWER: &str = "/fvm/lower";
    pub(super) const RW: &str = "/fvm/rw";
    pub(super) const UPPER: &str = "/fvm/rw/upper";
    pub(super) const WORK: &str = "/fvm/rw/work";
    pub(super) const ROOT: &str = "/fvm/root";
}

/// Where the overlay layers stay reachable after the switch, so the agent can
/// report what a workload changed. Relative to the new root.
const LAYERS_DIR: &str = "/run/fvm";

/// systemd binaries, in the order they are tried.
const SYSTEMD: [&CStr; 2] = [c"/usr/lib/systemd/systemd", c"/lib/systemd/systemd"];

/// Whether systemd is, or is about to be, PID 1. Set before the server
/// forks, so the server sees it too.
static UNDER_SYSTEMD: AtomicBool = AtomicBool::new(false);

/// Whether systemd runs the guest; the server then asks it to power off
/// rather than doing it itself.
pub(crate) fn under_systemd() -> bool {
    UNDER_SYSTEMD.load(Ordering::Relaxed)
}

/// The signal that makes systemd power off: `SIGRTMIN+4` as systemd counts,
/// from glibc's `SIGRTMIN` (34). Not `libc::SIGRTMIN() + 4`: musl, which the
/// agent is built with, reserves one more real-time signal, and its
/// `SIGRTMIN+4` is systemd's `SIGRTMIN+5`, reboot.
const SYSTEMD_POWER_OFF: libc::c_int = 34 + 4;

/// Asks systemd to stop its services and power off, what `systemctl
/// poweroff` amounts to; powers off directly if it cannot.
pub(crate) fn ask_systemd_to_power_off() {
    // SAFETY: plain kill(2) on PID 1 with a valid signal number.
    if unsafe { libc::kill(1, SYSTEMD_POWER_OFF) } != 0 {
        eprintln!(
            "fvm-agent: cannot ask systemd to power off: {}",
            io::Error::last_os_error()
        );
        power_off();
    }
}

/// Runs as PID 1. Never returns while the VM is up.
pub(crate) fn run() -> ExitCode {
    let systemd = match prepare() {
        Ok(systemd) => systemd,
        Err(err) => {
            eprintln!("fvm-agent: boot failed: {err}");
            power_off();
        }
    };
    if systemd.is_some() {
        UNDER_SYSTEMD.store(true, Ordering::Relaxed);
    }

    // Block every signal before forking. This process then waits for them
    // synchronously; the server unblocks them before starting its runtime.
    let blocked = signals::block_all();
    // SAFETY: nothing else runs yet (no threads, no async runtime), so the
    // child starts from a consistent copy of this process.
    match unsafe { libc::fork() } {
        -1 => {
            eprintln!("fvm-agent: fork failed: {}", io::Error::last_os_error());
            power_off();
        }
        0 => {
            signals::restore(&blocked);
            // The guest powers off when the server dies, so the kernel's
            // out-of-memory killer must pick anything else. Commands it
            // starts go back to the normal score.
            if let Err(err) = fs::write("/proc/self/oom_score_adj", "-1000") {
                eprintln!("fvm-agent: cannot protect the server from the OOM killer: {err}");
            }
            crate::server::run()
        }
        server => match systemd {
            Some(systemd) => hand_over(systemd, server, &blocked),
            None => reap_forever(server, &blocked),
        },
    }
}

/// Replaces this process with systemd, which keeps PID 1 and adopts the
/// running server. Only if that fails does the agent stay PID 1.
fn hand_over(systemd: &CStr, server: libc::pid_t, blocked: &signals::Blocked) -> ! {
    signals::restore(blocked);
    let argv = [systemd.as_ptr(), std::ptr::null()];
    // SAFETY: a NUL-terminated path and a NULL-terminated argv; execv only
    // returns on failure.
    unsafe { libc::execv(systemd.as_ptr(), argv.as_ptr()) };
    eprintln!(
        "fvm-agent: cannot start {}: {}; the agent stays PID 1",
        systemd.to_string_lossy(),
        io::Error::last_os_error()
    );
    let blocked = signals::block_all();
    reap_forever(server, &blocked)
}

/// Flushes file systems and powers the VM off.
pub(crate) fn power_off() -> ! {
    rustix::fs::sync();
    let err = rustix::system::reboot(rustix::system::RebootCommand::PowerOff);
    // `reboot` only returns on failure; there is nothing better left to do
    // than to stop here and let the host kill the VM.
    eprintln!("fvm-agent: power off failed: {err:?}");
    loop {
        std::thread::park();
    }
}

/// Files the agent writes for the guest; `Diff` leaves them out until
/// something else changes them.
pub(crate) const OWN_FILES: &[&str] = &["/etc/hostname", "/etc/hosts", "/etc/resolv.conf"];

/// Sets the guest up; returns the systemd to hand PID 1 to, when the host
/// asked for one and the image has it.
fn prepare() -> io::Result<Option<&'static CStr>> {
    mount_api_filesystems()?;
    let params = BootParams::from_cmdline(&fs::read_to_string("/proc/cmdline")?);
    match &params.root {
        Some(device) => switch_root(device, &params.root_fs, params.rw.as_deref())?,
        None => mount_fs("tmpfs", "/run", "tmpfs", nosuid_nodev(), Some(c"mode=0755"))?,
    }
    mount_fs("tmpfs", "/tmp", "tmpfs", nosuid_nodev(), Some(c"mode=1777"))?;
    if let Some(hostname) = &params.hostname {
        set_hostname(hostname);
    }
    if params.reidentify {
        crate::snapshot::reidentify();
    }
    if params.net_over_vsock
        && let Err(err) = crate::tap::create()
    {
        eprintln!("fvm-agent: cannot create {}: {err}", crate::tap::INTERFACE);
    }
    if params.dhcp {
        crate::net::configure_dhcp(params.hostname.as_deref());
    } else {
        crate::net::configure(params.network.as_ref());
    }
    let systemd = if params.systemd { find_systemd() } else { None };
    if params.systemd && systemd.is_none() {
        eprintln!("fvm-agent: --systemd, but the image has no systemd; the agent stays PID 1");
    }
    if systemd.is_some()
        && let Err(err) = crate::snapshot::ensure_machine_id()
    {
        eprintln!("fvm-agent: cannot write a machine id: {err}");
    }
    // `Diff` should not report the agent's own housekeeping.
    crate::files::remember_own_files(OWN_FILES);
    Ok(systemd)
}

fn find_systemd() -> Option<&'static CStr> {
    SYSTEMD.into_iter().find(|path| {
        path.to_str()
            .is_ok_and(|path| std::path::Path::new(path).is_file())
    })
}

fn mount_api_filesystems() -> io::Result<()> {
    let noexec = nosuid_nodev() | MountFlags::NOEXEC;
    mount_fs("proc", "/proc", "proc", noexec, None)?;
    mount_fs("sysfs", "/sys", "sysfs", noexec, None)?;
    mount_fs(
        "devtmpfs",
        "/dev",
        "devtmpfs",
        MountFlags::NOSUID,
        Some(c"mode=0755"),
    )?;
    mount_fs(
        "devpts",
        "/dev/pts",
        "devpts",
        MountFlags::NOSUID | MountFlags::NOEXEC,
        Some(c"mode=0620,gid=5,ptmxmode=0666"),
    )?;
    mount_fs(
        "tmpfs",
        "/dev/shm",
        "tmpfs",
        nosuid_nodev(),
        Some(c"mode=1777"),
    )
}

/// Assembles `lower (image, read-only) + upper` as an overlay and makes it
/// the root file system, like `switch_root(8)` does. The upper layer lives on
/// `rw_device` (ext4) when given, so changes survive a reboot; otherwise on
/// tmpfs and they vanish with the VM.
fn switch_root(device: &str, fs_type: &str, rw_device: Option<&str>) -> io::Result<()> {
    use staging::{LOWER, ROOT, RW, UPPER, WORK};

    wait_for_device(device)?;
    mount_fs(device, LOWER, fs_type, MountFlags::RDONLY, None)?;
    match rw_device {
        Some(rw) => {
            wait_for_device(rw)?;
            mount_fs(rw, RW, "ext4", nosuid_nodev(), None)?;
            grow_filesystem(rw, RW);
        }
        None => mount_fs("tmpfs", RW, "tmpfs", nosuid_nodev(), Some(c"mode=0755"))?,
    }
    fs::create_dir_all(UPPER)?;
    fs::create_dir_all(WORK)?;
    mount_fs(
        "overlay",
        ROOT,
        "overlay",
        MountFlags::empty(),
        Some(c"lowerdir=/fvm/lower,upperdir=/fvm/rw/upper,workdir=/fvm/rw/work"),
    )?;

    // A fresh /run in the new root, which also keeps the layers reachable.
    let run = format!("{ROOT}/run");
    mount_fs("tmpfs", &run, "tmpfs", nosuid_nodev(), Some(c"mode=0755"))?;
    for (layer, name) in [(LOWER, "lower"), (RW, "rw")] {
        move_mount(layer, &format!("{ROOT}{LAYERS_DIR}/{name}"))?;
    }
    for api in ["/dev", "/proc", "/sys"] {
        move_mount(api, &format!("{ROOT}{api}"))?;
    }

    rustix::process::chdir(ROOT)?;
    mount_move(".", "/").map_err(|err| context(err, "move the new root onto /"))?;
    rustix::process::chroot(".")?;
    rustix::process::chdir("/")?;
    Ok(())
}

/// Grows the ext4 file system mounted at `mount` to fill `device`, after
/// the host enlarged the disk (`fvm set --disk`). Online, so the image needs
/// no tool for it; a file system that fills its disk already is left as it
/// is. Failing only costs the new space, so it is logged, not fatal.
fn grow_filesystem(device: &str, mount: &str) {
    /// `BLKGETSIZE64`: a block device's size in bytes.
    const BLKGETSIZE64: libc::Ioctl = 0x8008_1272_u32 as libc::Ioctl;
    /// `EXT4_IOC_RESIZE_FS`: grow a mounted ext4 file system to a block count.
    const EXT4_IOC_RESIZE_FS: libc::Ioctl = 0x4008_6610;

    let result = (|| -> io::Result<()> {
        let disk = fs::File::open(device)?;
        let mut bytes: u64 = 0;
        // SAFETY: BLKGETSIZE64 writes one u64 to the pointer.
        if unsafe {
            libc::ioctl(
                std::os::fd::AsRawFd::as_raw_fd(&disk),
                BLKGETSIZE64,
                &mut bytes,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let stats = rustix::fs::statvfs(mount)?;
        let block = stats.f_frsize.max(1);
        let target: u64 = bytes / block;
        let root = fs::File::open(mount)?;
        // SAFETY: the ioctl reads one u64 from the pointer. The kernel
        // returns at once when the size is unchanged.
        if unsafe {
            libc::ioctl(
                std::os::fd::AsRawFd::as_raw_fd(&root),
                EXT4_IOC_RESIZE_FS,
                &target,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    if let Err(err) = result {
        eprintln!("fvm-agent: cannot grow the writable file system: {err}");
    }
}

/// Waits for a disk to appear. virtio disks exist before init runs; SCSI
/// disks under Hyper-V are probed in the background and show up a little
/// later.
fn wait_for_device(device: &str) -> io::Result<()> {
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
    let deadline = std::time::Instant::now() + TIMEOUT;
    while !std::path::Path::new(device).exists() {
        if std::time::Instant::now() > deadline {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{device} did not appear within {TIMEOUT:?}"),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(())
}

fn set_hostname(hostname: &str) {
    if let Err(err) = rustix::system::sethostname(hostname.as_bytes()) {
        eprintln!("fvm-agent: cannot set hostname: {err}");
        return;
    }
    // Tools such as sudo resolve the hostname; make it resolvable. Both
    // files live in the overlay, so the image itself is untouched.
    let _ = fs::write("/etc/hostname", format!("{hostname}\n"));
    let hosts = fs::read_to_string("/etc/hosts").unwrap_or_default();
    if !hosts.split_whitespace().any(|word| word == hostname) {
        let _ = fs::write("/etc/hosts", format!("{hosts}127.0.1.1\t{hostname}\n"));
    }
}

/// Waits for signals forever: reaps orphans and powers off on request or
/// when the server process dies.
fn reap_forever(server: libc::pid_t, blocked: &signals::Blocked) -> ! {
    loop {
        match signals::wait(blocked) {
            libc::SIGCHLD => loop {
                let mut status = 0;
                // SAFETY: plain waitpid(2) with a valid status pointer.
                let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
                if pid <= 0 {
                    break;
                }
                if pid == server {
                    eprintln!("fvm-agent: server exited (status {status}), powering off");
                    power_off();
                }
            },
            libc::SIGTERM | libc::SIGINT | libc::SIGPWR => power_off(),
            // What the server sends systemd; reaches the agent only when
            // systemd could not take over.
            SYSTEMD_POWER_OFF => power_off(),
            _ => {}
        }
    }
}

fn mount_fs(
    source: &str,
    target: &str,
    fs_type: &str,
    flags: MountFlags,
    data: Option<&CStr>,
) -> io::Result<()> {
    fs::create_dir_all(target)?;
    match mount(source, target, fs_type, flags, data) {
        // Already mounted, e.g. a devtmpfs the kernel set up itself.
        Err(rustix::io::Errno::BUSY) => Ok(()),
        result => result.map_err(|err| context(err, &format!("mount {fs_type} on {target}"))),
    }
}

fn move_mount(from: &str, to: &str) -> io::Result<()> {
    fs::create_dir_all(to)?;
    mount_move(from, to).map_err(|err| context(err, &format!("move {from} to {to}")))
}

fn nosuid_nodev() -> MountFlags {
    MountFlags::NOSUID | MountFlags::NODEV
}

fn context(err: rustix::io::Errno, what: &str) -> io::Error {
    let err = io::Error::from(err);
    io::Error::new(err.kind(), format!("{what}: {err}"))
}

/// Synchronous signal handling for PID 1.
mod signals {
    use std::ptr;

    /// The blocked set and the mask that was active before.
    pub(super) struct Blocked {
        set: libc::sigset_t,
        previous: libc::sigset_t,
    }

    pub(super) fn block_all() -> Blocked {
        // SAFETY: `sigset_t` is plain data; the calls only write through the
        // pointers they are given.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            let mut previous: libc::sigset_t = std::mem::zeroed();
            libc::sigfillset(&mut set);
            libc::sigprocmask(libc::SIG_BLOCK, &set, &mut previous);
            Blocked { set, previous }
        }
    }

    pub(super) fn restore(blocked: &Blocked) {
        // SAFETY: restores a mask previously returned by sigprocmask.
        unsafe {
            libc::sigprocmask(libc::SIG_SETMASK, &blocked.previous, ptr::null_mut());
        }
    }

    pub(super) fn wait(blocked: &Blocked) -> libc::c_int {
        let mut signal = 0;
        // SAFETY: waits on a valid, fully initialised set.
        unsafe {
            libc::sigwait(&blocked.set, &mut signal);
        }
        signal
    }
}
