//! Windows plumbing shared by fvm's crates: who a process runs as, sockets
//! std does not offer (Hyper-V, `AF_UNIX`), named pipes for gRPC, and job
//! objects that take child processes down with their parent.
//!
//! Empty on other platforms.

#![cfg(windows)]

pub mod elevation;
pub mod job;
pub mod net;
pub mod pipe;
pub mod security;
pub mod socket;

use std::io;

/// UTF-16, NUL-terminated, for Win32 calls.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// The last Win32 error as an [`io::Error`].
pub(crate) fn last_error() -> io::Error {
    io::Error::last_os_error()
}

/// Bytes free for the current user on the volume holding `path`.
pub fn free_bytes(path: &std::path::Path) -> io::Result<u64> {
    let path = wide(&path.to_string_lossy());
    let mut available = 0u64;
    // SAFETY: NUL-terminated path; only `available` is requested.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(last_error());
    }
    Ok(available)
}

/// The path an open file really has, after junctions and symbolic links,
/// as `C:\dir\file` (local volumes only).
pub fn final_path(file: &std::fs::File) -> io::Result<String> {
    /// The prefix of the verbatim paths `GetFinalPathNameByHandleW` returns.
    const VERBATIM: &str = "\\\\?\\";
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW,
    };
    let mut buffer = vec![0u16; 1024];
    loop {
        // SAFETY: the buffer holds `len` units.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                FILE_NAME_NORMALIZED,
            )
        } as usize;
        if len == 0 {
            return Err(last_error());
        }
        if len >= buffer.len() {
            buffer.resize(len + 1, 0);
            continue;
        }
        let path = String::from_utf16_lossy(&buffer[..len]);
        return match path.strip_prefix(VERBATIM) {
            Some(local) if !local.starts_with("UNC\\") => Ok(local.to_owned()),
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{path} is not on a local volume"),
            )),
        };
    }
}

/// Stops this process's standard handles from leaking into children.
///
/// Windows children inherit every inheritable handle, not only the ones
/// given as their standard streams. A background process started from a
/// terminal would otherwise hold the terminal's pipes open, and a pipeline
/// such as `fvm run ... | more` would never see its end.
pub fn keep_std_handles_private() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: plain handle queries and flag changes on our own handles;
        // invalid or null handles make the call fail harmlessly.
        unsafe {
            let handle = GetStdHandle(which);
            if !handle.is_null() {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}
