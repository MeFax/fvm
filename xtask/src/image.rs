//! Development images: a root file system tarball turned into an ext4 disk.
//!
//! Built through the same flatten and format steps as pulled images, which
//! keep file ownership without root privileges.

use std::fs::{self, File};
use std::io::BufWriter;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use clap::ValueEnum;
use fvm_core::paths::Paths;

use crate::assets;

/// Alpine 3.24.4 minirootfs: URL and SHA-256.
const ALPINE_URL: &str = "https://dl-cdn.alpinelinux.org/alpine/v3.24/releases/x86_64/alpine-minirootfs-3.24.4-x86_64.tar.gz";
const ALPINE_SHA256: &str = "cdaa38cb8de3537967ee5b6c9b6cd00cc962da2b018e6eea48696bb274923012";

/// Packages added to the Ubuntu image: an interactive terminal test bench
/// plus basic analysis tools.
const UBUNTU_PACKAGES: &[&str] = &[
    "bash-completion",
    "ca-certificates",
    "curl",
    "file",
    "htop",
    "iproute2",
    "iputils-ping",
    "less",
    "ncurses-term",
    "procps",
    "strace",
    "vim-tiny",
];
const UBUNTU_SUITE: &str = "noble";
const UBUNTU_MIRROR: &str = "http://archive.ubuntu.com/ubuntu";

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum Recipe {
    /// Alpine minirootfs: tiny and fast; busybox tools only.
    Alpine,
    /// Ubuntu 24.04 built with mmdebstrap; htop, vim and friends included.
    Ubuntu,
}

impl Recipe {
    fn name(self) -> &'static str {
        match self {
            Self::Alpine => "alpine",
            Self::Ubuntu => "ubuntu",
        }
    }
}

pub(crate) fn build(paths: &Paths, recipe: Recipe) -> Result<()> {
    let images = paths.images();
    fs::create_dir_all(&images)?;
    let work = images.join(format!(".{}-build", recipe.name()));
    fs::create_dir_all(&work)?;

    let tarball = match recipe {
        Recipe::Alpine => {
            let tarball = work.join("rootfs.tar.gz");
            assets::fetch_file(ALPINE_URL, ALPINE_SHA256, &tarball)?;
            tarball
        }
        Recipe::Ubuntu => {
            let tarball = work.join("rootfs.tar");
            mmdebstrap(&tarball)?;
            tarball
        }
    };

    let dest = paths.images().join(format!(
        "{}.{}",
        recipe.name(),
        fvm_image::ext4::DISK_EXTENSION
    ));
    make_ext4(&tarball, &dest)?;
    // Keep the downloaded Alpine tarball as a cache; the Ubuntu one is
    // rebuilt on every run anyway.
    if matches!(recipe, Recipe::Ubuntu) {
        let _ = fs::remove_dir_all(&work);
    }
    println!("built     {}", dest.display());
    Ok(())
}

fn mmdebstrap(tarball: &Path) -> Result<()> {
    println!("bootstrap Ubuntu {UBUNTU_SUITE} (this takes a few minutes)");
    crate::run(
        Command::new("mmdebstrap")
            .args([
                "--mode=unshare",
                "--variant=apt",
                "--components=main,universe",
            ])
            .arg(format!("--include={}", UBUNTU_PACKAGES.join(",")))
            // Small images: no docs, manuals or extra locales.
            .args([
                "--dpkgopt=path-exclude=/usr/share/doc/*",
                "--dpkgopt=path-exclude=/usr/share/man/*",
            ])
            .args([
                "--dpkgopt=path-exclude=/usr/share/locale/*",
                "--dpkgopt=path-include=/usr/share/locale/locale.alias",
            ])
            .args([UBUNTU_SUITE])
            .arg(tarball)
            .arg(UBUNTU_MIRROR),
    )
    .context("mmdebstrap failed; it needs the `mmdebstrap` and `uidmap` packages")
}

/// Turns a root file system tarball into a disk, through the same flatten
/// and format steps as pulled images.
fn make_ext4(tarball: &Path, dest: &Path) -> Result<()> {
    let flat = dest.with_extension("tar.partial");
    let partial = dest.with_extension("partial");
    let flattened = fvm_image::flatten::flatten(
        &[tarball.to_path_buf()],
        BufWriter::new(File::create(&flat)?),
    )
    .context("cannot read the root file system tarball")?;
    let formatted = fvm_image::ext4::from_tar(&flat, &partial, flattened.entries);
    let _ = fs::remove_file(&flat);
    formatted.context("building the disk failed")?;
    fs::rename(&partial, dest)?;
    Ok(())
}
