//! `fvm port`: list and change a VM's port forwards; `fvm connect`: one
//! connection to a guest port on stdin and stdout, e.g. for ssh's
//! `ProxyCommand`.

use std::process::ExitCode;

use fvm_proto::agent::v1::{TunnelOpen, TunnelRequest, tunnel_request};
use fvm_proto::daemon::v1::{self as api, PortRequest, VmRef};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::cli::{ConnectArgs, PortArgs};
use crate::commands::connect;
use crate::error::CliError;
use crate::output;

#[derive(Serialize)]
struct PortView {
    host: u32,
    guest: u32,
    protocol: &'static str,
    /// `published` (by the network backend, fixed at creation) or
    /// `forwarded` (through the agent, `fvm port`).
    kind: &'static str,
}

pub(crate) async fn port(args: PortArgs, json: bool) -> Result<ExitCode, CliError> {
    let mut daemon = connect().await?;
    let mut vm = daemon
        .get_vm(VmRef {
            vm: args.vm.clone(),
        })
        .await
        .map_err(CliError::daemon("find the VM"))?
        .into_inner();
    for host in args.remove {
        vm = daemon
            .remove_port(PortRequest {
                vm: vm.id.clone(),
                host_port: host.into(),
                guest_port: 0,
            })
            .await
            .map_err(CliError::daemon("remove the forward"))?
            .into_inner();
    }
    for forward in &args.forwards {
        let (host, guest) = parse_forward(forward)?;
        vm = daemon
            .add_port(PortRequest {
                vm: vm.id.clone(),
                host_port: host.into(),
                guest_port: guest.into(),
            })
            .await
            .map_err(CliError::daemon("forward the port"))?
            .into_inner();
    }

    let views = views(&vm);
    if json {
        output::json(&views)?;
    } else if views.is_empty() {
        println!("no ports lead into {}", vm.name);
    } else {
        let rows: Vec<Vec<String>> = views
            .iter()
            .map(|view| {
                vec![
                    format!("127.0.0.1:{}", view.host),
                    format!("{}/{}", view.guest, view.protocol),
                    view.kind.to_owned(),
                ]
            })
            .collect();
        output::table(&["HOST", "GUEST", "KIND"], &rows);
    }
    Ok(ExitCode::SUCCESS)
}

fn views(vm: &api::Vm) -> Vec<PortView> {
    let spec = vm.spec.clone().unwrap_or_default();
    let protocol = |port: &api::PortForward| {
        if port.protocol == i32::from(api::Protocol::Udp) {
            "udp"
        } else {
            "tcp"
        }
    };
    spec.ports
        .iter()
        .map(|port| PortView {
            host: port.host_port,
            guest: port.guest_port,
            protocol: protocol(port),
            kind: "published",
        })
        .chain(spec.tunnels.iter().map(|port| PortView {
            host: port.host_port,
            guest: port.guest_port,
            protocol: "tcp",
            kind: "forwarded",
        }))
        .collect()
}

/// `HOST:GUEST`, or `PORT` for the same number on both sides.
fn parse_forward(text: &str) -> Result<(u16, u16), CliError> {
    let invalid = || {
        CliError::InvalidArgs(format!(
            "invalid forward `{text}`: use HOST:GUEST, e.g. 8080:80 (TCP only)"
        ))
    };
    let port = |part: &str| part.parse::<u16>().ok().filter(|port| *port != 0);
    match text.split_once(':') {
        Some((host, guest)) => Ok((
            port(host).ok_or_else(invalid)?,
            port(guest).ok_or_else(invalid)?,
        )),
        None => port(text).map(|port| (port, port)).ok_or_else(invalid),
    }
}

/// `fvm connect VM PORT`: stdin to the guest port, the guest port to
/// stdout, until both sides are done.
pub(crate) async fn connect_stdio(args: ConnectArgs) -> Result<ExitCode, CliError> {
    let mut agent = crate::commands::exec::agent_of(&args.vm).await?;
    crate::session::require_capability(&mut agent, fvm_core::agent::capability::TUNNEL).await?;
    let (tx, rx) = mpsc::channel(16);
    let open = TunnelRequest {
        msg: Some(tunnel_request::Msg::Open(TunnelOpen {
            port: args.port.into(),
        })),
    };
    // Cannot fail: the receiver is alive until handed to the call below.
    let _ = tx.send(open).await;
    let mut from_guest = agent
        .tunnel(ReceiverStream::new(rx))
        .await
        .map_err(CliError::agent("connect to the port"))?
        .into_inner();

    let upstream = tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match stdin.read(&mut buf).await {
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
    });
    let mut stdout = tokio::io::stdout();
    loop {
        match from_guest.message().await {
            Ok(Some(chunk)) => {
                stdout.write_all(&chunk.data).await?;
                stdout.flush().await?;
            }
            Ok(None) => break,
            Err(status) => return Err(CliError::agent("relay the connection")(status)),
        }
    }
    // The guest closed: whatever stdin still has has nowhere to go.
    upstream.abort();
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_forwards() {
        assert_eq!(parse_forward("8080:80").ok(), Some((8080, 80)));
        assert_eq!(parse_forward("5432").ok(), Some((5432, 5432)));
        assert!(parse_forward("0:80").is_err());
        assert!(parse_forward("8080:80/udp").is_err());
        assert!(parse_forward("x").is_err());
    }
}
