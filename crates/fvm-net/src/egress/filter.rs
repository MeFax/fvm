//! The seccomp side of egress filtering: a filter installed in passt just
//! before it starts, and a thread that answers the filter's notifications.
//!
//! The filter pauses `connect`, `sendmmsg`, `sendmsg`, and `sendto` with an
//! address; everything else runs untouched. The supervisor reads the
//! destination from passt's memory, checks it against the [`EgressPolicy`],
//! and lets the call continue or fails it with `ENETUNREACH`. passt is
//! trusted and single-threaded, so the address cannot change between the
//! check and the call.
//!
//! Two details make this work on an unmodified passt:
//! - passt marks itself non-dumpable, which would stop us from reading its
//!   memory. The filter turns `prctl(PR_SET_DUMPABLE)` into a successful
//!   no-op; passt still drops capabilities and sandboxes itself as usual.
//! - The listener fd is created inside the child, between fork and exec, and
//!   sent back over a socket pair. That one `sendmsg` is let through by its
//!   socket and flags, which passt never uses together.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::Command;
use std::thread::{self, JoinHandle};

use super::{EgressPolicy, SockAddr};

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xc000_003e; // AUDIT_ARCH_X86_64
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc000_00b7; // AUDIT_ARCH_AARCH64
/// x32 system calls on x86_64; never valid for this filter's process.
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// Flags of the one `sendmsg` that hands the listener back.
const HANDOFF_FLAGS: u32 = (libc::MSG_NOSIGNAL | libc::MSG_EOR) as u32;
/// `sizeof(struct sockaddr_storage)`: the kernel rejects longer addresses.
const MAX_SOCKADDR: u64 = 128;
/// `SECCOMP_USER_NOTIF_FD_SYNC_WAKE_UP`.
const SYNC_WAKE_UP: libc::c_ulong = 1;
/// The kernel's cap on `sendmmsg` batches (`UIO_MAXIOV`).
const MAX_BATCH: u64 = 1024;
/// `struct user_msghdr` and `struct mmsghdr` on 64-bit Linux.
const MSGHDR_SIZE: u64 = 56;
const MMSGHDR_SIZE: u64 = 64;

/// A filter to be installed in one child process.
#[derive(Debug)]
pub(crate) struct Filter {
    program: Vec<libc::sock_filter>,
    parent: OwnedFd,
    child: OwnedFd,
}

impl Filter {
    pub(crate) fn new() -> io::Result<Self> {
        let mut fds = [0; 2];
        // SAFETY: socketpair writes two descriptors into `fds`.
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both descriptors are new and owned by nobody else.
        let (parent, child) =
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        Ok(Self {
            program: program(child.as_raw_fd()),
            parent,
            child,
        })
    }

    /// Installs the filter in the program `command` starts, just before it
    /// replaces itself with that program.
    pub(crate) fn attach(&self, command: &mut Command) {
        use std::os::unix::process::CommandExt;
        let program = self.program.clone();
        let handoff = self.child.as_raw_fd();
        // SAFETY: `install` only makes async-signal-safe system calls and
        // allocates nothing.
        unsafe {
            command.pre_exec(move || install(&program, handoff));
        }
    }

    /// Takes the listener from the started child and answers its
    /// notifications on a thread, until the child exits.
    pub(crate) fn supervise(self, policy: EgressPolicy, name: &str) -> io::Result<Supervisor> {
        drop(self.child);
        let listener = receive_fd(&self.parent)?;
        let sizes = notif_sizes()?;
        // Linux 6.6+: wake the supervisor on the waiting task's CPU, which
        // roughly halves the cost of each paused call. Older kernels refuse
        // the flag and simply run slower.
        // SAFETY: the flag is passed by value; nothing is read or written.
        unsafe {
            libc::ioctl(
                listener.as_raw_fd(),
                libc::SECCOMP_IOCTL_NOTIF_SET_FLAGS as _,
                SYNC_WAKE_UP,
            )
        };
        let name = name.to_owned();
        let thread = thread::Builder::new()
            .name(format!("egress-{name}"))
            .spawn(move || serve(&listener, &policy, sizes, &name))?;
        Ok(Supervisor { _thread: thread })
    }
}

