//! fvm-agent: the guest half of fvm.
//!
//! Started by the kernel as PID 1 from the initramfs, it:
//!
//! 1. mounts the basics and switches into the image's root file system
//!    ([`init`]);
//! 2. forks the gRPC server that the host talks to over vsock ([`server`]);
//! 3. stays behind as a minimal init that reaps orphans and powers the VM off
//!    when asked or when the server dies.
//!
//! Run as any other PID it skips straight to the server, which is handy when
//! debugging inside an existing guest.

#[cfg(target_os = "linux")]
mod account;
#[cfg(target_os = "linux")]
mod activity;
#[cfg(target_os = "linux")]
mod boot;
#[cfg(target_os = "linux")]
mod capture;
#[cfg(target_os = "linux")]
mod dhcp;
#[cfg(target_os = "linux")]
mod exec;
#[cfg(target_os = "linux")]
mod files;
#[cfg(target_os = "linux")]
mod init;
#[cfg(target_os = "linux")]
mod net;
#[cfg(target_os = "linux")]
mod people;
#[cfg(target_os = "linux")]
mod pty;
#[cfg(target_os = "linux")]
mod server;
#[cfg(target_os = "linux")]
mod shares;
#[cfg(target_os = "linux")]
mod snapshot;
#[cfg(target_os = "linux")]
mod tap;
#[cfg(target_os = "linux")]
mod tunnel;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    if std::process::id() == 1 {
        init::run()
    } else {
        server::run()
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("{} only runs inside Linux guests", env!("CARGO_BIN_NAME"));
    std::process::ExitCode::FAILURE
}
