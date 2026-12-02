//! Connections to the daemon (started on demand) and to VM agents.

use std::fs::OpenOptions;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use fvm_core::driver::AgentEndpoint;
use fvm_core::paths::Paths;
use fvm_daemon::API_VERSION;
use fvm_proto::agent::v1::agent_client::AgentClient;
use fvm_proto::daemon::v1::daemon_client::DaemonClient;
use fvm_proto::daemon::v1::{HelloRequest, ShutdownRequest, Vm};
use hyper_util::rt::TokioIo;
use tokio::time::{Instant, sleep};
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

use crate::error::CliError;

pub(crate) type Daemon = DaemonClient<Channel>;
pub(crate) type Agent = AgentClient<Channel>;

/// How long a freshly spawned daemon may take to accept connections.
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a stopping daemon may take to release its socket.
const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(10);
/// How long an agent of a running VM may take to answer.
const AGENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Connects to the daemon, starting it if needed. A daemon left over from
/// another build is replaced when it runs no VMs.
pub(crate) async fn daemon(paths: &Paths) -> Result<Daemon, CliError> {
    let (client, stale) = connect_or_spawn(paths).await?;
    if !stale {
        return Ok(client);
    }
    tracing::info!("replacing an idle daemon from another build");
    stop_daemon(client, paths).await?;
    let (client, _) = connect_or_spawn(paths).await?;
    Ok(client)
}

/// Connects only to an already running daemon.
pub(crate) async fn running_daemon(paths: &Paths) -> Option<Daemon> {
    connect(paths).await.ok()
}

/// Asks the daemon to stop and waits until it is gone.
pub(crate) async fn stop_daemon(mut client: Daemon, paths: &Paths) -> Result<(), CliError> {
    client
        .shutdown(ShutdownRequest {})
        .await
        .map_err(CliError::daemon("shut down"))?;
    drop(client);
    let deadline = Instant::now() + DAEMON_STOP_TIMEOUT;
    while connect(paths).await.is_ok() {
        if Instant::now() > deadline {
            return Err(CliError::DaemonUnavailable {
                log: paths.daemon_log(),
            });
        }
        sleep(POLL).await;
    }
    Ok(())
}

/// Returns the client and whether the daemon runs another build while idle.
async fn connect_or_spawn(paths: &Paths) -> Result<(Daemon, bool), CliError> {
    let mut client = match connect(paths).await {
        Ok(client) => client,
        Err(_) => {
            spawn_daemon(paths)?;
            let deadline = Instant::now() + DAEMON_START_TIMEOUT;
            loop {
                match connect(paths).await {
                    Ok(client) => break client,
                    Err(_) if Instant::now() < deadline => sleep(POLL).await,
                    Err(_) => {
                        return Err(CliError::DaemonUnavailable {
                            log: paths.daemon_log(),
                        });
                    }
                }
            }
        }
    };
    let hello = client
        .hello(HelloRequest {
            api_version: API_VERSION,
            client_version: env!("CARGO_PKG_VERSION").to_owned(),
        })
        .await
        .map_err(CliError::daemon("answer the greeting"))?
        .into_inner();
    if hello.api_version != API_VERSION {
        return Err(CliError::DaemonVersion {
            daemon: hello.api_version,
            cli: API_VERSION,
        });
    }
    let other_build = hello.build != fvm_daemon::current_build();
    if other_build && hello.running_vms > 0 {
        tracing::warn!(
            "the daemon runs another fvm build; restart it with `fvm daemon stop` once its VMs are done"
        );
    }
    Ok((client, other_build && hello.running_vms == 0))
}

async fn connect(paths: &Paths) -> Result<Daemon, tonic::transport::Error> {
    #[cfg(unix)]
    let address = paths.daemon_socket();
    #[cfg(windows)]
    let address = paths.daemon_pipe();
    let channel = Endpoint::from_static("http://fvmd")
        .connect_with_connector(service_fn(move |_: Uri| {
            let address = address.clone();
            async move {
                #[cfg(unix)]
                let stream = tokio::net::UnixStream::connect(address).await?;
                #[cfg(windows)]
                let stream = fvm_windows::pipe::connect(&address).await?;
                Ok::<_, std::io::Error>(TokioIo::new(stream))
            }
        }))
        .await?;
    Ok(DaemonClient::new(channel))
}

/// Starts `fvm daemon run` in the background, in its own process group so a
/// Ctrl-C in this terminal does not reach it.
fn spawn_daemon(paths: &Paths) -> Result<(), CliError> {
    std::fs::create_dir_all(paths.data_dir())?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.daemon_log())?;
    let exe = std::env::current_exe()?;
    tracing::debug!(exe = %exe.display(), "starting the daemon");
    let mut command = std::process::Command::new(exe);
    command
        .args(["daemon", "run"])
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    detach(&mut command);
    command.spawn()?;
    Ok(())
}

#[cfg(unix)]
fn detach(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

/// No console of its own, and outside this console's Ctrl-C group.
#[cfg(windows)]
fn detach(command: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    fvm_windows::keep_std_handles_private();
    command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
}

/// Opens a channel to the agent of a running VM.
pub(crate) async fn agent(vm: &Vm) -> Result<Agent, CliError> {
    let endpoint = if !vm.agent_vm_id.is_empty() {
        AgentEndpoint::HvSocket {
            vm_id: vm.agent_vm_id.clone(),
            port: vm.agent_port,
        }
    } else if !vm.agent_socket.is_empty() {
        AgentEndpoint::HybridVsock {
            socket: PathBuf::from(&vm.agent_socket),
            port: vm.agent_port,
        }
    } else {
        return Err(CliError::NotRunning(vm.name.clone()));
    };
    let channel = fvm_transport::host::connect(&endpoint, Instant::now() + AGENT_TIMEOUT).await?;
    Ok(AgentClient::new(channel))
}