/// Runs `true` under the filter: proves that this kernel supports
/// everything `nat` mode needs.
pub(crate) fn probe() -> io::Result<()> {
    let filter = Filter::new()?;
    let mut command = Command::new("true");
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    filter.attach(&mut command);
    let mut child = command.spawn()?;
    let _supervisor = filter.supervise(EgressPolicy::default(), "probe")?;
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "a filtered process ended with {status}"
        )))
    }
}

/// The thread answering one passt's notifications. It ends by itself when
/// passt exits; if it ever stopped early, passt's filtered calls would fail
/// with `ENOSYS`, so the filter fails closed.
#[derive(Debug)]
pub(crate) struct Supervisor {
    _thread: JoinHandle<()>,
}

// ---------------------------------------------------------------------------
// The BPF program

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Label {
    Next,
    Allow,
    Notify,
    Pretend,
    Refuse,
    NoSuchCall,
    Kill,
    SendTo,
    SendMsg,
    Prctl,
}

#[derive(Debug, Clone, Copy)]
enum Insn {
    At(Label),
    Load(u32),
    Jeq(u32, Label, Label),
    Jge(u32, Label, Label),
    Ret(u32),
}

/// Offsets into `struct seccomp_data` (little-endian halves of 64-bit args).
const NR: u32 = 0;
const ARCH: u32 = 4;
const fn arg_low(index: u32) -> u32 {
    16 + index * 8
}
const fn arg_high(index: u32) -> u32 {
    arg_low(index) + 4
}

fn program(handoff: RawFd) -> Vec<libc::sock_filter> {
    use Insn::{Jeq, Jge, Load, Ret};
    use Label::*;
    let nr = |call: libc::c_long| call as u32;
    let handoff = handoff as u32;
    assemble(&[
        Load(ARCH),
        Jeq(AUDIT_ARCH, Next, Kill),
        Load(NR),
        Jge(X32_SYSCALL_BIT, NoSuchCall, Next),
        Jeq(nr(libc::SYS_connect), Notify, Next),
        Jeq(nr(libc::SYS_sendmmsg), Notify, Next),
        Jeq(nr(libc::SYS_sendmsg), SendMsg, Next),
        Jeq(nr(libc::SYS_sendto), SendTo, Next),
        Jeq(nr(libc::SYS_prctl), Prctl, Next),
        // io_uring would issue the same calls without passing the filter.
        Jeq(nr(libc::SYS_io_uring_setup), Refuse, Allow),
        // sendto(fd, buf, len, flags, dest_addr, addrlen): no address, no check.
        Insn::At(SendTo),
        Load(arg_low(4)),
        Jeq(0, Next, Notify),
        Load(arg_high(4)),
        Jeq(0, Allow, Notify),
        // sendmsg(fd, msg, flags): only the listener handoff skips the check.
        Insn::At(SendMsg),
        Load(arg_low(0)),
        Jeq(handoff, Next, Notify),
        Load(arg_low(2)),
        Jeq(HANDOFF_FLAGS, Allow, Notify),
        Insn::At(Prctl),
        Load(arg_low(0)),
        Jeq(libc::PR_SET_DUMPABLE as u32, Pretend, Allow),
        Insn::At(Notify),
        Ret(libc::SECCOMP_RET_USER_NOTIF),
        Insn::At(Allow),
        Ret(libc::SECCOMP_RET_ALLOW),
        // An errno of 0 skips the call and reports success.
        Insn::At(Pretend),
        Ret(libc::SECCOMP_RET_ERRNO),
        Insn::At(Refuse),
        Ret(libc::SECCOMP_RET_ERRNO | errno_data(libc::EPERM)),
        Insn::At(NoSuchCall),
        Ret(libc::SECCOMP_RET_ERRNO | errno_data(libc::ENOSYS)),
        Insn::At(Kill),
        Ret(libc::SECCOMP_RET_KILL_PROCESS),
    ])
}

const fn errno_data(errno: libc::c_int) -> u32 {
    errno as u32 & libc::SECCOMP_RET_DATA
}

