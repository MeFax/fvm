//! Transports for the agent channel.
//!
//! - [`host`] connects the host to a guest agent and yields a gRPC channel.
//! - [`guest`] accepts the host's connections inside the guest.
//!
//! The gRPC layer above never sees which socket family carries it.

use std::io;

use thiserror::Error;

pub mod archive;
pub mod blocking;
pub mod host;
#[cfg(windows)]
pub mod hvsock;

#[cfg(target_os = "linux")]
pub mod guest;

/// Transport failure.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum TransportError {
    /// Nobody is listening yet: the VMM socket is missing or the guest port is
    /// closed. Worth retrying while the VM boots.
    #[error("the agent is not reachable yet")]
    NotReady(#[source] io::Error),
    /// The peer broke the handshake protocol.
    #[error("unexpected handshake reply from the VMM: {0}")]
    Handshake(String),
    /// The agent did not come up before the deadline.
    #[error("the agent did not answer within {0:?}")]
    Timeout(std::time::Duration),
    /// The endpoint kind is not supported on this host.
    #[error("this host cannot reach an agent endpoint of this kind")]
    Unsupported,
    /// The gRPC channel could not be established.
    #[error("cannot open the agent channel")]
    Channel(#[source] tonic::transport::Error),
    /// Any other I/O failure.
    #[error(transparent)]
    Io(io::Error),
}

impl TransportError {
    /// Whether retrying the connection may succeed.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::NotReady(_) | Self::Channel(_))
    }
}
