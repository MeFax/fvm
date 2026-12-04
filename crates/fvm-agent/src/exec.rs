//! Running processes for `Exec`.
//!
//! One exec is three tasks:
//! - **output**: forwards stdout/stderr (or the terminal) to the host and
//!   reports the exit status;
//! - **requests**: reads the host's stream and dispatches stdin, resizes and
//!   signals;
//! - **stdin**: writes input to the process, so a process that does not read
//!   its input can never stall output forwarding.
//!
//! Every queue is bounded. A slow host slows the process down instead of
//! growing the agent's memory.

use std::collections::HashMap;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use fvm_proto::agent::v1::{
    ExecEvent, ExecRequest, ExecStart, Exited, Started, exec_event::Event, exec_request::Msg,
    exited,
};
use rustix::process::{Pid, Signal};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Status, Streaming};

use crate::account::{self, Account};
use crate::pty::{self, PtyMaster};

/// Events queued per exec before output forwarding waits for the host.
const EVENT_QUEUE: usize = 16;
/// Bytes per output read; with [`EVENT_QUEUE`] it bounds per-exec memory.
const READ_CHUNK: usize = 32 * 1024;
/// Stdin chunks queued before reading from the host pauses.
const STDIN_QUEUE: usize = 16;
/// After the process exits, how long to keep forwarding output still held by
/// background children that share its terminal or pipes.
const DRAIN_GRACE: Duration = Duration::from_millis(200);
/// How long a hung-up process may take to exit before it is killed.
const HANGUP_GRACE: Duration = Duration::from_secs(1);

/// The response stream of `Exec`.
pub(crate) type EventStream = ReceiverStream<Result<ExecEvent, Status>>;

type Events = mpsc::Sender<Result<ExecEvent, Status>>;

/// Starts the process described by the first request and returns the event
/// stream; the rest of the exchange runs in background tasks.
pub(crate) async fn start(mut requests: Streaming<ExecRequest>) -> Result<EventStream, Status> {
    let first = requests
        .message()
        .await?
        .ok_or_else(|| Status::invalid_argument("empty exec request stream"))?;
    let Some(Msg::Start(start)) = first.msg else {
        return Err(Status::invalid_argument(
            "the first exec request must be `start`",
        ));
    };
    let spec = ProcessSpec::resolve(start)?;
    let process = spawn(&spec).map_err(|err| spawn_status(&spec, &err))?;
    tracing::info!(pid = process.pid, program = %spec.program, tty = spec.tty.is_some(), "exec started");

    let (events, stream) = mpsc::channel(EVENT_QUEUE);
    tokio::spawn(supervise(process, requests, events));
    Ok(ReceiverStream::new(stream))
}

/// What to run, with defaults filled in.
#[derive(Debug)]
struct ProcessSpec {
    program: String,
    args: Vec<String>,
    /// Overrides `argv[0]`; a leading `-` asks the shell for a login shell.
    arg0: Option<String>,
    env: HashMap<String, String>,
    cwd: String,
    tty: Option<rustix::termios::Winsize>,
    /// Set when the process must give up root.
    identity: Option<Identity>,
}

impl ProcessSpec {
    fn resolve(start: ExecStart) -> Result<Self, Status> {
        let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
        let group = std::fs::read_to_string("/etc/group").unwrap_or_default();
        let mut account =
            account::resolve(&start.user, &passwd, &group).map_err(Status::invalid_argument)?;
        if !Path::new(&account.shell).exists() {
            account.shell = "/bin/sh".to_owned();
        }
        let identity = (!account.is_root()).then(|| Identity {
            uid: account.uid,
            gid: account.gid,
            groups: account.groups.clone(),
        });
        let (program, args, arg0) = match start.argv.split_first() {
            Some((program, args)) => (program.clone(), args.to_vec(), None),
            None => {
                let name = Path::new(&account.shell).file_name().map_or_else(
                    || "sh".to_owned(),
                    |name| name.to_string_lossy().into_owned(),
                );
                (account.shell.clone(), Vec::new(), Some(format!("-{name}")))
            }
        };
        let tty = start.tty.then(|| {
            let size = start.size.unwrap_or_default();
            pty::winsize(size.rows, size.cols)
        });

        let mut env = base_env(&account);
        if tty.is_some() {
            env.insert("TERM".to_owned(), "xterm-256color".to_owned());
        }
        env.extend(start.env);

        // A user created without a home directory starts in `/`.
        let cwd = match start.cwd {
            cwd if !cwd.is_empty() => cwd,
            _ if Path::new(&account.home).is_dir() => account.home,
            _ => "/".to_owned(),
        };
        Ok(Self {
            program,
            args,
            arg0,
            env,
            cwd,
            tty,
            identity,
        })
    }
}

