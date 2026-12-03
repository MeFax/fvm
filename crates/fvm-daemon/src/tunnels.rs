//! Port forwards through the agent: a listener on this machine's loopback
//! per forward, and one agent `Tunnel` call per connection.
//!
//! Unlike ports the network backend publishes, these can be added to a
//! running VM and work without a guest network.

use std::collections::HashMap;
use std::io;
use std::time::Duration;

use fvm_core::driver::AgentEndpoint;
use fvm_proto::agent::v1::agent_client::AgentClient;
use fvm_proto::agent::v1::{TunnelOpen, TunnelRequest, tunnel_request};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tokio_stream::wrappers::ReceiverStream;

/// How long reaching the agent may take per connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Chunks queued towards the agent before reading from the client pauses.
const QUEUE: usize = 16;
const CHUNK: usize = 32 * 1024;

/// The forwards of one running VM; dropping it closes every listener.
#[derive(Debug, Default)]
pub(crate) struct Tunnels(HashMap<u16, AbortHandle>);

impl Tunnels {
    /// Listens on `127.0.0.1:host` and relays each connection to `guest`.
    pub(crate) async fn add(
        &mut self,
        host: u16,
        guest: u16,
        agent: AgentEndpoint,
    ) -> io::Result<()> {
        if self.0.contains_key(&host) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("port {host} is forwarded already"),
            ));
        }
        let listener = TcpListener::bind(("127.0.0.1", host)).await?;
        let task = tokio::spawn(async move {
            loop {
                let Ok((client, _)) = listener.accept().await else {
                    continue;
                };
                let agent = agent.clone();
                tokio::spawn(async move {
                    if let Err(err) = relay(client, guest, &agent).await {
                        tracing::debug!(guest, %err, "forwarded connection failed");
                    }
                });
            }
        });
        self.0.insert(host, task.abort_handle());
        Ok(())
    }

    /// Closes the listener on `host`.
    pub(crate) fn remove(&mut self, host: u16) {
        if let Some(task) = self.0.remove(&host) {
            task.abort();
        }
    }
}

impl Drop for Tunnels {
    fn drop(&mut self) {
        for task in self.0.values() {
            task.abort();
        }
    }
}

/// Carries one client connection to `guest` through the agent.
async fn relay(client: TcpStream, guest: u16, agent: &AgentEndpoint) -> io::Result<()> {
    let _ = client.set_nodelay(true);
    let channel = fvm_transport::host::connect(agent, Instant::now() + CONNECT_TIMEOUT)
        .await
        .map_err(io::Error::other)?;
    let (tx, rx) = mpsc::channel(QUEUE);
    let open = TunnelRequest {
        msg: Some(tunnel_request::Msg::Open(TunnelOpen { port: guest.into() })),
    };
    // Cannot fail: the receiver is alive until handed to the call below.
    let _ = tx.send(open).await;
    let mut from_guest = AgentClient::new(channel)
        .tunnel(ReceiverStream::new(rx))
        .await
        .map_err(|status| io::Error::other(status.message().to_owned()))?
        .into_inner();

    let (mut from_client, mut to_client) = client.into_split();
    let upstream = async move {
        let mut buf = vec![0u8; CHUNK];
        loop {
            match from_client.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let data = TunnelRequest {
                        msg: Some(tunnel_request::Msg::Data(buf[..n].to_vec())),
                    };
                    if tx.send(data).await.is_err() {
                        break;
                    }
                }
            }
        }
        // Dropping `tx` ends the request stream: the guest sees EOF.
    };
    let downstream = async move {
        while let Ok(Some(chunk)) = from_guest.message().await {
            if to_client.write_all(&chunk.data).await.is_err() {
                break;
            }
        }
        let _ = to_client.shutdown().await;
    };
    tokio::join!(upstream, downstream);
    Ok(())
}
