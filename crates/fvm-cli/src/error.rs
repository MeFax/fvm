//! Errors the CLI reports, with hints, and their exit codes.

use std::io;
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

#[derive(Debug, Error, Diagnostic)]
pub(crate) enum CliError {
    #[error("cannot start the async runtime")]
    Runtime(#[source] io::Error),

    #[error(transparent)]
    Paths(#[from] fvm_core::paths::NoDataDir),

    #[error("runtime assets are missing: {missing}")]
    #[diagnostic(help("build them with `cargo xtask setup` in the fvm repository"))]
    MissingAssets { missing: String },

    #[error("there is no local image named `{name}`")]
    #[diagnostic(help("{hint}"))]
    UnknownImage { name: String, hint: String },

    #[error("{0} is not supported on this host yet")]
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Unsupported(&'static str),

    #[error("{0}")]
    InvalidArgs(String),

    #[error("passt is not installed; fvm needs it for guest networking")]
    #[diagnostic(help(
        "install it with your package manager (apt/dnf/pacman install passt), or use --net none"
    ))]
    PasstMissing,

    #[cfg(target_os = "linux")]
    #[error("cannot start the guest network")]
    Network(#[from] fvm_net::NetworkError),

    #[error("invalid kernel command line")]
    Cmdline(#[from] fvm_core::cmdline::InvalidParam),

    #[error("cannot start the VM")]
    Driver(#[from] fvm_core::driver::DriverError),

    #[error("the VM stopped before its agent came up")]
    #[diagnostic(help("{logs}"))]
    BootFailed { logs: String },

    #[error("the agent did not come up within {seconds}s")]
    #[diagnostic(help("{logs}"))]
    AgentTimeout { seconds: u64, logs: String },

    #[error("cannot reach the agent in the VM")]
    Transport(#[from] fvm_transport::TransportError),

    #[error("the agent speaks protocol v{agent}, this fvm speaks v{host}")]
    #[diagnostic(help("rebuild the initramfs with `cargo xtask initramfs`"))]
    ProtocolMismatch { agent: u32, host: u32 },

    #[error("the agent failed to {action}: {message}")]
    Agent {
        action: &'static str,
        code: tonic::Code,
        message: String,
    },

    #[error("the agent closed the session without reporting an exit status")]
    AgentHungUp,

    #[error("invalid environment variable `{0}`")]
    #[diagnostic(help("use KEY=VALUE, or KEY to copy the variable from this shell"))]
    InvalidEnv(String),

    #[error("terminal error")]
    Terminal(#[source] io::Error),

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
            _ => EXIT_FVM_FAILED,
        };
        ExitCode::from(code)
    }
}
