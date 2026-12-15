//! The persistent record of a VM and its conversions to the API types.

use std::collections::BTreeMap;
use std::path::PathBuf;

use fvm_core::driver::AgentEndpoint;
use fvm_core::network::{NetworkMode, PortForward, Protocol};
use fvm_core::share::{MAX_SHARES, Share};
use fvm_proto::daemon::v1 as api;
use serde::{Deserialize, Serialize};

use crate::error::DaemonError;

/// What a VM is, as the user asked for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Spec {
    pub(crate) image: String,
    pub(crate) cpus: u32,
    pub(crate) memory_bytes: u64,
    pub(crate) network: Network,
    /// Port forwards as `HOST:GUEST/proto`.
    pub(crate) ports: Vec<String>,
    pub(crate) capture: Option<PathBuf>,
    pub(crate) ephemeral: bool,
    /// Size of the persistent writable disk; 0 keeps writes in memory.
    pub(crate) disk_bytes: u64,
    pub(crate) labels: BTreeMap<String, String>,
    /// Removed this long after creation; 0 for never.
    #[serde(default)]
    pub(crate) ttl_seconds: u64,
    /// Stopped after idling this long; 0 for never.
    #[serde(default)]
    pub(crate) idle_stop_seconds: u64,
    #[serde(default)]
    pub(crate) restart: Restart,
    /// TCP forwards through the agent, as `HOST:GUEST`.
    #[serde(default)]
    pub(crate) tunnels: Vec<String>,
    /// Shared folders, in mount order.
    #[serde(default)]
    pub(crate) shares: Vec<ShareRecord>,
    /// The bridge of a `bridge` VM; `None` for any bridge with a TAP device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bridge: Option<String>,
    /// Boots the image's systemd as PID 1.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) systemd: bool,
    /// Shows the guest the CPU's virtualization extensions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) nested: bool,
}

/// A shared folder as recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ShareRecord {
    pub(crate) host: PathBuf,
    pub(crate) guest: String,
    pub(crate) read_only: bool,
}

impl From<&ShareRecord> for Share {
    fn from(share: &ShareRecord) -> Self {
        Self {
            host: share.host.clone(),
            guest: share.guest.clone(),
            read_only: share.read_only,
        }
    }
}

/// When the daemon boots a VM again by itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Restart {
    #[default]
    No,
    OnFailure,
    Always,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Network {
    Nat,
    Open,
    None,
    Bridge,
}

impl From<Network> for NetworkMode {
    fn from(network: Network) -> Self {
        match network {
            Network::Nat => Self::Nat,
            Network::Open => Self::Open,
            Network::None => Self::None,
            Network::Bridge => Self::Bridge,
        }
    }
}

/// Lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum State {
    Created,
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
}

impl State {
    /// A VM in this state may be booted.
    pub(crate) fn can_start(self) -> bool {
        matches!(self, Self::Created | Self::Stopped | Self::Failed)
    }

    /// A process holds this VM right now.
    pub(crate) fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Stopping)
    }
}

/// Everything the daemon persists about a VM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct VmRecord {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) spec: Spec,
    pub(crate) state: State,
    pub(crate) created_unix: i64,
    pub(crate) started_unix: i64,
    pub(crate) boot_ms: u64,
    pub(crate) error: String,
    /// Stopped on purpose (through the API, or for idling): a restart
    /// policy does not bring it back.
    #[serde(default)]
    pub(crate) stopped_on_purpose: bool,
    /// A fork that has not booted yet: its first boot gives it a machine id
    /// and SSH host keys of its own.
    #[serde(default)]
    pub(crate) reidentify: bool,
}

impl VmRecord {
    /// When a VM with a time to live goes away.
    pub(crate) fn expires_unix(&self) -> Option<i64> {
        (self.spec.ttl_seconds > 0).then(|| {
            self.created_unix
                .saturating_add(i64::try_from(self.spec.ttl_seconds).unwrap_or(i64::MAX))
        })
    }
}

