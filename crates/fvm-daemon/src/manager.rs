//! The VM manager: lifecycle, state and the processes behind running VMs.
//!
//! Locking: an index (sync mutex, never held across an await) maps ids and
//! names to slots; each slot has an async mutex around its record. Waiting
//! for a VM to stop never happens while holding its slot lock, because the
//! supervisor needs that lock to record the exit.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fvm_core::driver::{AgentEndpoint, DriverError, Machine, MachineExit};
use fvm_core::paths::Paths;
use fvm_core::vm::{VmId, VmName};
use fvm_proto::agent::v1::agent_client::AgentClient;
use fvm_proto::agent::v1::{ActivityRequest, FreezeRequest, ShutdownRequest};
use fvm_proto::daemon::v1 as api;
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant, timeout};

use crate::boot::{self, BootEnv, NetworkHandle, RW_DISK, ShareServer};
use crate::error::DaemonError;
use crate::record::{Live, Restart, Spec, State, VmRecord};
use crate::snapshots::{self, Meta};
use crate::store::{self, Store};
use crate::tunnels::Tunnels;

/// How long a guest may take to power off before it is killed.
const POWER_OFF_TIMEOUT: Duration = Duration::from_secs(5);
/// The same for a guest running systemd, which stops its services first.
const SYSTEMD_POWER_OFF_TIMEOUT: Duration = Duration::from_secs(30);
/// How long to wait for the agent to accept a shutdown request.
const SHUTDOWN_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
/// Shortest unique id prefix accepted as a reference.
const MIN_PREFIX: usize = 3;
/// How often the daemon looks for expired VMs.
const HOUSEKEEPING: Duration = Duration::from_secs(5);
/// How often running VMs with an idle stop are asked how busy they are.
const IDLE_CHECK: Duration = Duration::from_secs(30);
/// A guest whose one-minute load stays below this counts as idle.
const IDLE_LOAD: f64 = 0.2;
/// How long the agent may take to report its activity.
const ACTIVITY_TIMEOUT: Duration = Duration::from_secs(3);
/// Longest wait between restarts of a VM that keeps stopping.
const MAX_RESTART_DELAY: Duration = Duration::from_secs(60);
/// A VM that ran this long before stopping restarts without delay.
const STABLE_RUN: Duration = Duration::from_secs(60);

/// Owns every VM of the user.
#[derive(Debug)]
pub(crate) struct Manager {
    paths: Paths,
    store: Store,
    env: BootEnv,
    index: Mutex<Index>,
    /// What happens to VMs, for `Events` streams.
    events: tokio::sync::broadcast::Sender<api::Event>,
}

#[derive(Debug, Default)]
struct Index {
    by_id: BTreeMap<String, Arc<Slot>>,
    names: BTreeMap<String, String>,
}

#[derive(Debug)]
struct Slot {
    id: String,
    state: tokio::sync::Mutex<SlotState>,
    /// Restarts in a row without a stable run, for the back-off.
    restarts: AtomicU32,
}

impl Slot {
    fn new(record: VmRecord) -> Arc<Self> {
        Arc::new(Self {
            id: record.id.clone(),
            state: tokio::sync::Mutex::new(SlotState { record, run: None }),
            restarts: AtomicU32::new(0),
        })
    }
}

#[derive(Debug)]
struct SlotState {
    record: VmRecord,
    run: Option<RunHandle>,
}

/// Handles to a running VM's supervisor.
#[derive(Debug)]
struct RunHandle {
    live: Live,
    kill: Option<oneshot::Sender<()>>,
    stopped: watch::Receiver<bool>,
    /// Forwards through the agent; closed when the VM stops.
    tunnels: Tunnels,
    /// Shared folders the daemon serves itself; stopped with the VM.
    _shares: ShareServer,
    /// Live copies of the frames, where the host relays them.
    taps: Option<fvm_net::Taps>,
}

impl Manager {
    /// Loads the VM records and reconciles them with reality: nothing runs
    /// when the daemon starts, and ephemeral VMs do not survive a restart.
    pub(crate) fn open(paths: Paths) -> Result<Arc<Self>, DaemonError> {
        let env = BootEnv::discover(&paths)?;
        let store = Store::new(paths.vms_dir());
        let mut index = Index::default();
        // Nothing runs yet: sockets and logs of VMs that ran under a daemon
        // that died, or of a template it was making, are leftovers.
        store::remove_dir(&paths.vms_runtime_dir());
        crate::templates::remove_unfinished(&paths);
        for mut record in store.load_all() {
            if record.spec.ephemeral {
                tracing::info!(vm = %record.name, "removing ephemeral VM left from a previous run");
                store.remove(&record.id)?;
                continue;
            }
            if record.state.is_active() {
                record.state = State::Stopped;
                store.save(&record)?;
            }
            index.names.insert(record.name.clone(), record.id.clone());
            let slot = Slot::new(record);
            index.by_id.insert(slot.id.clone(), slot);
        }
        tracing::info!(vms = index.by_id.len(), "VM records loaded");
        Ok(Arc::new(Self {
            paths,
            store,
            env,
            index: Mutex::new(index),
            events: tokio::sync::broadcast::channel(256).0,
        }))
    }

