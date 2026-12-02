//! `fvm images`: list local images.

use std::path::Path;
use std::process::ExitCode;

use fvm_core::paths::Paths;
use fvm_core::resources::ByteSize;
use serde::Serialize;

use crate::error::CliError;
use crate::output;

#[derive(Serialize)]
struct ImageView {
    name: String,
    size_bytes: u64,
}

pub(crate) fn list(json: bool) -> Result<ExitCode, CliError> {
    let paths = Paths::discover()?;
    let images = local_images(&paths.images());
    if json {
        let views: Vec<ImageView> = images
            .into_iter()
            .map(|(name, size_bytes)| ImageView { name, size_bytes })
            .collect();
        output::json(&views)?;
        return Ok(ExitCode::SUCCESS);
    }
    if images.is_empty() {
        eprintln!("No local images. Get one with `fvm pull alpine`.");
        return Ok(ExitCode::SUCCESS);
    }
    let rows: Vec<Vec<String>> = images
        .into_iter()
        .map(|(name, size)| vec![name, ByteSize::from_bytes(size).to_string()])
        .collect();
    output::table(&["NAME", "SIZE"], &rows);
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
