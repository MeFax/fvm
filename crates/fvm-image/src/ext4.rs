//! VM disks: an image's root file system from its flattened archive, and
//! empty writable layers.
//!
//! [`fvm_disk`] writes the ext4 file system itself, so no host tool is
//! needed and owners, modes and device nodes survive without root. Disks are
//! raw images on Linux (Cloud Hypervisor) and dynamic VHDs on Windows
//! (Hyper-V attaches nothing else).

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use fvm_disk::Sink;
use fvm_disk::ext4::{self, ArchiveSize, Options};

use crate::ImageError;

/// File extension of disks on this host.
pub const DISK_EXTENSION: &str = if cfg!(windows) { "vhd" } else { "ext4" };

/// Label of image root file systems.
const ROOT_LABEL: &str = "fvm-root";
/// Label of writable layers.
const RW_LABEL: &str = "fvm-rw";

/// Builds a journal-less ext4 disk holding the archive's files, as small as
/// it can be. The disk is attached read-only, so a journal would only cost
/// space.
pub fn from_tar(tar: &Path, dest: &Path, entries: u64) -> Result<(), ImageError> {
    let size = ArchiveSize {
        bytes: std::fs::metadata(tar)?.len(),
        entries,
    };
    let options = Options::new(ROOT_LABEL);
    // A file system never needs more than twice its archive plus metadata.
    let max = size.bytes * 2 + (256 << 20);
    write(dest, max, |sink| {
        ext4::from_tar(BufReader::new(File::open(tar)?), size, sink, &options)
    })
}

/// Creates an empty ext4 disk of `bytes`, with a journal, for a VM's
/// writable layer. Unwritten space costs nothing on the host, and the disk
/// can later [`grow`].
pub fn blank(dest: &Path, bytes: u64) -> Result<(), ImageError> {
    let options = Options::new(RW_LABEL);
    write(dest, bytes.max(GROWABLE_TO), |sink| {
        ext4::blank(bytes, sink, &options)
    })
}

/// How far a writable disk can grow: a VHD sets its block table aside at
/// creation (half a megabyte for this much); raw files grow freely.
const GROWABLE_TO: u64 = 256 << 30;

/// Grows the disk at `dest` to `bytes`; the guest grows the file system on
/// it at the next boot.
pub fn grow(dest: &Path, bytes: u64) -> Result<(), ImageError> {
    #[cfg(windows)]
    let result = fvm_disk::vhd::grow(dest, bytes);
    #[cfg(not(windows))]
    let result = std::fs::OpenOptions::new()
        .write(true)
        .open(dest)
        .and_then(|file| {
            if bytes < file.metadata()?.len() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "disks only grow",
                ));
            }
            file.set_len(bytes)
        });
    result.map_err(|err| ImageError::Tool(format!("cannot grow {}: {err}", dest.display())))
}

/// The disk format of this host.
#[cfg(windows)]
type HostDisk = fvm_disk::vhd::DynamicVhd;
#[cfg(not(windows))]
type HostDisk = fvm_disk::RawFile;

#[cfg(windows)]
fn open(dest: &Path, max: u64) -> std::io::Result<HostDisk> {
    HostDisk::create(dest, max.min(fvm_disk::vhd::MAX_SIZE))
}

#[cfg(not(windows))]
fn open(dest: &Path, _max: u64) -> std::io::Result<HostDisk> {
    HostDisk::create(dest)
}

/// Builds a disk at `dest` (at most `max` bytes); removes it on failure.
fn write(
    dest: &Path,
    max: u64,
    build: impl FnOnce(&mut HostDisk) -> std::io::Result<ext4::Report>,
) -> Result<(), ImageError> {
    let result = (|| {
        let mut disk = open(dest, max)?;
        let report = build(&mut disk)?;
        disk.finish(report.bytes)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    result.map_err(|err| ImageError::Tool(format!("cannot write {}: {err}", dest.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_root_and_blank_disks() {
        let dir = std::env::temp_dir().join(format!("fvm-image-ext4-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let tar_path = dir.join("root.tar");
        let mut builder = tar::Builder::new(File::create(&tar_path).expect("tar"));
        let mut header = tar::Header::new_gnu();
        header.set_size(2);
        header.set_mode(0o644);
        builder
            .append_data(&mut header, "etc/probe", &b"ok"[..])
            .expect("append");
        builder.into_inner().expect("finish");

        let root = dir.join(format!("root.{DISK_EXTENSION}"));
        from_tar(&tar_path, &root, 1).expect("root disk");
        assert!(std::fs::metadata(&root).expect("root").len() > 0);
        let rw = dir.join(format!("rw.{DISK_EXTENSION}"));
        blank(&rw, 64 << 20).expect("blank disk");
        assert!(std::fs::metadata(&rw).expect("rw").len() > 0);
        assert!(blank(&dir.join("tiny"), 1 << 20).is_err());
        assert!(!dir.join("tiny").exists(), "failed disks are removed");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
