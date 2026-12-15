//! Templates: VMs started from a memory snapshot of an identical VM that
//! already booted, instead of booting (ADR 0004).
//!
//! A template is made in the background the first time a VM of its kind
//! boots cold: a hidden VM with the same image, CPUs, memory, network
//! device and blank disk boots, its agent answers, and the hypervisor
//! writes its memory and device state. Later VMs of that kind restore it
//! copy-on-write and are ready in a fraction of the boot time; the agent
//! then gives each its own clock, randomness, hostname and machine id.
//!
//! Only drivers that can snapshot take part (Cloud Hypervisor). A template
//! is keyed by everything that shapes the guest's memory, the kernel,
//! initramfs and hypervisor binaries included, so changing any of them
//! makes new ones.

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fvm_core::cmdline::{KernelCmdline, key};
use fvm_core::driver::{Disk, DiskFormat, Driver, LaunchSpec};
use fvm_core::network::{GuestAddressing, NetworkAttachment, NetworkMode};
use fvm_core::paths::Paths;
use fvm_core::resources::ByteSize;
use fvm_core::vm::VmId;
use serde::{Deserialize, Serialize};

use crate::error::DaemonError;

/// Bumped when the way templates are made changes.
const FORMAT: u32 = 1;
/// Templates kept; the least recently used go first.
const MAX_TEMPLATES: usize = 8;
/// Hostname of the VM a template is made from; restored VMs take theirs.
const TEMPLATE_HOSTNAME: &str = "fvm-template";

/// Files of a template directory.
mod file {
    pub(super) const SNAPSHOT: &str = "snapshot";
    pub(super) const RW_DISK: &str = crate::boot::RW_DISK;
    pub(super) const META: &str = "template.json";
}

/// Templates being made right now, by fingerprint.
static BUILDING: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// What a template must match.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Kind {
    /// The image's disk.
    pub(crate) image: PathBuf,
    pub(crate) cpus: u32,
    pub(crate) memory_bytes: u64,
    /// A network device (passt), or none.
    pub(crate) network: bool,
    /// Size of the blank writable disk; 0 for none.
    pub(crate) disk_bytes: u64,
}

/// A template on disk.
#[derive(Debug, Clone)]
pub(crate) struct Template {
    dir: PathBuf,
    kind: Kind,
}

impl Template {
    /// The hypervisor's snapshot.
    pub(crate) fn snapshot(&self) -> PathBuf {
        self.dir.join(file::SNAPSHOT)
    }

    /// The writable disk as it was when the snapshot was taken.
    pub(crate) fn rw_disk(&self) -> Option<PathBuf> {
        (self.kind.disk_bytes > 0).then(|| self.dir.join(file::RW_DISK))
    }

    /// Marks the template used, for eviction.
    pub(crate) fn touch(&self) {
        let _ = std::fs::File::options()
            .append(true)
            .open(self.dir.join(file::META))
            .and_then(|meta| meta.set_modified(SystemTime::now()));
    }

