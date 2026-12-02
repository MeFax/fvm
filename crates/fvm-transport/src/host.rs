//! Host side: from an [`AgentEndpoint`] to a gRPC [`Channel`].

use std::io;
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::time::Duration;

use fvm_core::driver::AgentEndpoint;
use hyper_util::rt::TokioIo;
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::time::{Instant, sleep};
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

use crate::TransportError;

/// Delay between connection attempts while the guest boots.
const RETRY_DELAY: Duration = Duration::from_millis(5);

/// Longest handshake reply we accept; the real one is `OK <u32>`.
#[cfg(unix)]
const MAX_HANDSHAKE_LINE: usize = 32;

/// Opens a gRPC channel to the agent, retrying until `deadline` while the
/// guest is still booting.
pub async fn connect(
    endpoint: &AgentEndpoint,
    deadline: Instant,
) -> Result<Channel, TransportError> {
    let started = Instant::now();
    loop {
        match try_connect(endpoint).await {
            Ok(channel) => return Ok(channel),
            Err(err) if err.is_retryable() && Instant::now() + RETRY_DELAY < deadline => {
                tracing::trace!(error = %err, "agent not ready, retrying");
                sleep(RETRY_DELAY).await;
            }
            Err(err) if err.is_retryable() => {
                return Err(TransportError::Timeout(started.elapsed()));
            }
            Err(err) => return Err(err),
        }
    }
}

async fn try_connect(endpoint: &AgentEndpoint) -> Result<Channel, TransportError> {
    // The authority is never resolved; the connectors below decide where
    // bytes go.
    let channel = Endpoint::from_static("http://agent");
    match endpoint {
        #[cfg(unix)]
        AgentEndpoint::HybridVsock { socket, port } => {
            let (socket, port) = (socket.clone(), *port);
            channel
                .connect_with_connector(service_fn(move |_: Uri| {
                    let socket: PathBuf = socket.clone();
                    async move { connect_hybrid_vsock(&socket, port).await.map(TokioIo::new) }
                }))
                .await
                .map_err(TransportError::Channel)
        }
        #[cfg(windows)]
        AgentEndpoint::HvSocket { vm_id, port } => {
            let (vm_id, port) = (vm_id.clone(), *port);
            channel
                .connect_with_connector(service_fn(move |_: Uri| {
                    let vm_id = vm_id.clone();
                    async move { crate::hvsock::connect(&vm_id, port).await.map(TokioIo::new) }
                }))
                .await
                .map_err(TransportError::Channel)
        }
        #[allow(unreachable_patterns)]
        _ => Err(TransportError::Unsupported),
    }
}

/// Opens a stream to a guest vsock port through a VMM's hybrid vsock socket.
///
/// Protocol: write `CONNECT <port>\n`, then read `OK <host-port>\n`. The VMM
/// closes the connection instead when nothing listens on the guest port.
#[cfg(unix)]
pub async fn connect_hybrid_vsock(socket: &Path, port: u32) -> Result<UnixStream, TransportError> {
    let mut stream = UnixStream::connect(socket).await.map_err(not_ready_or_io)?;
    stream
        .write_all(format!("CONNECT {port}\n").as_bytes())
        .await
        .map_err(not_ready_or_io)?;

    // Read byte by byte so that no payload byte after the newline is consumed.
    let mut line = Vec::with_capacity(MAX_HANDSHAKE_LINE);
    loop {
        let byte = match stream.read_u8().await {
            Ok(byte) => byte,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(TransportError::NotReady(err));
            }
            Err(err) => return Err(not_ready_or_io(err)),
        };
        if byte == b'\n' {
            break;
        }
        if line.len() == MAX_HANDSHAKE_LINE {
            return Err(TransportError::Handshake(
                String::from_utf8_lossy(&line).into_owned(),
            ));
        }
        line.push(byte);
    }
    if line.starts_with(b"OK ") {
        Ok(stream)
    } else {
        Err(TransportError::Handshake(
            String::from_utf8_lossy(&line).into_owned(),
        ))
    }
}

pub(crate) fn not_ready_or_io(err: io::Error) -> TransportError {
    match err.kind() {
        io::ErrorKind::NotFound
        | io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe => TransportError::NotReady(err),
        _ => TransportError::Io(err),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    async fn fake_vmm(reply: &'static [u8]) -> (tempdir::Dir, tokio::task::JoinHandle<()>) {
        let dir = tempdir::Dir::new();
        let listener = UnixListener::bind(dir.path().join("vsock.sock")).expect("bind");
        let task = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.expect("accept");
            let mut request = [0u8; 13];
            conn.read_exact(&mut request).await.expect("read");
            assert_eq!(&request, b"CONNECT 1024\n");
            conn.write_all(reply).await.expect("write");
        });
        (dir, task)
    }

    #[tokio::test]
    async fn accepts_ok_and_keeps_following_bytes() {
        let (dir, task) = fake_vmm(b"OK 1073741824\npayload").await;
        let mut stream = connect_hybrid_vsock(&dir.path().join("vsock.sock"), 1024)
            .await
            .expect("handshake");
        let mut rest = [0u8; 7];
        stream.read_exact(&mut rest).await.expect("payload");
        assert_eq!(&rest, b"payload");
        task.await.expect("vmm");
    }

    #[tokio::test]
    async fn closed_port_is_not_ready() {
        let (dir, task) = fake_vmm(b"").await;
        let err = connect_hybrid_vsock(&dir.path().join("vsock.sock"), 1024)
            .await
            .unwrap_err();
        assert!(err.is_retryable(), "{err}");
        task.await.expect("vmm");
    }

    #[tokio::test]
    async fn missing_socket_is_not_ready() {
        let dir = tempdir::Dir::new();
        let err = connect_hybrid_vsock(&dir.path().join("none.sock"), 1024)
            .await
            .unwrap_err();
        assert!(err.is_retryable(), "{err}");
    }

    /// Minimal temporary directory, removed on drop.
    mod tempdir {
        use std::path::{Path, PathBuf};

        pub(super) struct Dir(PathBuf);

        impl Dir {
            pub(super) fn new() -> Self {
                let path = std::env::temp_dir().join(format!(
                    "fvm-transport-test-{}",
                    fvm_core::vm::VmId::generate()
                ));
                std::fs::create_dir_all(&path).expect("create temp dir");
                Self(path)
            }

            pub(super) fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }
}