    pub(crate) async fn create(&self, spec: api::VmSpec) -> Result<api::Vm, DaemonError> {
        let id = VmId::generate();
        let name = if spec.name.is_empty() {
            VmName::for_id(&id)
        } else {
            spec.name.parse::<VmName>()?
        };
        let mut spec = Spec::from_api(spec)?;
        if self.env.resolve_image(&spec.image).is_none() {
            return Err(DaemonError::UnknownImage(spec.image));
        }
        spec.systemd |= self.env.image_wants_systemd(&spec.image);
        // Reserve the name before the slow part, so two creates cannot race.
        {
            let mut index = self.lock_index();
            if index.names.contains_key(name.as_str()) {
                return Err(DaemonError::NameTaken(name.to_string()));
            }
            index.names.insert(name.to_string(), id.to_string());
        }
        let record = VmRecord {
            id: id.to_string(),
            name: name.to_string(),
            spec,
            state: State::Created,
            created_unix: now_unix(),
            started_unix: 0,
            boot_ms: 0,
            error: String::new(),
            stopped_on_purpose: false,
            reidentify: false,
        };
        let created = self.persist_new(&record).await;
        if let Err(err) = created {
            self.lock_index().names.remove(name.as_str());
            let _ = self.store.remove(&record.id);
            return Err(err);
        }
        let api = self.describe(&record, &Live::default());
        self.emit("created", &record, record.spec.image.clone());
        let slot = Slot::new(record);
        self.lock_index().by_id.insert(slot.id.clone(), slot);
        tracing::info!(vm = %name, %id, "created");
        Ok(api)
    }

    /// Events from now on.
    pub(crate) fn subscribe(&self) -> tokio::sync::broadcast::Receiver<api::Event> {
        self.events.subscribe()
    }

