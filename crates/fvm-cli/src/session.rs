//! One `Exec` exchange with the agent, wired to this process's stdio.

use std::collections::HashMap;
use std::process::ExitCode;

use fvm_core::agent::capability;
use fvm_proto::agent::v1::agent_client::AgentClient;
use fvm_proto::agent::v1::{
    EnsureAccountRequest, EnsureAccountResponse, ExecEvent, ExecRequest, ExecStart, Exited,
    HelloRequest, StdinClose, TerminalSize, exec_event::Event, exec_request::Msg, exited,
};
use fvm_term::{RawMode, Resizes, TermSize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Streaming;
use tonic::transport::Channel;

use crate::error::CliError;

/// Requests queued before stdin reading pauses.
const REQUEST_QUEUE: usize = 16;
/// Bytes per stdin read.
const STDIN_CHUNK: usize = 8 * 1024;

/// What to run in the guest.
#[derive(Debug, Default)]
pub(crate) struct ExecOptions {
    /// Program and arguments; empty for the login shell.
    pub(crate) argv: Vec<String>,
    pub(crate) env: HashMap<String, String>,
    pub(crate) cwd: Option<String>,
    /// Account to run as; `None` is root.
    pub(crate) user: Option<String>,
    /// Run in a terminal, with this process's terminal in raw mode.
    pub(crate) tty: bool,
}

/// How the guest process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuestExit {
    Code(i32),
    Signal(i32),
}

