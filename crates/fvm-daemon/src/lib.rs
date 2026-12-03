//! The fvm daemon.
//!
//! One per user. It owns every VM: boots them, keeps their network backends
//! alive, records their state under the data directory and removes ephemeral
//! ones. Clients talk to it over a unix socket in the runtime directory
//! (Linux) or a named pipe only its user may open (Windows); for commands
//! inside a VM they get the agent endpoint from it and talk to the agent
//! directly.

mod boot;
mod error;
mod hooks;
mod manager;
mod record;
mod service;
mod snapshots;
mod store;
mod templates;
mod tunnels;

use std::fs::{self, File};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use fvm_core::paths::Paths;
use fvm_proto::daemon::v1::daemon_server::DaemonServer;
use tokio::sync::watch;

pub use crate::error::DaemonError;
use crate::manager::Manager;
use crate::service::DaemonService;

/// Version of the daemon API. Clients refuse a daemon with another one.
pub const API_VERSION: u32 = 1;

/// How long open client connections may delay the exit once VMs are down.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Runs the daemon until a signal or a `Shutdown` call stops it.
pub async fn run(paths: Paths) -> Result<(), DaemonError> {
    fs::create_dir_all(paths.run_dir())?;
    restrict(paths.run_dir())?;
    let _lock = acquire_lock(&paths.daemon_lock())?;
    let (incoming, address) = listen(&paths)?;

    let manager = Manager::open(paths.clone())?;
    tokio::spawn(Arc::clone(&manager).housekeep());
    {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move { manager.start_always().await });
    }
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let service = DaemonService {
        manager: manager.clone(),
        build: build_id(),
        shutdown: shutdown_tx.clone(),
    };
    tracing::info!(%address, pid = std::process::id(), "daemon listening");

    let stop_signal = {
        let manager = manager.clone();
        async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => tracing::info!("interrupted"),
                () = terminated() => tracing::info!("terminated"),
                () = wait_until_true(&mut shutdown_rx) => {}
            }
            manager.stop_all().await;
            let _ = shutdown_tx.send(true);
        }
    };

    let (stopped_tx, stopped_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tonic::transport::Server::builder()
        .add_service(DaemonServer::new(service))
        .serve_with_incoming_shutdown(incoming, async move {
            stop_signal.await;
            let _ = stopped_tx.send(());
        });
    // Graceful shutdown waits for open connections; do not let a client that
    // never disconnects keep the daemon alive.
    let drain_deadline = async {
        let _ = stopped_rx.await;
        tokio::time::sleep(DRAIN_TIMEOUT).await;
    };
    tokio::select! {
        result = server => result?,
        () = drain_deadline => tracing::warn!("clients still connected; exiting anyway"),
    }

    #[cfg(unix)]
    let _ = fs::remove_file(paths.daemon_socket());
    tracing::info!("daemon stopped");
    Ok(())
}

#[cfg(unix)]
fn restrict(dir: &Path) -> Result<(), DaemonError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Windows: the data directory under the user's profile is private already.
#[cfg(windows)]
fn restrict(_dir: &Path) -> Result<(), DaemonError> {
    Ok(())
}

#[cfg(unix)]
fn listen(
    paths: &Paths,
) -> Result<(tokio_stream::wrappers::UnixListenerStream, String), DaemonError> {
    use std::os::unix::fs::PermissionsExt;
    let socket = paths.daemon_socket();
    match fs::remove_file(&socket) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
        _ => {}
    }
    let listener = tokio::net::UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    Ok((
        tokio_stream::wrappers::UnixListenerStream::new(listener),
        socket.display().to_string(),
    ))
}

#[cfg(windows)]
fn listen(
    paths: &Paths,
) -> Result<
    (
        impl futures::Stream<Item = std::io::Result<fvm_windows::pipe::PipeConnection>> + use<>,
        String,
    ),
    DaemonError,
> {
    let sid = fvm_windows::security::current_user_sid()?;
    let pipe = paths.daemon_pipe();
    // Only this user (and SYSTEM) may connect.
    let incoming = fvm_windows::pipe::incoming(&pipe, &format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)"))?;
    Ok((incoming, pipe))
}

/// Resolves when the service manager or `kill` asks the daemon to stop.
#[cfg(unix)]
async fn terminated() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut terminate) => {
            terminate.recv().await;
        }
        Err(_) => std::future::pending().await,
    }
}

/// Windows has no SIGTERM; Ctrl-C and `Shutdown` stop the daemon.
#[cfg(windows)]
async fn terminated() {
    std::future::pending().await
}

/// Takes the single-instance lock, held until the returned file is dropped.
fn acquire_lock(path: &Path) -> Result<File, DaemonError> {
    let file = File::create(path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(DaemonError::AlreadyRunning),
        Err(std::fs::TryLockError::Error(err)) => Err(err.into()),
    }
}

/// Identifies this executable: path and modification time.
fn build_id() -> String {
    std::env::current_exe()
        .and_then(|exe| {
            let modified = fs::metadata(&exe)?
                .modified()?
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(std::io::Error::other)?;
            Ok(format!("{}@{}", exe.display(), modified.as_secs()))
        })
        .unwrap_or_default()
}

/// Waits until a watched flag becomes `true` (or its sender is gone).
///
/// Returns `()` rather than the channel's read guard, which is not `Send`
/// and must not live across an await in a spawned task.
pub(crate) async fn wait_until_true(flag: &mut watch::Receiver<bool>) {
    let _ = flag.wait_for(|value| *value).await;
}

/// The build identity of the current executable, for clients that compare
/// it with a running daemon's.
pub fn current_build() -> String {
    build_id()
}