    /// Deletes a template that failed to restore.
    pub(crate) fn discard(&self) {
        tracing::warn!(dir = %self.dir.display(), "discarding a template that did not restore");
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// What the description of a template says.
#[derive(Debug, Serialize, Deserialize)]
struct Meta {
    format: u32,
    kind: Kind,
    created_unix: u64,
}

/// Everything a template's identity depends on besides its [`Kind`].
#[derive(Debug, Clone)]
pub(crate) struct Inputs {
    pub(crate) driver: Arc<dyn Driver>,
    #[cfg(any(target_os = "linux", windows))]
    pub(crate) net: Option<fvm_net::Backend>,
    pub(crate) kernel: PathBuf,
    pub(crate) initramfs: PathBuf,
    pub(crate) vmm: Option<PathBuf>,
}

impl Inputs {
    /// A name for templates of `kind` with these binaries.
    fn fingerprint(&self, kind: &Kind) -> String {
        let mut hasher = DefaultHasher::new();
        FORMAT.hash(&mut hasher);
        kind.hash(&mut hasher);
        for path in [Some(&self.kernel), Some(&self.initramfs), self.vmm.as_ref()]
            .into_iter()
            .flatten()
        {
            path.hash(&mut hasher);
            if let Ok(meta) = std::fs::metadata(path) {
                meta.len().hash(&mut hasher);
                meta.modified().ok().hash(&mut hasher);
            }
        }
        format!("{:016x}", hasher.finish())
    }
}

/// The templates directory.
pub(crate) fn dir(paths: &Paths) -> PathBuf {
    paths.data_dir().join("templates")
}

/// Whether templates are on: `fvm config set templates off` turns them off.
pub(crate) fn enabled(paths: &Paths) -> bool {
    let Ok(text) = std::fs::read(paths.data_dir().join("config.json")) else {
        return true;
    };
    serde_json::from_slice::<serde_json::Value>(&text)
        .ok()
        .and_then(|config| config.get("templates").and_then(serde_json::Value::as_bool))
        .unwrap_or(true)
}

/// The template for `kind`, if one is ready.
pub(crate) fn find(paths: &Paths, inputs: &Inputs, kind: &Kind) -> Option<Template> {
    let dir = dir(paths).join(inputs.fingerprint(kind));
    let meta: Meta = serde_json::from_slice(&std::fs::read(dir.join(file::META)).ok()?).ok()?;
    (meta.format == FORMAT && meta.kind == *kind).then(|| Template {
        dir,
        kind: kind.clone(),
    })
}

/// Makes the template for `kind` in the background, unless one is being
/// made already.
pub(crate) fn make_later(paths: &Paths, inputs: &Inputs, kind: Kind) {
    let fingerprint = inputs.fingerprint(&kind);
    {
        let mut building = BUILDING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !building
            .get_or_insert_with(HashSet::new)
            .insert(fingerprint.clone())
        {
            return;
        }
    }
    let paths = paths.clone();
    let inputs = inputs.clone();
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        match make(&paths, &inputs, &kind, &fingerprint).await {
            Ok(()) => tracing::info!(
                image = %kind.image.display(),
                ms = started.elapsed().as_millis(),
                "made a template"
            ),
            Err(err) => {
                tracing::warn!(image = %kind.image.display(), %err, "cannot make a template")
            }
        }
        let mut building = BUILDING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(building) = building.as_mut() {
            building.remove(&fingerprint);
        }
    });
}

async fn make(
    paths: &Paths,
    inputs: &Inputs,
    kind: &Kind,
    fingerprint: &str,
) -> Result<(), DaemonError> {
    let root = dir(paths);
    let work = root.join(format!(".making-{fingerprint}"));
    let _ = tokio::fs::remove_dir_all(&work).await;
    tokio::fs::create_dir_all(&work).await?;
    let made = make_in(paths, inputs, kind, &work).await;
    if let Err(err) = made {
        let _ = tokio::fs::remove_dir_all(&work).await;
        return Err(err);
    }
    // Turned off while it was being made.
    if !enabled(paths) {
        let _ = tokio::fs::remove_dir_all(&root).await;
        return Ok(());
    }
    let target = root.join(fingerprint);
    let _ = tokio::fs::remove_dir_all(&target).await;
    tokio::fs::rename(&work, &target).await?;
    evict(&root);
    Ok(())
}

