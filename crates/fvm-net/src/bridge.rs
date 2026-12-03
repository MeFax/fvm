//! `bridge` mode (Linux): the guest's virtio-net device is a TAP device on
//! a bridge of the host, so the guest is one more machine on that network
//! and takes its address from the network's DHCP server.
//!
//! Making TAP devices takes root, once: `sudo fvm net bridge BRIDGE` creates
//! persistent ones owned by a user and puts them on the bridge ([`setup`]).
//! Each VM then claims a free one without any privilege ([`claim`]): the
//! kernel lets a TAP device's owner attach to it.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

use fvm_core::driver::AgentEndpoint;
use fvm_core::network::NetworkAttachment;

use crate::NetworkError;

/// Names of the TAP devices fvm makes: `fvmtap0`, `fvmtap1`, ...
pub const TAP_PREFIX: &str = "fvmtap";

const SYS_NET: &str = "/sys/class/net";

// From <linux/if_tun.h> and <linux/sockios.h>.
const TUNSETIFF: libc::Ioctl = 0x4004_54ca;
const TUNSETPERSIST: libc::Ioctl = 0x4004_54cb;
const TUNSETOWNER: libc::Ioctl = 0x4004_54cc;
const SIOCBRADDIF: libc::Ioctl = 0x89a2;
const IFF_TAP: libc::c_short = 0x0002;
const IFF_NO_PI: libc::c_short = 0x1000;
const IFF_VNET_HDR: libc::c_short = 0x4000;
/// What Cloud Hypervisor expects of a TAP device it is handed.
const TAP_FLAGS: libc::c_short = IFF_TAP | IFF_NO_PI | IFF_VNET_HDR;

/// A TAP device claimed for one VM. Dropping it lets the device go; the VMM
/// holds its own copy of the descriptor while it runs.
#[derive(Debug)]
pub struct BridgeNetwork {
    _tap: OwnedFd,
    name: String,
    bridge: String,
    attachment: NetworkAttachment,
}

impl BridgeNetwork {
    /// What the VMM attaches the guest's network device to.
    pub fn attachment(&self) -> Option<&NetworkAttachment> {
        Some(&self.attachment)
    }

    /// The TAP device.
    pub fn tap(&self) -> &str {
        &self.name
    }

    /// The bridge it is on.
    pub fn bridge(&self) -> &str {
        &self.bridge
    }

    /// Nothing to do once the guest is up.
    pub async fn attach_guest(&mut self, _agent: &AgentEndpoint) -> Result<(), NetworkError> {
        Ok(())
    }
}

/// A TAP device of this user on a bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tap {
    /// Interface name.
    pub name: String,
    /// The bridge it is on.
    pub bridge: String,
}

/// TAP devices owned by `uid` that sit on a bridge, by name; only those on
/// `bridge` when it is given.
pub fn taps_of(uid: u32, bridge: Option<&str>) -> Vec<Tap> {
    let Ok(entries) = fs::read_dir(SYS_NET) else {
        return Vec::new();
    };
    let mut taps: Vec<Tap> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let dir = entry.path();
            if !dir.join("tun_flags").exists() {
                return None;
            }
            let owner: i64 = fs::read_to_string(dir.join("owner"))
                .ok()?
                .trim()
                .parse()
                .ok()?;
            if owner != i64::from(uid) {
                return None;
            }
            let master = fs::read_link(dir.join("master")).ok()?;
            let master = master.file_name()?.to_string_lossy().into_owned();
            if !is_bridge(&master) || bridge.is_some_and(|wanted| wanted != master) {
                return None;
            }
            Some(Tap {
                name: entry.file_name().to_string_lossy().into_owned(),
                bridge: master,
            })
        })
        .collect();
    taps.sort_by_key(|tap| natural_key(&tap.name));
    taps
}

/// Whether the interface `name` is a bridge.
pub fn is_bridge(name: &str) -> bool {
    Path::new(SYS_NET).join(name).join("bridge").is_dir()
}

/// Claims a free TAP device of this user on `bridge` (or on any bridge) for
/// a guest with MAC address `mac`.
pub fn claim(bridge: Option<&str>, mac: [u8; 6]) -> Result<BridgeNetwork, NetworkError> {
    // SAFETY: geteuid cannot fail.
    let uid = unsafe { libc::geteuid() };
    let taps = taps_of(uid, bridge);
    let on = bridge.map_or_else(|| "a bridge".to_owned(), |name| name.to_owned());
    if taps.is_empty() {
        return Err(NetworkError::Bridge(format!(
            "none of your TAP devices is on {on}; make some once with `sudo fvm net bridge {}`",
            bridge.unwrap_or("BRIDGE")
        )));
    }
    let mut busy = 0;
    for tap in &taps {
        match attach(&tap.name) {
            Ok(fd) => {
                let attachment = NetworkAttachment::TapFd {
                    fd: fd.as_raw_fd(),
                    mac,
                };
                return Ok(BridgeNetwork {
                    _tap: fd,
                    name: tap.name.clone(),
                    bridge: tap.bridge.clone(),
                    attachment,
                });
            }
            Err(err) if err.raw_os_error() == Some(libc::EBUSY) => busy += 1,
            Err(err) => {
                return Err(NetworkError::Bridge(format!(
                    "cannot use {}: {err}",
                    tap.name
                )));
            }
        }
    }
    Err(NetworkError::Bridge(format!(
        "all {busy} of your TAP devices on {on} are in use; add more with \
         `sudo fvm net bridge {} --taps {}`",
        taps[0].bridge,
        busy + 4
    )))
}

