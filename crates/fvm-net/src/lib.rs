//! Host side of guest networking.
//!
//! The Linux backend is [passt](https://passt.top) in vhost-user mode: the
//! guest gets a real virtio-net device, and passt turns its traffic into
//! ordinary sockets of the calling user. No root, no TAP device, no bridge,
//! and passt sandboxes itself. Because the guest has a real interface, tools
//! that need one (ping, nmap's connect scans, VPN clients) work unchanged.

#![cfg(unix)]

mod egress;

use std::ffi::OsString;
use std::fs::File;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use fvm_core::network::{GuestAddressing, NetworkAttachment, NetworkMode, PortForward, Protocol};
use thiserror::Error;
use tokio::process::Child;
use tokio::time::{Instant, sleep};

/// File names inside the VM's state directory.
mod file {
    pub(super) const SOCKET: &str = "net.sock";
    pub(super) const LOG: &str = "passt.log";
}

/// How long passt may take to create its socket.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(2);
const STARTUP_POLL: Duration = Duration::from_millis(2);

/// The network a VM should get.
#[derive(Debug, Clone)]
pub struct NetworkSpec {
    /// What the guest may reach. Must not be [`NetworkMode::None`].
    pub mode: NetworkMode,
    /// Guest-side addressing.
    pub addressing: GuestAddressing,
    /// Host ports forwarded into the guest.
    pub forwards: Vec<PortForward>,
    /// Record the guest's traffic to this pcap file.
    pub capture: Option<PathBuf>,
    /// The VM's private directory, for the socket and log.
    pub state_dir: PathBuf,
}

/// Network backend failure.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum NetworkError {
    /// The spec asks for no network; there is nothing to start.
    #[error("network mode `none` needs no backend")]
    NothingToStart,
    /// passt could not be started.
    #[error("cannot start {program}")]
    Spawn {
        /// Program that failed to start.
        program: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// passt started but did not become ready.
    #[error("passt did not start: {log}")]
    Startup {
        /// Tail of passt's log.
        log: String,
    },
    /// The filter that keeps `nat` guests off internal networks could not
    /// be set up.
    #[error("cannot filter the guest's traffic")]
    Egress(#[source] std::io::Error),
    /// Any other I/O failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The passt binary.
#[derive(Debug, Clone)]
pub struct Passt {
    binary: PathBuf,
}

impl Passt {
    /// File name of the passt binary.
    pub const BINARY_NAME: &str = "passt";

    /// Finds passt among fvm's runtime assets first, then on `PATH`.
    pub fn locate(runtime_assets: &Path) -> Option<Self> {
        let bundled = runtime_assets.join(Self::BINARY_NAME);
        let binary = if bundled.is_file() {
            bundled
        } else {
            fvm_core::host::find_program(Self::BINARY_NAME)?
        };
        Some(Self { binary })
    }

    /// Starts passt for one VM and waits until its socket accepts the VMM.
    pub async fn start(&self, spec: &NetworkSpec) -> Result<PasstNetwork, NetworkError> {
        let socket = spec.state_dir.join(file::SOCKET);
        let log_path = spec.state_dir.join(file::LOG);
        tokio::fs::create_dir_all(&spec.state_dir).await?;
        let args = arguments(spec, &socket)?;
        tracing::debug!(binary = %self.binary.display(), ?args, "starting passt");

        let mut command = Command::new(&self.binary);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(File::create(&log_path)?));
        die_with_parent(&mut command);
        // In `nat`, passt runs under the egress filter from its first
        // instruction on.
        let filter = match spec.mode {
            NetworkMode::Nat => {
                let filter = egress::Filter::new().map_err(NetworkError::Egress)?;
                filter.attach(&mut command);
                Some(filter)
            }
            NetworkMode::Open | NetworkMode::None => None,
        };
        let mut command = tokio::process::Command::from(command);
        command.kill_on_drop(true);
        let mut child = command.spawn().map_err(|source| NetworkError::Spawn {
            program: self.binary.clone(),
            source,
        })?;
        let egress = match filter {
            Some(filter) => {
                let name = spec
                    .state_dir
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                let policy = egress::EgressPolicy::for_host();
                Some(
                    filter
                        .supervise(policy, &name)
                        .map_err(NetworkError::Egress)?,
                )
            }
            None => None,
        };

        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if is_socket(&socket).await {
                return Ok(PasstNetwork {
                    _child: child,
                    _egress: egress,
                    attachment: NetworkAttachment::VhostUser { socket },
                });
            }
            let exited = child.try_wait()?.is_some();
            if exited || Instant::now() >= deadline {
                let _ = child.start_kill();
                let log = tokio::fs::read_to_string(&log_path)
                    .await
                    .unwrap_or_default();
                return Err(NetworkError::Startup {
                    log: log.trim().to_owned(),
                });
            }
            sleep(STARTUP_POLL).await;
        }
    }
}

