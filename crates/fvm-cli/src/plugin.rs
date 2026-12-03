//! External commands: `fvm NAME ARGS...` runs `fvm-NAME ARGS...`, from
//! fvm's own plugin folder (`fvm plugin install`) or `PATH`, the way git
//! and cargo do it. On Windows `fvm-NAME.exe`, `.cmd` or `.bat`.
//!
//! A plugin is any executable in any language. It drives fvm through the
//! CLI, with `--json` where it reads output, using the binary in `FVM_BIN`,
//! so it never links against fvm and keeps working across versions.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use fvm_core::brand;

use crate::error::CliError;

/// Runs the plugin named by the first argument. On Unix the plugin replaces
/// this process, so its exit status and signals are its own.
pub(crate) fn run(args: Vec<OsString>, json: bool, verbose: u8) -> Result<ExitCode, CliError> {
    let mut args = args.into_iter();
    let name = args.next().unwrap_or_default();
    let name = name.to_string_lossy().into_owned();
    let program = locate(&name).ok_or_else(|| CliError::UnknownCommand(name.clone()))?;

    let mut command = command_for(&program);
    command.args(args);
    if let Ok(exe) = std::env::current_exe() {
        command.env(brand::env_var("BIN"), exe);
    }
    if json {
        command.env(brand::env_var("JSON"), "1");
    }
    if verbose > 0 {
        command.env(brand::env_var("VERBOSE"), verbose.to_string());
    }
    launch(command, program)
}

/// The program for plugin `name`: an installed plugin first, then one on
/// `PATH`.
pub(crate) fn locate(name: &str) -> Option<PathBuf> {
    let candidates = file_names(&program_name(name)?);
    if let Some(dir) = plugins_dir() {
        let installed = candidates
            .iter()
            .map(|file| dir.join(file))
            .find(|path| path.is_file());
        if installed.is_some() {
            return installed;
        }
    }
    candidates
        .iter()
        .find_map(|file| fvm_core::host::find_program(file))
}

/// Where `fvm plugin install` puts plugins.
pub(crate) fn plugins_dir() -> Option<PathBuf> {
    fvm_core::paths::Paths::discover()
        .ok()
        .map(|paths| paths.data_dir().join("plugins"))
}

/// The file names a plugin program may have here.
pub(crate) fn file_names(program: &str) -> Vec<String> {
    if cfg!(windows) {
        ["exe", "cmd", "bat"]
            .iter()
            .map(|extension| format!("{program}.{extension}"))
            .collect()
    } else {
        vec![program.to_owned()]
    }
}

/// How to start `program`: batch files through `cmd`.
fn command_for(program: &std::path::Path) -> Command {
    let batch = program
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
    if batch {
        let mut command = Command::new("cmd");
        command.arg("/C").arg(program);
        command
    } else {
        Command::new(program)
    }
}

/// `fvm-NAME` for a plain lowercase word; nothing that could name a path.
pub(crate) fn program_name(name: &str) -> Option<String> {
    let valid = name
        .bytes()
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    let program = format!("{}{name}", brand::PLUGIN_PREFIX);
    // fvm's own helper programs share the prefix; they are not commands.
    (valid && program != brand::AGENT_NAME).then_some(program)
}

#[cfg(unix)]
fn launch(mut command: Command, program: PathBuf) -> Result<ExitCode, CliError> {
    use std::os::unix::process::CommandExt;
    // exec only returns on failure.
    let source = command.exec();
    Err(CliError::Plugin { program, source })
}

#[cfg(not(unix))]
fn launch(mut command: Command, program: PathBuf) -> Result<ExitCode, CliError> {
    let status = command
        .status()
        .map_err(|source| CliError::Plugin { program, source })?;
    let code = status.code().unwrap_or(1);
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_names_are_plain_words() {
        assert_eq!(program_name("hello").as_deref(), Some("fvm-hello"));
        assert_eq!(program_name("net-scan2").as_deref(), Some("fvm-net-scan2"));
        for name in ["", "../x", "a/b", "Upper", "-flag", "a b", "agent"] {
            assert!(program_name(name).is_none(), "`{name}` must not resolve");
        }
    }
}
