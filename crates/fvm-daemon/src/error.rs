//! Daemon errors and their mapping to gRPC status codes.

use std::io;

use thiserror::Error;
use tonic::Status;

/// A daemon operation failed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DaemonError {
    /// No VM matches the reference.
    #[error("no VM matches `{0}`")]
    NotFound(String),
    /// The reference matches several VMs.
    #[error("`{0}` matches more than one VM; use more of the id")]
    Ambiguous(String),
    /// The name is in use.
    #[error("a VM named `{0}` already exists")]
    NameTaken(String),
    /// The name is not a valid VM name.
    #[error(transparent)]
    InvalidName(#[from] fvm_core::vm::InvalidName),
    /// The spec is inconsistent.
    #[error("{0}")]
    InvalidSpec(String),
    /// The VM's state does not allow the operation.
    #[error("VM `{name}` is {state}")]
    WrongState {
        /// VM name.
        name: String,
        /// Its current state.
        state: String,
    },
    /// The image does not exist locally.
    #[error("there is no local image named `{0}`")]
    UnknownImage(String),
    /// The VM did not come up.
    #[error("the VM did not boot: {0}")]
    Boot(String),
    /// Another daemon holds the lock.
    #[error("another daemon is already running")]
    AlreadyRunning,
    /// The host cannot do this yet.
    #[error("{0} is not supported on this host yet")]
    Unsupported(&'static str),
    /// A runtime asset or tool is missing.
    #[error("{0}")]
    Missing(String),
    /// Any other I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// A record could not be read or written.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// The API server failed.
    #[error(transparent)]
    Server(#[from] tonic::transport::Error),
}

impl From<DaemonError> for Status {
    fn from(err: DaemonError) -> Self {
        let message = err.to_string();
        match err {
            DaemonError::NotFound(_) | DaemonError::UnknownImage(_) => Self::not_found(message),
            DaemonError::NameTaken(_) => Self::already_exists(message),
            DaemonError::Ambiguous(_)
            | DaemonError::InvalidName(_)
            | DaemonError::InvalidSpec(_) => Self::invalid_argument(message),
            DaemonError::WrongState { .. } => Self::failed_precondition(message),
            DaemonError::Unsupported(_) => Self::unimplemented(message),
            DaemonError::Missing(_) => Self::failed_precondition(message),
            _ => Self::internal(message),
        }
    }
}
