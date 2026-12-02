//! The VM manager: lifecycle, state and the processes behind running VMs.
//!
//! Locking: an index (sync mutex, never held across an await) maps ids and
//! names to slots; each slot has an async mutex around its record. Waiting
//! for a VM to stop never happens while holding its slot lock, because the
//! supervisor needs that lock to record the exit.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fvm_core::driver::{AgentEndpoint, DriverError, Machine, MachineExit};
use fvm_core::paths::Paths;
use fvm_core::vm::{VmId, VmName};
use fvm_proto::agent::v1::ShutdownRequest;
use fvm_proto::agent::v1::agent_client::AgentClient;
use fvm_proto::daemon::v1 as api;
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant, timeout};

use crate::boot::{self, BootEnv, NetworkHandle, RW_DISK};
use crate::error::DaemonError;
use crate::record::{Live, Spec, State, VmRecord};
use crate::store::{self, Store};

/// How long a guest may take to power off before it is killed.
const POWER_OFF_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait for the agent to accept a shutdown request.
const SHUTDOWN_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
/// Shortest unique id prefix accepted as a reference.
const MIN_PREFIX: usize = 3;

/// Owns every VM of the user.
#[derive(Debug)]
pub(crate) struct Manager {
    paths: Paths,
    store: Store,
    env: BootEnv,
    index: Mutex<Index>,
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
}

impl Manager {
    /// Loads the VM records and reconciles them with reality: nothing runs
    /// when the daemon starts, and ephemeral VMs do not survive a restart.
    pub(crate) fn open(paths: Paths) -> Result<Arc<Self>, DaemonError> {
        let env = BootEnv::discover(&paths)?;
        let store = Store::new(paths.vms_dir());
        let mut index = Index::default();
        for mut record in store.load_all() {
            store::remove_dir(&paths.vm_runtime_dir(&parse_id(&record.id)?));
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
            let slot = Arc::new(Slot {
                id: record.id.clone(),
                state: tokio::sync::Mutex::new(SlotState { record, run: None }),
            });
            index.by_id.insert(slot.id.clone(), slot);
        }
        tracing::info!(vms = index.by_id.len(), "VM records loaded");
        Ok(Arc::new(Self {
            paths,
            store,
            env,
            index: Mutex::new(index),
        }))
    }

    pub(crate) async fn create(&self, spec: api::VmSpec) -> Result<api::Vm, DaemonError> {
        let id = VmId::generate();
        let name = if spec.name.is_empty() {
            VmName::for_id(&id)
        } else {
            spec.name.parse::<VmName>()?
        };
        let spec = Spec::from_api(spec)?;
        if self.env.resolve_image(&spec.image).is_none() {
            return Err(DaemonError::UnknownImage(spec.image));
        }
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
        };
        let created = self.persist_new(&record).await;
        if let Err(err) = created {
            self.lock_index().names.remove(name.as_str());
            let _ = self.store.remove(&record.id);
            return Err(err);
        }
        let api = self.describe(&record, &Live::default());
        let slot = Arc::new(Slot {
            id: record.id.clone(),
            state: tokio::sync::Mutex::new(SlotState { record, run: None }),
        });
        self.lock_index().by_id.insert(slot.id.clone(), slot);
        tracing::info!(vm = %name, %id, "created");
        Ok(api)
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
        self.store.save(&state.record)?;

        let booted = match boot::boot(&self.env, &self.paths, &state.record).await {
            Ok(booted) => booted,
            Err(err) => {
                tracing::warn!(vm = %state.record.name, %err, "boot failed");
                state.record.state = State::Failed;
                state.record.error = err.to_string();
                self.store.save(&state.record)?;
                store::remove_dir(&self.paths.vm_runtime_dir(&parse_id(&slot.id)?));
                return Err(err);
            }
        };

        let live = match &booted.endpoint {
            AgentEndpoint::HybridVsock { socket, port } => Live {
                agent_socket: Some(socket.clone()),
                agent_port: *port,
                address: booted.address.clone(),
            },
            #[allow(unreachable_patterns)]
            _ => Live::default(),
        };
        let (kill_tx, kill_rx) = oneshot::channel();
        let (stopped_tx, stopped_rx) = watch::channel(false);
        state.run = Some(RunHandle {
            live,
            kill: Some(kill_tx),
            stopped: stopped_rx,
        });
        state.record.state = State::Running;
        state.record.started_unix = now_unix();
        state.record.boot_ms = booted.boot_ms;
        self.store.save(&state.record)?;
        tracing::info!(vm = %state.record.name, boot_ms = booted.boot_ms, "running");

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
    pub(crate) async fn stop(&self, reference: &str, force: bool) -> Result<api::Vm, DaemonError> {
        let slot = self.resolve(reference)?;
        let (socket, port, kill, mut stopped) = {
            let mut state = slot.state.lock().await;
            let Some(run) = state.run.as_mut() else {
                // Already down: stopping is idempotent.
                return Ok(self.describe(&state.record, &Live::default()));
            };
            let target = (
                run.live.agent_socket.clone(),
                run.live.agent_port,
                run.kill.take(),
                run.stopped.clone(),
            );
            state.record.state = State::Stopping;
            self.store.save(&state.record)?;
            target
        };

        if !force && let Some(socket) = socket {
            request_shutdown(socket, port).await;
        }
        let grace = if force {
            Duration::ZERO
        } else {
            POWER_OFF_TIMEOUT
        };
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
            self.stop(&slot.id, false).await?;
        }
        let state = slot.state.lock().await;
        if state.record.state.is_active() {
            return Err(wrong_state(&state.record));
        }
        self.forget(&state.record);
        tracing::info!(vm = %state.record.name, "removed");
        Ok(())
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
        let stops = running.iter().map(|id| async move {
            if let Err(err) = self.stop(id, false).await {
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

    /// Records that a VM's hypervisor exited.
    async fn on_exit(&self, id: &str, exit: Result<MachineExit, DriverError>) {
        let Ok(slot) = self.resolve(id) else { return };
        let mut state = slot.state.lock().await;
        state.run = None;
        let clean = matches!(exit, Ok(MachineExit { code: Some(0) }));
        if state.record.state == State::Stopping || clean {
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
        if state.record.spec.ephemeral {
            self.forget(&state.record);
        } else if let Err(err) = self.store.save(&state.record) {
            tracing::warn!(vm = %state.record.name, %err, "cannot save the VM record");
        }
    }

    /// Drops a VM from the index and deletes its files.
    fn forget(&self, record: &VmRecord) {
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
async fn supervise(
    manager: Weak<Manager>,
    id: String,
    mut machine: Box<dyn Machine>,
    network: Option<NetworkHandle>,
    mut kill: oneshot::Receiver<()>,
    stopped: watch::Sender<bool>,
) {
    let exit = tokio::select! {
        exit = machine.wait() => exit,
        Ok(()) = &mut kill => machine.kill().await,
    };
    drop(network);
    if let Some(manager) = manager.upgrade() {
        manager.on_exit(&id, exit).await;
    }
    let _ = stopped.send(true);
}

/// Asks the agent to power the guest off; failures only mean a kill follows.
async fn request_shutdown(socket: std::path::PathBuf, port: u32) {
    let endpoint = AgentEndpoint::HybridVsock { socket, port };
    let deadline = Instant::now() + SHUTDOWN_REQUEST_TIMEOUT;
    let request = async {
        let channel = fvm_transport::host::connect(&endpoint, deadline)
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