    /// Tells `Events` streams and hooks that `kind` happened to `record`.
    fn emit(&self, kind: &str, record: &VmRecord, detail: impl Into<String>) {
        let event = api::Event {
            kind: kind.to_owned(),
            vm_id: record.id.clone(),
            vm_name: record.name.clone(),
            unix_nanos: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| {
                    u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
                }),
            detail: detail.into(),
        };
        crate::hooks::run(&self.paths.data_dir().join("hooks"), &event);
        let _ = self.events.send(event);
    }

    async fn persist_new(&self, record: &VmRecord) -> Result<(), DaemonError> {
        self.store.save(record)?;
        if record.spec.disk_bytes > 0 {
            let disk = self.store.vm_dir(&record.id).join(RW_DISK);
            boot::create_rw_disk(&disk, record.spec.disk_bytes).await?;
        }
        Ok(())
    }

    /// Boots a VM and returns once its agent answers.
    pub(crate) async fn start(self: &Arc<Self>, reference: &str) -> Result<api::Vm, DaemonError> {
        let slot = self.resolve(reference)?;
        let mut state = slot.state.lock().await;
        if !state.record.state.can_start() {
            return Err(wrong_state(&state.record));
        }
        state.record.state = State::Starting;
        state.record.error.clear();
        state.record.stopped_on_purpose = false;
        self.store.save(&state.record)?;
        self.emit("starting", &state.record, "");

        let booted = match boot::boot(&self.env, &self.paths, &state.record).await {
            Ok(booted) => booted,
            Err(err) => {
                tracing::warn!(vm = %state.record.name, %err, "boot failed");
                state.record.state = State::Failed;
                state.record.error = err.to_string();
                self.store.save(&state.record)?;
                self.emit("failed", &state.record, err.to_string());
                store::remove_dir(&self.paths.vm_runtime_dir(&parse_id(&slot.id)?));
                return Err(err);
            }
        };

        let live = Live {
            agent: Some(booted.endpoint.clone()),
            address: booted.address.clone(),
        };
        let (kill_tx, kill_rx) = oneshot::channel();
        let (stopped_tx, stopped_rx) = watch::channel(false);
        let mut tunnels = Tunnels::default();
        for (host, guest) in state.record.spec.tunnel_ports() {
            if let Err(err) = tunnels.add(host, guest, booted.endpoint.clone()).await {
                tracing::warn!(vm = %state.record.name, host, %err, "cannot forward port");
            }
        }
        state.run = Some(RunHandle {
            live,
            kill: Some(kill_tx),
            stopped: stopped_rx,
            tunnels,
            _shares: booted.shares,
            taps: boot::taps_of(booted.network.as_ref()),
        });
        state.record.state = State::Running;
        state.record.started_unix = now_unix();
        state.record.boot_ms = booted.boot_ms;
        // The fork has its own identity now.
        state.record.reidentify = false;
        self.store.save(&state.record)?;
        tracing::info!(
            vm = %state.record.name,
            boot_ms = booted.boot_ms,
            from_template = booted.from_template,
            "running"
        );
        self.emit(
            "running",
            &state.record,
            format!("booted in {} ms", booted.boot_ms),
        );

        tokio::spawn(supervise(
            Arc::downgrade(self),
            slot.id.clone(),
            booted.machine,
            booted.network,
            kill_rx,
            stopped_tx,
        ));
        Ok(self.describe(
            &state.record,
            &state
                .run
                .as_ref()
                .map(|run| run.live.clone())
                .unwrap_or_default(),
        ))
    }

    /// Stops a VM: asks the guest to power off, kills it if it does not.
    /// `on_purpose` keeps restart policies from bringing it back.
    pub(crate) async fn stop(
        &self,
        reference: &str,
        force: bool,
        on_purpose: bool,
    ) -> Result<api::Vm, DaemonError> {
        let slot = self.resolve(reference)?;
        let (agent, kill, mut stopped, grace) = {
            let mut state = slot.state.lock().await;
            if on_purpose && !state.record.stopped_on_purpose {
                state.record.stopped_on_purpose = true;
                self.store.save(&state.record)?;
            }
            let grace = if state.record.spec.systemd {
                SYSTEMD_POWER_OFF_TIMEOUT
            } else {
                POWER_OFF_TIMEOUT
            };
            let Some(run) = state.run.as_mut() else {
                // Already down: stopping is idempotent.
                return Ok(self.describe(&state.record, &Live::default()));
            };
            let target = (
                run.live.agent.clone(),
                run.kill.take(),
                run.stopped.clone(),
                grace,
            );
            state.record.state = State::Stopping;
            self.store.save(&state.record)?;
            target
        };

        if !force && let Some(agent) = agent {
            request_shutdown(&agent).await;
        }
        let grace = if force { Duration::ZERO } else { grace };
        let powered_off = timeout(grace, crate::wait_until_true(&mut stopped))
            .await
            .is_ok();
        if !powered_off {
            tracing::info!(vm = reference, "killing the VM");
            if let Some(kill) = kill {
                let _ = kill.send(());
            }
            crate::wait_until_true(&mut stopped).await;
        }
        self.get_or_gone(&slot).await
    }

    /// Removes a VM and its disk. A running VM needs `force`.
    pub(crate) async fn remove(&self, reference: &str, force: bool) -> Result<(), DaemonError> {
        let slot = self.resolve(reference)?;
        let active = slot.state.lock().await.record.state.is_active();
        if active {
            if !force {
                return Err(wrong_state(&slot.state.lock().await.record));
            }
            self.stop(&slot.id, false, true).await?;
        }
        let state = slot.state.lock().await;
        if state.record.state.is_active() {
            return Err(wrong_state(&state.record));
        }
        self.forget(&state.record);
        tracing::info!(vm = %state.record.name, "removed");
        Ok(())
    }

    /// Forwards `host` on this machine to `guest` in the VM through its
    /// agent: now if it runs, and at every start.
    pub(crate) async fn add_port(
        &self,
        reference: &str,
        host: u16,
        guest: u16,
    ) -> Result<api::Vm, DaemonError> {
        if host == 0 || guest == 0 {
            return Err(DaemonError::InvalidSpec("ports run from 1 to 65535".into()));
        }
        let slot = self.resolve(reference)?;
        let mut state = slot.state.lock().await;
        let published = state
            .record
            .spec
            .port_forwards()
            .iter()
            .any(|port| port.host == host);
        let forwarded = state
            .record
            .spec
            .tunnel_ports()
            .iter()
            .any(|(port, _)| *port == host);
        if published || forwarded {
            return Err(DaemonError::InvalidSpec(format!(
                "port {host} already leads into this VM"
            )));
        }
        if let Some(run) = state.run.as_mut() {
            let agent = run.live.agent.clone().ok_or_else(|| {
                DaemonError::InvalidSpec("the VM's agent is not reachable".into())
            })?;
            run.tunnels.add(host, guest, agent).await.map_err(|err| {
                DaemonError::InvalidSpec(format!("cannot listen on {host}: {err}"))
            })?;
        }
        state.record.spec.tunnels.push(format!("{host}:{guest}"));
        self.store.save(&state.record)?;
        tracing::info!(vm = %state.record.name, host, guest, "port forwarded");
        self.emit("port", &state.record, format!("+{host}:{guest}"));
        Ok(self.describe(&state.record, &live_of(&state)))
    }

    /// Ends a forward `add_port` made.
    pub(crate) async fn remove_port(
        &self,
        reference: &str,
        host: u16,
    ) -> Result<api::Vm, DaemonError> {
        let slot = self.resolve(reference)?;
        let mut state = slot.state.lock().await;
        let before = state.record.spec.tunnels.len();
        state
            .record
            .spec
            .tunnels
            .retain(|tunnel| !tunnel.starts_with(&format!("{host}:")));
        if state.record.spec.tunnels.len() == before {
            let published = state
                .record
                .spec
                .port_forwards()
                .iter()
                .any(|port| port.host == host);
            return Err(DaemonError::InvalidSpec(if published {
                format!("port {host} was published with -p when the VM was created and stays")
            } else {
                format!("port {host} is not forwarded")
            }));
        }
        if let Some(run) = state.run.as_mut() {
            run.tunnels.remove(host);
        }
        self.store.save(&state.record)?;
        self.emit("port", &state.record, format!("-{host}"));
        Ok(self.describe(&state.record, &live_of(&state)))
    }

    /// Changes resources, policies and labels. CPUs and memory of a running
    /// VM take effect at its next start; the disk grows only while it is
    /// stopped.
    pub(crate) async fn update(
        &self,
        request: api::UpdateVmRequest,
    ) -> Result<api::Vm, DaemonError> {
        let invalid = |message: &str| DaemonError::InvalidSpec(message.to_owned());
        let slot = self.resolve(&request.vm)?;
        let mut state = slot.state.lock().await;
        let mut spec = state.record.spec.clone();
        if let Some(cpus) = request.cpus {
            if cpus == 0 {
                return Err(invalid("a VM needs at least one CPU"));
            }
            spec.cpus = cpus;
        }
        if let Some(memory) = request.memory_bytes {
            if memory < 64 << 20 {
                return Err(invalid("a VM needs at least 64M of memory"));
            }
            spec.memory_bytes = memory;
        }
        if let Some(disk) = request.disk_bytes
            && disk != spec.disk_bytes
        {
            if state.record.state.is_active() {
                return Err(invalid("stop the VM to grow its disk"));
            }
            if spec.disk_bytes == 0 {
                return Err(invalid(
                    "this VM keeps its writes in memory; it has no disk to grow",
                ));
            }
            if disk < spec.disk_bytes {
                return Err(invalid("disks only grow"));
            }
            let path = self.store.vm_dir(&state.record.id).join(RW_DISK);
            fvm_image::ext4::grow(&path, disk).map_err(|err| invalid(&err.to_string()))?;
            spec.disk_bytes = disk;
        }
        if let Some(ttl) = request.ttl_seconds {
            // From now on, whatever the VM's age.
            let age =
                u64::try_from(now_unix().saturating_sub(state.record.created_unix)).unwrap_or(0);
            spec.ttl_seconds = if ttl == 0 { 0 } else { age.saturating_add(ttl) };
        }
        if let Some(idle) = request.idle_stop_seconds {
            spec.idle_stop_seconds = idle;
        }
        if let Some(restart) = request.restart {
            spec.restart = match api::RestartPolicy::try_from(restart) {
                Ok(api::RestartPolicy::Unspecified) => Restart::No,
                Ok(api::RestartPolicy::OnFailure) => Restart::OnFailure,
                Ok(api::RestartPolicy::Always) => Restart::Always,
                Err(_) => return Err(invalid("unknown restart policy")),
            };
            if spec.ephemeral && spec.restart != Restart::No {
                return Err(invalid("a VM removed when it stops cannot be restarted"));
            }
        }
        if let Some(nested) = request.nested {
            spec.nested = nested;
        }
        for key in &request.remove_labels {
            spec.labels.remove(key);
        }
        spec.labels.extend(request.set_labels);
        state.record.spec = spec;
        self.store.save(&state.record)?;
        tracing::info!(vm = %state.record.name, "updated");
        self.emit("updated", &state.record, "");
        Ok(self.describe(&state.record, &live_of(&state)))
    }

    /// Copies the VM's writable disk as snapshot `name`.
    pub(crate) async fn snapshot(
        &self,
        reference: &str,
        name: &str,
    ) -> Result<api::Snapshot, DaemonError> {
        valid_snapshot_name(name)?;
        let slot = self.resolve(reference)?;
        let state = slot.state.lock().await;
        let dir = snapshots::dir(&self.store.vm_dir(&state.record.id), name);
        if dir.exists() {
            return Err(DaemonError::InvalidSpec(format!(
                "snapshot `{name}` exists; remove it first"
            )));
        }
        std::fs::create_dir_all(&dir)?;
        let meta = Meta {
            created_unix: now_unix(),
            disk_bytes: state.record.spec.disk_bytes,
        };
        let taken = async {
            self.copy_disk_of(&state, &snapshots::disk(&dir)).await?;
            snapshots::write_meta(&dir, &meta)?;
            Ok::<_, DaemonError>(())
        };
        if let Err(err) = taken.await {
            store::remove_dir(&dir);
            return Err(err);
        }
        tracing::info!(vm = %state.record.name, snapshot = name, "snapshot taken");
        self.emit("snapshot", &state.record, name);
        Ok(snapshots::describe(name, &dir, &meta))
    }

    pub(crate) async fn snapshots(
        &self,
        reference: &str,
    ) -> Result<Vec<api::Snapshot>, DaemonError> {
        let slot = self.resolve(reference)?;
        let state = slot.state.lock().await;
        Ok(snapshots::list(&self.store.vm_dir(&state.record.id)))
    }

    /// Makes snapshot `name` the disk of the stopped VM again.
    pub(crate) async fn restore(
        &self,
        reference: &str,
        name: &str,
    ) -> Result<api::Vm, DaemonError> {
        valid_snapshot_name(name)?;
        let slot = self.resolve(reference)?;
        let mut state = slot.state.lock().await;
        if state.record.state.is_active() {
            return Err(DaemonError::InvalidSpec(
                "stop the VM to restore a snapshot".to_owned(),
            ));
        }
        let vm_dir = self.store.vm_dir(&state.record.id);
        let dir = snapshots::dir(&vm_dir, name);
        let meta = snapshots::read_meta(&dir).map_err(|_| no_snapshot(name))?;
        copy_disk(snapshots::disk(&dir), vm_dir.join(RW_DISK)).await?;
        state.record.spec.disk_bytes = meta.disk_bytes;
        self.store.save(&state.record)?;
        tracing::info!(vm = %state.record.name, snapshot = name, "snapshot restored");
        self.emit("restored", &state.record, name);
        Ok(self.describe(&state.record, &live_of(&state)))
    }

    pub(crate) async fn remove_snapshot(
        &self,
        reference: &str,
        name: &str,
    ) -> Result<(), DaemonError> {
        valid_snapshot_name(name)?;
        let slot = self.resolve(reference)?;
        let state = slot.state.lock().await;
        let dir = snapshots::dir(&self.store.vm_dir(&state.record.id), name);
        if snapshots::read_meta(&dir).is_err() {
            return Err(no_snapshot(name));
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// Creates a VM with a copy of `reference`'s disk, or of its snapshot
    /// `snapshot`. Host ports, forwards and captures stay with the source;
    /// the fork renews its machine id and SSH host keys at first boot.
    pub(crate) async fn fork(
        &self,
        reference: &str,
        name: &str,
        snapshot: &str,
    ) -> Result<api::Vm, DaemonError> {
        if !snapshot.is_empty() {
            valid_snapshot_name(snapshot)?;
        }
        let slot = self.resolve(reference)?;
        let source = slot.state.lock().await;
        let id = VmId::generate();
        let name = if name.is_empty() {
            VmName::for_id(&id)
        } else {
            name.parse::<VmName>()?
        };
        {
            let mut index = self.lock_index();
            if index.names.contains_key(name.as_str()) {
                return Err(DaemonError::NameTaken(name.to_string()));
            }
            index.names.insert(name.to_string(), id.to_string());
        }
        let mut spec = source.record.spec.clone();
        spec.ports.clear();
        spec.tunnels.clear();
        spec.capture = None;
        spec.ttl_seconds = 0;
        spec.ephemeral = false;
        let mut record = VmRecord {
            id: id.to_string(),
            name: name.to_string(),
            spec,
            state: State::Created,
            created_unix: now_unix(),
            started_unix: 0,
            boot_ms: 0,
            error: String::new(),
            stopped_on_purpose: false,
            reidentify: true,
        };
        let disk = self.store.vm_dir(&record.id).join(RW_DISK);
        let made = async {
            self.store.save(&record)?;
            if snapshot.is_empty() {
                self.copy_disk_of(&source, &disk).await?;
            } else {
                let dir = snapshots::dir(&self.store.vm_dir(&source.record.id), snapshot);
                let meta = snapshots::read_meta(&dir).map_err(|_| no_snapshot(snapshot))?;
                copy_disk(snapshots::disk(&dir), disk.clone()).await?;
                record.spec.disk_bytes = meta.disk_bytes;
                self.store.save(&record)?;
            }
            Ok::<_, DaemonError>(())
        };
        if let Err(err) = made.await {
            self.lock_index().names.remove(name.as_str());
            let _ = self.store.remove(&record.id);
            return Err(err);
        }
        let origin = source.record.name.clone();
        drop(source);
        let api = self.describe(&record, &Live::default());
        self.emit("forked", &record, format!("from {origin}"));
        let slot = Slot::new(record);
        self.lock_index().by_id.insert(slot.id.clone(), slot);
        tracing::info!(vm = %name, from = reference, "forked");
        Ok(api)
    }

    /// Copies the writable disk of the VM in `state` to `to`; a running
    /// guest's file system is frozen for the copy.
    async fn copy_disk_of(
        &self,
        state: &SlotState,
        to: &std::path::Path,
    ) -> Result<(), DaemonError> {
        if state.record.spec.disk_bytes == 0 {
            return Err(DaemonError::InvalidSpec(
                "this VM keeps its writes in memory; it has no disk to copy".to_owned(),
            ));
        }
        if matches!(state.record.state, State::Starting | State::Stopping) {
            return Err(wrong_state(&state.record));
        }
        let from = self.store.vm_dir(&state.record.id).join(RW_DISK);
        let agent = state.run.as_ref().and_then(|run| run.live.agent.clone());
        if let Some(agent) = &agent {
            freeze(agent, true).await?;
        }
        let copied = copy_disk(from, to.to_path_buf()).await;
        if let Some(agent) = &agent
            && let Err(err) = freeze(agent, false).await
        {
            tracing::warn!(%err, "thawing failed; the guest thaws by itself within a minute");
        }
        copied
    }

    /// Where a running VM's traffic can be captured: the host's copies of
    /// its frames, or its agent, which captures inside the guest.
    pub(crate) async fn capture_source(
        &self,
        reference: &str,
    ) -> Result<CaptureSource, DaemonError> {
        let slot = self.resolve(reference)?;
        let state = slot.state.lock().await;
        let Some(run) = state.run.as_ref() else {
            return Err(wrong_state(&state.record));
        };
        if state.record.spec.network == crate::record::Network::None {
            return Err(DaemonError::InvalidSpec(
                "this VM has no network to capture".to_owned(),
            ));
        }
        if let Some(taps) = &run.taps {
            return Ok(CaptureSource::Host(taps.subscribe()));
        }
        run.live
            .agent
            .clone()
            .map(CaptureSource::Guest)
            .ok_or_else(|| DaemonError::InvalidSpec("the VM's agent is not reachable".to_owned()))
    }

    pub(crate) async fn get(&self, reference: &str) -> Result<api::Vm, DaemonError> {
        let slot = self.resolve(reference)?;
        let state = slot.state.lock().await;
        Ok(self.describe(&state.record, &live_of(&state)))
    }

    pub(crate) async fn list(
        &self,
        labels: &std::collections::HashMap<String, String>,
    ) -> Vec<api::Vm> {
        let mut vms = Vec::new();
        for slot in self.slots() {
            let state = slot.state.lock().await;
            let matches = labels
                .iter()
                .all(|(key, value)| state.record.spec.labels.get(key) == Some(value));
            if matches {
                vms.push(self.describe(&state.record, &live_of(&state)));
            }
        }
        vms.sort_by(|a, b| {
            a.created_unix
                .cmp(&b.created_unix)
                .then(a.name.cmp(&b.name))
        });
        vms
    }

    /// Called when a `Hold` ends: an ephemeral VM goes away with its holder.
    pub(crate) async fn release(&self, id: &str) {
        let Ok(slot) = self.resolve(id) else { return };
        if !slot.state.lock().await.record.spec.ephemeral {
            return;
        }
        tracing::info!(vm = id, "holder left, removing ephemeral VM");
        if let Err(err) = self.remove(id, true).await
            && !matches!(err, DaemonError::NotFound(_))
        {
            tracing::warn!(vm = id, %err, "cannot remove released VM");
        }
    }

    /// Stops every running VM, in parallel.
    pub(crate) async fn stop_all(&self) {
        let mut running = Vec::new();
        for slot in self.slots() {
            if slot.state.lock().await.run.is_some() {
                running.push(slot.id.clone());
            }
        }
        // Not on purpose: VMs that restart always come back with the daemon.
        let stops = running.iter().map(|id| async move {
            if let Err(err) = self.stop(id, false, false).await {
                tracing::warn!(vm = %id, %err, "stop failed");
            }
        });
        futures::future::join_all(stops).await;
    }

    pub(crate) async fn running_count(&self) -> usize {
        let mut count = 0;
        for slot in self.slots() {
            if slot.state.lock().await.run.is_some() {
                count += 1;
            }
        }
        count
    }

    /// Records that a VM's hypervisor exited, and restarts it if its policy
    /// says so.
    /// The network backend of a running VM exited: the guest has no network
    /// until it restarts. Says so; the VM keeps running.
    async fn on_network_lost(self: &Arc<Self>, id: &str) {
        let Ok(slot) = self.resolve(id) else { return };
        let mut state = slot.state.lock().await;
        if state.record.state != State::Running {
            return;
        }
        let message = "the network backend exited, so the VM has no network; \
                       stop and start it to get it back";
        tracing::warn!(vm = %state.record.name, "{message}");
        message.clone_into(&mut state.record.error);
        if let Err(err) = self.store.save(&state.record) {
            tracing::warn!(vm = %state.record.name, %err, "cannot save the VM record");
        }
        self.emit("network-lost", &state.record, message);
    }

    async fn on_exit(self: &Arc<Self>, id: &str, exit: Result<MachineExit, DriverError>) {
        let Ok(slot) = self.resolve(id) else { return };
        let mut state = slot.state.lock().await;
        state.run = None;
        let clean = matches!(exit, Ok(MachineExit { code: Some(0) }));
        let asked_to_stop = state.record.state == State::Stopping;
        // `reboot` inside the VM. Cloud Hypervisor restarts the guest in
        // place; Hyper-V stops it (StopOnReset), so it is started again
        // here.
        let rebooted =
            clean && !asked_to_stop && guest_restarted(&self.store.vm_dir(id).join("console.log"));
        if asked_to_stop || clean {
            state.record.state = State::Stopped;
        } else {
            state.record.state = State::Failed;
            state.record.error = match exit {
                Ok(exit) => format!("the VM exited unexpectedly (code {:?})", exit.code),
                Err(err) => format!("lost the VM: {err}"),
            };
        }
        if let Ok(vm_id) = parse_id(id) {
            store::remove_dir(&self.paths.vm_runtime_dir(&vm_id));
        }
        tracing::info!(vm = %state.record.name, state = ?state.record.state, "stopped");
        if state.record.state == State::Failed {
            self.emit("failed", &state.record, state.record.error.clone());
        } else {
            self.emit("stopped", &state.record, "");
        }
        if state.record.spec.ephemeral {
            self.forget(&state.record);
            return;
        }
        if let Err(err) = self.store.save(&state.record) {
            tracing::warn!(vm = %state.record.name, %err, "cannot save the VM record");
        }
        let restart = !asked_to_stop
            && (rebooted
                || match state.record.spec.restart {
                    Restart::No => false,
                    Restart::OnFailure => state.record.state == State::Failed,
                    Restart::Always => true,
                });
        if restart {
            let ran = now_unix().saturating_sub(state.record.started_unix);
            if u64::try_from(ran).unwrap_or(0) >= STABLE_RUN.as_secs() {
                slot.restarts.store(0, Ordering::SeqCst);
            }
            drop(state);
            self.schedule_restart(&slot);
        }
    }

    /// Starts a VM again after a back-off that grows while it keeps
    /// stopping: 1 s, 2 s, 4 s ... up to a minute.
    fn schedule_restart(self: &Arc<Self>, slot: &Arc<Slot>) {
        let attempt = slot.restarts.fetch_add(1, Ordering::SeqCst);
        let delay = Duration::from_secs(1u64 << attempt.min(6)).min(MAX_RESTART_DELAY);
        let manager = Arc::clone(self);
        let slot = Arc::clone(slot);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            {
                let state = slot.state.lock().await;
                // Removed, started by someone else, or stopped on purpose
                // in the meantime.
                if !state.record.state.can_start() || state.record.stopped_on_purpose {
                    return;
                }
                tracing::info!(vm = %state.record.name, ?delay, "restarting");
                manager.emit("restarting", &state.record, format!("after {delay:?}"));
            }
            if manager.resolve(&slot.id).is_err() {
                return;
            }
            if let Err(err) = manager.start(&slot.id).await {
                tracing::warn!(vm = %slot.id, %err, "restart failed");
                manager.schedule_restart(&slot);
            }
        });
    }

    /// Starts the VMs that restart always, unless they were stopped on
    /// purpose; called when the daemon starts.
    pub(crate) async fn start_always(self: &Arc<Self>) {
        for slot in self.slots() {
            let wanted = {
                let state = slot.state.lock().await;
                state.record.spec.restart == Restart::Always
                    && !state.record.stopped_on_purpose
                    && state.record.state.can_start()
            };
            if wanted && let Err(err) = self.start(&slot.id).await {
                tracing::warn!(vm = %slot.id, %err, "cannot start a VM that restarts always");
                self.schedule_restart(&slot);
            }
        }
    }

    /// Removes expired VMs and stops idle ones, until the daemon exits.
    pub(crate) async fn housekeep(self: Arc<Self>) {
        let mut ticker = tokio::time::interval(HOUSEKEEPING);
        let checks_per_idle_check = (IDLE_CHECK.as_secs() / HOUSEKEEPING.as_secs()).max(1);
        let mut tick: u64 = 0;
        loop {
            ticker.tick().await;
            tick += 1;
            let check_idle = tick.is_multiple_of(checks_per_idle_check);
            let now = now_unix();
            for slot in self.slots() {
                let (expired, idle_check, agent, name) = {
                    let state = slot.state.lock().await;
                    let record = &state.record;
                    let expired = record.expires_unix().is_some_and(|at| now >= at);
                    let idle_after = record.spec.idle_stop_seconds;
                    let running_for =
                        u64::try_from(now.saturating_sub(record.started_unix)).unwrap_or(0);
                    let idle_check = check_idle
                        && idle_after > 0
                        && record.state == State::Running
                        && running_for >= idle_after;
                    (
                        expired,
                        idle_check.then_some(idle_after),
                        state.run.as_ref().and_then(|run| run.live.agent.clone()),
                        record.name.clone(),
                    )
                };
                if expired {
                    tracing::info!(vm = %name, "time to live is over; removing");
                    if let Ok(slot) = self.resolve(&slot.id) {
                        self.emit("expired", &slot.state.lock().await.record, "");
                    }
                    if let Err(err) = self.remove(&slot.id, true).await {
                        tracing::warn!(vm = %name, %err, "cannot remove an expired VM");
                    }
                    continue;
                }
                if let (Some(idle_after), Some(agent)) = (idle_check, agent)
                    && is_idle(&agent, Duration::from_secs(idle_after)).await
                {
                    tracing::info!(vm = %name, "idle; stopping");
                    self.emit("idle", &slot.state.lock().await.record, "");
                    if let Err(err) = self.stop(&slot.id, false, true).await {
                        tracing::warn!(vm = %name, %err, "cannot stop an idle VM");
                    }
                }
            }
        }
    }

    /// Drops a VM from the index and deletes its files.
    fn forget(&self, record: &VmRecord) {
        self.emit("removed", record, "");
        {
            let mut index = self.lock_index();
            index.by_id.remove(&record.id);
            index.names.remove(&record.name);
        }
        if let Err(err) = self.store.remove(&record.id) {
            tracing::warn!(vm = %record.name, %err, "cannot delete the VM directory");
        }
    }

    async fn get_or_gone(&self, slot: &Slot) -> Result<api::Vm, DaemonError> {
        let state = slot.state.lock().await;
        Ok(self.describe(&state.record, &live_of(&state)))
    }

    fn describe(&self, record: &VmRecord, live: &Live) -> api::Vm {
        let console = self.store.vm_dir(&record.id).join("console.log");
        record.to_api(live, console)
    }

    fn resolve(&self, reference: &str) -> Result<Arc<Slot>, DaemonError> {
        let index = self.lock_index();
        if let Some(slot) = index.by_id.get(reference) {
            return Ok(Arc::clone(slot));
        }
        if let Some(id) = index.names.get(reference)
            && let Some(slot) = index.by_id.get(id)
        {
            return Ok(Arc::clone(slot));
        }
        if reference.len() >= MIN_PREFIX {
            let mut matches = index
                .by_id
                .iter()
                .filter(|(id, _)| id.starts_with(reference));
            if let Some((_, slot)) = matches.next() {
                if matches.next().is_some() {
                    return Err(DaemonError::Ambiguous(reference.to_owned()));
                }
                return Ok(Arc::clone(slot));
            }
        }
        Err(DaemonError::NotFound(reference.to_owned()))
    }

    fn slots(&self) -> Vec<Arc<Slot>> {
        self.lock_index().by_id.values().cloned().collect()
    }

    fn lock_index(&self) -> std::sync::MutexGuard<'_, Index> {
        // A panic while holding this lock cannot leave the index half
        // updated (every update is a single insert or remove), so a poisoned
        // lock is still safe to use.
        self.index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Owns a running VM's hypervisor and network until the VM stops.
