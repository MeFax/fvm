//! Runtime assets fvm needs on the host.
//!
//! - The VMM and the guest kernel are downloaded from fixed URLs and checked
//!   against fixed SHA-256 digests ([`PINNED`]).
//! - The agent's initramfs ships inside the `fvm` binary of a release, so the
//!   agent always matches the CLI; [`install_initramfs`] writes it out.

pub mod release;

use std::fs;
use std::io::{self, Read};
use std::path::Path;

use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::AsyncWriteExt;

/// File name of the initramfs in the runtime directory.
pub const INITRAMFS: &str = "initramfs.cpio";

/// A file fetched from a fixed URL and checked against a fixed digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pinned {
    /// File name in the runtime directory.
    pub file: &'static str,
    /// Download URL.
    pub url: &'static str,
    /// Hex SHA-256 of the file.
    pub sha256: &'static str,
    /// Mark the file executable.
    pub executable: bool,
    /// Replace a file with a different digest. Off for the kernel, which
    /// users may swap for their own build.
    pub replace: bool,
    /// Digests of files fvm pinned here before: replaced even when
    /// `replace` is off, since they are fvm's and not the user's own.
    pub superseded: &'static [&'static str],
}

/// Cloud Hypervisor v55.0, static build.
pub const CLOUD_HYPERVISOR: Pinned = Pinned {
    file: "cloud-hypervisor",
    url: "https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/v55.0/cloud-hypervisor-static",
    sha256: "ce7133bf535ed5a4e2a63ea1f26025445a5b1241f73ddfb81ff2fbcb2e803a59",
    executable: true,
    replace: true,
    superseded: &[],
};

/// fvm's own guest kernel (fvm-images), on both hypervisors: virtio and
/// Hyper-V drivers, erofs, BTF, full netfilter, and KVM and binder for
/// `--nested`.
pub const KERNEL: Pinned = Pinned {
    file: "vmlinux",
    url: "https://github.com/MeFax/fvm-images/releases/download/kernel-6.18.68/vmlinux",
    sha256: "5d2bb265fd03d8c581e2b448b37bcc385c907667621f579442b337c6670e1747",
    executable: false,
    replace: false,
    superseded: &[
        // The Cloud Hypervisor project's kernel (Linux 7.2.8), which Linux
        // hosts used before fvm's own.
        "77690853bc1ebe56aa316e602c3b98f8cbb708c280980d90c4e4d00169ae15e4",
        // fvm's 6.18.66, without KVM and binder.
        "c12fe801763fffed4a3ac33b4ac494175b1e0c509c7dbbec7fccbb727c8b2f60",
    ],
};

/// gvproxy v0.9.1, the user-mode network stack fvm gives Windows guests.
pub const GVPROXY: Pinned = Pinned {
    file: "gvproxy.exe",
    url: "https://github.com/containers/gvisor-tap-vsock/releases/download/v0.9.1/gvproxy-windows.exe",
    sha256: "67d39fd25bb883814c4d0e6d914d717e3795719a08818c516391f032a2d171dc",
    executable: true,
    replace: true,
    superseded: &[],
};

/// Everything `fvm setup` downloads on this host.
#[cfg(not(windows))]
pub const PINNED: [Pinned; 2] = [CLOUD_HYPERVISOR, KERNEL];
/// Everything `fvm setup` downloads on this host.
#[cfg(windows)]
pub const PINNED: [Pinned; 2] = [GVPROXY, KERNEL];

impl Pinned {
    /// Whether a file with digest `current`, not the pinned one, is to be
    /// replaced: always when `replace`, otherwise only an earlier pin.
    pub fn replaces(&self, current: &str) -> bool {
        self.replace || self.superseded.contains(&current)
    }
}

/// What fetching did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fetched {
    /// The right file was already there.
    Present,
    /// A different file is there and was kept on purpose.
    KeptCustom,
    /// The file was downloaded.
    Downloaded,
}

/// Asset failure.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum AssetError {
    /// The download failed.
    #[error("cannot download {url}: {message}")]
    Download {
        /// URL tried.
        url: String,
        /// Cause.
        message: String,
    },
    /// The download does not match its pinned digest.
    #[error("checksum mismatch for {url}: expected {expected}, got {actual}")]
    Checksum {
        /// URL downloaded.
        url: String,
        /// Pinned digest.
        expected: String,
        /// Digest of the received bytes.
        actual: String,
    },
    /// Any other I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Makes sure `pinned` is in `dir`, downloading it if needed.