/// Boots the template VM in `work`, snapshots it, and stops it.
async fn make_in(
    paths: &Paths,
    inputs: &Inputs,
    kind: &Kind,
    work: &Path,
) -> Result<(), DaemonError> {
    let invalid = |err: fvm_core::cmdline::InvalidParam| DaemonError::InvalidSpec(err.to_string());
    let id = VmId::generate();
    // Sockets go where every VM's do: their paths must stay short.
    let run_dir = paths.vm_runtime_dir(&id);
    let [root_device, rw_device] = crate::boot::DEVICES;
    let mut cmdline = KernelCmdline::new();
    cmdline
        .set(key::ROOT, root_device)
        .and_then(|c| c.set(key::ROOT_FS, "ext4"))
        .and_then(|c| c.set(key::HOSTNAME, TEMPLATE_HOSTNAME))
        .map_err(invalid)?;
    let mut disks = vec![Disk {
        path: kind.image.clone(),
        format: DiskFormat::Raw,
        read_only: true,
    }];
    if kind.disk_bytes > 0 {
        let rw = work.join(file::RW_DISK);
        crate::boot::create_rw_disk(&rw, kind.disk_bytes).await?;
        disks.push(Disk {
            path: rw,
            format: DiskFormat::Raw,
            read_only: false,
        });
        cmdline.set(key::RW, rw_device).map_err(invalid)?;
    }

    #[cfg(any(target_os = "linux", windows))]
    let network = if kind.network {
        let backend = inputs
            .net
            .as_ref()
            .ok_or_else(|| DaemonError::Missing("no network backend".to_owned()))?;
        let addressing: GuestAddressing = backend.addressing();
        addressing.write_to(&mut cmdline).map_err(invalid)?;
        let spec = fvm_net::NetworkSpec {
            mode: NetworkMode::Nat,
            addressing,
            forwards: Vec::new(),
            capture: None,
            state_dir: run_dir.clone(),
        };
        Some(
            backend
                .start(&spec)
                .await
                .map_err(|err| DaemonError::Boot(format!("network: {err}")))?,
        )
    } else {
        None
    };
    #[cfg(any(target_os = "linux", windows))]
    let attachment: Option<NetworkAttachment> = network
        .as_ref()
        .and_then(|network| network.attachment().cloned());
    #[cfg(not(any(target_os = "linux", windows)))]
    let attachment: Option<NetworkAttachment> = None;

    let spec = LaunchSpec {
        id,
        cpus: kind.cpus,
        memory: ByteSize::from_bytes(kind.memory_bytes),
        kernel: inputs.kernel.clone(),
        initramfs: inputs.initramfs.clone(),
        cmdline,
        disks,
        network: attachment,
        nested: false,
        shares: Vec::new(),
        state_dir: run_dir.clone(),
        log_dir: work.to_path_buf(),
    };
    let mut machine = inputs
        .driver
        .launch(spec)
        .await
        .map_err(|err| DaemonError::Boot(err.to_string()))?;
    let endpoint = machine.agent_endpoint().clone();
    let result = async {
        crate::boot::wait_for_agent(machine.as_mut(), &endpoint).await?;
        // Let the guest finish what boot started (module probes, the
        // first timers) so restored VMs do not all redo it.
        tokio::time::sleep(Duration::from_millis(200)).await;
        machine
            .snapshot(&work.join(file::SNAPSHOT))
            .await
            .map_err(|err| DaemonError::Boot(format!("snapshot: {err}")))
    }
    .await;
    let _ = machine.kill().await;
    #[cfg(any(target_os = "linux", windows))]
    drop(network);
    let _ = tokio::fs::remove_dir_all(&run_dir).await;
    result?;
    // Guest memory that is not shared is written out whole, zeros and all.
    let memory = work.join(file::SNAPSHOT).join("memory-ranges");
    if memory.is_file() {
        tokio::task::spawn_blocking(move || punch_zero_pages(&memory))
            .await
            .map_err(|err| DaemonError::Boot(err.to_string()))??;
    }
    let meta = Meta {
        format: FORMAT,
        kind: kind.clone(),
        created_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
    };
    tokio::fs::write(work.join(file::META), serde_json::to_vec_pretty(&meta)?).await?;
    Ok(())
}