/// Whether the guest's kernel last said it is restarting, rather than
/// powering off, on the console in `console_log`. A panic restarts without
/// saying so, and stays a stop.
fn guest_restarted(console_log: &std::path::Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL: u64 = 8 * 1024;
    let Ok(mut file) = std::fs::File::open(console_log) else {
        return false;
    };
    let length = file.metadata().map_or(0, |meta| meta.len());
    let mut tail = Vec::new();
    if file
        .seek(SeekFrom::Start(length.saturating_sub(TAIL)))
        .is_err()
        || file.read_to_end(&mut tail).is_err()
    {
        return false;
    }
    last_power_event(&tail) == Some(PowerEvent::Restart)
}

#[derive(Debug, PartialEq, Eq)]
enum PowerEvent {
    Restart,
    PowerOff,
}

/// The last of the kernel's restart and power-off messages in `console`.
/// It prints them at emergency level, so `quiet` does not hide them.
fn last_power_event(console: &[u8]) -> Option<PowerEvent> {
    let find = |needle: &[u8]| {
        console
            .windows(needle.len())
            .rposition(|window| window == needle)
    };
    match (
        find(b"reboot: Restarting system"),
        find(b"reboot: Power down"),
    ) {
        (Some(restart), Some(off)) if off > restart => Some(PowerEvent::PowerOff),
        (Some(_), _) => Some(PowerEvent::Restart),
        (None, Some(_)) => Some(PowerEvent::PowerOff),
        (None, None) => None,
    }
}

