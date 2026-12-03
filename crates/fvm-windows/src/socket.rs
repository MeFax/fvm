//! Blocking stream sockets of families std does not offer: Hyper-V sockets
//! (`AF_HYPERV`) to reach a VM, and `AF_UNIX`.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Once;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use windows_sys::Win32::Networking::WinSock::{
    AF_HYPERV, AF_UNIX, INVALID_SOCKET, SD_BOTH, SD_SEND, SOCK_STREAM, SOCKADDR, SOCKADDR_UN,
    SOCKET, SOCKET_ERROR, SOMAXCONN, WSA_FLAG_NO_HANDLE_INHERIT, WSA_FLAG_OVERLAPPED, WSADATA,
    WSAGetLastError, WSASocketW, WSAStartup, accept, bind, closesocket, connect, listen, recv,
    send, setsockopt, shutdown,
};
use windows_sys::Win32::System::Hypervisor::{
    HV_PROTOCOL_RAW, HVSOCKET_CONNECT_TIMEOUT, SOCKADDR_HV,
};
use windows_sys::core::GUID;

/// The last of the Hyper-V socket service GUID's fields; the first holds the
/// Linux guest's vsock port.
const VSOCK_TEMPLATE: (u16, u16, [u8; 8]) = (
    0xFACB,
    0x11E6,
    [0xBD, 0x58, 0x64, 0x00, 0x6A, 0x79, 0x86, 0xD3],
);

/// A connected, blocking stream socket. Reads and writes take `&self`, so
/// one thread may read while another writes.
#[derive(Debug)]
pub struct Socket(SOCKET);

impl Socket {
    fn new(family: u16, protocol: i32) -> io::Result<Self> {
        startup();
        // SAFETY: plain socket creation; the handle is owned by the result.
        let socket = unsafe {
            WSASocketW(
                i32::from(family),
                SOCK_STREAM,
                protocol,
                std::ptr::null(),
                0,
                WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
            )
        };
        if socket == INVALID_SOCKET {
            return Err(wsa_error());
        }
        Ok(Self(socket))
    }

    /// Connects to vsock `port` of the Linux guest in the VM with runtime id
    /// `vm_id`, waiting at most `timeout` for the guest to accept.
    pub fn connect_vsock(vm_id: &str, port: u32, timeout: Duration) -> io::Result<Self> {
        let vm = parse_guid(vm_id)?;
        let socket = Self::new(AF_HYPERV, HV_PROTOCOL_RAW as i32)?;
        let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: a u32 option value of the right size.
        unsafe {
            setsockopt(
                socket.0,
                HV_PROTOCOL_RAW as i32,
                HVSOCKET_CONNECT_TIMEOUT as i32,
                (&raw const millis).cast(),
                size_of::<u32>() as i32,
            )
        };
        let address = SOCKADDR_HV {
            Family: AF_HYPERV,
            Reserved: 0,
            VmId: vm,
            ServiceId: vsock_service(port),
        };
        socket.connect((&raw const address).cast(), size_of::<SOCKADDR_HV>())?;
        Ok(socket)
    }

    /// Connects to a unix socket.
    pub fn connect_unix(path: &Path) -> io::Result<Self> {
        let mut address = SOCKADDR_UN {
            sun_family: AF_UNIX,
            sun_path: [0; 108],
        };
        let bytes = path.to_string_lossy();
        if bytes.len() >= address.sun_path.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "socket path too long",
            ));
        }
        for (slot, byte) in address.sun_path.iter_mut().zip(bytes.bytes()) {
            *slot = byte as i8;
        }
        let socket = Self::new(AF_UNIX, 0)?;
        socket.connect((&raw const address).cast(), size_of::<SOCKADDR_UN>())?;
        Ok(socket)
    }

    fn connect(&self, address: *const SOCKADDR, len: usize) -> io::Result<()> {
        // SAFETY: `address` points at a socket address of `len` bytes.
        if unsafe { connect(self.0, address, len as i32) } == SOCKET_ERROR {
            return Err(wsa_error());
        }
        Ok(())
    }

    /// Stops sending; the peer reads end of stream.
    pub fn shutdown_write(&self) {
        // SAFETY: owned socket.
        unsafe { shutdown(self.0, SD_SEND) };
    }

    /// Stops both directions, waking a thread blocked in a read.
    pub fn shutdown(&self) {
        // SAFETY: owned socket.
        unsafe { shutdown(self.0, SD_BOTH) };
    }
}

impl Read for &Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = i32::try_from(buf.len()).unwrap_or(i32::MAX);
        // SAFETY: `buf` is writable for `len` bytes.
        let read = unsafe { recv(self.0, buf.as_mut_ptr(), len, 0) };
        if read == SOCKET_ERROR {
            return Err(wsa_error());
        }
        Ok(read as usize)
    }
}

