//! Builds the guest agent and packs it as the initramfs `/init`.

use std::env;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use fvm_core::paths::{Paths, asset};

use crate::cpio;

/// The agent is a static musl binary so it runs in any guest.
pub(crate) const AGENT_TARGET: &str = "x86_64-unknown-linux-musl";
const AGENT_PACKAGE: &str = "fvm-agent";

/// Builds the initramfs into fvm's runtime directory, for development.
pub(crate) fn build(paths: &Paths) -> Result<()> {
    let dir = paths.runtime_assets();
    fs::create_dir_all(&dir)?;
    write(&dir.join(asset::INITRAMFS))
}

/// Builds the agent and writes the initramfs to `dest`.
pub(crate) fn write(dest: &Path) -> Result<()> {
    let mut build = Command::new(cargo());
    build
        .args([
            "build",
            "--release",
            "--package",
            AGENT_PACKAGE,
            "--target",
            AGENT_TARGET,
        ])
        .current_dir(workspace_root());
    // The agent is pure Rust: Rust's own linker and bundled musl link it on
    // any host, so Windows needs no cross toolchain.
    if cfg!(windows) {
        build.env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER", "rust-lld");
    }
    crate::run(&mut build)?;
    let agent_path = target_dir()
        .join(AGENT_TARGET)
        .join("release")
        .join(AGENT_PACKAGE);
    let agent = fs::read(&agent_path).with_context(|| format!("read {}", agent_path.display()))?;

    let partial = dest.with_extension("partial");
    let mut archive = cpio::Writer::new(BufWriter::new(File::create(&partial)?));
    for (path, perm) in [
        ("dev", 0o755),
        ("proc", 0o555),
        ("sys", 0o555),
        ("run", 0o755),
    ] {
        archive.dir(path, perm)?;
    }
    archive.dir("tmp", 0o1777)?;
    // The kernel opens /dev/console for PID 1's stdio before devtmpfs exists.
    archive.char_device("dev/console", 0o600, 5, 1)?;
    archive.file("init", 0o755, &agent)?;
    archive
        .finish()?
        .into_inner()
        .map_err(|err| err.into_error())?
        .sync_all()?;
    fs::rename(&partial, dest)?;

    println!(
        "built     {} (agent {} KiB)",
        dest.display(),
        agent.len() / 1024
    );
    Ok(())
}

pub(crate) fn cargo() -> std::ffi::OsString {
    env::var_os("CARGO").unwrap_or_else(|| "cargo".into())
}

pub(crate) fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

pub(crate) fn target_dir() -> PathBuf {
    env::var_os("CARGO_TARGET_DIR").map_or_else(|| workspace_root().join("target"), PathBuf::from)
}