async fn supervise(
    manager: Weak<Manager>,
    id: String,
    mut machine: Box<dyn Machine>,
    network: Option<NetworkHandle>,
    mut kill: oneshot::Receiver<()>,
    stopped: watch::Sender<bool>,
) {
    let mut network = network;
    let mut network_up = network.is_some();
    let exit = loop {
        tokio::select! {
            exit = machine.wait() => break exit,
            Ok(()) = &mut kill => break machine.kill().await,
            () = boot::network_exited(network.as_mut()), if network_up => {
                network_up = false;
                if let Some(manager) = manager.upgrade() {
                    manager.on_network_lost(&id).await;
                }
            }
        }
    };
    drop(network);
    if let Some(manager) = manager.upgrade() {
        manager.on_exit(&id, exit).await;
    }
    let _ = stopped.send(true);
}

/// Asks the agent to power the guest off; failures only mean a kill follows.
async fn request_shutdown(endpoint: &AgentEndpoint) {
    let deadline = Instant::now() + SHUTDOWN_REQUEST_TIMEOUT;
    let request = async {
        let channel = fvm_transport::host::connect(endpoint, deadline)
            .await
            .ok()?;
        AgentClient::new(channel)
            .shutdown(ShutdownRequest {})
            .await
            .ok()
    };
    if timeout(SHUTDOWN_REQUEST_TIMEOUT, request)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        tracing::debug!("the agent did not accept the shutdown request");
    }
}