impl GuestExit {
    /// The exit code a shell would report: the code itself, or 128 + signal.
    pub(crate) fn exit_code(self) -> ExitCode {
        let code = match self {
            Self::Code(code) => code,
            Self::Signal(signal) => 128 + signal,
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        ExitCode::from((code & 0xff) as u8)
    }
}

impl From<Exited> for GuestExit {
    fn from(exited: Exited) -> Self {
        match exited.status {
            Some(exited::Status::Code(code)) => Self::Code(code),
            Some(exited::Status::Signal(signal)) => Self::Signal(signal),
            None => Self::Code(-1),
        }
    }
}

/// Runs a command in the guest with stdio forwarded, and waits for it.
pub(crate) async fn exec(
    agent: &mut AgentClient<Channel>,
    options: ExecOptions,
) -> Result<GuestExit, CliError> {
    let size = if options.tty {
        Some(fvm_term::size().map_err(CliError::Terminal)?)
    } else {
        None
    };
    let tty = options.tty;
    if options.user.is_some() {
        require(agent, capability::EXEC_USER).await?;
    }

    let (requests, outgoing) = mpsc::channel(REQUEST_QUEUE);
    let start = ExecStart {
        argv: options.argv,
        env: options.env,
        cwd: options.cwd.unwrap_or_default(),
        tty,
        size: size.map(terminal_size),
        user: options.user.unwrap_or_default(),
    };
    // Cannot fail: the receiver is alive until handed to the call below.
    let _ = requests.send(request(Msg::Start(start))).await;
    let mut events = agent
        .exec(ReceiverStream::new(outgoing))
        .await
        .map_err(CliError::agent("start the command"))?
        .into_inner();

    let raw_mode = if tty {
        Some(RawMode::enable().map_err(CliError::Terminal)?)
    } else {
        None
    };
    let stdin = tokio::spawn(pump_stdin(requests.clone(), tty));
    let resizes = tty.then(|| tokio::spawn(pump_resizes(requests.clone())));
    drop(requests);

    let outcome = forward_events(&mut events).await;

    stdin.abort();
    if let Some(resizes) = resizes {
        resizes.abort();
    }
    drop(raw_mode);
    outcome
}

/// Fails unless the agent reports `capability`. Agents ignore fields they do
/// not know, so a request relying on a new field must check first.
/// Creates the personal account `name` in the guest unless it exists.
pub(crate) async fn ensure_account(
    agent: &mut AgentClient<Channel>,
    name: &str,
) -> Result<EnsureAccountResponse, CliError> {
    require(agent, capability::ACCOUNT_ENSURE).await?;
    Ok(agent
        .ensure_account(EnsureAccountRequest {
            name: name.to_owned(),
        })
        .await
        .map_err(CliError::agent("create your account"))?
        .into_inner())
}

/// Fails unless the agent reports `capability`.
pub(crate) async fn require_capability(
    agent: &mut AgentClient<Channel>,
    capability: &'static str,
) -> Result<(), CliError> {
    require(agent, capability).await
}

async fn require(
    agent: &mut AgentClient<Channel>,
    capability: &'static str,
) -> Result<(), CliError> {
    let hello = agent
        .hello(HelloRequest {
            protocol_version: fvm_core::agent::PROTOCOL_VERSION,
            host_version: env!("CARGO_PKG_VERSION").to_owned(),
        })
        .await
        .map_err(CliError::agent("greet the agent"))?
        .into_inner();
    if hello.capabilities.iter().any(|name| name == capability) {
        Ok(())
    } else {
        Err(CliError::AgentLacks(capability))
    }
}

/// Copies output events to stdout/stderr until the exit event.
async fn forward_events(events: &mut Streaming<ExecEvent>) -> Result<GuestExit, CliError> {
    let mut stdout = tokio::io::stdout();
    let mut stderr = tokio::io::stderr();
    loop {
        let message = events
            .message()
            .await
            .map_err(CliError::agent("run the command"))?;
        let Some(ExecEvent { event }) = message else {
            return Err(CliError::AgentHungUp);
        };
        match event {
            Some(Event::Stdout(data)) => {
                stdout.write_all(&data).await?;
                stdout.flush().await?;
            }
            Some(Event::Stderr(data)) => {
                stderr.write_all(&data).await?;
                stderr.flush().await?;
            }
            Some(Event::Exited(exited)) => return Ok(exited.into()),
            // `Started`, or an event type added after this fvm was built.
            Some(Event::Started(_)) | None => {}
        }
    }
}

/// Forwards this process's stdin to the guest.
async fn pump_stdin(requests: mpsc::Sender<ExecRequest>, tty: bool) {
    // Without a guest terminal, an interactive stdin is not forwarded:
    // keystrokes meant for the local shell would vanish into the VM. Closing
    // it right away lets commands that read stdin finish.
    if !tty && fvm_term::stdin_is_terminal() {
        let _ = requests.send(request(Msg::StdinClose(StdinClose {}))).await;
        return;
    }
    let mut stdin = tokio::io::stdin();
    let mut buf = vec![0u8; STDIN_CHUNK];
    loop {
        match stdin.read(&mut buf).await {
            Ok(0) | Err(_) => {
                if !tty {
                    let _ = requests.send(request(Msg::StdinClose(StdinClose {}))).await;
                }
                return;
            }
            Ok(n) => {
                if requests
                    .send(request(Msg::Stdin(buf[..n].to_vec())))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}

/// Forwards terminal size changes to the guest.
async fn pump_resizes(requests: mpsc::Sender<ExecRequest>) {
    let Ok(mut resizes) = Resizes::watch() else {
        return;
    };
    while let Some(size) = resizes.next().await {
        if requests
            .send(request(Msg::Resize(terminal_size(size))))
            .await
            .is_err()
        {
            return;
        }
    }
}

fn request(msg: Msg) -> ExecRequest {
    ExecRequest { msg: Some(msg) }
}

fn terminal_size(size: TermSize) -> TerminalSize {
    TerminalSize {
        rows: size.rows.into(),
        cols: size.cols.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_shell_conventions() {
        assert_eq!(GuestExit::Code(3).exit_code(), ExitCode::from(3));
        assert_eq!(GuestExit::Signal(9).exit_code(), ExitCode::from(137));
        assert_eq!(GuestExit::Code(256 + 7).exit_code(), ExitCode::from(7));
    }
}
