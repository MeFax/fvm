//! Named pipes carrying gRPC: a server whose connections tonic accepts, and
//! a client that waits while every pipe instance is busy.

use std::io;
use std::os::windows::io::AsRawHandle;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::Stream;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerSessionId};

use crate::security::SecurityAttributes;

/// How long to wait between attempts while every instance is busy.
const BUSY_RETRY: Duration = Duration::from_millis(5);

/// Facts about the client of an accepted connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipeInfo {
    /// Process id of the client.
    pub client_pid: u32,
}

/// One accepted connection.
#[derive(Debug)]
pub struct PipeConnection {
    pipe: NamedPipeServer,
    info: PipeInfo,
}

impl PipeConnection {
    /// Facts about the client.
    pub fn info(&self) -> PipeInfo {
        self.info
    }
}

impl AsyncRead for PipeConnection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_read(cx, buf)
    }
}

impl AsyncWrite for PipeConnection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.pipe).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(cx)
    }
}

impl tonic::transport::server::Connected for PipeConnection {
    type ConnectInfo = PipeInfo;

    fn connect_info(&self) -> PipeInfo {
        self.info
    }
}

/// Listens on pipe `name`, which only principals allowed by `sddl` may
/// open. Fails if another process already owns the name, so nobody can
/// squat it ahead of us.
pub fn incoming(
    name: &str,
    sddl: &str,
) -> io::Result<impl Stream<Item = io::Result<PipeConnection>> + Send + use<>> {
    let security = Arc::new(SecurityAttributes::from_sddl(sddl)?);
    let first = create(name, &security, true)?;
    let state = (first, name.to_owned(), security);
    Ok(futures::stream::unfold(Some(state), |state| async move {
        let (server, name, security) = state?;
        if let Err(err) = server.connect().await {
            return Some((Err(err), Some((server, name, security))));
        }
        // The next instance exists before this one is handed out, so a
        // client never finds the pipe missing.
        let next = match create(&name, &security, false) {
            Ok(next) => next,
            Err(err) => return Some((Err(err), None)),
        };
        let mut pid = 0;
        // SAFETY: valid pipe handle; `pid` is plain output.
        unsafe { GetNamedPipeClientProcessId(server.as_raw_handle(), &mut pid) };
        let connection = PipeConnection {
            pipe: server,
            info: PipeInfo { client_pid: pid },
        };
        Some((Ok(connection), Some((next, name, security))))
    }))
}

fn create(name: &str, security: &SecurityAttributes, first: bool) -> io::Result<NamedPipeServer> {
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(first)
        .reject_remote_clients(true);
    // SAFETY: `security` points at valid SECURITY_ATTRIBUTES for the call.
    unsafe { options.create_with_security_attributes_raw(name, security.as_ptr()) }
}

/// Opens pipe `name`, waiting while every instance is busy.
pub async fn connect(name: &str) -> io::Result<NamedPipeClient> {
    loop {
        match ClientOptions::new().open(name) {
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                tokio::time::sleep(BUSY_RETRY).await;
            }
            result => return result,
        }
    }
}

/// The session the server of a connected pipe runs in. Services run in
/// session 0, which no signed-in user's process can join: a client that
/// expects a service checks this to refuse a pipe instance someone else
/// created under the same name.
pub fn server_session(client: &NamedPipeClient) -> io::Result<u32> {
    let mut session = 0;
    // SAFETY: valid pipe handle; `session` is plain output.
    if unsafe { GetNamedPipeServerSessionId(client.as_raw_handle(), &mut session) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(session)
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[tokio::test]
    async fn serves_clients_and_refuses_a_second_owner() {
        let name = format!(r"\\.\pipe\fvm-test-{}", std::process::id());
        let sid = crate::security::current_user_sid().expect("sid");
        let sddl = format!("D:P(A;;GA;;;{sid})");
        let mut connections = Box::pin(incoming(&name, &sddl).expect("listen"));
        assert!(incoming(&name, &sddl).is_err(), "the name is taken");

        let client = tokio::spawn({
            let name = name.clone();
            async move {
                let mut client = connect(&name).await.expect("connect");
                client.write_all(b"ping").await.expect("write");
            }
        });
        let mut connection = connections.next().await.expect("one").expect("accepted");
        assert_eq!(connection.info().client_pid, std::process::id());
        let mut buf = [0u8; 4];
        connection.read_exact(&mut buf).await.expect("read");
        assert_eq!(&buf, b"ping");
        client.await.expect("client");
    }
}
