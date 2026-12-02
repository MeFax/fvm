//! Generated gRPC code for fvm's APIs.
//!
//! Do not edit by hand: the source of truth is the `proto/` directory at the
//! repository root.

/// The guest agent API.
pub mod agent {
    /// Version 1 of the agent API.
    pub mod v1 {
        #![allow(missing_debug_implementations, unreachable_pub, clippy::all)]
        tonic::include_proto!("fvm.agent.v1");
    }
}

/// The daemon API.
pub mod daemon {
    /// Version 1 of the daemon API.
    pub mod v1 {
        #![allow(missing_debug_implementations, unreachable_pub, clippy::all)]
        tonic::include_proto!("fvm.daemon.v1");
    }
}

/// The Windows broker API: the privileged service that makes Host Compute
/// Service calls for unprivileged users.
pub mod broker {
    /// Version 1 of the broker API.
    pub mod v1 {
        #![allow(missing_debug_implementations, unreachable_pub, clippy::all)]
        tonic::include_proto!("fvm.broker.v1");
    }
}
