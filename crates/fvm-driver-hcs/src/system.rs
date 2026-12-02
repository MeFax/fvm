//! Thin, owned wrappers over the Host Compute Service API
//! (`computecore.dll`). Every call is synchronous: it creates an operation,
//! starts the request and waits for the operation's result document.

use std::io;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows_sys::Win32::System::HostComputeSystem::{
    HCS_OPERATION, HCS_SYSTEM, HcsCloseComputeSystem, HcsCloseOperation, HcsCreateComputeSystem,
    HcsCreateOperation, HcsGetComputeSystemProperties, HcsGrantVmAccess, HcsStartComputeSystem,
    HcsTerminateComputeSystem, HcsWaitForOperationResult,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::core::{HRESULT, PWSTR};

/// Wait without a time limit.
const INFINITE: u32 = u32::MAX;

/// An open compute system. Closing the last handle terminates the VM
/// (`ShouldTerminateOnLastHandleClosed`).
#[derive(Debug)]
pub(crate) struct System(HCS_SYSTEM);

// SAFETY: HCS handles may be used from any thread; the API serializes
// operations on one compute system itself.
unsafe impl Send for System {}
// SAFETY: as above; every method takes `&self` and only passes the handle.
unsafe impl Sync for System {}

impl System {
    /// Creates (but does not start) a compute system from its document.
    pub(crate) fn create(id: &str, document: &str) -> io::Result<Self> {
        let operation = Operation::new()?;
        let mut handle: HCS_SYSTEM = ptr::null_mut();
        let (id, document) = (wide(id), wide(document));
        // SAFETY: the strings are NUL-terminated and outlive the call;
        // `handle` receives the new system.
        let hr = unsafe {
            HcsCreateComputeSystem(
                id.as_ptr(),
                document.as_ptr(),
                operation.0,
                ptr::null(),
                &mut handle,
            )
        };
        check(hr, "")?;
        let system = Self(handle);
        operation.wait()?;
        Ok(system)
    }

    pub(crate) fn start(&self) -> io::Result<()> {
        let operation = Operation::new()?;
        // SAFETY: valid handles; no options document.
        let hr = unsafe { HcsStartComputeSystem(self.0, operation.0, ptr::null()) };
        check(hr, "")?;
        operation.wait().map(drop)
    }

    pub(crate) fn terminate(&self) -> io::Result<()> {
        let operation = Operation::new()?;
        // SAFETY: valid handles; no options document.
        let hr = unsafe { HcsTerminateComputeSystem(self.0, operation.0, ptr::null()) };
        check(hr, "")?;
        operation.wait().map(drop)
    }

    /// The properties document for `query`, e.g. `{}` for state and
    /// runtime id.
    pub(crate) fn properties(&self, query: &str) -> io::Result<String> {
        let operation = Operation::new()?;
        let query = wide(query);
        // SAFETY: valid handles; the query is NUL-terminated.
        let hr = unsafe { HcsGetComputeSystemProperties(self.0, operation.0, query.as_ptr()) };
        check(hr, "")?;
        operation.wait()
    }
}

impl Drop for System {
    fn drop(&mut self) {
        // SAFETY: the handle came from HcsCreateComputeSystem and is
        // closed once.
        unsafe { HcsCloseComputeSystem(self.0) };
    }
}

/// Lets the VM with compute system id `vm_id` read `path`.
pub(crate) fn grant_vm_access(vm_id: &str, path: &str) -> io::Result<()> {
    let (vm_id, path) = (wide(vm_id), wide(path));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    check(
        unsafe { HcsGrantVmAccess(vm_id.as_ptr(), path.as_ptr()) },
        "",
    )
}

/// The SID of the user this process runs as, e.g. `S-1-5-21-...`.
pub(crate) fn current_user_sid() -> io::Result<String> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: the pseudo-handle of the current process needs no closing;
    // `token` receives a handle closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = token_user_sid(token);
    // SAFETY: `token` was opened above and is closed once.
    unsafe { CloseHandle(token) };
    result
}

fn token_user_sid(token: HANDLE) -> io::Result<String> {
    let mut len = 0u32;
    // SAFETY: a size query: no buffer, only `len` is written.
    unsafe { GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut len) };
    // u64 words keep TOKEN_USER aligned.
    let mut buffer = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: the buffer holds at least `len` bytes.
    if unsafe { GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), len, &mut len) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: GetTokenInformation wrote a TOKEN_USER at the start.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut text: PWSTR = ptr::null_mut();
    // SAFETY: the SID lives inside `buffer`; `text` receives a LocalAlloc
    // string freed by `take_wide`.
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(take_wide(text))
}

/// One HCS operation; HCS reports results through it.
struct Operation(HCS_OPERATION);

impl Operation {
    fn new() -> io::Result<Self> {
        // SAFETY: no context and no callback: results are waited for.
        let operation = unsafe { HcsCreateOperation(ptr::null(), None) };
        if operation.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(operation))
    }

    /// Waits for the operation and returns its result document.
    fn wait(&self) -> io::Result<String> {
        let mut document: PWSTR = ptr::null_mut();
        // SAFETY: `document` receives a LocalAlloc string or stays null.
        let hr = unsafe { HcsWaitForOperationResult(self.0, INFINITE, &mut document) };
        let document = take_wide(document);
        check(hr, &document)?;
        Ok(document)
    }
}

impl Drop for Operation {
    fn drop(&mut self) {
        // SAFETY: the handle came from HcsCreateOperation and is closed once.
        unsafe { HcsCloseOperation(self.0) };
    }
}

/// A NUL-terminated UTF-16 copy of `text`.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Reads a NUL-terminated UTF-16 string allocated by the system, and frees it.
fn take_wide(text: PWSTR) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: `text` is a NUL-terminated string from LocalAlloc; it is read
    // up to the terminator and freed once.
    unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let value = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        value
    }
}

/// Turns a failed HRESULT into an error carrying HCS's own explanation.
fn check(hr: HRESULT, document: &str) -> io::Result<()> {
    if hr >= 0 {
        return Ok(());
    }
    let detail = serde_json::from_str::<serde_json::Value>(document)
        .ok()
        .and_then(|value| value["Error"].as_str().map(str::to_owned))
        .unwrap_or_else(|| document.to_owned());
    Err(io::Error::other(format!(
        "HCS call failed with 0x{hr:08x}: {detail}"
    )))
}
