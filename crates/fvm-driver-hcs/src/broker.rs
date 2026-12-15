//! The broker: the privileged half of fvm on Windows.
//!
//! HCS answers only administrators, so this service runs as SYSTEM and
//! makes the calls for every user over a named pipe. It does as little as
//! possible with that power:
//!
//! - It builds the VM document itself from a narrow configuration; callers
//!   never pass HCS JSON.
//! - Every file a VM gets (kernel, initramfs, disks) is opened while acting
//!   as the caller, with the access the VM needs, so a user can only attach
//!   files they could open anyway. The file stays open without delete
//!   sharing until the VM is gone, so it cannot be swapped for another one
//!   between that check and HCS opening it.
//! - The VM's Hyper-V sockets admit only SYSTEM and the caller.
//! - A VM lives exactly as long as the `Run` call that created it.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures::Stream;
use fvm_core::brand;
use fvm_proto::broker::v1::broker_server::{Broker, BrokerServer};
use fvm_proto::broker::v1::run_event::Event;
use fvm_proto::broker::v1::run_input::Input;
use fvm_proto::broker::v1::{
    Exited, HelloReply, HelloRequest, RunEvent, RunInput, Started, VmConfig as ApiConfig,
};
use fvm_windows::pipe::PipeInfo;
use fvm_windows::security::Token;
use tokio::io::AsyncReadExt;
use tokio::net::windows::named_pipe::ClientOptions;
use tokio::sync::{mpsc, watch};
use tonic::{Request, Response, Status, Streaming};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

use crate::schema::{self, DiskConfig, VmConfig};
use crate::system::{self, System};

/// Version of the broker API; clients refuse another one.
pub const API_VERSION: u32 = 1;
/// Features this broker has beyond API v1, as `Hello` lists them.
pub const FEATURE_NESTED: &str = "nested";
/// The broker's pipe.
pub const PIPE: &str = r"\\.\pipe\fvm-broker";

/// The pipe of a development broker, from `FVM_BROKER_PIPE`, so it can run
/// beside the service without taking its clients. Daemons use it only with
/// `FVM_DEV_BROKER=1`.
pub fn dev_pipe() -> Option<String> {
    std::env::var(brand::env_var("BROKER_PIPE"))
        .ok()
        .filter(|name| name.starts_with(r"\\.\pipe\") && name.len() > r"\\.\pipe\".len())
}
/// SYSTEM and administrators own the pipe; signed-in users may call it.
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)";
/// How long the VM's console pipe may take to appear.
const CONSOLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Guest parameters: COM1 is the console (one UART, as hcsshim sets it up);
/// vsock must use the Hyper-V transport, so the virtio one, built into the
/// same kernel for Cloud Hypervisor, may not claim it first; a panic
/// reboots, which `StopOnReset` turns into a stop.
const KERNEL_PARAMS: &str = concat!(
    "console=ttyS0,115200 8250_core.nr_uarts=1 8250_core.skip_txen_test=1 ",
    "initcall_blacklist=virtio_vsock_init quiet panic=-1",
);
const MAX_DISKS: usize = 8;
const MAX_CMDLINE: usize = 4096;
const MIN_MEMORY_MIB: u64 = 128;

/// Serves the broker until `shutdown` resolves.
pub async fn serve(shutdown: impl Future<Output = ()> + Send) -> io::Result<()> {
    let pipe = dev_pipe().unwrap_or_else(|| PIPE.to_owned());
    let incoming = fvm_windows::pipe::incoming(&pipe, PIPE_SDDL)?;
    tracing::info!(pipe, "broker listening");
    tonic::transport::Server::builder()
        .add_service(BrokerServer::new(BrokerService))
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await
        .map_err(io::Error::other)
}

#[derive(Debug)]
struct BrokerService;

type EventStream = Pin<Box<dyn Stream<Item = Result<RunEvent, Status>> + Send>>;

#[tonic::async_trait]
impl Broker for BrokerService {
    async fn hello(&self, _: Request<HelloRequest>) -> Result<Response<HelloReply>, Status> {
        Ok(Response::new(HelloReply {
            api_version: API_VERSION,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            features: vec![FEATURE_NESTED.to_owned()],
        }))
    }

    type RunStream = EventStream;

    async fn run(
        &self,
        request: Request<Streaming<RunInput>>,
    ) -> Result<Response<EventStream>, Status> {
        let pid = request
            .extensions()
            .get::<PipeInfo>()
            .map(|info| info.client_pid)
            .ok_or_else(|| Status::internal("the caller is unknown"))?;
        let mut inputs = request.into_inner();
        let config = match inputs.message().await? {
            Some(RunInput {
                input: Some(Input::Config(config)),
            }) => config,
            _ => {
                return Err(Status::invalid_argument(
                    "the first message must be the VM configuration",
                ));
            }
        };
        validate(&config)?;
        let caller = Token::of_process(pid).map_err(|err| denied("identify the caller", &err))?;
        let sid = caller
            .user_sid()
            .map_err(|err| denied("identify the caller", &err))?;
        tracing::info!(vm = %config.id, user = %sid, "run");

        let caller = Arc::new(caller);
        let prepared = tokio::task::spawn_blocking(move || prepare(&config, caller, &sid))
            .await
            .map_err(|err| Status::internal(err.to_string()))??;

        let (events, receiver) = mpsc::channel(64);
        let (stop, stopped) = watch::channel(false);
        tokio::spawn(async move {
            // A Stop message, the end of the input stream or a broken
            // connection all mean the same: the caller is done with the VM.
            loop {
                match inputs.message().await {
                    Ok(Some(RunInput {
                        input: Some(Input::Stop(_)),
                    }))
                    | Ok(None)
                    | Err(_) => break,
                    Ok(Some(_)) => {}
                }
            }
            let _ = stop.send(true);
        });
        tokio::spawn(supervise(prepared, events, stopped));
        Ok(Response::new(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(receiver),
        )))
    }
}

