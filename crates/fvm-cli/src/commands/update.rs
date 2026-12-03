//! `fvm update`: replace this fvm with a newer release.
//!
//! The release's binary for this platform is downloaded next to the running
//! one, checked against the release's `SHA256SUMS`, run once to confirm it
//! works here, and then moved over the old one. On Windows the running
//! executable cannot be overwritten, only renamed: it moves aside to
//! `fvm.exe.old` (removed by the next update) and the service's copy is
//! updated through `fvm service install`, which asks for administrator
//! rights. Finally the new fvm runs `setup`, for assets a new release may
//! pin.
//!
//! The daemon keeps running the old build until it is idle; the next command
//! replaces it then.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use fvm_assets::release::{self, Release, Releases};
use fvm_core::brand;
use fvm_core::paths::Paths;
use fvm_proto::daemon::v1::HelloRequest;
use serde::Serialize;

use crate::cli::UpdateArgs;
use crate::client;
use crate::error::CliError;
use crate::output;

const CURRENT: &str = env!("CARGO_PKG_VERSION");

#[derive(Serialize)]
struct UpdateView {
    current: &'static str,
    latest: String,
    /// Whether `latest` is newer than `current`.
    available: bool,
    /// Whether this run installed it.
    updated: bool,
}

pub(crate) async fn update(args: UpdateArgs, json: bool) -> Result<ExitCode, CliError> {
    let releases = Releases::new(
        brand::REPOSITORY,
        std::env::var(brand::env_var("UPDATE_URL")).ok(),
    )?;
    let release = match &args.version {
        Some(version) => releases.tagged(version).await?,
        None => releases.latest().await?,
    };
    let latest = release.version().to_owned();
    let available = release::is_newer(&latest, CURRENT);
    let mut view = UpdateView {
        current: CURRENT,
        latest: latest.clone(),
        available,
        updated: false,
    };

    // An explicit version is installed even when older: that is a rollback.
    let wanted = available || args.force || (args.version.is_some() && latest != CURRENT);
    if args.check || !wanted {
        if json {
            output::json(&view)?;
        } else if available {
            println!("fvm {latest} is available (this is {CURRENT}); run `fvm update`");
        } else {
            println!("fvm {CURRENT} is up to date");
        }
        return Ok(ExitCode::SUCCESS);
    }

    let exe = current_exe()?;
    if !json {
        eprintln!("downloading fvm {latest}");
    }
    let staged = download(&releases, &release, &exe).await?;
    if let Err(err) = confirm_version(&staged, &latest) {
        let _ = std::fs::remove_file(&staged);
        return Err(err);
    }
    replace(&staged, &exe)?;
    view.updated = true;
    if !json {
        println!("updated fvm {CURRENT} -> {latest} ({})", exe.display());
    }

    #[cfg(windows)]
    update_service(&exe, json)?;
    run_setup(&exe, json);
    report_daemon(json).await;

    if json {
        output::json(&view)?;
    }
    Ok(ExitCode::SUCCESS)
}

/// The executable to replace, with links resolved, so the file that is
/// replaced is the one that runs.
fn current_exe() -> Result<PathBuf, CliError> {
    let exe = std::env::current_exe()?;
    // Windows reports the file that runs already; canonicalizing would only
    // add the verbatim `\\?\` prefix.
    if cfg!(windows) {
        return Ok(exe);
    }
    Ok(std::fs::canonicalize(&exe).unwrap_or(exe))
}

/// Downloads this platform's binary of `release` into the directory of
/// `exe` (renames only stay atomic on one file system) and checks it.
async fn download(releases: &Releases, release: &Release, exe: &Path) -> Result<PathBuf, CliError> {
    let name = release::binary_name(brand::NAME, release.version());
    let missing = |what: &str| {
        CliError::Update(format!(
            "release {} has no {what}; it may still be uploading",
            release.tag_name
        ))
    };
    let binary = release
        .asset(&name)
        .ok_or_else(|| missing(&format!("build for this platform ({name})")))?;
    let sums = release
        .asset(release::CHECKSUMS)
        .ok_or_else(|| missing(release::CHECKSUMS))?;
    let sha256 = release::checksum_for(&releases.text(sums).await?, &name)
        .ok_or_else(|| missing(&format!("checksum for {name}")))?;

    let dir = exe
        .parent()
        .ok_or_else(|| CliError::Update(format!("{} has no directory", exe.display())))?;
    let staged = dir.join(format!(".{}-update-{}", brand::NAME, std::process::id()));
    if let Err(err) = releases.download(binary, &sha256, &staged).await {
        let _ = std::fs::remove_file(&staged);
        return Err(match err {
            fvm_assets::AssetError::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied => {
                CliError::Update(format!(
                    "cannot write to {}; update with the account that installed fvm there",
                    dir.display()
                ))
            }
            other => other.into(),
        });
    }
    make_executable(&staged)?;
    Ok(staged)
}

