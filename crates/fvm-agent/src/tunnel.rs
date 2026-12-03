//! `Tunnel`: TCP connections to guest ports, relayed over the agent channel,
//! so ports reach the host even without a guest network.

use fvm_proto::agent::v1::{TunnelData, TunnelRequest, tunnel_request};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Status, Streaming};

/// Chunks queued towards the host before reading from the guest pauses.
const QUEUE: usize = 16;
/// Bytes per read from the guest connection.
const CHUNK: usize = 32 * 1024;

pub(crate) type DataStream = ReceiverStream<Result<TunnelData, Status>>;

/// Opens the connection the first request names and relays until both
/// sides are done.
pub(crate) async fn open(mut requests: Streaming<TunnelRequest>) -> Result<DataStream, Status> {
    let first = requests
        .message()
        .await?
        .ok_or_else(|| Status::invalid_argument("empty tunnel request stream"))?;
    let Some(tunnel_request::Msg::Open(open)) = first.msg else {
        return Err(Status::invalid_argument(
            "the first tunnel request must be `open`",
        ));
    };
    let port = u16::try_from(open.port)
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| Status::invalid_argument("port out of range"))?;
    let stream = match TcpStream::connect(("127.0.0.1", port)).await {
        Ok(stream) => stream,
        Err(_) => TcpStream::connect(("::1", port)).await.map_err(|err| {
            Status::unavailable(format!("nothing accepts connections on port {port}: {err}"))
        })?,
    };
    let _ = stream.set_nodelay(true);
    let (mut from_guest, mut to_guest) = stream.into_split();

    let (tx, rx) = mpsc::channel(QUEUE);
    tokio::spawn(async move {
        let mut buf = vec![0u8; CHUNK];
        loop {
            match from_guest.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let data = TunnelData {
                        data: buf[..n].to_vec(),
                    };
                    if tx.send(Ok(data)).await.is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(Status::aborted(err.to_string()))).await;
                    break;
                }
            }
        }
    });
    tokio::spawn(async move {
        while let Ok(Some(request)) = requests.message().await {
            if let Some(tunnel_request::Msg::Data(data)) = request.msg
                && to_guest.write_all(&data).await.is_err()
            {
                break;
            }
        }
        let _ = to_guest.shutdown().await;
    });
    Ok(ReceiverStream::new(rx))
}
