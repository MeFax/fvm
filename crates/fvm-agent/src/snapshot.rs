//! Helping the host copy a VM: freezing the writable file system while its
//! disk is copied, and giving a fork, or a VM restored from a template, an
//! identity of its own.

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

/// A VM restored from a template wakes up as the template: its clock, its
/// random state, its hostname and machine id. Takes this VM's.
pub(crate) fn restored(hostname: &str, unix_nanos: i64, entropy: &[u8]) {
    if let Err(err) = set_clock(unix_nanos) {
        eprintln!("fvm-agent: cannot set the clock: {err}");
    }
    if let Err(err) = reseed(entropy) {
        eprintln!("fvm-agent: cannot reseed the random number generator: {err}");
    }
    rename_host(hostname);
    reidentify();
    crate::net::announce_again();
    crate::files::remember_own_files(crate::init::OWN_FILES);
}

fn set_clock(unix_nanos: i64) -> io::Result<()> {
    let time = libc::timespec {
        tv_sec: unix_nanos.div_euclid(1_000_000_000),
        tv_nsec: unix_nanos.rem_euclid(1_000_000_000),
    };
    // SAFETY: a valid timespec for CLOCK_REALTIME.
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &time) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Mixes the host's bytes into the input pool, crediting them, and makes
/// the kernel draw new keys from it at once: two VMs restored from one
/// template must not produce the same "random" numbers.
fn reseed(entropy: &[u8]) -> io::Result<()> {
    // From <linux/random.h>.
    const RNDADDENTROPY: libc::Ioctl = 0x4008_5203;
    const RNDRESEEDCRNG: libc::Ioctl = 0x5207;
    let random = fs::OpenOptions::new().write(true).open("/dev/urandom")?;
    let bytes = &entropy[..entropy.len().min(512)];
    let len = i32::try_from(bytes.len()).unwrap_or(0);
    // struct rand_pool_info { int entropy_count; int buf_size; __u32 buf[]; }
    let mut info = Vec::with_capacity(8 + bytes.len() + 3);
    info.extend_from_slice(&(len * 8).to_ne_bytes());
    info.extend_from_slice(&len.to_ne_bytes());
    info.extend_from_slice(bytes);
    info.resize(info.len().next_multiple_of(4), 0);
    let mut words: Vec<u32> = info
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| u32::from_ne_bytes(*chunk))
        .collect();
    // SAFETY: the buffer holds a rand_pool_info header and `len` bytes;
    // RNDRESEEDCRNG takes no argument.
    unsafe {
        if libc::ioctl(random.as_raw_fd(), RNDADDENTROPY, words.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::ioctl(random.as_raw_fd(), RNDRESEEDCRNG) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The template's hostname, in the kernel and in `/etc/hostname` and
/// `/etc/hosts`, becomes `hostname`.
fn rename_host(hostname: &str) {
    let old = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    if let Err(err) = rustix::system::sethostname(hostname.as_bytes()) {
        eprintln!("fvm-agent: cannot set hostname: {err}");
        return;
    }
    let _ = fs::write("/etc/hostname", format!("{hostname}\n"));
    let hosts = fs::read_to_string("/etc/hosts").unwrap_or_default();
    let renamed: String = hosts
        .lines()
        .map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            if words.len() > 1 && words[1..].contains(&old.as_str()) {
                let names: Vec<&str> = words[1..]
                    .iter()
                    .map(|word| if *word == old { hostname } else { word })
                    .collect();
                format!("{}\t{}\n", words[0], names.join(" "))
            } else {
                format!("{line}\n")
            }
        })
        .collect();
    let _ = fs::write("/etc/hosts", renamed);
}

/// Gives a fork its own machine id and SSH host keys, which it would
/// otherwise share with the VM it was copied from.
pub(crate) fn reidentify() {
    if let Err(err) = new_machine_id() {
        eprintln!("fvm-agent: cannot set a new machine id: {err}");
    }
    new_host_keys();
}

/// Gives the guest a machine id when the image has none (an empty
/// `/etc/machine-id`, as images meant to boot systemd ship it). systemd
/// would otherwise treat every boot as the first and may prompt on the
/// console. The id lives in the writable layer, so it stays.
pub(crate) fn ensure_machine_id() -> io::Result<()> {
    const PATH: &str = "/etc/machine-id";
    let current = fs::read_to_string(PATH).unwrap_or_default();
    if current.trim().is_empty() {
        fs::write(PATH, format!("{}\n", random_id()?))?;
    }
    Ok(())
}

fn random_id() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn new_machine_id() -> io::Result<()> {
    let id = random_id()?;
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