/// Resolves labels into the forward jump offsets classic BPF uses.
fn assemble(insns: &[Insn]) -> Vec<libc::sock_filter> {
    const LD_W_ABS: u16 = 0x20; // BPF_LD (0) | BPF_W (0) | BPF_ABS
    const JEQ_K: u16 = 0x05 | 0x10; // BPF_JMP | BPF_JEQ | BPF_K
    const JGE_K: u16 = 0x05 | 0x30; // BPF_JMP | BPF_JGE | BPF_K
    const RET_K: u16 = 0x06; // BPF_RET | BPF_K

    let mut positions = Vec::new();
    let mut index = 0usize;
    for insn in insns {
        match insn {
            Insn::At(label) => positions.push((*label, index)),
            _ => index += 1,
        }
    }
    let offset = |from: usize, label: Label| -> u8 {
        if label == Label::Next {
            return 0;
        }
        let (_, target) = positions
            .iter()
            .find(|(candidate, _)| *candidate == label)
            .unwrap_or_else(|| panic!("label {label:?} is not placed"));
        u8::try_from(target - (from + 1)).expect("jump fits in eight bits")
    };
    let mut program = Vec::with_capacity(index);
    for insn in insns {
        let here = program.len();
        let (code, jt, jf, k) = match *insn {
            Insn::At(_) => continue,
            Insn::Load(k) => (LD_W_ABS, 0, 0, k),
            Insn::Jeq(k, yes, no) => (JEQ_K, offset(here, yes), offset(here, no), k),
            Insn::Jge(k, yes, no) => (JGE_K, offset(here, yes), offset(here, no), k),
            Insn::Ret(k) => (RET_K, 0, 0, k),
        };
        program.push(libc::sock_filter { code, jt, jf, k });
    }
    program
}

// ---------------------------------------------------------------------------
// In the child, between fork and exec

fn install(program: &[libc::sock_filter], handoff: RawFd) -> io::Result<()> {
    let prog = libc::sock_fprog {
        len: u16::try_from(program.len()).map_err(|_| io::Error::from_raw_os_error(libc::E2BIG))?,
        filter: program.as_ptr().cast_mut(),
    };
    // SAFETY: prctl and seccomp read only `prog`, which outlives the calls.
    let listener = unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &raw const prog,
        )
    };
    let Ok(listener) = RawFd::try_from(listener) else {
        return Err(io::Error::last_os_error());
    };
    if listener < 0 {
        return Err(io::Error::last_os_error());
    }
    let sent = send_fd(handoff, listener);
    // SAFETY: the listener was created above and is closed once; the
    // supervisor holds its own copy.
    unsafe { libc::close(listener) };
    sent
}

/// Sends `fd` over `socket` with [`HANDOFF_FLAGS`], without allocating.
fn send_fd(socket: RawFd, fd: RawFd) -> io::Result<()> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    // CMSG_SPACE(sizeof(int)) is 24 bytes on 64-bit Linux; u64 keeps it aligned.
    let mut space = [0u64; 4];
    // SAFETY: msghdr is plain data; the pointers set below outlive sendmsg,
    // and the control buffer is large enough for one descriptor.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = space.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
        let header = libc::CMSG_FIRSTHDR(&raw const msg);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        libc::CMSG_DATA(header).cast::<RawFd>().write_unaligned(fd);
        if libc::sendmsg(socket, &raw const msg, HANDOFF_FLAGS as libc::c_int) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// In the parent

fn receive_fd(socket: &OwnedFd) -> io::Result<OwnedFd> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut space = [0u64; 4];
    // SAFETY: as in `send_fd`; the kernel writes at most `msg_controllen`
    // bytes of control data, and the descriptor read back is new.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = space.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
        // The child sent it before exec, so it is already queued.
        let flags = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
        if libc::recvmsg(socket.as_raw_fd(), &raw mut msg, flags) < 0 {
            return Err(io::Error::other(format!(
                "egress filter was not handed over: {}",
                io::Error::last_os_error()
            )));
        }
        let header = libc::CMSG_FIRSTHDR(&raw const msg);
        if header.is_null()
            || (*header).cmsg_level != libc::SOL_SOCKET
            || (*header).cmsg_type != libc::SCM_RIGHTS
        {
            return Err(io::Error::other("egress filter was not handed over"));
        }
        let fd = libc::CMSG_DATA(header).cast::<RawFd>().read_unaligned();
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

/// Buffer sizes the running kernel uses for notifications.
#[derive(Debug, Clone, Copy)]
struct Sizes {
    notif: usize,
    resp: usize,
}