/// Whether the guest had no session for `idle_for` and its CPU is idle.
/// An agent that does not answer, or predates the call, is not idle.
async fn is_idle(endpoint: &AgentEndpoint, idle_for: Duration) -> bool {
    let deadline = Instant::now() + ACTIVITY_TIMEOUT;
    let query = async {
        let channel = fvm_transport::host::connect(endpoint, deadline)
            .await
            .ok()?;
        AgentClient::new(channel)
            .activity(ActivityRequest {})
            .await
            .ok()
            .map(tonic::Response::into_inner)
    };
    match timeout(ACTIVITY_TIMEOUT, query).await.ok().flatten() {
        Some(activity) => {
            activity.sessions == 0
                && Duration::from_millis(activity.idle_ms) >= idle_for
                && activity.load1 < IDLE_LOAD
        }
        None => false,
    }
}

/// Where `fvm net capture` gets frames from.
pub(crate) enum CaptureSource {
    /// Copies the host's relay makes.
    Host(std::sync::mpsc::Receiver<fvm_net::Frame>),
    /// The agent, capturing inside the guest.
    Guest(AgentEndpoint),
}

/// Freezes or thaws a running guest's writable file system.
async fn freeze(endpoint: &AgentEndpoint, freeze: bool) -> Result<(), DaemonError> {
    let channel = fvm_transport::host::connect(endpoint, Instant::now() + ACTIVITY_TIMEOUT)
        .await
        .map_err(|err| DaemonError::Boot(err.to_string()))?;
    AgentClient::new(channel)
        .freeze(FreezeRequest { freeze })
        .await
        .map_err(|status| {
            DaemonError::InvalidSpec(format!(
                "the agent cannot freeze the disk ({}); stop the VM, or restart it to update its agent",
                status.message()
            ))
        })?;
    Ok(())
}

