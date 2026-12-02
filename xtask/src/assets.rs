//! Pinned downloads, through the same code as `fvm setup`.

use std::path::Path;

use anyhow::{Context, Result};
use fvm_assets::Fetched;
use fvm_core::paths::Paths;

/// Downloads every pinned runtime asset that is missing or out of date.
pub(crate) fn fetch_all(paths: &Paths) -> Result<()> {
    let dir = paths.runtime_assets();
    runtime()?.block_on(async {
        for pinned in fvm_assets::PINNED {
            let outcome = fvm_assets::fetch(&pinned, &dir).await?;
            let note = match outcome {
                Fetched::Present => "ok",
                Fetched::KeptCustom => "kept (custom)",
                Fetched::Downloaded => "downloaded",
            };
            println!("{note:<10}{}", dir.join(pinned.file).display());
        }
        Ok(())
    })
}

/// Downloads `url` to `dest` unless a file with the right digest is there.
pub(crate) fn fetch_file(url: &str, sha256: &str, dest: &Path) -> Result<()> {
    if dest.is_file() && fvm_assets::sha256_file(dest)? == sha256 {
        println!("ok        {}", dest.display());
        return Ok(());
    }
    println!("download  {url}");
    runtime()?
        .block_on(fvm_assets::fetch_to(url, sha256, dest))
        .with_context(|| format!("downloading {url}"))
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}