fn notif_sizes() -> io::Result<Sizes> {
    // SAFETY: plain data, filled by the kernel.
    let mut sizes: libc::seccomp_notif_sizes = unsafe { std::mem::zeroed() };
    // SAFETY: SECCOMP_GET_NOTIF_SIZES writes one seccomp_notif_sizes.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_GET_NOTIF_SIZES,
            0,
            &raw mut sizes,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Sizes {
        notif: usize::from(sizes.seccomp_notif).max(size_of::<libc::seccomp_notif>()),
        resp: usize::from(sizes.seccomp_notif_resp).max(size_of::<libc::seccomp_notif_resp>()),
    })
}

/// What happens to a paused call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Continue,
    Fail(libc::c_int),
}

fn serve(listener: &OwnedFd, policy: &EgressPolicy, sizes: Sizes, name: &str) {
    let fd = listener.as_raw_fd();
    // u64 words keep both buffers aligned for the kernel structs.
    let mut request = vec![0u64; sizes.notif.div_ceil(8)];
    let mut response = vec![0u64; sizes.resp.div_ceil(8)];
    while wait_readable(fd) {
        request.fill(0);
        // SAFETY: the buffer is zeroed and at least the kernel's size.
        let rc = unsafe {
            libc::ioctl(
                fd,
                libc::SECCOMP_IOCTL_NOTIF_RECV as _,
                request.as_mut_ptr(),
            )
        };
        if rc != 0 {
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR | libc::ENOENT) => continue,
                _ => {
                    tracing::warn!(vm = name, error = %io::Error::last_os_error(), "egress supervisor stopped");
                    return;
                }
            }
        }
        // SAFETY: the kernel filled a seccomp_notif at the buffer's start.
        let notif = unsafe { request.as_ptr().cast::<libc::seccomp_notif>().read() };
        let verdict = decide(&notif, policy, name);
        // If the target died meanwhile, the kernel discards the answer.
        respond(fd, notif.id, verdict, &mut response);
    }
}

fn wait_readable(fd: RawFd) -> bool {
    loop {
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let rc = unsafe { libc::poll(&raw mut poll, 1, -1) };
        if rc < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return false;
        }
        // POLLHUP: every process using the filter has exited.
        return poll.revents & libc::POLLIN != 0;
    }
}

fn respond(fd: RawFd, id: u64, verdict: Verdict, buffer: &mut [u64]) {
    buffer.fill(0);
    let (error, flags) = match verdict {
        Verdict::Continue => (0, libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32),
        Verdict::Fail(errno) => (-errno, 0),
    };
    let response = libc::seccomp_notif_resp {
        id,
        val: 0,
        error,
        flags,
    };
    // SAFETY: the buffer is aligned and at least seccomp_notif_resp long.
    unsafe {
        buffer
            .as_mut_ptr()
            .cast::<libc::seccomp_notif_resp>()
            .write(response);
        // ENOENT means the call was interrupted or the target died.
        libc::ioctl(fd, libc::SECCOMP_IOCTL_NOTIF_SEND as _, buffer.as_mut_ptr());
    }
}

fn decide(notif: &libc::seccomp_notif, policy: &EgressPolicy, name: &str) -> Verdict {
    let pid = notif.pid as libc::pid_t;
    let args = notif.data.args;
    let names = match libc::c_long::from(notif.data.nr) {
        libc::SYS_connect => vec![(args[1], args[2])],
        libc::SYS_sendto => vec![(args[4], args[5])],
        libc::SYS_sendmsg => match message_names(pid, args[1], 1, MSGHDR_SIZE) {
            Ok(names) => names,
            Err(_) => return Verdict::Fail(libc::EFAULT),
        },
        libc::SYS_sendmmsg => {
            match message_names(pid, args[1], args[2].min(MAX_BATCH), MMSGHDR_SIZE) {
                Ok(names) => names,
                Err(_) => return Verdict::Fail(libc::EFAULT),
            }
        }
        _ => return Verdict::Continue,
    };
    for (address, len) in names {
        if address == 0 {
            continue;
        }
        if len > MAX_SOCKADDR {
            return Verdict::Fail(libc::EINVAL);
        }
        let mut bytes = [0u8; MAX_SOCKADDR as usize];
        let bytes = &mut bytes[..len as usize];
        if read_remote(pid, address, bytes).is_err() {
            tracing::warn!(vm = name, "egress supervisor cannot read passt's memory");
            return Verdict::Fail(libc::EFAULT);
        }
        match SockAddr::parse(bytes) {
            SockAddr::Ip(destination) if !policy.permits(destination) => {
                tracing::debug!(vm = name, %destination, "refused guest traffic to an internal address");
                return Verdict::Fail(libc::ENETUNREACH);
            }
            SockAddr::Invalid => return Verdict::Fail(libc::EINVAL),
            SockAddr::Ip(_) | SockAddr::Other => {}
        }
    }
    Verdict::Continue
}