fn base_env(account: &Account) -> HashMap<String, String> {
    [
        (
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        ),
        ("HOME", &account.home),
        ("USER", &account.name),
        ("LOGNAME", &account.name),
        ("SHELL", &account.shell),
        ("LANG", "C.UTF-8"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect()
}

/// The ids a process switches to before exec.
#[derive(Debug, Clone)]
struct Identity {
    uid: u32,
    gid: u32,
    groups: Vec<u32>,
}

impl Identity {
    /// Gives up root: groups first, then group id, then user id, so that
    /// no step loses the right to take the next.
    fn adopt(&self) -> io::Result<()> {
        let check = |rc: libc::c_long| {
            if rc == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        };
        // SAFETY: raw system calls, async-signal-safe; after fork this thread
        // is the whole process, so the per-thread semantics of the raw calls
        // cover it. `groups` was allocated before fork.
        unsafe {
            check(libc::syscall(
                libc::SYS_setgroups,
                self.groups.len(),
                self.groups.as_ptr(),
            ))?;
            check(libc::syscall(
                libc::SYS_setresgid,
                self.gid,
                self.gid,
                self.gid,
            ))?;
            check(libc::syscall(
                libc::SYS_setresuid,
                self.uid,
                self.uid,
                self.uid,
            ))?;
        }
        Ok(())
    }
}

/// A started process and its I/O.
struct Process {
    pid: u32,
    child: Child,
    io: ProcessIo,
}

enum ProcessIo {
    Tty(Arc<PtyMaster>),
    Pipes {
        stdin: Option<ChildStdin>,
        stdout: ChildStdout,
        stderr: ChildStderr,
    },
}

fn spawn(spec: &ProcessSpec) -> io::Result<Process> {
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .env_clear()
        .envs(&spec.env)
        .current_dir(&spec.cwd)
        .kill_on_drop(true);
    if let Some(arg0) = &spec.arg0 {
        command.arg0(arg0);
    }
    // SAFETY: only async-signal-safe system calls, no allocation.
    unsafe { command.pre_exec(normal_oom_score) };

    // `command` owns the child's ends of the terminal or pipes and closes
    // them when it goes out of scope at the end of this function. That
    // matters: the terminal only reports EOF once no process holds it.
    let process = match spec.tty {
        Some(size) => {
            let (master, slave) = pty::open(size)?;
            if let Some(identity) = &spec.identity {
                // The terminal belongs to the user, as after a login.
                rustix::fs::fchown(&slave, Some(rustix::fs::Uid::from_raw(identity.uid)), None)?;
            }
            command
                .stdin(Stdio::from(slave.try_clone()?))
                .stdout(Stdio::from(slave.try_clone()?))
                .stderr(Stdio::from(slave));
            // SAFETY: runs between fork and exec and only makes
            // async-signal-safe system calls.
            unsafe { command.pre_exec(pty::become_session_leader) };
            drop_root(&mut command, spec);
            let child = command.spawn()?;
            Process {
                pid: child.id().unwrap_or_default(),
                child,
                io: ProcessIo::Tty(Arc::new(master)),
            }
        }
        None => {
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            // A session of its own, so signals reach the whole job.
            // SAFETY: setsid(2) is async-signal-safe.
            unsafe {
                command.pre_exec(|| {
                    rustix::process::setsid()?;
                    Ok(())
                })
            };
            drop_root(&mut command, spec);
            let mut child = command.spawn()?;
            let missing = || io::Error::other("child pipes were not created");
            let stdin = child.stdin.take();
            let stdout = child.stdout.take().ok_or_else(missing)?;
            let stderr = child.stderr.take().ok_or_else(missing)?;
            Process {
                pid: child.id().unwrap_or_default(),
                child,
                io: ProcessIo::Pipes {
                    stdin,
                    stdout,
                    stderr,
                },
            }
        }
    };
    // Close our copies of the child's ends now; only the handles kept in
    // `process` remain open in the agent.
    drop(command);
    Ok(process)
}

/// Undoes the server's protection from the out-of-memory killer, which
/// children inherit: a command that eats the guest's memory is what the
/// kernel should kill, not the agent.
fn normal_oom_score() -> io::Result<()> {
    // SAFETY: open, write and close with a static path and buffer.
    unsafe {
        let fd = libc::open(
            c"/proc/self/oom_score_adj".as_ptr(),
            libc::O_WRONLY | libc::O_CLOEXEC,
        );
        if fd >= 0 {
            libc::write(fd, b"0".as_ptr().cast(), 1);
            libc::close(fd);
        }
    }
    Ok(())
}

/// Makes the child give up root after its session is set up, when the
/// spec names another account.
fn drop_root(command: &mut Command, spec: &ProcessSpec) {
    if let Some(identity) = spec.identity.clone() {
        // SAFETY: `adopt` only makes raw system calls and allocates nothing.
        unsafe { command.pre_exec(move || identity.adopt()) };
    }
}

fn spawn_status(spec: &ProcessSpec, err: &io::Error) -> Status {
    let message = format!("cannot run `{}` in `{}`: {err}", spec.program, spec.cwd);
    match err.kind() {
        io::ErrorKind::NotFound => Status::not_found(message),
        io::ErrorKind::PermissionDenied => Status::permission_denied(message),
        _ => Status::internal(message),
    }
}

/// Drives one exec to completion.
async fn supervise(process: Process, requests: Streaming<ExecRequest>, events: Events) {
    // Counts as activity until this function returns, however it does.
    let _session = crate::activity::Session::begin();
    let Process { pid, child, io } = process;
    if events
        .send(Ok(event(Event::Started(Started { pid }))))
        .await
        .is_err()
    {
        return; // The host left already; dropping `child` kills the process.
    }

    let (stdin_tx, stdin_rx) = mpsc::channel(STDIN_QUEUE);
    let outcome = match io {
        ProcessIo::Tty(master) => {
            let stdin = tokio::spawn(write_stdin(StdinSink::Tty(Arc::clone(&master)), stdin_rx));
            let reader = tokio::spawn(read_requests(
                requests,
                pid,
                stdin_tx,
                Some(Arc::clone(&master)),
            ));
            let outcome = forward_tty(child, pid, &master, &events).await;
            reader.abort();
            stdin.abort();
            outcome
        }
        ProcessIo::Pipes {
            stdin,
            stdout,
            stderr,
        } => {
            let stdin = tokio::spawn(write_stdin(StdinSink::Pipe(stdin), stdin_rx));
            let reader = tokio::spawn(read_requests(requests, pid, stdin_tx, None));
            let outcome = forward_pipes(child, pid, stdout, stderr, &events).await;
            reader.abort();
            stdin.abort();
            outcome
        }
    };

    match outcome {
        Ok(status) => {
            tracing::info!(pid, ?status, "exec finished");
            let _ = events.send(Ok(event(Event::Exited(exited(status))))).await;
        }
        Err(err) => {
            tracing::warn!(pid, %err, "exec failed");
            let _ = events
                .send(Err(Status::internal(format!("exec failed: {err}"))))
                .await;
        }
    }
}

/// Forwards terminal output until the terminal closes, or until the process
/// exited and [`DRAIN_GRACE`] passed.
async fn forward_tty(
    mut child: Child,
    pid: u32,
    master: &PtyMaster,
    events: &Events,
) -> io::Result<ExitStatus> {
    let mut buf = vec![0u8; READ_CHUNK];
    let mut status = None;
    let mut drain_until = None;
    loop {
        tokio::select! {
            read = master.read(&mut buf) => match read? {
                0 => break,
                n => if !forward(events, Event::Stdout(buf[..n].to_vec())).await {
                    return hang_up(child, pid).await;
                },
            },
            exited = child.wait(), if status.is_none() => {
                status = Some(exited?);
                drain_until = Some(Instant::now() + DRAIN_GRACE);
            }
            () = sleep_until(drain_until.unwrap_or_else(Instant::now)), if drain_until.is_some() => break,
            () = events.closed() => return hang_up(child, pid).await,
        }
    }
    match status {
        Some(status) => Ok(status),
        None => child.wait().await,
    }
}

/// Forwards stdout and stderr until both close, or until the process exited
/// and [`DRAIN_GRACE`] passed.
async fn forward_pipes(
    mut child: Child,
    pid: u32,
    mut stdout: ChildStdout,
    mut stderr: ChildStderr,
    events: &Events,
) -> io::Result<ExitStatus> {
    let mut out_buf = vec![0u8; READ_CHUNK];
    let mut err_buf = vec![0u8; READ_CHUNK];
    let (mut out_open, mut err_open) = (true, true);
    let mut status = None;
    let mut drain_until = None;
    while out_open || err_open || status.is_none() {
        tokio::select! {
            read = stdout.read(&mut out_buf), if out_open => match read? {
                0 => out_open = false,
                n => if !forward(events, Event::Stdout(out_buf[..n].to_vec())).await {
                    return hang_up(child, pid).await;
                },
            },
            read = stderr.read(&mut err_buf), if err_open => match read? {
                0 => err_open = false,
                n => if !forward(events, Event::Stderr(err_buf[..n].to_vec())).await {
                    return hang_up(child, pid).await;
                },
            },
            exited = child.wait(), if status.is_none() => {
                status = Some(exited?);
                drain_until = Some(Instant::now() + DRAIN_GRACE);
            }
            () = sleep_until(drain_until.unwrap_or_else(Instant::now)), if drain_until.is_some() => break,
            () = events.closed() => return hang_up(child, pid).await,
        }
    }
    match status {
        Some(status) => Ok(status),
        None => child.wait().await,
    }
}

/// Sends one event; `false` means the host is gone.
async fn forward(events: &Events, event_body: Event) -> bool {
    events.send(Ok(event(event_body))).await.is_ok()
}

/// The host went away: hang up the job like a closed terminal would, then
/// kill it if it does not exit.
async fn hang_up(mut child: Child, pid: u32) -> io::Result<ExitStatus> {
    tracing::info!(pid, "host left, hanging up");
    signal_job(pid, libc::SIGHUP);
    match timeout(HANGUP_GRACE, child.wait()).await {
        Ok(status) => status,
        Err(_) => {
            signal_job(pid, libc::SIGKILL);
            child.wait().await
        }
    }
}

/// Reads the host's requests after `start` and dispatches them.
async fn read_requests(
    mut requests: Streaming<ExecRequest>,
    pid: u32,
    stdin: mpsc::Sender<StdinMsg>,
    terminal: Option<Arc<PtyMaster>>,
) {
    loop {
        let msg = match requests.message().await {
            Ok(Some(request)) => request.msg,
            // The host finished sending; that closes stdin.
            Ok(None) => {
                let _ = stdin.send(StdinMsg::Close).await;
                return;
            }
            Err(status) => {
                tracing::debug!(pid, %status, "request stream ended");
                return;
            }
        };
        match msg {
            Some(Msg::Stdin(data)) => {
                if stdin.send(StdinMsg::Data(data)).await.is_err() {
                    tracing::debug!(pid, "stdin is closed, dropping input");
                }
            }
            Some(Msg::StdinClose(_)) => {
                let _ = stdin.send(StdinMsg::Close).await;
            }
            Some(Msg::Resize(size)) => match &terminal {
                Some(terminal) => {
                    if let Err(err) = terminal.resize(pty::winsize(size.rows, size.cols)) {
                        tracing::warn!(pid, %err, "resize failed");
                    }
                }
                None => tracing::debug!(pid, "resize ignored: no terminal"),
            },
            Some(Msg::Signal(signal)) => signal_job(pid, signal),
            Some(Msg::Start(_)) => tracing::warn!(pid, "ignoring a second `start`"),
            // A message type added after this agent was built.
            None => {}
        }
    }
}

enum StdinMsg {
    Data(Vec<u8>),
    Close,
}

enum StdinSink {
    Tty(Arc<PtyMaster>),
    Pipe(Option<ChildStdin>),
}

async fn write_stdin(mut sink: StdinSink, mut input: mpsc::Receiver<StdinMsg>) {
    while let Some(msg) = input.recv().await {
        let result = match (&mut sink, msg) {
            (StdinSink::Tty(master), StdinMsg::Data(data)) => master.write_all(&data).await,
            (StdinSink::Pipe(Some(pipe)), StdinMsg::Data(data)) => pipe.write_all(&data).await,
            (StdinSink::Pipe(pipe), StdinMsg::Close) => {
                // Dropping the pipe delivers EOF to the process.
                pipe.take();
                Ok(())
            }
            // A terminal has no EOF of its own; the user types Ctrl-D.
            (StdinSink::Tty(_), StdinMsg::Close) | (StdinSink::Pipe(None), StdinMsg::Data(_)) => {
                Ok(())
            }
        };
        if let Err(err) = result {
            tracing::debug!(%err, "stdin write failed; the process closed its input");
            return;
        }
    }
}

/// Signals the process group the exec started; every exec leads its own
/// session, so the group is the whole job.
fn signal_job(pid: u32, signal: i32) {
    let (Some(pid), Some(sig)) = (
        i32::try_from(pid).ok().and_then(Pid::from_raw),
        Signal::from_named_raw(signal),
    ) else {
        tracing::warn!(pid, signal, "ignoring an invalid signal request");
        return;
    };
    if let Err(err) = rustix::process::kill_process_group(pid, sig) {
        tracing::debug!(signal, %err, "signal not delivered");
    }
}

fn event(event: Event) -> ExecEvent {
    ExecEvent { event: Some(event) }
}

fn exited(status: ExitStatus) -> Exited {
    let status = match (status.code(), status.signal()) {
        (Some(code), _) => exited::Status::Code(code),
        (None, Some(signal)) => exited::Status::Signal(signal),
        (None, None) => exited::Status::Code(-1),
    };
    Exited {
        status: Some(status),
    }
}