pub async fn fetch(pinned: &Pinned, dir: &Path) -> Result<Fetched, AssetError> {
    let dest = dir.join(pinned.file);
    if dest.is_file() {
        let current = sha256_file(&dest)?;
        if current == pinned.sha256 {
            return Ok(Fetched::Present);
        }
        if !pinned.replaces(&current) {
            return Ok(Fetched::KeptCustom);
        }
    }
    fetch_to(pinned.url, pinned.sha256, &dest).await?;
    if pinned.executable {
        set_executable(&dest)?;
    }
    Ok(Fetched::Downloaded)
}

/// Downloads `url` to `dest`, keeping it only if its SHA-256 is `sha256`.
pub async fn fetch_to(url: &str, sha256: &str, dest: &Path) -> Result<(), AssetError> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let download_error = |err: reqwest::Error| AssetError::Download {
        url: url.to_owned(),
        message: describe(&err),
    };
    let mut response = reqwest::get(url)
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(download_error)?;
    let partial = dest.with_extension("partial");
    let mut file = tokio::fs::File::create(&partial).await?;
    let mut hasher = Sha256::new();
    while let Some(chunk) = response.chunk().await.map_err(download_error)? {
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.sync_all().await?;
    drop(file);
    let actual = hex::encode(hasher.finalize());
    if actual != sha256 {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(AssetError::Checksum {
            url: url.to_owned(),
            expected: sha256.to_owned(),
            actual,
        });
    }
    tokio::fs::rename(&partial, dest).await?;
    Ok(())
}

/// Downloads `url` (HTTPS only) to `dest` and returns its SHA-256; the file
/// is kept only if `expected` is `None` or matches.
pub async fn download(
    url: &str,
    expected: Option<&str>,
    dest: &Path,
) -> Result<String, AssetError> {
    if !url.starts_with("https://") {
        return Err(AssetError::Download {
            url: url.to_owned(),
            message: "only https:// downloads are allowed".to_owned(),
        });
    }
    let download_error = |err: reqwest::Error| AssetError::Download {
        url: url.to_owned(),
        message: describe(&err),
    };
    let mut response = reqwest::get(url)
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(download_error)?;
    let partial = dest.with_extension("partial");
    let mut file = tokio::fs::File::create(&partial).await?;
    let mut hasher = Sha256::new();
    while let Some(chunk) = response.chunk().await.map_err(download_error)? {
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.sync_all().await?;
    drop(file);
    let actual = hex::encode(hasher.finalize());
    if let Some(expected) = expected
        && !actual.eq_ignore_ascii_case(expected)
    {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(AssetError::Checksum {
            url: url.to_owned(),
            expected: expected.to_owned(),
            actual,
        });
    }
    tokio::fs::rename(&partial, dest).await?;
    Ok(actual)
}

/// Writes the embedded initramfs to `dir` unless an identical one is there.
/// Returns whether the file changed.
pub fn install_initramfs(dir: &Path, bytes: &[u8]) -> Result<bool, AssetError> {
    let dest = dir.join(INITRAMFS);
    let wanted = hex::encode(Sha256::digest(bytes));
    if dest.is_file() && sha256_file(&dest)? == wanted {
        return Ok(false);
    }
    fs::create_dir_all(dir)?;
    let partial = dest.with_extension("partial");
    fs::write(&partial, bytes)?;
    fs::rename(&partial, &dest)?;
    Ok(true)
}

/// Hex SHA-256 of a file.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buf[..read]);
    }
}

/// Marks a file executable (Unix; nothing to do on Windows).
#[cfg(unix)]
pub fn set_executable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

/// Marks a file executable (Unix; nothing to do on Windows).
#[cfg(not(unix))]
pub fn set_executable(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn describe(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_the_initramfs_only_when_it_changes() {
        let dir = std::env::temp_dir().join(format!("fvm-assets-test-{}", std::process::id()));
        assert!(install_initramfs(&dir, b"agent v1").expect("first"));
        assert!(!install_initramfs(&dir, b"agent v1").expect("same"));
        assert!(install_initramfs(&dir, b"agent v2").expect("changed"));
        assert_eq!(fs::read(dir.join(INITRAMFS)).expect("read"), b"agent v2");
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn only_earlier_pins_of_the_kernel_are_replaced() {
        let ch_kernel = KERNEL.superseded[0];
        assert!(KERNEL.replaces(ch_kernel));
        assert!(
            !KERNEL.replaces(&"0".repeat(64)),
            "a kernel of the user's own stays"
        );
        assert!(CLOUD_HYPERVISOR.replaces(&"0".repeat(64)));
    }

    #[test]
    fn pins_are_well_formed() {
        for pinned in PINNED {
            assert_eq!(pinned.sha256.len(), 64, "{}", pinned.file);
            assert!(pinned.url.starts_with("https://"), "{}", pinned.file);
        }
    }
}