impl Spec {
    /// Validates and converts an API spec.
    pub(crate) fn from_api(spec: api::VmSpec) -> Result<Self, DaemonError> {
        let invalid = |message: &str| DaemonError::InvalidSpec(message.to_owned());
        if spec.image.is_empty() {
            return Err(invalid("an image is required"));
        }
        if spec.cpus == 0 {
            return Err(invalid("a VM needs at least one CPU"));
        }
        let network = match api::NetworkMode::try_from(spec.network) {
            Ok(api::NetworkMode::Nat | api::NetworkMode::Unspecified) => Network::Nat,
            Ok(api::NetworkMode::Open) => Network::Open,
            Ok(api::NetworkMode::None) => Network::None,
            Ok(api::NetworkMode::Bridge) => Network::Bridge,
            Err(_) => return Err(invalid("unknown network mode")),
        };
        if network == Network::Bridge && cfg!(not(target_os = "linux")) {
            return Err(invalid(
                "bridge mode needs a Linux host for now; use open, or publish ports",
            ));
        }
        let bridge = (!spec.bridge.is_empty()).then(|| spec.bridge.clone());
        if bridge.is_some() && network != Network::Bridge {
            return Err(invalid("a bridge is only for --net bridge"));
        }
        if bridge
            .as_deref()
            .is_some_and(|name| !fvm_core::network::valid_interface_name(name))
        {
            return Err(invalid("not a bridge name"));
        }
        let ports: Vec<String> = spec
            .ports
            .iter()
            .map(|port| {
                let host =
                    u16::try_from(port.host_port).map_err(|_| invalid("port out of range"))?;
                let guest =
                    u16::try_from(port.guest_port).map_err(|_| invalid("port out of range"))?;
                let protocol = match api::Protocol::try_from(port.protocol) {
                    Ok(api::Protocol::Udp) => Protocol::Udp,
                    _ => Protocol::Tcp,
                };
                Ok(PortForward {
                    protocol,
                    host,
                    guest,
                }
                .to_string())
            })
            .collect::<Result<_, DaemonError>>()?;
        if network == Network::None && (!ports.is_empty() || !spec.capture_path.is_empty()) {
            return Err(invalid("port forwards and captures need a network"));
        }
        if network == Network::Bridge && !ports.is_empty() {
            return Err(invalid(
                "a bridged VM has its own address on your network: reach its ports there, \
                 or forward one with `fvm port`",
            ));
        }
        if network == Network::Bridge && !spec.capture_path.is_empty() {
            return Err(invalid(
                "--capture records nat and open VMs; record a running bridged VM with \
                 `fvm net capture`, or on its bridge",
            ));
        }
        let capture = (!spec.capture_path.is_empty()).then(|| PathBuf::from(&spec.capture_path));
        if capture.as_ref().is_some_and(|path| !path.is_absolute()) {
            return Err(invalid("the capture path must be absolute"));
        }
        let restart = match api::RestartPolicy::try_from(spec.restart) {
            Ok(api::RestartPolicy::Unspecified) => Restart::No,
            Ok(api::RestartPolicy::OnFailure) => Restart::OnFailure,
            Ok(api::RestartPolicy::Always) => Restart::Always,
            Err(_) => return Err(invalid("unknown restart policy")),
        };
        if spec.ephemeral && restart != Restart::No {
            return Err(invalid(
                "a VM removed when it stops cannot be restarted; drop --rm or --restart",
            ));
        }
        if spec.shares.len() > MAX_SHARES {
            return Err(invalid(&format!(
                "a VM shares at most {MAX_SHARES} folders"
            )));
        }
        let mut shares: Vec<ShareRecord> = Vec::with_capacity(spec.shares.len());
        for share in &spec.shares {
            let host = PathBuf::from(&share.host);
            if !host.is_absolute() {
                return Err(invalid(
                    "shared folders need absolute paths on this machine",
                ));
            }
            if !host.is_dir() {
                return Err(invalid(&format!("{} is not a folder", host.display())));
            }
            if !Share::valid_guest_path(&share.guest) {
                return Err(invalid(&format!(
                    "`{}` is not a path a folder can be mounted on",
                    share.guest
                )));
            }
            if shares.iter().any(|other| other.guest == share.guest) {
                return Err(invalid(&format!("two folders mounted on {}", share.guest)));
            }
            shares.push(ShareRecord {
                host,
                guest: share.guest.clone(),
                read_only: share.read_only,
            });
        }
        Ok(Self {
            image: spec.image,
            cpus: spec.cpus,
            memory_bytes: spec.memory_bytes,
            network,
            ports,
            capture,
            ephemeral: spec.ephemeral,
            disk_bytes: spec.disk_bytes,
            labels: spec.labels.into_iter().collect(),
            ttl_seconds: spec.ttl_seconds,
            idle_stop_seconds: spec.idle_stop_seconds,
            restart,
            tunnels: Vec::new(),
            shares,
            bridge,
            systemd: spec.systemd,
            nested: spec.nested,
        })
    }