fn validate(config: &ApiConfig) -> Result<(), Status> {
    let id_ok = !config.id.is_empty()
        && config.id.len() <= 64
        && config
            .id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !id_ok {
        return Err(Status::invalid_argument("invalid VM id"));
    }
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
    if config.cpus == 0 || config.cpus > cpus {
        return Err(Status::invalid_argument(format!(
            "cpus must be between 1 and {cpus}"
        )));
    }
    if config.memory_mib < MIN_MEMORY_MIB {
        return Err(Status::invalid_argument(format!(
            "memory must be at least {MIN_MEMORY_MIB} MiB"
        )));
    }
    if config.disks.is_empty() || config.disks.len() > MAX_DISKS {
        return Err(Status::invalid_argument(format!(
            "a VM takes 1 to {MAX_DISKS} disks"
        )));
    }
    if config.cmdline.len() > MAX_CMDLINE || config.cmdline.contains('\0') {
        return Err(Status::invalid_argument("invalid kernel command line"));
    }
    Ok(())
}

/// A VM whose files are checked and held, ready to create.
struct Prepared {
    id: String,
    /// The caller, whose rights every change to a file's access goes
    /// through.
    caller: Arc<Token>,
    document: String,
    console_pipe: String,
    files: Vec<HeldFile>,
}

/// A file opened as the caller and kept open so it cannot be replaced.
struct HeldFile {
    path: String,
    _handle: File,
}