/// Opens the existing TAP device `name`.
fn attach(name: &str) -> io::Result<OwnedFd> {
    let tun = open_tun()?;
    let mut request = interface_request(name)?;
    request.ifr_ifru.ifru_flags = TAP_FLAGS;
    // SAFETY: TUNSETIFF reads and writes the `ifreq` passed by pointer.
    if unsafe { libc::ioctl(tun.as_raw_fd(), TUNSETIFF, &mut request) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(tun)
}

/// Gives user `uid` at least `count` TAP devices on `bridge`, creating
/// persistent ones as needed, and returns all of theirs there. Needs root.
/// The devices last until the host restarts.
pub fn setup(bridge: &str, uid: u32, count: usize) -> io::Result<Vec<Tap>> {
    if !is_bridge(bridge) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{bridge} is not a bridge on this machine"),
        ));
    }
    let existing = taps_of(uid, Some(bridge)).len();
    let mut missing = count.saturating_sub(existing);
    let mut index = 0;
    while missing > 0 {
        let name = format!("{TAP_PREFIX}{index}");
        index += 1;
        if Path::new(SYS_NET).join(&name).exists() {
            continue;
        }
        create(&name, uid, bridge)?;
        missing -= 1;
    }
    Ok(taps_of(uid, Some(bridge)))
}

/// Deletes the TAP devices of user `uid` on `bridge`; returns their names.
/// Needs root.
pub fn remove(bridge: &str, uid: u32) -> io::Result<Vec<String>> {
    let mut removed = Vec::new();
    for tap in taps_of(uid, Some(bridge)) {
        let tun = attach(&tap.name)?;
        // SAFETY: TUNSETPERSIST takes an integer argument.
        if unsafe { libc::ioctl(tun.as_raw_fd(), TUNSETPERSIST, 0 as libc::c_ulong) } < 0 {
            return Err(io::Error::last_os_error());
        }
        removed.push(tap.name);
    }
    Ok(removed)
}

fn create(name: &str, uid: u32, bridge: &str) -> io::Result<()> {
    let tun = open_tun()?;
    let mut request = interface_request(name)?;
    request.ifr_ifru.ifru_flags = TAP_FLAGS;
    // SAFETY: each ioctl gets the argument type it documents: an `ifreq`
    // pointer for TUNSETIFF, integers for the others.
    unsafe {
        if libc::ioctl(tun.as_raw_fd(), TUNSETIFF, &mut request) < 0
            || libc::ioctl(tun.as_raw_fd(), TUNSETOWNER, libc::c_ulong::from(uid)) < 0
            || libc::ioctl(tun.as_raw_fd(), TUNSETPERSIST, 1 as libc::c_ulong) < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    drop(tun);
    let socket = control_socket()?;
    let index = interface_index(name)?;
    let mut request = interface_request(bridge)?;
    request.ifr_ifru.ifru_ifindex = index;
    // SAFETY: SIOCBRADDIF reads the bridge name and the port's index.
    if unsafe { libc::ioctl(socket.as_raw_fd(), SIOCBRADDIF, &mut request) } < 0 {
        return Err(io::Error::last_os_error());
    }
    set_up(&socket, name)
}

fn set_up(socket: &OwnedFd, name: &str) -> io::Result<()> {
    let mut request = interface_request(name)?;
    // SAFETY: SIOCGIFFLAGS fills `ifru_flags`; SIOCSIFFLAGS reads it.
    unsafe {
        if libc::ioctl(
            socket.as_raw_fd(),
            libc::SIOCGIFFLAGS as libc::Ioctl,
            &mut request,
        ) < 0
        {
            return Err(io::Error::last_os_error());
        }
        request.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
        if libc::ioctl(
            socket.as_raw_fd(),
            libc::SIOCSIFFLAGS as libc::Ioctl,
            &mut request,
        ) < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn open_tun() -> io::Result<OwnedFd> {
    // SAFETY: open(2) with a valid NUL-terminated path; the descriptor is
    // owned right away.
    unsafe {
        let fd = libc::open(c"/dev/net/tun".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

fn control_socket() -> io::Result<OwnedFd> {
    // SAFETY: a plain socket(2) call; the descriptor is owned right away.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

fn interface_index(name: &str) -> io::Result<libc::c_int> {
    let name = CString::new(name).map_err(|_| invalid_name())?;
    // SAFETY: a valid NUL-terminated string.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index == 0 {
        return Err(io::Error::last_os_error());
    }
    libc::c_int::try_from(index).map_err(|_| invalid_name())
}

fn interface_request(name: &str) -> io::Result<libc::ifreq> {
    if !fvm_core::network::valid_interface_name(name) {
        return Err(invalid_name());
    }
    // SAFETY: `ifreq` is plain data; all-zero is a valid value.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (slot, byte) in request.ifr_name.iter_mut().zip(name.bytes()) {
        *slot = byte as libc::c_char;
    }
    Ok(request)
}

fn invalid_name() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "not a network interface name")
}

/// `fvmtap10` after `fvmtap9`.
fn natural_key(name: &str) -> (String, u64) {
    let digits = name.len() - name.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let (stem, number) = name.split_at(name.len() - digits);
    (stem.to_owned(), number.parse().unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taps_sort_by_number() {
        let mut names = vec!["fvmtap10", "fvmtap2", "fvmtap1"];
        names.sort_by_key(|name| natural_key(name));
        assert_eq!(names, ["fvmtap1", "fvmtap2", "fvmtap10"]);
    }

    #[test]
    fn interface_names_are_checked() {
        assert!(interface_request("br0").is_ok());
        assert!(interface_request("../etc").is_err());
        assert!(interface_request("much-too-long-name").is_err());
    }
}
