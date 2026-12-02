//! Keeps `nat` guests off internal networks.
//!
//! passt turns guest traffic into sockets of the calling user, so on its own
//! it lets a guest reach whatever the host can: other machines on the LAN,
//! services on the host's own addresses, cloud metadata at 169.254.169.254.
//! fvm closes that without root by supervising passt with a seccomp
//! user-notification filter: every system call that names a destination
//! (`connect`, and the `send*` calls that carry an address) waits while fvm
//! reads the address from passt's memory, then either continues or fails
//! with `ENETUNREACH`.
//!
//! Deciding on passt's system calls rather than on guest packets covers TCP,
//! UDP and ICMP alike, and the guest has no way around it: it never touches
//! the host's network stack except through passt.

pub(crate) use crate::policy::{EgressPolicy, SockAddr};

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod filter;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(crate) use filter::{Filter, Supervisor, probe};
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub(crate) use unsupported::{Filter, Supervisor, probe};

/// Where the filter cannot run, `nat` refuses to start rather than run open.
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod unsupported {
    use std::io;
    use std::process::Command;

    use super::EgressPolicy;

    #[derive(Debug)]
    pub(crate) struct Filter;

    #[derive(Debug)]
    pub(crate) struct Supervisor;

    pub(crate) fn probe() -> io::Result<()> {
        Filter::new().map(drop)
    }

    impl Filter {
        pub(crate) fn new() -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "egress filtering needs Linux on x86_64 or aarch64",
            ))
        }

        pub(crate) fn attach(&self, _command: &mut Command) {}

        pub(crate) fn supervise(
            self,
            _policy: EgressPolicy,
            _name: &str,
        ) -> io::Result<Supervisor> {
            Ok(Supervisor)
        }
    }
}
