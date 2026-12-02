//! The network for guests without a network device (Hyper-V without
//! administrator rights): a TAP interface whose frames travel over vsock to
//! the host, which relays them to its user-mode network stack.
//!
//! PID 1 creates the interface before configuring the network, so the
//! server it forks inherits the descriptor; the server then waits for the
//! host on [`NET_VSOCK_PORT`] and moves frames both ways, each as a 16-bit
//! little-endian length followed by the frame.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::OnceLock;

use fvm_core::agent::NET_VSOCK_PORT;

/// Name the interface gets, so it is the guest's first interface.
pub(crate) const INTERFACE: &str = "eth0";
/// Largest frame a 16-bit length describes.
const MAX_FRAME: usize = u16::MAX as usize;

/// The TAP descriptor, set by PID 1 before it forks the server.
static TAP: OnceLock<OwnedFd> = OnceLock::new();

/// Creates the TAP interface. Its descriptor stays open for the life of the
/// VM: closing it would remove the interface.
pub(crate) fn create() -> io::Result<()> {
    let tun = File::options()
        .read(true)
        .write(true)
        .open("/dev/net/tun")?;
    // SAFETY: `ifreq` is plain data; zero is a valid start.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (slot, byte) in request.ifr_name.iter_mut().zip(INTERFACE.bytes()) {
        *slot = byte as libc::c_char;
    }
    request.ifr_ifru.ifru_flags = (libc::IFF_TAP | libc::IFF_NO_PI) as libc::c_short;
    // SAFETY: TUNSETIFF reads the request it is given.
    if unsafe { libc::ioctl(tun.as_raw_fd(), libc::TUNSETIFF as _, &mut request) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let _ = TAP.set(OwnedFd::from(tun));
    Ok(())
}

/// Starts relaying frames between the TAP interface and the host, if PID 1
/// created one. Runs on its own threads for the life of the process.
pub(crate) fn spawn_bridge() {
    let Some(tap) = TAP.get() else { return };
    let tap = tap.as_raw_fd();
    std::thread::spawn(move || {
        if let Err(err) = serve(tap) {
            tracing::error!(%err, "network bridge stopped");
        }
    });
}

/// Accepts the host, one connection at a time: the host reconnects if its
/// relay restarts.
fn serve(tap: i32) -> io::Result<()> {
    let listener = vsock_listener(NET_VSOCK_PORT)?;
    tracing::info!(port = NET_VSOCK_PORT, "network bridge listening");
    loop {
        // SAFETY: plain accept4(2) on a listening socket.
        let fd = unsafe {
            libc::accept4(
                listener.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: accept4 returned a new descriptor we now own.
        let host = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        relay(tap, host);
    }
}

/// Moves frames until the host goes away.
fn relay(tap: i32, host: File) {
    let Ok(mut to_host) = host.try_clone() else {
        return;
    };
    // SAFETY: borrows the TAP descriptor without closing it on drop.
    let tap_reader = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(tap) });
    let outbound = std::thread::spawn(move || {
        let mut tap_reader = &*tap_reader;
        let mut frame = vec![0u8; MAX_FRAME + 2];
        loop {
            let Ok(len) = tap_reader.read(&mut frame[2..]) else {
                return;
            };
            frame[..2].copy_from_slice(&(len as u16).to_le_bytes());
            if to_host.write_all(&frame[..len + 2]).is_err() {
                return;
            }
        }
    });
    // SAFETY: as above.
    let mut tap_writer = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(tap) });
    let mut from_host = host;
    let mut frame = vec![0u8; MAX_FRAME];
    loop {
        let mut len = [0u8; 2];
        if from_host.read_exact(&mut len).is_err() {
            break;
        }
        let len = usize::from(u16::from_le_bytes(len));
        if from_host.read_exact(&mut frame[..len]).is_err() {
            break;
        }
        // One write per frame: the TAP device takes whole frames.
        let _ = tap_writer.write(&frame[..len]);
    }
    // Wakes the outbound thread: its next write fails.
    // SAFETY: shutdown(2) on a descriptor this function owns.
    unsafe { libc::shutdown(from_host.as_raw_fd(), libc::SHUT_RDWR) };
    drop(from_host);
    drop(outbound);
}

fn vsock_listener(port: u32) -> io::Result<OwnedFd> {
    // SAFETY: plain socket(2); owned right away.
    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socket(2) returned a new descriptor.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: plain data; zero is a valid start.
    let mut address: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    address.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    address.svm_port = port;
    address.svm_cid = libc::VMADDR_CID_ANY;
    // SAFETY: `address` is a sockaddr_vm of the size given.
    let bound = unsafe {
        libc::bind(
            socket.as_raw_fd(),
            (&raw const address).cast(),
            size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        )
    };
    // SAFETY: plain listen(2).
    if bound < 0 || unsafe { libc::listen(socket.as_raw_fd(), 1) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}