/// Checks that this host can run the filter that keeps `nat` guests off
/// internal networks, by starting `true` under it.
pub fn probe_egress_filter() -> std::io::Result<()> {
    egress::probe()
}

/// A running passt instance. Dropping it stops passt.
#[derive(Debug)]
pub struct PasstNetwork {
    _child: Child,
    /// Answers passt's filtered calls in `nat`; ends when passt does.
    _egress: Option<egress::Supervisor>,
    attachment: NetworkAttachment,
}

impl PasstNetwork {
    /// What the VMM attaches the guest's network device to.
    pub fn attachment(&self) -> &NetworkAttachment {
        &self.attachment
    }
}

fn arguments(spec: &NetworkSpec, socket: &Path) -> Result<Vec<OsString>, NetworkError> {
    let addressing = &spec.addressing;
    let mut args: Vec<OsString> = ["--foreground", "--quiet", "--vhost-user", "--socket"]
        .into_iter()
        .map(OsString::from)
        .collect();
    args.push(socket.into());
    for (flag, value) in [
        ("--address", addressing.address.to_string()),
        ("--netmask", addressing.prefix.to_string()),
        ("--gateway", addressing.gateway.to_string()),
        ("--dns-forward", addressing.dns.to_string()),
    ] {
        args.extend([flag.into(), value.into()]);
    }
    match spec.mode {
        NetworkMode::None => return Err(NetworkError::NothingToStart),
        // Without this, the gateway address would lead to the host's
        // loopback and expose every local service to the guest.
        NetworkMode::Nat => args.push("--no-map-gw".into()),
        NetworkMode::Open => {
            args.extend([
                "--map-host-loopback".into(),
                addressing.gateway.to_string().into(),
            ]);
        }
    }
    for forward in &spec.forwards {
        let flag = match forward.protocol {
            Protocol::Tcp => "--tcp-ports",
            Protocol::Udp => "--udp-ports",
        };
        args.extend([
            flag.into(),
            format!("{}:{}", forward.host, forward.guest).into(),
        ]);
    }
    if let Some(capture) = &spec.capture {
        args.extend(["--pcap".into(), capture.into()]);
    }
    Ok(args)
}

/// Makes passt die with the process that started it. See the same function
/// in the Cloud Hypervisor driver for the thread caveat.
#[cfg(target_os = "linux")]
fn die_with_parent(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: prctl(2) is async-signal-safe and touches no memory.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn die_with_parent(_command: &mut Command) {}

async fn is_socket(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|meta| meta.file_type().is_socket())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(mode: NetworkMode) -> NetworkSpec {
        NetworkSpec {
            mode,
            addressing: GuestAddressing::default(),
            forwards: vec![
                "8080:80".parse().expect("valid"),
                "5353:53/udp".parse().expect("valid"),
            ],
            capture: Some("/tmp/x.pcap".into()),
            state_dir: "/run/vm".into(),
        }
    }

    fn joined(mode: NetworkMode) -> String {
        arguments(&spec(mode), Path::new("/run/vm/net.sock"))
            .expect("valid")
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn nat_hides_the_host_loopback() {
        let args = joined(NetworkMode::Nat);
        assert!(args.contains("--vhost-user --socket /run/vm/net.sock"));
        assert!(args.contains("--address 10.0.2.15 --netmask 24 --gateway 10.0.2.2"));
        assert!(args.contains("--no-map-gw"));
        assert!(!args.contains("--map-host-loopback"));
    }

    #[test]
    fn open_maps_the_gateway_to_the_host() {
        let args = joined(NetworkMode::Open);
        assert!(args.contains("--map-host-loopback 10.0.2.2"));
        assert!(!args.contains("--no-map-gw"));
    }

    #[test]
    fn forwards_and_capture_are_passed_on() {
        let args = joined(NetworkMode::Nat);
        assert!(args.contains("--tcp-ports 8080:80"));
        assert!(args.contains("--udp-ports 5353:53"));
        assert!(args.contains("--pcap /tmp/x.pcap"));
    }

    #[test]
    fn mode_none_has_no_backend() {
        assert!(arguments(&spec(NetworkMode::None), Path::new("/x")).is_err());
    }
}
