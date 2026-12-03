//! `fvm plugin`: install, list and remove external commands.
//!
//! An installed plugin is a program in fvm's plugin folder, found before
//! anything on `PATH`. It comes from a file here, an HTTPS URL, or a GitHub
//! release (`github:OWNER/REPO[@TAG]`), whose asset for this platform is
//! checked against the release's `SHA256SUMS` when it has one.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fvm_assets::release::{self, Releases};
use fvm_core::brand;
use serde::Serialize;

use crate::cli::{PluginCommand, PluginInstallArgs};
use crate::error::CliError;
use crate::output;
use crate::plugin;

#[derive(Serialize)]
struct PluginView {
    name: String,
    path: String,
    /// `installed` (fvm's plugin folder) or `path`.
    source: &'static str,
}

pub(crate) async fn plugin(command: PluginCommand, json: bool) -> Result<ExitCode, CliError> {
    match command {
        PluginCommand::Install(args) => install(args, json).await,
        PluginCommand::Ls => list(json),
        PluginCommand::Rm { name } => remove(&name),
    }
}

async fn install(args: PluginInstallArgs, json: bool) -> Result<ExitCode, CliError> {
    let dir = plugin::plugins_dir()
        .ok_or_else(|| CliError::InvalidArgs("no data directory".to_owned()))?;
    std::fs::create_dir_all(&dir)?;
    let staged = dir.join(format!(".download-{}", std::process::id()));
    let (origin_name, digest, verified) = fetch(&args, &staged).await.inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })?;

    let name = match &args.name {
        Some(name) => name.clone(),
        None => plugin_name(&origin_name).ok_or_else(|| {
            CliError::InvalidArgs(format!(
                "cannot tell the plugin's name from `{origin_name}`; pass --name"
            ))
        })?,
    };
    let program = plugin::program_name(&name).ok_or_else(|| {
        CliError::InvalidArgs(format!(
            "`{name}` is not a plugin name: lower-case letters, digits and -"
        ))
    })?;
    let extension = Path::new(&origin_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| ["exe", "cmd", "bat"].contains(&ext.to_ascii_lowercase().as_str()));
    let file = match (cfg!(windows), extension) {
        (true, Some(ext)) => format!("{program}.{}", ext.to_ascii_lowercase()),
        (true, None) => format!("{program}.exe"),
        (false, _) => program,
    };
    let target = dir.join(&file);
    std::fs::rename(&staged, &target)?;
    fvm_assets::set_executable(&target)?;
    if json {
        output::json(&serde_json::json!({
            "name": name,
            "path": target.display().to_string(),
            "sha256": digest,
            "verified": verified,
        }))?;
    } else {
        println!("installed `fvm {name}` ({})", target.display());
        if !verified {
            eprintln!(
                "its download was not checked against a published digest; it was sha256 {digest}"
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Fetches the plugin to `to`; returns the name it came under, its digest
/// and whether that digest was checked.
async fn fetch(args: &PluginInstallArgs, to: &Path) -> Result<(String, String, bool), CliError> {
    let source = args.source.as_str();
    if let Some(repo) = source.strip_prefix("github:") {
        let (repo, tag) = match repo.split_once('@') {
            Some((repo, tag)) => (repo, Some(tag)),
            None => (repo, None),
        };
        let releases = Releases::new(repo, None)?;
        let release = match tag {
            Some(tag) => releases.tagged(tag).await?,
            None => releases.latest().await?,
        };
        let platform = format!(
            "{}-{}",
            std::env::consts::ARCH,
            if cfg!(windows) { "windows" } else { "linux" }
        );
        let asset = release
            .assets
            .iter()
            .find(|asset| {
                asset.name.starts_with(brand::PLUGIN_PREFIX) && asset.name.contains(&platform)
            })
            .ok_or_else(|| {
                CliError::InvalidArgs(format!(
                    "release {} of {repo} has no fvm-* asset for {platform}",
                    release.tag_name
                ))
            })?;
        let published = match release.asset(release::CHECKSUMS) {
            Some(sums) => release::checksum_for(&releases.text(sums).await?, &asset.name),
            None => None,
        };
        let expected = args.sha256.clone().or(published);
        let verified = expected.is_some();
        let digest = match expected {
            Some(sha256) => {
                releases.download(asset, &sha256, to).await?;
                sha256
            }
            None => fvm_assets::download(&asset.browser_download_url, None, to).await?,
        };
        return Ok((asset.name.clone(), digest, verified));
    }
    if source.starts_with("https://") {
        let digest = fvm_assets::download(source, args.sha256.as_deref(), to).await?;
        let name = source.rsplit('/').next().unwrap_or(source).to_owned();
        return Ok((name, digest, args.sha256.is_some()));
    }
    if source.contains("://") {
        return Err(CliError::InvalidArgs(
            "plugins download over https:// only".to_owned(),
        ));
    }
    let path = PathBuf::from(source);
    std::fs::copy(&path, to)?;
    let digest = fvm_assets::sha256_file(to)?;
    if let Some(expected) = &args.sha256
        && !expected.eq_ignore_ascii_case(&digest)
    {
        return Err(CliError::InvalidArgs(format!(
            "{source} has sha256 {digest}, not {expected}"
        )));
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    // A file of yours needs no published digest.
    Ok((name, digest, true))
}

/// `fvm-scan-x86_64-linux` or `fvm-scan.exe` → `scan`.
fn plugin_name(file: &str) -> Option<String> {
    let stem = file.strip_prefix(brand::PLUGIN_PREFIX)?;
    let stem = stem
        .strip_suffix(".exe")
        .or_else(|| stem.strip_suffix(".cmd"))
        .or_else(|| stem.strip_suffix(".bat"))
        .unwrap_or(stem);
    // A version and platform after the name: `scan-1.2.0-x86_64-linux`.
    let name: Vec<&str> = stem
        .split('-')
        .take_while(|part| {
            !part.starts_with(|c: char| c.is_ascii_digit()) && *part != std::env::consts::ARCH
        })
        .collect();
    let name = name.join("-");
    (!name.is_empty()).then_some(name)
}

fn list(json: bool) -> Result<ExitCode, CliError> {
    let mut views = Vec::new();
    if let Some(dir) = plugin::plugins_dir()
        && let Ok(entries) = std::fs::read_dir(&dir)
    {
        for entry in entries.filter_map(Result::ok) {
            let file = entry.file_name().to_string_lossy().into_owned();
            if file.starts_with('.') {
                continue;
            }
            if let Some(name) = plugin_name(&file) {
                views.push(PluginView {
                    name,
                    path: entry.path().display().to_string(),
                    source: "installed",
                });
            }
        }
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let file = entry.file_name().to_string_lossy().into_owned();
            let Some(name) = plugin_name(&file) else {
                continue;
            };
            if name == "agent" || views.iter().any(|view| view.name == name) {
                continue;
            }
            if plugin::locate(&name).is_some_and(|found| found == entry.path()) {
                views.push(PluginView {
                    name,
                    path: entry.path().display().to_string(),
                    source: "path",
                });
            }
        }
    }
    views.sort_by(|a, b| a.name.cmp(&b.name));
    if json {
        output::json(&views)?;
    } else if views.is_empty() {
        println!("no plugins; `fvm plugin install` adds one");
    } else {
        let rows: Vec<Vec<String>> = views
            .iter()
            .map(|view| vec![view.name.clone(), view.source.to_owned(), view.path.clone()])
            .collect();
        output::table(&["NAME", "FROM", "PATH"], &rows);
    }
    Ok(ExitCode::SUCCESS)
}

fn remove(name: &str) -> Result<ExitCode, CliError> {
    let program = plugin::program_name(name)
        .ok_or_else(|| CliError::InvalidArgs(format!("`{name}` is not a plugin name")))?;
    let dir = plugin::plugins_dir()
        .ok_or_else(|| CliError::InvalidArgs("no data directory".to_owned()))?;
    let removed = plugin::file_names(&program)
        .iter()
        .map(|file| dir.join(file))
        .filter(|path| path.is_file())
        .map(std::fs::remove_file)
        .collect::<Result<Vec<_>, _>>()?;
    if removed.is_empty() {
        return Err(CliError::InvalidArgs(format!(
            "no installed plugin `{name}`; ones on PATH are yours to remove"
        )));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_come_from_file_names() {
        assert_eq!(plugin_name("fvm-scan").as_deref(), Some("scan"));
        assert_eq!(plugin_name("fvm-scan.exe").as_deref(), Some("scan"));
        assert_eq!(
            plugin_name("fvm-port-scan-1.2.0-x86_64-linux").as_deref(),
            Some("port-scan")
        );
        assert_eq!(
            plugin_name("fvm-scan-x86_64-windows.exe").as_deref(),
            Some("scan")
        );
        assert_eq!(plugin_name("scan"), None);
    }
}