/// Turns runs of zero pages in `path` into holes, so the file takes only
/// the space of the memory the guest used.
#[cfg(target_os = "linux")]
fn punch_zero_pages(path: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;

    const PAGE: usize = 4096;
    const CHUNK: usize = 1 << 20;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let len = file.metadata()?.len();
    let punch = |start: u64, end: u64| -> std::io::Result<()> {
        let (Ok(offset), Ok(length)) = (
            libc::off_t::try_from(start),
            libc::off_t::try_from(end - start),
        ) else {
            return Ok(());
        };
        // SAFETY: fallocate(2) on an open descriptor with plain integers.
        let result = unsafe {
            libc::fallocate(
                file.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                offset,
                length,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    let mut buffer = vec![0u8; CHUNK];
    let mut offset = 0u64;
    let mut zeros_from: Option<u64> = None;
    while offset < len {
        let read = file.read_at(&mut buffer, offset)?;
        if read == 0 {
            break;
        }
        for (index, page) in buffer[..read].chunks(PAGE).enumerate() {
            let at = offset + (index * PAGE) as u64;
            let zero = page.iter().all(|byte| *byte == 0);
            match (zero, zeros_from) {
                (true, None) => zeros_from = Some(at),
                (false, Some(start)) => {
                    punch(start, at)?;
                    zeros_from = None;
                }
                _ => {}
            }
        }
        offset += read as u64;
    }
    if let Some(start) = zeros_from {
        punch(start, offset)?;
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn punch_zero_pages(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Keeps the newest [`MAX_TEMPLATES`] whose image still exists.
fn evict(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut templates: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let dir = entry.path();
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let meta_path = dir.join(file::META);
        let meta: Option<Meta> = std::fs::read(&meta_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let usable = meta.is_some_and(|meta| meta.format == FORMAT && meta.kind.image.is_file());
        if !usable {
            let _ = std::fs::remove_dir_all(&dir);
            continue;
        }
        let used = std::fs::metadata(&meta_path)
            .and_then(|meta| meta.modified())
            .unwrap_or(UNIX_EPOCH);
        templates.push((used, dir));
    }
    templates.sort_by_key(|(used, _)| std::cmp::Reverse(*used));
    for (_, dir) in templates.into_iter().skip(MAX_TEMPLATES) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Deletes templates a daemon that died was making.
pub(crate) fn remove_unfinished(paths: &Paths) {
    let Ok(entries) = std::fs::read_dir(dir(paths)) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        if entry.file_name().to_string_lossy().starts_with(".making-") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Deletes every template.
pub(crate) fn clear(paths: &Paths) {
    let _ = std::fs::remove_dir_all(dir(paths));
}

/// Random bytes for a restored guest's pool.
pub(crate) fn entropy() -> Vec<u8> {
    let mut bytes = vec![0u8; 64];
    let random = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut bytes));
    if random.is_err() {
        // Not a secret either way; only different per VM.
        let mut hasher = DefaultHasher::new();
        SystemTime::now().hash(&mut hasher);
        std::process::id().hash(&mut hasher);
        for (index, chunk) in bytes.chunks_mut(8).enumerate() {
            index.hash(&mut hasher);
            chunk.copy_from_slice(&hasher.finish().to_ne_bytes()[..chunk.len()]);
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_are_off_only_when_said() {
        let temp = std::env::temp_dir().join(format!("fvm-templates-{}", std::process::id()));
        let paths = Paths::with_home(temp.clone());
        assert!(enabled(&paths));
        std::fs::create_dir_all(paths.data_dir()).expect("dir");
        std::fs::write(
            paths.data_dir().join("config.json"),
            r#"{"templates":false}"#,
        )
        .expect("write");
        assert!(!enabled(&paths));
        std::fs::write(paths.data_dir().join("config.json"), r#"{"login":"root"}"#).expect("write");
        assert!(enabled(&paths));
        let _ = std::fs::remove_dir_all(temp);
    }
}
