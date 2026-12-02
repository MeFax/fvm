//! ext4 disks: from a tar archive (image roots) or empty (writable layers).
//!
//! `mke2fs -d <tarball>` (e2fsprogs 1.47.1+, with libarchive) keeps owners,
//! modes and device nodes without root privileges, which unpacking into a
//! directory as a normal user cannot.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::ImageError;

const MIB: u64 = 1024 * 1024;

/// Builds a journal-less ext4 image holding the archive's files. The image is
/// attached read-only, so a journal would only cost space.
pub fn from_tar(tar: &Path, dest: &Path, entries: u64) -> Result<(), ImageError> {
    let content = std::fs::metadata(tar)?.len();
    // Room for metadata and block slack; images with many small files need
    // more inodes than the default ratio gives.
    let size_mib = content / MIB * 13 / 10 + 64;
    let inodes = entries * 2 + 4096;
    mkfs(&[
        "-O".as_ref(),
        "^has_journal".as_ref(),
        "-N".as_ref(),
        inodes.to_string().as_ref(),
        "-L".as_ref(),
        "fvm-root".as_ref(),
        "-d".as_ref(),
        tar.as_os_str(),
        dest.as_os_str(),
        format!("{size_mib}M").as_ref(),
    ])
}

/// Creates a sparse, empty ext4 disk of `bytes` for a VM's writable layer.
pub fn blank(dest: &Path, bytes: u64) -> Result<(), ImageError> {
    std::fs::File::create(dest)?.set_len(bytes)?;
    let result = mkfs(&[
        "-L".as_ref(),
        "fvm-rw".as_ref(),
        "-E".as_ref(),
        "lazy_itable_init=1,lazy_journal_init=1".as_ref(),
        dest.as_os_str(),
    ]);
    if result.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    result
}

fn mkfs(args: &[&std::ffi::OsStr]) -> Result<(), ImageError> {
    let tool = find_tool("mkfs.ext4");
    let output = Command::new(&tool)
        .args(["-q", "-F"])
        .args(args)
        .output()
        .map_err(|err| ImageError::Tool(format!("cannot run {}: {err}", tool.display())))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(ImageError::Tool(format!(
            "mkfs.ext4 failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// Finds a system tool on `PATH` or in the sbin directories, which are not
/// always on an unprivileged user's `PATH`.
pub fn find_tool(name: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/sbin", "/sbin"].map(PathBuf::from))
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from(name))
}
