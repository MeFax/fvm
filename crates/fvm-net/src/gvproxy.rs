//! gvproxy, the Windows backend.
//!
//! Each VM gets its own gvproxy, talking the "stdio" protocol (16-bit
//! little-endian length, then the frame) on its standard input and output.
//! The guest's agent speaks the same framing on a Hyper-V socket; fvm sits
//! between the two and drops what the guest may not send.

use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use fvm_core::agent::NET_VSOCK_PORT;
use fvm_core::driver::AgentEndpoint;
use fvm_core::network::{GuestAddressing, NetworkAttachment, NetworkMode, Protocol};
use fvm_windows::job::KillOnClose;
use fvm_windows::socket::Socket;

use crate::frames::FrameFilter;
use crate::policy::EgressPolicy;
use crate::{NetworkError, NetworkSpec};

mod file {
    pub(super) const CONFIG: &str = "gvproxy.yaml";
    pub(super) const LOG: &str = "gvproxy.log";
}

/// Where the host's loopback appears to an `open` guest.
const HOST_ADDRESS: &str = "10.0.2.254";
/// Largest frame the 16-bit length can describe.
const MAX_FRAME: usize = u16::MAX as usize;
/// How long the agent may take to accept the frame connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Keep Windows from showing a console window for gvproxy.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The gvproxy binary.
#[derive(Debug, Clone)]
pub struct GvProxy {
    binary: PathBuf,
}

impl GvProxy {
    /// File name of the gvproxy binary among fvm's runtime assets.
    pub const BINARY_NAME: &str = "gvproxy.exe";

    /// Finds gvproxy among fvm's runtime assets first, then on `PATH`.
    pub fn locate(runtime_assets: &Path) -> Option<Self> {
        let bundled = runtime_assets.join(Self::BINARY_NAME);
        let binary = if bundled.is_file() {
            bundled
        } else {
            fvm_core::host::find_program(Self::BINARY_NAME)?
        };
        Some(Self { binary })
    }

    /// The addresses the guest uses. gvproxy answers DNS on its gateway
    /// only, so the gateway is the resolver too.
    pub fn addressing(&self) -> GuestAddressing {
        let default = GuestAddressing::default();
        GuestAddressing {
            dns: default.gateway,
            ..default
        }
    }

    /// Starts gvproxy for one VM. The guest is connected once its agent
    /// runs, with [`GvProxyNetwork::attach_guest`].
    pub async fn start(&self, spec: &NetworkSpec) -> Result<GvProxyNetwork, NetworkError> {
        if spec.mode == NetworkMode::None {
            return Err(NetworkError::NothingToStart);
        }
        std::fs::create_dir_all(&spec.state_dir)?;
        let config = spec.state_dir.join(file::CONFIG);
        let log = spec.state_dir.join(file::LOG);
        std::fs::write(&config, config_yaml(spec))?;

        let mut command = Command::new(&self.binary);
        command
            .arg("-config")
            .arg(&config)
            .args(["-listen-stdio", "accept", "-log-file"])
            .arg(&log)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(capture) = &spec.capture {
            command.arg("-pcap").arg(capture);
        }
        std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
        let mut child = command.spawn().map_err(|source| NetworkError::Spawn {
            program: self.binary.clone(),
            source,
        })?;
        // gvproxy dies with the daemon, whatever way the daemon ends.
        if let Some(job) = children() {
            let _ = job.assign(&child);
        }
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            return Err(NetworkError::Io(io::Error::other("gvproxy has no pipes")));
        };
        let gateway = spec.addressing.gateway;
        Ok(GvProxyNetwork {
            child,
            pipes: Some((stdin, stdout)),
            filter: FrameFilter::new(spec.mode, gateway, EgressPolicy::for_host()),
            log,
        })
    }
}

/// The job holding every gvproxy this process starts.
fn children() -> Option<&'static KillOnClose> {
    static JOB: OnceLock<Option<KillOnClose>> = OnceLock::new();
    JOB.get_or_init(|| KillOnClose::new().ok()).as_ref()
}

/// gvproxy's configuration: the same addressing as passt gives guests on
/// Linux, and the published ports, on the host's loopback.
fn config_yaml(spec: &NetworkSpec) -> String {
    let addressing = &spec.addressing;
    let mut yaml = format!(
        "stack:\n  mtu: 1500\n  subnet: {network}/{prefix}\n  gatewayIP: {gateway}\n  deviceIP: {device}\n  hostIP: {HOST_ADDRESS}\n",
        network = network_address(addressing),
        prefix = addressing.prefix,
        gateway = addressing.gateway,
        device = addressing.address,
    );
    // `nat` guests never reach the host address (the frame filter drops
    // it); `open` ones find the host's loopback there, as with passt.
    yaml.push_str(&format!(
        "  nat:\n    \"{HOST_ADDRESS}\": \"127.0.0.1\"\n  gatewayVirtualIPs:\n    - \"{HOST_ADDRESS}\"\n"
    ));
    if spec.forwards.is_empty() {
        yaml.push_str("  forwards: {}\n");
    } else {
        yaml.push_str("  forwards:\n");
        for forward in &spec.forwards {
            let prefix = match forward.protocol {
                Protocol::Tcp => "",
                Protocol::Udp => "udp:",
            };
            yaml.push_str(&format!(
                "    \"{prefix}127.0.0.1:{}\": \"{}:{}\"\n",
                forward.host, addressing.address, forward.guest
            ));
        }
    }
    yaml
}

