//! Helping the host copy a VM: freezing the writable file system while its
//! disk is copied, and giving a fork an identity of its own.

use std::fs;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Where the writable layer's file system is mounted after boot.
const RW_MOUNT: &str = "/run/fvm/rw";
/// A freeze the host never ends thaws after this long, so a host that died
/// mid-copy cannot leave the guest stuck.
const FREEZE_LIMIT: Duration = Duration::from_secs(60);

/// `FIFREEZE` and `FITHAW`.
const FIFREEZE: libc::Ioctl = 0xC004_5877_u32 as libc::Ioctl;
const FITHAW: libc::Ioctl = 0xC004_5878_u32 as libc::Ioctl;

/// Counts freezes, so a timer only thaws the freeze it was set for.
static FREEZES: AtomicU64 = AtomicU64::new(0);

/// Freezes the writable file system: data reaches the disk, and writes wait
/// until [`thaw`].
pub(crate) fn freeze() -> io::Result<()> {
    rustix::fs::sync();
    fs_ioctl(FIFREEZE)?;
    let this = FREEZES.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        std::thread::sleep(FREEZE_LIMIT);
        if FREEZES.load(Ordering::SeqCst) == this && fs_ioctl(FITHAW).is_ok() {
            eprintln!("fvm-agent: thawed a freeze the host did not end");
        }
    });
    Ok(())
}

/// Ends a [`freeze`]. Thawing a file system that is not frozen is no error.
pub(crate) fn thaw() -> io::Result<()> {
    FREEZES.fetch_add(1, Ordering::SeqCst);
    match fs_ioctl(FITHAW) {
        Err(err) if err.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        other => other,
    }
}

fn fs_ioctl(request: libc::Ioctl) -> io::Result<()> {
    if !Path::new(RW_MOUNT).is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "this VM has no writable disk",
        ));
    }
    let mount = fs::File::open(RW_MOUNT)?;
    // SAFETY: FIFREEZE and FITHAW take an unused int argument.
    if unsafe { libc::ioctl(mount.as_raw_fd(), request, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Gives a fork its own machine id and SSH host keys, which it would
/// otherwise share with the VM it was copied from.
pub(crate) fn reidentify() {
    if let Err(err) = new_machine_id() {
        eprintln!("fvm-agent: cannot set a new machine id: {err}");
    }
    new_host_keys();
}

fn new_machine_id() -> io::Result<()> {
    let mut bytes = [0u8; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let id: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    for path in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        // Only real files: dbus's is often a link to /etc/machine-id.
        let is_file = fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file());
        if is_file {
            fs::write(path, format!("{id}\n"))?;
        }
    }
    Ok(())
}

/// Replaces the SSH host keys, when there are any and the image can make
/// new ones; otherwise leaves them.
fn new_host_keys() {
    let keygen = ["/usr/bin/ssh-keygen", "/bin/ssh-keygen"]
        .into_iter()
        .find(|path| Path::new(path).is_file());
    let Some(keygen) = keygen else { return };
    let Ok(entries) = fs::read_dir("/etc/ssh") else {
        return;
    };
    let keys: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("ssh_host_") && name.contains("_key"))
        })
        .collect();
    if keys.is_empty() {
        return;
    }
    for key in &keys {
        let _ = fs::remove_file(key);
    }
    match std::process::Command::new(keygen).arg("-A").status() {
        Ok(status) if status.success() => {}
        _ => eprintln!("fvm-agent: cannot make new SSH host keys"),
    }
}
