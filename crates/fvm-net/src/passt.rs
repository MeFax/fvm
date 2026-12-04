//! passt in vhost-user mode, the Linux backend.

use std::ffi::OsString;
use std::fs::File;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use fvm_core::driver::AgentEndpoint;
use fvm_core::network::{GuestAddressing, NetworkAttachment, NetworkMode, Protocol};
use tokio::process::Child;
use tokio::time::{Instant, sleep};

use crate::{NetworkError, NetworkSpec, egress};

/// File names inside the VM's state directory.
mod file {
    pub(super) const SOCKET: &str = "net.sock";
    pub(super) const LOG: &str = "passt.log";
}

/// How long passt may take to create its socket.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(2);
const STARTUP_POLL: Duration = Duration::from_millis(2);

/// The passt binary.
#[derive(Debug, Clone)]
pub struct Passt {
    binary: PathBuf,
    /// Whether it serves vhost-user, which Cloud Hypervisor needs; passt
    /// releases before late 2024 (Ubuntu 24.04's) do not.
    vhost_user: bool,
}

impl Passt {
    /// File name of the passt binary.
    pub const BINARY_NAME: &str = "passt";

    /// Finds passt among fvm's runtime assets first, then on `PATH`,
    /// preferring one that serves vhost-user.
    pub fn locate(runtime_assets: &Path) -> Option<Self> {
        let bundled = runtime_assets.join(Self::BINARY_NAME);
        let candidates: Vec<PathBuf> = [
            bundled.is_file().then_some(bundled),
            fvm_core::host::find_program(Self::BINARY_NAME),
        ]
        .into_iter()
        .flatten()
        .collect();
        candidates
            .iter()
            .find(|binary| serves_vhost_user(binary))
            .map(|binary| Self {
                binary: binary.clone(),
                vhost_user: true,
            })
            .or_else(|| {
                candidates.first().map(|binary| Self {
                    binary: binary.clone(),
                    vhost_user: false,
                })
            })
    }

    /// The binary in use.
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    /// Whether it serves vhost-user; without it no VM gets a network.
    pub fn serves_vhost_user(&self) -> bool {
        self.vhost_user
    }

    /// The addresses the guest uses: QEMU user mode's, which passt serves.
    pub fn addressing(&self) -> GuestAddressing {
        GuestAddressing::default()
    }

    /// Starts passt for one VM and waits until its socket accepts the VMM.
    pub async fn start(&self, spec: &NetworkSpec) -> Result<crate::Network, NetworkError> {
        if !self.vhost_user {
            return Err(NetworkError::Startup {
                log: format!(
                    "{} is too old: it lacks --vhost-user, added in passt 2024_11; \
                     `fvm doctor` says how to get a newer one",
                    self.binary.display()
                ),
            });
        }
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
            NetworkMode::Open | NetworkMode::None | NetworkMode::Bridge => None,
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
                return Ok(crate::Network::Passt(PasstNetwork {
                    child,
                    _egress: egress,
                    attachment: NetworkAttachment::VhostUser { socket },
                }));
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

/// Whether the passt at `binary` has `--vhost-user`.
fn serves_vhost_user(binary: &Path) -> bool {
    Command::new(binary)
        .arg("--help")
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|output| {
            let text = [output.stdout, output.stderr].concat();
            String::from_utf8_lossy(&text).contains("--vhost-user")
        })
}

/// Checks that this host can run the filter that keeps `nat` guests off
/// internal networks, by starting `true` under it.
pub fn probe_egress_filter() -> std::io::Result<()> {
    egress::probe()
}

/// A running passt instance. Dropping it stops passt.
#[derive(Debug)]
pub struct PasstNetwork {
    child: Child,
    /// Answers passt's filtered calls in `nat`; ends when passt does.
    _egress: Option<egress::Supervisor>,
    attachment: NetworkAttachment,
}

impl PasstNetwork {
    /// What the VMM attaches the guest's network device to.
    pub fn attachment(&self) -> Option<&NetworkAttachment> {
        Some(&self.attachment)
    }

    /// passt carries the frames itself: no live copies on the host. Its
    /// own pcap (`NetworkSpec::capture`) is set when it starts.
    pub fn taps(&self) -> Option<crate::Taps> {
        None
    }

    /// Resolves when passt exits. The VMM does not reconnect to a new one.
    pub async fn exited(&mut self) {
        let status = self.child.wait().await;
        tracing::warn!(?status, "passt exited");
    }

    /// Nothing to do once the guest is up: its virtio-net device is
    /// already connected.
    pub async fn attach_guest(&mut self, _agent: &AgentEndpoint) -> Result<(), NetworkError> {
        Ok(())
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
        NetworkMode::Bridge => {
            return Err(NetworkError::Bridge(
                "bridge mode uses a TAP device, not passt".to_owned(),
            ));
        }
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
