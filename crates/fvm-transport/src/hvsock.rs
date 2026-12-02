//! Hyper-V sockets to a guest's vsock port, as async streams.
//!
//! Tokio cannot poll `AF_HYPERV` sockets, so each connection gets two
//! threads doing blocking I/O, joined to an in-memory duplex stream that the
//! async side reads and writes.

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;

use fvm_windows::socket::Socket;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

use crate::TransportError;
use crate::host::not_ready_or_io;

/// How long the guest may take to accept one connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// Bytes buffered in each direction.
const BUFFER: usize = 256 * 1024;

/// Connects to vsock `port` of the VM with runtime id `vm_id`.
pub async fn connect(vm_id: &str, port: u32) -> Result<DuplexStream, TransportError> {
    let vm_id = vm_id.to_owned();
    let socket =
        tokio::task::spawn_blocking(move || Socket::connect_vsock(&vm_id, port, CONNECT_TIMEOUT))
            .await
            .map_err(|err| TransportError::Io(std::io::Error::other(err)))?
            .map_err(|err| match err.kind() {
                // The VM is still booting, or its agent is not listening yet.
                std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::HostUnreachable
                | std::io::ErrorKind::NetworkUnreachable => TransportError::NotReady(err),
                _ => not_ready_or_io(err),
            })?;
    Ok(bridge(socket))
}

/// Joins a blocking socket to an async duplex stream.
pub fn bridge(socket: Socket) -> DuplexStream {
    let socket = Arc::new(socket);
    let (ours, theirs) = tokio::io::duplex(BUFFER);
    let (mut from_async, mut to_async) = tokio::io::split(theirs);
    let runtime = tokio::runtime::Handle::current();

    let reader = Arc::clone(&socket);
    let handle = runtime.clone();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match (&*reader).read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if handle.block_on(to_async.write_all(&buf[..n])).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = handle.block_on(to_async.shutdown());
    });

    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match runtime.block_on(from_async.read(&mut buf)) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if (&*socket).write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        // The async side is gone: wake the reader thread too.
        socket.shutdown();
    });
    ours
}