fn network_address(addressing: &GuestAddressing) -> std::net::Ipv4Addr {
    let mask = u32::MAX
        .checked_shl(32 - u32::from(addressing.prefix))
        .unwrap_or(0);
    std::net::Ipv4Addr::from(u32::from(addressing.address) & mask)
}

/// A running gvproxy. Dropping it stops gvproxy and the relay.
#[derive(Debug)]
pub struct GvProxyNetwork {
    child: Child,
    /// gvproxy's input and output, until the guest is attached.
    pipes: Option<(ChildStdin, ChildStdout)>,
    filter: FrameFilter,
    log: PathBuf,
}

impl GvProxyNetwork {
    /// Hyper-V VMs have no network device for it: always `None`.
    pub fn attachment(&self) -> Option<&NetworkAttachment> {
        None
    }

    /// Connects the guest's frame port to gvproxy, through the filter.
    pub async fn attach_guest(&mut self, agent: &AgentEndpoint) -> Result<(), NetworkError> {
        let AgentEndpoint::HvSocket { vm_id, .. } = agent else {
            return Err(NetworkError::Io(io::Error::other(
                "gvproxy serves Hyper-V VMs only",
            )));
        };
        let Some((to_proxy, from_proxy)) = self.pipes.take() else {
            return Ok(());
        };
        if let Ok(Some(status)) = self.child.try_wait() {
            let log = std::fs::read_to_string(&self.log).unwrap_or_default();
            return Err(NetworkError::Startup {
                log: format!("gvproxy exited ({status}): {}", log.trim()),
            });
        }
        let vm_id = vm_id.clone();
        let guest = tokio::task::spawn_blocking(move || {
            Socket::connect_vsock(&vm_id, NET_VSOCK_PORT, CONNECT_TIMEOUT)
        })
        .await
        .map_err(|err| NetworkError::Io(io::Error::other(err)))??;
        relay(guest, to_proxy, from_proxy, self.filter.clone());
        Ok(())
    }
}

impl Drop for GvProxyNetwork {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Moves frames between the guest and gvproxy on two threads. Guest frames
/// pass the filter; gvproxy's frames go to the guest unchanged.
fn relay(guest: Socket, to_proxy: ChildStdin, from_proxy: ChildStdout, filter: FrameFilter) {
    let guest = std::sync::Arc::new(guest);
    let outbound = std::sync::Arc::clone(&guest);
    std::thread::spawn(move || {
        let mut reader = BufReader::new(&*outbound);
        let mut writer = BufWriter::new(to_proxy);
        let mut frame = vec![0u8; MAX_FRAME];
        let mut dropped = 0u64;
        while let Ok(len) = read_frame(&mut reader, &mut frame) {
            if filter.permits(&frame[..len]) {
                let ok = writer
                    .write_all(&(len as u16).to_le_bytes())
                    .and_then(|()| writer.write_all(&frame[..len]))
                    .and_then(|()| writer.flush());
                if ok.is_err() {
                    break;
                }
            } else {
                dropped += 1;
                if dropped.is_power_of_two() {
                    tracing::debug!(dropped, "dropped guest frames to internal destinations");
                }
            }
        }
        outbound.shutdown();
    });
    std::thread::spawn(move || {
        let mut from_proxy = from_proxy;
        let _ = io::copy(&mut from_proxy, &mut &*guest);
        guest.shutdown();
    });
}

/// Reads one length-prefixed frame into `frame`; returns its length.
fn read_frame(reader: &mut impl Read, frame: &mut [u8]) -> io::Result<usize> {
    let mut len = [0u8; 2];
    reader.read_exact(&mut len)?;
    let len = usize::from(u16::from_le_bytes(len));
    reader.read_exact(&mut frame[..len])?;
    Ok(len)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> NetworkSpec {
        let backend = GvProxy {
            binary: PathBuf::new(),
        };
        NetworkSpec {
            mode: NetworkMode::Nat,
            addressing: backend.addressing(),
            forwards: vec![
                "8080:80".parse().expect("valid"),
                "5353:53/udp".parse().expect("valid"),
            ],
            capture: None,
            state_dir: PathBuf::new(),
        }
    }

    #[test]
    fn configures_addressing_and_loopback_forwards() {
        let yaml = config_yaml(&spec());
        assert!(yaml.contains("subnet: 10.0.2.0/24"), "{yaml}");
        assert!(yaml.contains("gatewayIP: 10.0.2.2"));
        assert!(yaml.contains("deviceIP: 10.0.2.15"));
        assert!(yaml.contains("\"127.0.0.1:8080\": \"10.0.2.15:80\""));
        assert!(yaml.contains("\"udp:127.0.0.1:5353\": \"10.0.2.15:53\""));
        assert_eq!(spec().addressing.dns, spec().addressing.gateway);
    }

    #[test]
    fn reads_length_prefixed_frames() {
        let mut stream: &[u8] = &[3, 0, b'a', b'b', b'c', 1, 0];
        let mut frame = vec![0u8; MAX_FRAME];
        assert_eq!(read_frame(&mut stream, &mut frame).expect("frame"), 3);
        assert_eq!(&frame[..3], b"abc");
        assert!(read_frame(&mut stream, &mut frame).is_err(), "truncated");
    }
}
