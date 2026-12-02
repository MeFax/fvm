//! Pinned downloads, verified by SHA-256.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use fvm_core::paths::{Paths, asset};
use sha2::{Digest, Sha256};

/// A file fetched from a fixed URL and checked against a fixed digest.
#[derive(Debug)]
pub(crate) struct Pinned {
    pub(crate) url: &'static str,
    pub(crate) sha256: &'static str,
}

/// Cloud Hypervisor v55.0, static build.
const CLOUD_HYPERVISOR: Pinned = Pinned {
    url: "https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/v55.0/cloud-hypervisor-static",
    sha256: "ce7133bf535ed5a4e2a63ea1f26025445a5b1241f73ddfb81ff2fbcb2e803a59",
};

/// Cloud Hypervisor's guest kernel build (Linux 7.2.8). Lacks erofs; our own
/// kernel replaces it in phase 1.
const KERNEL: Pinned = Pinned {
    url: "https://github.com/cloud-hypervisor/linux/releases/download/ch-release-v7.2.8-20261125/vmlinux-x86_64",
    sha256: "77690853bc1ebe56aa316e602c3b98f8cbb708c280980d90c4e4d00169ae15e4",
};

/// Downloads every runtime asset that is missing or out of date.
pub(crate) fn fetch_all(paths: &Paths) -> Result<()> {
    let dir = paths.runtime_assets();
    fs::create_dir_all(&dir)?;
    fetch(
        &CLOUD_HYPERVISOR,
        &dir.join(fvm_driver_chv::BINARY_NAME),
        true,
    )?;
    fetch(&KERNEL, &dir.join(asset::KERNEL), false)
}

/// Downloads `pinned` to `dest` unless a file with the right digest is there.
pub(crate) fn fetch(pinned: &Pinned, dest: &Path, executable: bool) -> Result<()> {
    if dest.is_file() && sha256_file(dest)? == pinned.sha256 {
        println!("ok        {}", dest.display());
        return Ok(());
    }
    println!("download  {}", pinned.url);
    let partial = dest.with_extension("partial");
    let digest = download(pinned.url, &partial)?;
    if digest != pinned.sha256 {
        let _ = fs::remove_file(&partial);
        bail!(
            "checksum mismatch for {}: expected {}, got {digest}",
            pinned.url,
            pinned.sha256
        );
    }
    if executable {
        set_executable(&partial)?;
    }
    fs::rename(&partial, dest)?;
    println!("saved     {}", dest.display());
    Ok(())
}

/// Streams a URL to a file and returns the SHA-256 of what was written.
fn download(url: &str, dest: &Path) -> Result<String> {
    let response = ureq::get(url)
        .call()
        .with_context(|| format!("GET {url}"))?;
    let mut file = File::create(dest).with_context(|| format!("create {}", dest.display()))?;
    let digest = copy_hashing(response.into_body().into_reader(), &mut file)?;
    file.sync_all()?;
    Ok(digest)
}

fn sha256_file(path: &Path) -> Result<String> {
    copy_hashing(File::open(path)?, io::sink())
}

/// Copies `reader` into `sink` and returns the hex SHA-256 of the bytes.
fn copy_hashing(mut reader: impl Read, mut sink: impl Write) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buf)?;
        if read == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buf[..read]);
        sink.write_all(&buf[..read])?;
    }
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<()> {
    Ok(())
}