    /// The agent forwards, as (host, guest) ports.
    pub(crate) fn tunnel_ports(&self) -> Vec<(u16, u16)> {
        self.tunnels
            .iter()
            .filter_map(|tunnel| {
                let (host, guest) = tunnel.split_once(':')?;
                Some((host.parse().ok()?, guest.parse().ok()?))
            })
            .collect()
    }

    pub(crate) fn port_forwards(&self) -> Vec<PortForward> {
        self.ports
            .iter()
            .filter_map(|port| port.parse().ok())
            .collect()
    }

    fn to_api(&self) -> api::VmSpec {
        let ports = self
            .port_forwards()
            .into_iter()
            .map(|port| api::PortForward {
                protocol: match port.protocol {
                    Protocol::Tcp => api::Protocol::Tcp,
                    Protocol::Udp => api::Protocol::Udp,
                }
                .into(),
                host_port: port.host.into(),
                guest_port: port.guest.into(),
            })
            .collect();
        api::VmSpec {
            name: String::new(),
            image: self.image.clone(),
            cpus: self.cpus,
            memory_bytes: self.memory_bytes,
            network: match self.network {
                Network::Nat => api::NetworkMode::Nat,
                Network::Open => api::NetworkMode::Open,
                Network::None => api::NetworkMode::None,
                Network::Bridge => api::NetworkMode::Bridge,
            }
            .into(),
            ports,
            capture_path: self
                .capture
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            ephemeral: self.ephemeral,
            disk_bytes: self.disk_bytes,
            labels: self.labels.clone().into_iter().collect(),
            ttl_seconds: self.ttl_seconds,
            idle_stop_seconds: self.idle_stop_seconds,
            restart: match self.restart {
                Restart::No => api::RestartPolicy::Unspecified,
                Restart::OnFailure => api::RestartPolicy::OnFailure,
                Restart::Always => api::RestartPolicy::Always,
            }
            .into(),
            tunnels: self
                .tunnel_ports()
                .into_iter()
                .map(|(host, guest)| api::PortForward {
                    protocol: api::Protocol::Tcp.into(),
                    host_port: host.into(),
                    guest_port: guest.into(),
                })
                .collect(),
            shares: self
                .shares
                .iter()
                .map(|share| api::Share {
                    host: share.host.display().to_string(),
                    guest: share.guest.clone(),
                    read_only: share.read_only,
                })
                .collect(),
            bridge: self.bridge.clone().unwrap_or_default(),
            systemd: self.systemd,
            nested: self.nested,
        }
    }
}

/// Details only known while the VM runs.
#[derive(Debug, Clone, Default)]
pub(crate) struct Live {
    pub(crate) agent: Option<AgentEndpoint>,
    pub(crate) address: Option<String>,
}