/// Copies a disk file on a blocking thread.
async fn copy_disk(from: std::path::PathBuf, to: std::path::PathBuf) -> Result<(), DaemonError> {
    tokio::task::spawn_blocking(move || fvm_disk::copy_disk(&from, &to))
        .await
        .map_err(|err| DaemonError::Io(std::io::Error::other(err)))?
        .map_err(|err| DaemonError::InvalidSpec(format!("cannot copy the disk: {err}")))
}

fn valid_snapshot_name(name: &str) -> Result<(), DaemonError> {
    name.parse::<VmName>().map(drop).map_err(|_| {
        DaemonError::InvalidSpec(format!(
            "invalid snapshot name `{name}`: lower-case letters, digits and -"
        ))
    })
}

fn no_snapshot(name: &str) -> DaemonError {
    DaemonError::InvalidSpec(format!("no snapshot named `{name}`"))
}

fn live_of(state: &SlotState) -> Live {
    state
        .run
        .as_ref()
        .map(|run| run.live.clone())
        .unwrap_or_default()
}

fn wrong_state(record: &VmRecord) -> DaemonError {
    DaemonError::WrongState {
        name: record.name.clone(),
        state: format!("{:?}", record.state).to_lowercase(),
    }
}

fn parse_id(id: &str) -> Result<VmId, DaemonError> {
    id.parse()
        .map_err(|err: fvm_core::vm::InvalidId| DaemonError::InvalidSpec(err.to_string()))
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kernels_last_word_decides_between_reboot_and_power_off() {
        let restart =
            b"[  OK  ] Reached target reboot.target\r\n[   9.1] reboot: Restarting system\r\n";
        assert_eq!(last_power_event(restart), Some(PowerEvent::Restart));
        let off = b"[   2.0] reboot: Power down\r\n";
        assert_eq!(last_power_event(off), Some(PowerEvent::PowerOff));
        // Cloud Hypervisor restarts in place: an older restart, then a
        // power-off, is a power-off.
        let both = [restart.as_slice(), off.as_slice()].concat();
        assert_eq!(last_power_event(&both), Some(PowerEvent::PowerOff));
        assert_eq!(last_power_event(b"Kernel panic - not syncing"), None);
    }
}