/// `(msg_name, msg_namelen)` of `count` message headers of `stride` bytes.
fn message_names(
    pid: libc::pid_t,
    address: u64,
    count: u64,
    stride: u64,
) -> io::Result<Vec<(u64, u64)>> {
    let mut headers = vec![0u8; (count * stride) as usize];
    read_remote(pid, address, &mut headers)?;
    Ok(headers
        .chunks_exact(stride as usize)
        .map(|header| {
            let name = u64::from_ne_bytes(header[..8].try_into().expect("eight bytes"));
            let len = u32::from_ne_bytes(header[8..12].try_into().expect("four bytes"));
            (name, u64::from(len))
        })
        .collect())
}

fn read_remote(pid: libc::pid_t, address: u64, buffer: &mut [u8]) -> io::Result<()> {
    if buffer.is_empty() {
        return Ok(());
    }
    let local = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    let remote = libc::iovec {
        iov_base: address as *mut libc::c_void,
        iov_len: buffer.len(),
    };
    // SAFETY: reads `buffer.len()` bytes from another process into `buffer`.
    let read = unsafe { libc::process_vm_readv(pid, &raw const local, 1, &raw const remote, 1, 0) };
    if usize::try_from(read).ok() == Some(buffer.len()) {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use std::net::{SocketAddr, TcpListener};
    use std::process::{Command, Stdio};

    use super::*;

    #[test]
    fn program_assembles_with_forward_jumps() {
        let program = program(7);
        assert!(program.len() < 64);
        // Ends with the four return blocks' last entry: kill.
        let last = program.last().expect("not empty");
        assert_eq!(last.code, 0x06);
        assert_eq!(last.k, libc::SECCOMP_RET_KILL_PROCESS);
    }

    /// Runs `script` in bash under the filter and returns (success, stderr).
    fn run_guarded(script: &str, policy: EgressPolicy) -> Option<(bool, String)> {
        let bash = fvm_core::host::find_program("bash")?;
        let filter = Filter::new().expect("socket pair");
        let mut command = Command::new(bash);
        command
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        filter.attach(&mut command);
        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                eprintln!("skipping: seccomp user notification unavailable: {error}");
                return None;
            }
        };
        let _supervisor = filter.supervise(policy, "test").expect("supervisor");
        let output = child.wait_with_output().expect("bash ran");
        Some((
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ))
    }

    #[test]
    fn refuses_internal_destinations_and_allows_exceptions() {
        let blocked = TcpListener::bind("127.0.0.1:0").expect("listener");
        let allowed = TcpListener::bind("127.0.0.1:0").expect("listener");
        let blocked_port = blocked.local_addr().expect("address").port();
        let allowed_port = allowed.local_addr().expect("address").port();
        let policy = EgressPolicy::new(
            vec![SocketAddr::from(([127, 0, 0, 1], allowed_port))],
            vec![],
        );

        let connect = |port: u16| format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
        let Some((ok, _)) = run_guarded(&connect(allowed_port), policy.clone()) else {
            return;
        };
        assert!(ok, "the excepted destination must stay reachable");
        let (ok, stderr) = run_guarded(&connect(blocked_port), policy).expect("ran before");
        assert!(!ok, "loopback must be refused");
        assert!(stderr.contains("unreachable"), "unexpected error: {stderr}");
    }

    #[test]
    fn processes_stay_dumpable() {
        // passt clears this flag; the filter keeps it set so that the
        // supervisor can read the process's memory.
        let script = "exec python3 -c 'import ctypes,sys; l=ctypes.CDLL(None); l.prctl(4,0,0,0,0); sys.exit(0 if l.prctl(3,0,0,0,0)==1 else 1)'";
        if fvm_core::host::find_program("python3").is_none() {
            return;
        }
        if let Some((ok, stderr)) = run_guarded(script, EgressPolicy::default()) {
            assert!(ok, "PR_SET_DUMPABLE must be a no-op: {stderr}");
        }
    }
}
