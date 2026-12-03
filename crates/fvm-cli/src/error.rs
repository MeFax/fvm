//! Errors the CLI reports, with hints, and their exit codes.

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use miette::Diagnostic;
use thiserror::Error;

/// Exit code for failures of fvm itself, as opposed to the guest command.
/// Same convention as `docker run`.
const EXIT_FVM_FAILED: u8 = 125;
/// The command exists in the VM but cannot be executed.
const EXIT_CANNOT_EXECUTE: u8 = 126;
/// The command does not exist in the VM.
const EXIT_NOT_FOUND: u8 = 127;
/// The command line itself is wrong; the same code clap uses.
const EXIT_USAGE: u8 = 2;

#[derive(Debug, Error, Diagnostic)]
pub(crate) enum CliError {
    #[error("cannot start the async runtime")]
    Runtime(#[source] io::Error),

    #[error(transparent)]
    Paths(#[from] fvm_core::paths::NoDataDir),

    #[error("{0}")]
    InvalidArgs(String),

    #[error("the fvm daemon did not start")]
    #[diagnostic(help("see its log: {}", log.display()))]
    DaemonUnavailable { log: PathBuf },

    #[error("the daemon speaks API v{daemon}, this fvm speaks v{cli}")]
    #[diagnostic(help("restart it with `fvm daemon stop`; the next command starts the new one"))]
    DaemonVersion { daemon: u32, cli: u32 },

    #[error("cannot {action}: {message}")]
    Daemon {
        action: &'static str,
        code: tonic::Code,
        message: String,
    },

    #[error("the daemon failed")]
    DaemonRun(#[from] fvm_daemon::DaemonError),

    #[error("VM `{0}` is not running")]
    #[diagnostic(help("start it with `fvm start {0}`"))]
    NotRunning(String),

    #[error("cannot reach the agent in the VM")]
    Transport(#[from] fvm_transport::TransportError),

    #[error("the agent failed to {action}: {message}")]
    Agent {
        action: &'static str,
        code: tonic::Code,
        message: String,
    },

    #[error("the agent in this VM does not support `{0}`")]
    #[diagnostic(help(
        "it predates this fvm; restart the VM with `fvm stop` and `fvm start` to update it"
    ))]
    AgentLacks(&'static str),

    #[error("the agent closed the session without reporting an exit status")]
    AgentHungUp,

    #[error("unknown command `{0}`")]
    #[diagnostic(help(
        "see `fvm --help`; an external command `fvm {0}` needs a program named `fvm-{0}` on PATH"
    ))]
    UnknownCommand(String),

    #[error("cannot run {}", program.display())]
    Plugin {
        program: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("invalid environment variable `{0}`")]
    #[diagnostic(help("use KEY=VALUE, or KEY to copy the variable from this shell"))]
    InvalidEnv(String),

    #[error("terminal error")]
    Terminal(#[source] io::Error),

    #[cfg(windows)]
    #[error("fvm service: {0}")]
    Service(String),

    #[error("update failed: {0}")]
    #[diagnostic(help("the installed fvm is unchanged unless the message says otherwise"))]
    Update(String),

    #[error(transparent)]
    Image(#[from] fvm_image::ImageError),

    #[error(transparent)]
    Asset(#[from] fvm_assets::AssetError),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Io(#[from] io::Error),
}

impl CliError {
    /// Wraps a failed agent call.
    pub(crate) fn agent(action: &'static str) -> impl FnOnce(tonic::Status) -> Self {
        move |status| Self::Agent {
            action,
            code: status.code(),
            message: status.message().to_owned(),
        }
    }

    /// Wraps a failed daemon call.
    pub(crate) fn daemon(action: &'static str) -> impl FnOnce(tonic::Status) -> Self {
        move |status| Self::Daemon {
            action,
            code: status.code(),
            message: status.message().to_owned(),
        }
    }

    /// Process exit code for this error.
    pub(crate) fn exit_code(&self) -> ExitCode {
        let code = match self {
            Self::Agent {
                code: tonic::Code::NotFound,
                ..
            } => EXIT_NOT_FOUND,
            Self::Agent {
                code: tonic::Code::PermissionDenied,
                ..
            } => EXIT_CANNOT_EXECUTE,
            Self::UnknownCommand(_) => EXIT_USAGE,
            _ => EXIT_FVM_FAILED,
        };
        ExitCode::from(code)
    }
}
