//! `fvm images`: list local images.

use std::path::Path;
use std::process::ExitCode;

use fvm_core::paths::Paths;
use fvm_core::resources::ByteSize;

use crate::error::CliError;

pub(crate) fn list() -> Result<ExitCode, CliError> {
    let paths = Paths::discover()?;
    let images = local_images(&paths.images());
    if images.is_empty() {
        eprintln!("No local images. Build one with `cargo xtask image <name>`.");
        return Ok(ExitCode::SUCCESS);
    }
    println!("{:<20} {:>8}", "NAME", "SIZE");
    for (name, size) in images {
        println!("{name:<20} {:>8}", ByteSize::from_bytes(size).to_string());
    }
    Ok(ExitCode::SUCCESS)
}

/// Names and sizes of the images in `dir`, sorted by name.
pub(crate) fn local_images(dir: &Path) -> Vec<(String, u64)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut images: Vec<_> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            (path.extension()? == "ext4").then_some(())?;
            let name = path.file_stem()?.to_string_lossy().into_owned();
            Some((name, entry.metadata().ok()?.len()))
        })
        .collect();
    images.sort();
    images
}
