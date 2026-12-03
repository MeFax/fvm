//! `Mount`: folders the host shares, through virtio-fs or Hyper-V's Plan 9
//! server.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use fvm_core::share::Share;
use fvm_proto::agent::v1::MountRequest;
use fvm_proto::agent::v1::mount_request::Kind;
use rustix::mount::{MountFlags, mount};

/// The guest side of a vsock connection to the host.
const VMADDR_CID_HOST: u32 = 2;
/// Bytes per Plan 9 message; what Hyper-V's server and hcsshim use.
const PLAN9_MSIZE: u32 = 65_536;

/// Mounts the share `request` describes.
pub(crate) fn mount_share(request: &MountRequest) -> io::Result<()> {
    if !Share::valid_guest_path(&request.target) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "`{}` is not a path a share can be mounted on",
                request.target
            ),
        ));
    }
    if request.tag.is_empty() || request.tag.contains([',', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid share tag",
        ));
    }
    fs::create_dir_all(&request.target)?;
    let flags = if request.read_only {
        MountFlags::RDONLY | MountFlags::NODEV
    } else {
        MountFlags::NODEV
    };
    match Kind::try_from(request.kind) {
        Ok(Kind::Virtiofs) => mount(
            request.tag.as_str(),
            request.target.as_str(),
            "virtiofs",
            flags,
            None,
        )
        .map_err(io::Error::from),
        Ok(Kind::Plan9) => {
            let channel = connect_host(request.port)?;
            let fd = channel.as_raw_fd();
            let options = CString::new(format!(
                "trans=fd,rfdno={fd},wfdno={fd},msize={PLAN9_MSIZE},version=9p2000.L,aname={}",
                request.tag
            ))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid share tag"))?;
            // The kernel takes its own reference to the connection; ours
            // closes when `channel` drops.
            mount(
                request.tag.as_str(),
                request.target.as_str(),
                "9p",
                flags,
                Some(options.as_c_str()),
            )
            .map_err(io::Error::from)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unknown kind of share",
        )),
    }
}

/// A vsock stream to the host's `port`.
fn connect_host(port: u32) -> io::Result<OwnedFd> {
    // SAFETY: plain socket creation; the descriptor is owned right after.
    let raw = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh descriptor nothing else owns.
    let socket = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: an all-zero sockaddr_vm is valid; the fields are set below.
    let mut address: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    address.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    address.svm_cid = VMADDR_CID_HOST;
    address.svm_port = port;
    // SAFETY: `address` is a valid sockaddr_vm of the stated size.
    let connected = unsafe {
        libc::connect(
            socket.as_raw_fd(),
            (&raw const address).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        )
    };
    if connected != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}
