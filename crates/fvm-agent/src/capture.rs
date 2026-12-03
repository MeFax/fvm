//! `Capture`: the guest's network frames, read with a packet socket.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fvm_proto::agent::v1::CapturedFrame;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;

/// Frames queued towards the host; a slow host loses frames, it does not
/// slow the guest's network down.
const QUEUE: usize = 1024;
/// How often a quiet capture checks whether the host still listens.
const POLL: Duration = Duration::from_secs(1);

pub(crate) type FrameStream = ReceiverStream<Result<CapturedFrame, Status>>;

/// Starts capturing on `interface` (`eth0` when empty).
pub(crate) fn start(interface: &str) -> Result<FrameStream, Status> {
    let interface = if interface.is_empty() {
        "eth0"
    } else {
        interface
    };
    let socket = open(interface).map_err(|err| {
        Status::failed_precondition(format!("cannot capture on {interface}: {err}"))
    })?;
    let (tx, rx) = mpsc::channel(QUEUE);
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 65_536];
        while !tx.is_closed() {
            // SAFETY: `buf` is writable for its length.
            let read =
                unsafe { libc::recv(socket.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if read < 0 {
                let err = io::Error::last_os_error();
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) {
                    continue;
                }
                let _ = tx.blocking_send(Err(Status::aborted(err.to_string())));
                return;
            }
            let unix_nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| {
                    u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
                });
            let frame = CapturedFrame {
                data: buf[..read as usize].to_vec(),
                unix_nanos,
            };
            if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(Ok(frame)) {
                return;
            }
        }
    });
    Ok(ReceiverStream::new(rx))
}

/// A packet socket bound to `interface`, seeing both directions, with a
/// receive timeout so a quiet capture notices the host leaving.
fn open(interface: &str) -> io::Result<OwnedFd> {
    let all = (libc::ETH_P_ALL as u16).to_be();
    // SAFETY: plain socket creation; the descriptor is owned right after.
    let raw = unsafe {
        libc::socket(
            libc::AF_PACKET,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            i32::from(all),
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor nothing else owns.
    let socket = unsafe { OwnedFd::from_raw_fd(raw) };
    let name = CString::new(interface).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: NUL-terminated name.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: an all-zero sockaddr_ll is valid; the fields are set below.
    let mut address: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
    address.sll_family = libc::AF_PACKET as u16;
    address.sll_protocol = all;
    address.sll_ifindex = index as i32;
    // SAFETY: a sockaddr_ll of the stated size.
    let bound = unsafe {
        libc::bind(
            socket.as_raw_fd(),
            (&raw const address).cast(),
            std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
        )
    };
    if bound != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: an all-zero timeval is valid; the seconds are set below.
    let mut timeout: libc::timeval = unsafe { std::mem::zeroed() };
    timeout.tv_sec = POLL.as_secs().try_into().unwrap_or(1);
    // SAFETY: a timeval option of the stated size.
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const timeout).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    Ok(socket)
}