impl VmRecord {
    pub(crate) fn to_api(&self, live: &Live, console_log: PathBuf) -> api::Vm {
        let mut spec = self.spec.to_api();
        spec.name.clone_from(&self.name);
        api::Vm {
            id: self.id.clone(),
            name: self.name.clone(),
            spec: Some(spec),
            state: match self.state {
                State::Created => api::VmState::Created,
                State::Starting => api::VmState::Starting,
                State::Running => api::VmState::Running,
                State::Stopping => api::VmState::Stopping,
                State::Stopped => api::VmState::Stopped,
                State::Failed => api::VmState::Failed,
            }
            .into(),
            agent_socket: match &live.agent {
                Some(AgentEndpoint::HybridVsock { socket, .. }) => socket.display().to_string(),
                _ => String::new(),
            },
            agent_vm_id: match &live.agent {
                Some(AgentEndpoint::HvSocket { vm_id, .. }) => vm_id.clone(),
                _ => String::new(),
            },
            agent_port: match &live.agent {
                Some(
                    AgentEndpoint::HybridVsock { port, .. } | AgentEndpoint::HvSocket { port, .. },
                ) => *port,
                _ => 0,
            },
            address: live.address.clone().unwrap_or_default(),
            created_unix: self.created_unix,
            started_unix: self.started_unix,
            boot_ms: self.boot_ms,
            error: self.error.clone(),
            console_log: console_log.display().to_string(),
            expires_unix: self.expires_unix().unwrap_or(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api_spec() -> api::VmSpec {
        api::VmSpec {
            image: "alpine".into(),
            cpus: 2,
            memory_bytes: 1 << 30,
            network: api::NetworkMode::Nat.into(),
            ports: vec![api::PortForward {
                protocol: api::Protocol::Udp.into(),
                host_port: 5353,
                guest_port: 53,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn round_trips_through_the_api() {
        let spec = Spec::from_api(api_spec()).expect("valid");
        assert_eq!(spec.ports, vec!["5353:53/udp".to_owned()]);
        let back = spec.to_api();
        assert_eq!(back.ports, api_spec().ports);
        assert_eq!(back.network, i32::from(api::NetworkMode::Nat));
    }

    #[test]
    fn rejects_inconsistent_specs() {
        let mut no_image = api_spec();
        no_image.image.clear();
        assert!(Spec::from_api(no_image).is_err());

        let mut ports_without_network = api_spec();
        ports_without_network.network = api::NetworkMode::None.into();
        assert!(Spec::from_api(ports_without_network).is_err());

        let mut relative_capture = api_spec();
        relative_capture.capture_path = "out.pcap".into();
        assert!(Spec::from_api(relative_capture).is_err());

        let mut restarting_ephemeral = api_spec();
        restarting_ephemeral.ephemeral = true;
        restarting_ephemeral.restart = api::RestartPolicy::Always.into();
        assert!(Spec::from_api(restarting_ephemeral).is_err());
    }

    #[test]
    fn older_records_read_with_default_policies() {
        let json = r#"{"image":"alpine","cpus":1,"memory_bytes":1,"network":"nat",
            "ports":[],"capture":null,"ephemeral":false,"disk_bytes":0,"labels":{}}"#;
        let spec: Spec = serde_json::from_str(json).expect("old record");
        assert_eq!(
            (spec.ttl_seconds, spec.idle_stop_seconds, spec.restart),
            (0, 0, Restart::No)
        );
        assert!(!spec.systemd);
        let round = Spec::from_api(
            Spec {
                restart: Restart::OnFailure,
                systemd: true,
                nested: true,
                ..spec
            }
            .to_api(),
        )
        .expect("valid");
        assert_eq!(round.restart, Restart::OnFailure);
        assert!(round.systemd);
        assert!(round.nested);
    }

    #[test]
    fn bridged_vms_take_no_published_ports() {
        let mut bridged = api_spec();
        bridged.ports.clear();
        bridged.network = api::NetworkMode::Bridge.into();
        bridged.bridge = "br0".to_owned();
        if cfg!(target_os = "linux") {
            let spec = Spec::from_api(bridged.clone()).expect("valid");
            assert_eq!(spec.bridge.as_deref(), Some("br0"));
            assert_eq!(Spec::from_api(spec.to_api()).expect("round trip"), spec);
            bridged.ports.push(api::PortForward {
                protocol: api::Protocol::Tcp.into(),
                host_port: 8080,
                guest_port: 80,
            });
        }
        assert!(Spec::from_api(bridged).is_err());
        let mut stray = api_spec();
        stray.bridge = "br0".to_owned();
        assert!(Spec::from_api(stray).is_err());
    }

    #[test]
    fn states_say_what_is_allowed() {
        assert!(State::Stopped.can_start());
        assert!(!State::Running.can_start());
        assert!(State::Stopping.is_active());
        assert!(!State::Failed.is_active());
    }
}
