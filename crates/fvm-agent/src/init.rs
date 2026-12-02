//! PID 1 duties: prepare the system, start the server, reap orphans.

use std::ffi::CStr;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::ExitCode;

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

/// Runs as PID 1. Never returns while the VM is up.
pub(crate) fn run() -> ExitCode {
    if let Err(err) = prepare() {
        eprintln!("fvm-agent: boot failed: {err}");
        power_off();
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
            crate::server::run()
        }
        server => reap_forever(server, &blocked),
    }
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

fn prepare() -> io::Result<()> {
    mount_api_filesystems()?;
    let params = BootParams::from_cmdline(&fs::read_to_string("/proc/cmdline")?);
    match &params.root {
        Some(device) => switch_root(device, &params.root_fs)?,
        None => mount_fs("tmpfs", "/run", "tmpfs", nosuid_nodev(), Some(c"mode=0755"))?,
    }
    mount_fs("tmpfs", "/tmp", "tmpfs", nosuid_nodev(), Some(c"mode=1777"))?;
    if let Some(hostname) = &params.hostname {
        set_hostname(hostname);
    }
    if let Err(err) = bring_up_loopback() {
        eprintln!("fvm-agent: cannot bring up lo: {err}");
    }
    Ok(())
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

/// Assembles `lower (image, read-only) + upper (tmpfs)` as an overlay and
/// makes it the root file system, like `switch_root(8)` does.
fn switch_root(device: &str, fs_type: &str) -> io::Result<()> {
    use staging::{LOWER, ROOT, RW, UPPER, WORK};

    mount_fs(device, LOWER, fs_type, MountFlags::RDONLY, None)?;
    mount_fs("tmpfs", RW, "tmpfs", nosuid_nodev(), Some(c"mode=0755"))?;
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

fn bring_up_loopback() -> io::Result<()> {
    // SAFETY: a plain socket(2) call; the descriptor is owned right away.
    let socket = unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(fd)
    };
    // SAFETY: `ifreq` is plain data; all-zero is a valid value.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (slot, byte) in request.ifr_name.iter_mut().zip(b"lo") {
        *slot = *byte as libc::c_char;
    }
    // SAFETY: SIOCGIFFLAGS/SIOCSIFFLAGS read and write `ifr_flags` of a
    // correctly sized, NUL-terminated `ifreq`.
    unsafe {
        if libc::ioctl(socket.as_raw_fd(), libc::SIOCGIFFLAGS as _, &mut request) < 0 {
            return Err(io::Error::last_os_error());
        }
        request.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
        if libc::ioctl(socket.as_raw_fd(), libc::SIOCSIFFLAGS as _, &request) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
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