/// Runs the new binary once: it must start on this host and be the version
/// the release says.
fn confirm_version(binary: &Path, expected: &str) -> Result<(), CliError> {
    let output = Command::new(binary)
        .args(["version", "--json"])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| CliError::Update(format!("the downloaded fvm does not start: {err}")))?;
    let reported = serde_json::from_slice::<serde_json::Value>(&output.stdout)
        .ok()
        .and_then(|value| value["version"].as_str().map(str::to_owned));
    match reported {
        Some(version) if version == expected => Ok(()),
        Some(version) => Err(CliError::Update(format!(
            "the downloaded fvm says it is {version}, not {expected}"
        ))),
        None => Err(CliError::Update(
            "the downloaded fvm does not report its version".to_owned(),
        )),
    }
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), CliError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<(), CliError> {
    Ok(())
}

/// Moves `staged` over `exe`.
#[cfg(unix)]
fn replace(staged: &Path, exe: &Path) -> Result<(), CliError> {
    // A rename replaces the directory entry; processes running the old
    // binary keep their copy.
    std::fs::rename(staged, exe)?;
    Ok(())
}

/// Moves `staged` over `exe`. A running executable cannot be overwritten or
/// deleted on Windows, but it can be renamed.
#[cfg(windows)]
fn replace(staged: &Path, exe: &Path) -> Result<(), CliError> {
    let aside = old_copy(exe);
    // Left by the previous update; gone unless something still runs it.
    let _ = std::fs::remove_file(&aside);
    let aside = if aside.exists() {
        exe.with_extension(format!("exe.{}.old", std::process::id()))
    } else {
        aside
    };
    std::fs::rename(exe, &aside)?;
    if let Err(err) = std::fs::rename(staged, exe) {
        // Put the old one back rather than leave no fvm at all.
        let _ = std::fs::rename(&aside, exe);
        let _ = std::fs::remove_file(staged);
        return Err(err.into());
    }
    Ok(())
}

/// Where the replaced executable goes until it can be deleted.
#[cfg(windows)]
pub(crate) fn old_copy(exe: &Path) -> PathBuf {
    exe.with_extension("exe.old")
}

/// Updates the service's copy of fvm when the service is installed and runs
/// something else. Installing asks for administrator rights.
#[cfg(windows)]
fn update_service(exe: &Path, json: bool) -> Result<(), CliError> {
    let Some(installed) = super::service::installed_copy() else {
        return Ok(());
    };
    let same = match (
        fvm_assets::sha256_file(&installed),
        fvm_assets::sha256_file(exe),
    ) {
        (Ok(installed), Ok(new)) => installed == new,
        _ => false,
    };
    if same {
        return Ok(());
    }
    if !json {
        eprintln!("updating the fvm service; Windows asks for administrator rights");
    }
    let status = Command::new(exe)
        .args(["service", "install"])
        .stdin(Stdio::null())
        .stdout(if json {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .status()?;
    if !status.success() {
        return Err(CliError::Update(
            "fvm is updated, but the service still runs the old version; \
             run `fvm service install` to update it"
                .to_owned(),
        ));
    }
    Ok(())
}

/// Lets the new fvm fetch what its release pins (kernel, VMM, gvproxy) and
/// install its agent. Failure is not fatal: `fvm setup` can be run later.
fn run_setup(exe: &Path, json: bool) {
    let ok = Command::new(exe)
        .args(["setup", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !ok && !json {
        eprintln!("the new fvm's setup did not finish; run `fvm setup` to see why");
    }
}

/// The daemon keeps running the old build while VMs run; say so.
async fn report_daemon(json: bool) {
    let Ok(paths) = Paths::discover() else {
        return;
    };
    let Some(mut daemon) = client::running_daemon(&paths).await else {
        return;
    };
    let running = daemon
        .hello(HelloRequest {
            api_version: fvm_daemon::API_VERSION,
            client_version: CURRENT.to_owned(),
        })
        .await
        .map(|hello| hello.into_inner().running_vms)
        .unwrap_or(0);
    if running > 0 && !json {
        eprintln!(
            "the daemon keeps the old version while its {running} VM(s) run; \
             `fvm daemon stop` (which stops them) switches it now"
        );
    }
}