impl Write for &Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = i32::try_from(buf.len()).unwrap_or(i32::MAX);
        // SAFETY: `buf` is readable for `len` bytes.
        let sent = unsafe { send(self.0, buf.as_ptr(), len, 0) };
        if sent == SOCKET_ERROR {
            return Err(wsa_error());
        }
        Ok(sent as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        // SAFETY: owned socket, closed once.
        unsafe { closesocket(self.0) };
    }
}

/// A Hyper-V socket on which the Linux guest of one VM connects to the
/// host's vsock `port`. [`Listener::stop`] wakes a thread blocked in
/// [`Listener::accept`].
#[derive(Debug)]
pub struct Listener(AtomicUsize);

impl Listener {
    /// Listens for the guest of the VM with runtime id `vm_id` connecting to
    /// vsock `port` on the host. The VM's bind security descriptor decides
    /// who may do this.
    pub fn vsock(vm_id: &str, port: u32) -> io::Result<Self> {
        let vm = parse_guid(vm_id)?;
        let socket = Socket::new(AF_HYPERV, HV_PROTOCOL_RAW as i32)?;
        let address = SOCKADDR_HV {
            Family: AF_HYPERV,
            Reserved: 0,
            VmId: vm,
            ServiceId: vsock_service(port),
        };
        // SAFETY: a SOCKADDR_HV of the stated size; plain listen call.
        unsafe {
            if bind(
                socket.0,
                (&raw const address).cast(),
                size_of::<SOCKADDR_HV>() as i32,
            ) == SOCKET_ERROR
                || listen(socket.0, SOMAXCONN as i32) == SOCKET_ERROR
            {
                return Err(wsa_error());
            }
        }
        let raw = socket.0;
        std::mem::forget(socket);
        Ok(Self(AtomicUsize::new(raw)))
    }

    /// Waits for the next connection.
    pub fn accept(&self) -> io::Result<Socket> {
        let listening = self.0.load(Ordering::SeqCst);
        if listening == INVALID_SOCKET {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "stopped"));
        }
        // SAFETY: a listening socket we own; no peer address wanted.
        let socket = unsafe { accept(listening, std::ptr::null_mut(), std::ptr::null_mut()) };
        if socket == INVALID_SOCKET {
            return Err(wsa_error());
        }
        Ok(Socket(socket))
    }

    /// Stops listening; a pending `accept` fails.
    pub fn stop(&self) {
        let listening = self.0.swap(INVALID_SOCKET, Ordering::SeqCst);
        if listening != INVALID_SOCKET {
            // SAFETY: the socket was ours and is closed once: the swap
            // above hands it to exactly one caller.
            unsafe { closesocket(listening) };
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The Hyper-V service GUID for a Linux guest's vsock port.
pub fn vsock_service(port: u32) -> GUID {
    let (data2, data3, data4) = VSOCK_TEMPLATE;
    GUID {
        data1: port,
        data2,
        data3,
        data4,
    }
}

/// `GUID` from its usual text form, braces optional.
pub fn parse_guid(text: &str) -> io::Result<GUID> {
    let uuid = uuid::Uuid::parse_str(text.trim_matches(['{', '}']))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let (data1, data2, data3, data4) = uuid.as_fields();
    Ok(GUID {
        data1,
        data2,
        data3,
        data4: *data4,
    })
}

fn startup() {
    static STARTUP: Once = Once::new();
    STARTUP.call_once(|| {
        // SAFETY: `data` is plain output storage. Winsock stays initialised
        // for the life of the process.
        let mut data: WSADATA = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        unsafe { WSAStartup(0x0202, &mut data) };
    });
}

fn wsa_error() -> io::Error {
    // SAFETY: reads the calling thread's Winsock error.
    io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vsock_ports_map_to_service_guids() {
        let guid = vsock_service(1024);
        assert_eq!(
            (guid.data1, guid.data2, guid.data3, guid.data4),
            parse_guid("00000400-FACB-11E6-BD58-64006A7986D3")
                .map(|g| (g.data1, g.data2, g.data3, g.data4))
                .expect("valid")
        );
        assert!(parse_guid("{00000400-FACB-11E6-BD58-64006A7986D3}").is_ok());
        assert!(parse_guid("nope").is_err());
    }

    #[test]
    fn unknown_vms_refuse_quickly() {
        let err = Socket::connect_vsock(
            "11111111-2222-3333-4444-555555555555",
            1024,
            Duration::from_millis(200),
        )
        .expect_err("no such VM");
        assert!(err.raw_os_error().is_some(), "{err}");
    }
}