fn prepare(config: &ApiConfig, caller: Arc<Token>, sid: &str) -> Result<Prepared, Status> {
    let id = format!("{}-{}", brand::NAME, config.id);
    let hold = |path: &str, write: bool| {
        hold_as(&caller, path, write).map_err(|err| denied(&format!("open {path}"), &err))
    };
    let kernel = hold(&config.kernel, false)?;
    let initrd = hold(&config.initrd, false)?;
    let mut disks = Vec::with_capacity(config.disks.len());
    for disk in &config.disks {
        let is_vhd = disk.path.to_ascii_lowercase().ends_with(".vhd")
            || disk.path.to_ascii_lowercase().ends_with(".vhdx");
        if !is_vhd {
            return Err(Status::invalid_argument(format!(
                "HCS attaches .vhd and .vhdx files only: {}",
                disk.path
            )));
        }
        disks.push((hold(&disk.path, !disk.read_only)?, disk.read_only));
    }
    let console_pipe = format!(r"\\.\pipe\{id}-console");
    let document = schema::document(&VmConfig {
        owner: brand::NAME.to_owned(),
        cpus: config.cpus,
        memory_mib: config.memory_mib,
        kernel: kernel.path.clone(),
        initrd: initrd.path.clone(),
        cmdline: format!("{KERNEL_PARAMS} {}", config.cmdline),
        disks: disks
            .iter()
            .map(|(file, read_only)| DiskConfig {
                path: file.path.clone(),
                read_only: *read_only,
            })
            .collect(),
        console_pipe: console_pipe.clone(),
        hvsock_sddl: schema::hvsock_sddl(sid),
        nested: config.nested,
    });
    let mut files = vec![kernel, initrd];
    files.extend(disks.into_iter().map(|(file, _)| file));
    Ok(Prepared {
        id,
        caller,
        document,
        console_pipe,
        files,
    })
}

/// Opens `path` as the caller and keeps it open: read access makes the
/// handle take part in sharing checks (a handle with attribute access only
/// does not), and leaving out delete sharing keeps anyone from renaming or
/// deleting the file while it is held. Also checks that the caller may write
/// it when `write`.
fn hold_as(caller: &Token, path: &str, write: bool) -> io::Result<HeldFile> {
    let _acting = caller.impersonate()?;
    let handle = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)?;
    if !handle.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file"));
    }
    let path = fvm_windows::final_path(&handle)?;
    if write {
        OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)?;
    }
    Ok(HeldFile {
        path,
        _handle: handle,
    })
}

fn denied(what: &str, err: &io::Error) -> Status {
    match err.kind() {
        io::ErrorKind::PermissionDenied => {
            Status::permission_denied(format!("cannot {what}: {err}"))
        }
        io::ErrorKind::NotFound => Status::not_found(format!("cannot {what}: {err}")),
        _ => Status::failed_precondition(format!("cannot {what}: {err}")),
    }
}

/// Creates, starts and watches one VM; terminates it when the caller is
/// done; reports everything as events.
async fn supervise(
    vm: Prepared,
    events: mpsc::Sender<Result<RunEvent, Status>>,
    mut stop: watch::Receiver<bool>,
) {
    let send = |event: Event| {
        let events = events.clone();
        async move {
            let _ = events.send(Ok(RunEvent { event: Some(event) })).await;
        }
    };
    let exited = |reason: String| Event::Exited(Exited { reason });

    // The VM's worker creates COM1's pipe, as Hyper-V does for any COM
    // port; connect as soon as it appears, to miss as little of the boot as
    // possible.
    tokio::spawn(relay_console(vm.console_pipe.clone(), events.clone()));
    let (id, document) = (vm.id.clone(), vm.document.clone());
    let paths: Vec<String> = vm.files.iter().map(|file| file.path.clone()).collect();
    let caller = Arc::clone(&vm.caller);
    let started = tokio::task::spawn_blocking(move || -> io::Result<(Arc<System>, String)> {
        let system = System::create(&id, &document)?;
        {
            // Granting changes each file's ACL: do it with the caller's
            // rights, so only files the caller may change can be granted,
            // whatever the path points at by now.
            let _acting = caller.impersonate()?;
            for path in &paths {
                system::grant_vm_access(&id, path)?;
            }
        }
        system.start()?;
        let properties = system.properties("{}")?;
        let runtime_id = property(&properties, "RuntimeId")
            .ok_or_else(|| io::Error::other("HCS reported no runtime id"))?;
        Ok((Arc::new(system), runtime_id))
    })
    .await
    .unwrap_or_else(|err| Err(io::Error::other(err)));

    let system = match started {
        Ok((system, runtime_id)) => {
            tracing::info!(vm = %vm.id, %runtime_id, "started");
            send(Event::Started(Started { runtime_id })).await;
            system
        }
        Err(err) => {
            tracing::warn!(vm = %vm.id, %err, "boot failed");
            revoke(&vm).await;
            send(exited(err.to_string())).await;
            return;
        }
    };

    // A stop request, or the caller hanging up.
    let stopping = async {
        let _ = stop.wait_for(|stop| *stop).await;
    };
    let mut exit = system.exit();
    let ended = async {
        exit.wait_for(Option::is_some)
            .await
            .map(|status| status.clone().unwrap_or_default())
    };
    let reason = tokio::select! {
        () = stopping => {
            let system = Arc::clone(&system);
            // Fails when the VM has already stopped, which is the goal.
            let _ = tokio::task::spawn_blocking(move || system.terminate()).await;
            String::new()
        }
        status = ended => match status {
            Ok(status) => {
                tracing::debug!(vm = %vm.id, %status, "exited");
                system::exit_reason(&status)
            }
            Err(_) => String::from("lost track of the VM"),
        },
    };
    drop(system);
    revoke(&vm).await;
    tracing::info!(vm = %vm.id, %reason, "stopped");
    send(exited(reason)).await;
}

