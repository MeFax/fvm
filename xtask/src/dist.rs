//! Release artifacts: kernel builds and the self-contained `fvm` binary.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use fvm_core::paths::{Paths, asset};

use crate::initramfs::{self, cargo, target_dir, workspace_root};

/// What `dist` builds on this host: a static Linux binary, or a Windows one.
#[cfg(not(windows))]
const RELEASE: Release = Release {
    target: "x86_64-unknown-linux-musl",
    binary: "fvm",
    platform: "x86_64-linux",
    extension: "",
};
#[cfg(windows)]
const RELEASE: Release = Release {
    target: "x86_64-pc-windows-msvc",
    binary: "fvm.exe",
    platform: "x86_64-windows",
    extension: ".exe",
};

struct Release {
    target: &'static str,
    binary: &'static str,
    platform: &'static str,
    extension: &'static str,
}

/// Builds `fvm` with the agent initramfs embedded, into `target/dist/`, and
/// writes its checksum next to it (`SHA256SUMS-<platform>`).
pub(crate) fn dist() -> Result<()> {
    let out = target_dir().join("dist");
    fs::create_dir_all(&out)?;
    let initramfs = out.join(asset::INITRAMFS);
    initramfs::write(&initramfs)?;

    crate::run(
        Command::new(cargo())
            .args([
                "build",
                "--release",
                "--package",
                "fvm-cli",
                "--target",
                RELEASE.target,
            ])
            .env("FVM_EMBED_INITRAMFS", &initramfs)
            .current_dir(workspace_root()),
    )?;
    let built = target_dir()
        .join(RELEASE.target)
        .join("release")
        .join(RELEASE.binary);
    let version = env!("CARGO_PKG_VERSION");
    let name = format!("fvm-{version}-{}{}", RELEASE.platform, RELEASE.extension);
    fs::copy(&built, out.join(&name)).with_context(|| format!("copy {}", built.display()))?;
    let digest = fvm_assets::sha256_file(&out.join(&name))?;
    fs::write(
        out.join(format!("SHA256SUMS-{}", RELEASE.platform)),
        format!("{digest}  {name}\n"),
    )?;
    println!("built     {}", out.join(&name).display());
    Ok(())
}

/// Builds the guest kernel from the fvm-images checkout and installs it as
/// the development kernel.
pub(crate) fn kernel(paths: &Paths) -> Result<()> {
    let images = std::env::var_os("FVM_IMAGES_DIR")
        .map_or_else(|| workspace_root().join("../fvm-images"), PathBuf::from);
    let script = images.join("kernel/build.sh");
    if !script.is_file() {
        bail!(
            "{} not found; clone fvm-images next to fvm or set FVM_IMAGES_DIR",
            script.display()
        );
    }
    let out = target_dir().join("kernel");
    crate::run(Command::new("bash").arg(&script).arg(&out))?;
    let dest = paths.runtime_assets().join(asset::KERNEL);
    fs::create_dir_all(paths.runtime_assets())?;
    fs::copy(out.join("vmlinux"), &dest)?;
    println!("installed {}", dest.display());
    Ok(())
}
