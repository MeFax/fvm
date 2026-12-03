//! Hooks: programs in `hooks/` under the data directory that run when
//! something happens to a VM, like git's hooks.
//!
//! A hook is named after the event it wants (`running`, `stopped`, ...) or
//! `any`. On Linux it is any executable file of that name; on Windows a
//! `.exe`, `.cmd`, `.bat` or `.ps1` with that stem. Each runs with
//! `FVM_EVENT`, `FVM_VM`, `FVM_VM_ID` and `FVM_DETAIL` set, has a minute to
//! finish, and its output goes to the daemon's log. Hooks run after the
//! fact and cannot stop anything.

use std::path::{Path, PathBuf};
use std::time::Duration;

use fvm_proto::daemon::v1 as api;
use tokio::process::Command;

/// How long a hook may run.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Runs, in the background, every hook that wants `event`.
pub(crate) fn run(dir: &Path, event: &api::Event) {
    for program in matching(dir, &event.kind) {
        let event = event.clone();
        tokio::spawn(async move {
            let Some(mut command) = command_for(&program) else {
                return;
            };
            command
                .env("FVM_EVENT", &event.kind)
                .env("FVM_VM", &event.vm_name)
                .env("FVM_VM_ID", &event.vm_id)
                .env("FVM_DETAIL", &event.detail)
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true);
            let name = program.display().to_string();
            match tokio::time::timeout(TIMEOUT, command.output()).await {
                Ok(Ok(output)) => {
                    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned()
                        + String::from_utf8_lossy(&output.stderr).trim();
                    tracing::info!(hook = %name, event = %event.kind, status = ?output.status.code(), output = %text, "hook ran");
                }
                Ok(Err(err)) => tracing::warn!(hook = %name, %err, "hook did not start"),
                Err(_) => tracing::warn!(hook = %name, "hook ran past its minute and was stopped"),
            }
        });
    }
}

/// The hooks in `dir` for `kind`, in name order.
fn matching(dir: &Path, kind: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut programs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            let stem = if cfg!(windows) {
                path.file_stem()
            } else {
                path.file_name()
            };
            stem.and_then(|stem| stem.to_str())
                .is_some_and(|stem| stem == kind || stem == "any")
        })
        .collect();
    programs.sort();
    programs
}

/// How to start `program`, or `None` when it is not something to run.
#[cfg(unix)]
fn command_for(program: &Path) -> Option<Command> {
    use std::os::unix::fs::PermissionsExt;
    let executable =
        std::fs::metadata(program).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0);
    executable.then(|| Command::new(program))
}

/// How to start `program`, or `None` when it is not something to run.
#[cfg(windows)]
fn command_for(program: &Path) -> Option<Command> {
    let extension = program
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("exe") => Some(Command::new(program)),
        Some("cmd" | "bat") => {
            let mut command = Command::new("cmd");
            command.arg("/C").arg(program);
            Some(command)
        }
        Some("ps1") => {
            let mut command = Command::new("powershell");
            command
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(program);
            Some(command)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_match_their_event_or_any() {
        let dir = std::env::temp_dir().join(format!("fvm-hooks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let names = if cfg!(windows) {
            ["running.cmd", "any.ps1", "stopped.cmd"]
        } else {
            ["running", "any", "stopped"]
        };
        for name in names {
            std::fs::write(dir.join(name), "").expect("hook");
        }
        let found: Vec<String> = matching(&dir, "running")
            .iter()
            .filter_map(|path| path.file_name()?.to_str().map(str::to_owned))
            .collect();
        assert_eq!(found, [names[1], names[0]]);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
