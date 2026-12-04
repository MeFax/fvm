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
use crate::taps::Taps;
use crate::{NetworkError, NetworkSpec};

mod file {
    pub(super) const CONFIG: &str = "gvproxy.yaml";
    pub(super) const LOG: &str = "gvproxy.log";
}

/// Where the host's loopback appears to an `open` guest.
const HOST_ADDRESS: &str = "10.0.2.254";
/// Largest frame the 16-bit length can describe.
const MAX_FRAME: usize = u16::MAX as usize;
/// How long gvproxy may take to start.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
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
        if spec.mode == NetworkMode::Bridge {
            return Err(NetworkError::Bridge(
                "bridge mode needs a Linux host for now; use open, or publish ports".to_owned(),
            ));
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
        // gvproxy binds the published ports first; a port in use ends it
        // here, which is better reported now than after the VM booted.
        wait_until_ready(&mut child, &log).await?;
        let gateway = spec.addressing.gateway;
        Ok(GvProxyNetwork {
            child,
            pipes: Some((stdin, stdout)),
            filter: FrameFilter::new(spec.mode, gateway, EgressPolicy::for_host(), &spec.forwards),
            log,
            taps: Taps::default(),
        })
    }
}

/// Waits for gvproxy to log that it accepts its guest, or to exit.
async fn wait_until_ready(child: &mut Child, log: &Path) -> Result<(), NetworkError> {
    const READY: &str = "waiting for clients";
    let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
    loop {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if text.contains(READY) {
            return Ok(());
        }
        let exited = child.try_wait()?.is_some();
        if exited || tokio::time::Instant::now() >= deadline {
            let _ = child.kill();
            let reason = text
                .lines()
                .rev()
                .find_map(|line| line.split("msg=").nth(1))
                .unwrap_or("no log")
                .trim_matches('"')
                .to_owned();
            return Err(NetworkError::Startup { log: reason });
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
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
    // `open` guests find this machine's loopback at the gateway, as with
    // passt (gvproxy's own DNS and API ports aside), and at the host
    // address. `nat` gets no such mapping at all, on top of the frame filter
    // dropping both.
    if spec.mode == NetworkMode::Open {
        yaml.push_str(&format!(
            "  nat:\n    \"{gateway}\": \"127.0.0.1\"\n    \"{HOST_ADDRESS}\": \"127.0.0.1\"\n",
            gateway = addressing.gateway,
        ));
    } else {
        yaml.push_str("  nat: {}\n");
    }
    yaml.push_str(&format!("  gatewayVirtualIPs:\n    - \"{HOST_ADDRESS}\"\n"));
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
    taps: Taps,
}

impl GvProxyNetwork {
    /// Resolves when gvproxy exits; checked every two seconds.
    pub async fn exited(&mut self) {
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    tracing::warn!(?status, "gvproxy exited");
                    return;
                }
                Ok(None) => tokio::time::sleep(std::time::Duration::from_secs(2)).await,
                // Cannot tell: say nothing rather than raise a false alarm.
                Err(_) => std::future::pending().await,
            }
        }
    }

    /// Hyper-V VMs have no network device for it: always `None`.
    pub fn attachment(&self) -> Option<&NetworkAttachment> {
        None
    }

    /// Live copies of the frames the relay carries, both ways.
    pub fn taps(&self) -> Option<Taps> {
        Some(self.taps.clone())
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
        relay(
            guest,
            to_proxy,
            from_proxy,
            self.filter.clone(),
            self.taps.clone(),
        );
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
/// pass the filter; gvproxy's go to the guest unchanged, once the filter has
/// seen them.
fn relay(
    guest: Socket,
    to_proxy: ChildStdin,
    from_proxy: ChildStdout,
    filter: FrameFilter,
    taps: Taps,
) {
    let guest = std::sync::Arc::new(guest);
    let outbound = std::sync::Arc::clone(&guest);
    let inbound_filter = filter.clone();
    let inbound_taps = taps.clone();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(&*outbound);
        let mut writer = BufWriter::new(to_proxy);
        let mut frame = vec![0u8; MAX_FRAME];
        let mut dropped = 0u64;
        while let Ok(len) = read_frame(&mut reader, &mut frame) {
            // Captures see what the guest sent, filtered or not.
            taps.send(&frame[..len]);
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
        let mut reader = BufReader::new(from_proxy);
        let mut writer = BufWriter::new(&*guest);
        let mut frame = vec![0u8; MAX_FRAME];
        while let Ok(len) = read_frame(&mut reader, &mut frame) {
            inbound_filter.observe(&frame[..len]);
            inbound_taps.send(&frame[..len]);
            let ok = writer
                .write_all(&(len as u16).to_le_bytes())
                .and_then(|()| writer.write_all(&frame[..len]))
                .and_then(|()| writer.flush());
            if ok.is_err() {
                break;
            }
        }
        drop(writer);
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
                "15353:53/udp".parse().expect("valid"),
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
        assert!(yaml.contains("\"udp:127.0.0.1:15353\": \"10.0.2.15:53\""));
        assert_eq!(spec().addressing.dns, spec().addressing.gateway);
        // `nat` maps nothing to this machine.
        assert!(yaml.contains("  nat: {}"), "{yaml}");
    }

    #[test]
    fn open_maps_the_gateway_to_this_machine() {
        let yaml = config_yaml(&NetworkSpec {
            mode: NetworkMode::Open,
            ..spec()
        });
        assert!(yaml.contains("    \"10.0.2.2\": \"127.0.0.1\""), "{yaml}");
        assert!(yaml.contains("    \"10.0.2.254\": \"127.0.0.1\""), "{yaml}");
    }

    /// Talks to a real gvproxy with fvm's configuration: ARP for the gateway
    /// must be answered through the stdio framing.
    #[test]
    #[ignore = "needs gvproxy.exe; run with FVM_GVPROXY=path --ignored"]
    fn gvproxy_answers_arp_for_the_gateway() {
        let binary = std::env::var_os("FVM_GVPROXY").expect("set FVM_GVPROXY");
        let dir = std::env::temp_dir().join(format!("fvm-gvproxy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let config = dir.join(file::CONFIG);
        std::fs::write(&config, config_yaml(&spec())).expect("config");
        let mut child = Command::new(binary)
            .arg("-config")
            .arg(&config)
            .args(["-listen-stdio", "accept", "-log-file"])
            .arg(dir.join(file::LOG))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("gvproxy starts");
        let mut stdin = child.stdin.take().expect("stdin");
        let mut stdout = child.stdout.take().expect("stdout");

        let guest_mac = [0x02, 0, 0, 0, 0, 0x15];
        let mut arp = Vec::new();
        arp.extend_from_slice(&[0xff; 6]); // broadcast
        arp.extend_from_slice(&guest_mac);
        arp.extend_from_slice(&[0x08, 0x06]); // ARP
        arp.extend_from_slice(&[0, 1, 0x08, 0, 6, 4, 0, 1]); // Ethernet/IPv4, request
        arp.extend_from_slice(&guest_mac);
        arp.extend_from_slice(&[10, 0, 2, 15]);
        arp.extend_from_slice(&[0; 6]);
        arp.extend_from_slice(&[10, 0, 2, 2]);
        stdin
            .write_all(&(arp.len() as u16).to_le_bytes())
            .and_then(|()| stdin.write_all(&arp))
            .and_then(|()| stdin.flush())
            .expect("send");

        let mut frame = vec![0u8; MAX_FRAME];
        let reply = loop {
            let len = read_frame(&mut stdout, &mut frame).unwrap_or_else(|err| {
                let log = std::fs::read_to_string(dir.join(file::LOG)).unwrap_or_default();
                panic!("no frame back ({err}); gvproxy log:\n{log}")
            });
            if frame[12..14] == [0x08, 0x06] && frame[20..22] == [0, 2] {
                break frame[..len].to_vec();
            }
        };
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(&reply[28..32], &[10, 0, 2, 2], "the gateway answers");
        assert_eq!(&reply[0..6], &guest_mac, "to the guest");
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
