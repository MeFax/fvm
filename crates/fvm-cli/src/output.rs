//! Human and JSON views of what the commands return.
//!
//! JSON field names are part of fvm's interface for scripts and AI agents:
//! add fields freely, never rename or remove one.

use std::collections::BTreeMap;

use fvm_core::duration::HumanDuration;
use fvm_proto::daemon::v1 as api;
use serde::Serialize;

/// A VM as shown to users and scripts.
#[derive(Debug, Serialize)]
pub(crate) struct VmView {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) state: &'static str,
    pub(crate) image: String,
    pub(crate) cpus: u32,
    pub(crate) memory_bytes: u64,
    pub(crate) disk_bytes: u64,
    pub(crate) network: &'static str,
    pub(crate) address: Option<String>,
    pub(crate) ports: Vec<String>,
    pub(crate) ephemeral: bool,
    pub(crate) labels: BTreeMap<String, String>,
    pub(crate) created_unix: i64,
    pub(crate) started_unix: Option<i64>,
    pub(crate) boot_ms: Option<u64>,
    pub(crate) error: Option<String>,
    pub(crate) console_log: String,
    /// Time to live, e.g. `30m`.
    pub(crate) ttl: Option<String>,
    /// When the time to live ends.
    pub(crate) expires_unix: Option<i64>,
    /// Idle time after which the VM stops, e.g. `1h`.
    pub(crate) idle_stop: Option<String>,
    /// `no`, `on-failure` or `always`.
    pub(crate) restart: &'static str,
    /// Shared folders as `HOST:GUEST[:ro]`.
    pub(crate) shares: Vec<String>,
    /// Ports forwarded through the agent, as `HOST:GUEST`.
    pub(crate) forwards: Vec<String>,
    /// Boots the image's systemd.
    pub(crate) systemd: bool,
    /// Sees the CPU's virtualization extensions.
    pub(crate) nested: bool,
}

impl From<&api::Vm> for VmView {
    fn from(vm: &api::Vm) -> Self {
        let spec = vm.spec.clone().unwrap_or_default();
        let state = match api::VmState::try_from(vm.state) {
            Ok(api::VmState::Created) => "created",
            Ok(api::VmState::Starting) => "starting",
            Ok(api::VmState::Running) => "running",
            Ok(api::VmState::Stopping) => "stopping",
            Ok(api::VmState::Stopped) => "stopped",
            Ok(api::VmState::Failed) => "failed",
            _ => "unknown",
        };
        let network = match api::NetworkMode::try_from(spec.network) {
            Ok(api::NetworkMode::Open) => "open",
            Ok(api::NetworkMode::None) => "none",
            Ok(api::NetworkMode::Bridge) => "bridge",
            _ => "nat",
        };
        let ports = spec
            .ports
            .iter()
            .map(|port| {
                let protocol = if port.protocol == i32::from(api::Protocol::Udp) {
                    "udp"
                } else {
                    "tcp"
                };
                format!("{}:{}/{protocol}", port.host_port, port.guest_port)
            })
            .collect();
        let non_empty = |text: &str| (!text.is_empty()).then(|| text.to_owned());
        Self {
            id: vm.id.clone(),
            name: vm.name.clone(),
            state,
            image: spec.image,
            cpus: spec.cpus,
            memory_bytes: spec.memory_bytes,
            disk_bytes: spec.disk_bytes,
            network,
            address: non_empty(&vm.address),
            ports,
            ephemeral: spec.ephemeral,
            labels: spec.labels.into_iter().collect(),
            created_unix: vm.created_unix,
            started_unix: (vm.started_unix > 0).then_some(vm.started_unix),
            boot_ms: (vm.boot_ms > 0).then_some(vm.boot_ms),
            error: non_empty(&vm.error),
            console_log: vm.console_log.clone(),
            ttl: (spec.ttl_seconds > 0)
                .then(|| HumanDuration::from_secs(spec.ttl_seconds).to_string()),
            expires_unix: (vm.expires_unix > 0).then_some(vm.expires_unix),
            idle_stop: (spec.idle_stop_seconds > 0)
                .then(|| HumanDuration::from_secs(spec.idle_stop_seconds).to_string()),
            restart: match api::RestartPolicy::try_from(spec.restart) {
                Ok(api::RestartPolicy::OnFailure) => "on-failure",
                Ok(api::RestartPolicy::Always) => "always",
                _ => "no",
            },
            shares: spec
                .shares
                .iter()
                .map(|share| {
                    let mode = if share.read_only { ":ro" } else { "" };
                    format!("{}:{}{mode}", share.host, share.guest)
                })
                .collect(),
            forwards: spec
                .tunnels
                .iter()
                .map(|port| format!("{}:{}", port.host_port, port.guest_port))
                .collect(),
            systemd: spec.systemd,
            nested: spec.nested,
        }
    }
}

/// Prints a value as pretty JSON on stdout.
pub(crate) fn json<T: Serialize>(value: &T) -> Result<(), serde_json::Error> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// Prints rows as an aligned table with a header.
pub(crate) fn table(header: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = header.iter().map(|title| title.len()).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let line = |cells: &mut dyn Iterator<Item = &str>| {
        let padded: Vec<String> = cells
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        println!("{}", padded.join("  ").trim_end());
    };
    line(&mut header.iter().copied());
    for row in rows {
        line(&mut row.iter().map(String::as_str));
    }
}