async fn revoke(vm: &Prepared) {
    let id = vm.id.clone();
    let paths: Vec<String> = vm.files.iter().map(|file| file.path.clone()).collect();
    let caller = Arc::clone(&vm.caller);
    let _ = tokio::task::spawn_blocking(move || {
        let Ok(_acting) = caller.impersonate() else {
            return;
        };
        for path in paths {
            let _ = system::revoke_vm_access(&id, &path);
        }
    })
    .await;
}

/// Copies COM1 into console events until the VM closes the pipe.
async fn relay_console(pipe: String, events: mpsc::Sender<Result<RunEvent, Status>>) {
    let deadline = tokio::time::Instant::now() + CONSOLE_TIMEOUT;
    let mut console = loop {
        match ClientOptions::new().open(&pipe) {
            Ok(console) => break console,
            Err(_) if tokio::time::Instant::now() < deadline && !events.is_closed() => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(err) => {
                tracing::warn!(%pipe, %err, "no console");
                return;
            }
        }
    };
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        match console.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                let event = RunEvent {
                    event: Some(Event::Console(buf[..n].to_vec())),
                };
                if events.send(Ok(event)).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// A string field of a properties document.
fn property(document: &str, name: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(document).ok()?;
    value[name].as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ApiConfig {
        ApiConfig {
            id: "0123abcd".into(),
            cpus: 1,
            memory_mib: 512,
            kernel: r"C:\k".into(),
            initrd: r"C:\i".into(),
            cmdline: "fvm.root=/dev/sda".into(),
            disks: vec![fvm_proto::broker::v1::Disk {
                path: r"C:\d.vhd".into(),
                read_only: true,
            }],
            nested: false,
        }
    }

    #[test]
    fn validation_rejects_what_hcs_should_never_see() {
        assert!(validate(&config()).is_ok());
        for broken in [
            ApiConfig {
                id: "../x".into(),
                ..config()
            },
            ApiConfig {
                cpus: 0,
                ..config()
            },
            ApiConfig {
                cpus: 100_000,
                ..config()
            },
            ApiConfig {
                memory_mib: 1,
                ..config()
            },
            ApiConfig {
                disks: Vec::new(),
                ..config()
            },
            ApiConfig {
                cmdline: "a\0b".into(),
                ..config()
            },
        ] {
            assert!(validate(&broken).is_err(), "{broken:?}");
        }
    }

    #[test]
    fn files_are_opened_as_the_caller() {
        let dir = std::env::temp_dir().join(format!("fvm-broker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let file = dir.join("disk.vhd");
        std::fs::write(&file, b"x").expect("write");
        let me = Token::of_process(std::process::id()).expect("token");

        let held = hold_as(&me, &file.to_string_lossy(), true).expect("own file");
        assert!(held.path.ends_with("disk.vhd"), "{}", held.path);
        // Held without delete sharing: the file cannot be swapped.
        assert!(std::fs::remove_file(&file).is_err());
        drop(held);
        assert!(hold_as(&me, &dir.join("missing").to_string_lossy(), false).is_err());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
