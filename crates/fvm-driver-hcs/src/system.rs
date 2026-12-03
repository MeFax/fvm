//! Thin, owned wrappers over the Host Compute Service API
//! (`computecore.dll`). Every call is synchronous: it creates an operation,
//! starts the request and waits for the operation's result document. Run
//! them on blocking threads.

use std::ffi::c_void;
use std::io;
use std::ptr;

use fvm_windows::security::take_local_string;
use fvm_windows::wide;
use tokio::sync::watch;
use windows_sys::Win32::System::HostComputeSystem::{
    HCS_EVENT, HCS_OPERATION, HCS_SYSTEM, HcsCloseComputeSystem, HcsCloseOperation,
    HcsCreateComputeSystem, HcsCreateOperation, HcsEventOptionNone, HcsEventSystemExited,
    HcsGetComputeSystemProperties, HcsGrantVmAccess, HcsRevokeVmAccess,
    HcsSetComputeSystemCallback, HcsStartComputeSystem, HcsTerminateComputeSystem,
    HcsWaitForOperationResult,
};
use windows_sys::core::{HRESULT, PCWSTR, PWSTR};

/// Wait without a time limit.
const INFINITE: u32 = u32::MAX;

/// What HCS reported when the system exited: its `SystemExitStatus`
/// document, `None` while it runs.
type ExitReport = watch::Sender<Option<String>>;

/// An open compute system. Closing the last handle terminates the VM
/// (`ShouldTerminateOnLastHandleClosed`).
///
/// Its state in a properties query is no use for noticing that the guest
/// powered off: it still reads `Running` once the VM worker is gone. HCS
/// says so only through the system's event callback.
#[derive(Debug)]
pub(crate) struct System {
    handle: HCS_SYSTEM,
    /// The callback's context. HCS keeps a pointer to it until the handle
    /// is closed, which `Drop` does before the box is freed.
    exit: Box<ExitReport>,
}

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
        let system = Self {
            handle,
            exit: Box::new(watch::channel(None).0),
        };
        operation.wait()?;
        // SAFETY: the context outlives the registration (see `exit`), and
        // `on_event` only reads it through a shared reference.
        let hr = unsafe {
            HcsSetComputeSystemCallback(
                system.handle,
                HcsEventOptionNone,
                ptr::from_ref::<ExitReport>(&*system.exit).cast::<c_void>(),
                Some(on_event),
            )
        };
        check(hr, "")?;
        Ok(system)
    }

    pub(crate) fn start(&self) -> io::Result<()> {
        let operation = Operation::new()?;
        // SAFETY: valid handles; no options document.
        let hr = unsafe { HcsStartComputeSystem(self.handle, operation.0, ptr::null()) };
        check(hr, "")?;
        operation.wait().map(drop)
    }

    pub(crate) fn terminate(&self) -> io::Result<()> {
        let operation = Operation::new()?;
        // SAFETY: valid handles; no options document.
        let hr = unsafe { HcsTerminateComputeSystem(self.handle, operation.0, ptr::null()) };
        check(hr, "")?;
        operation.wait().map(drop)
    }

    /// The properties document for `query`, e.g. `{}` for the runtime id.
    pub(crate) fn properties(&self, query: &str) -> io::Result<String> {
        let operation = Operation::new()?;
        let query = wide(query);
        // SAFETY: valid handles; the query is NUL-terminated.
        let hr = unsafe { HcsGetComputeSystemProperties(self.handle, operation.0, query.as_ptr()) };
        check(hr, "")?;
        operation.wait()
    }

    /// Becomes `Some(status document)` once the system has exited, for
    /// whatever reason: the guest powered off, it was terminated, or the VM
    /// worker failed.
    pub(crate) fn exit(&self) -> watch::Receiver<Option<String>> {
        self.exit.subscribe()
    }
}

impl Drop for System {
    fn drop(&mut self) {
        // SAFETY: the handle came from HcsCreateComputeSystem and is
        // closed once; closing it also ends the callback registration.
        unsafe { HcsCloseComputeSystem(self.handle) };
    }
}

/// The system callback: records the exit, ignores every other event.
unsafe extern "system" fn on_event(event: *const HCS_EVENT, context: *const c_void) {
    // SAFETY: HCS passes a valid event for the duration of the call, and the
    // context registered in `System::create`, alive until the handle closes.
    let (event, exit) = unsafe { (&*event, &*context.cast::<ExitReport>()) };
    if event.Type == HcsEventSystemExited {
        // SAFETY: HCS's event data is null or a NUL-terminated string valid
        // for the duration of the call.
        let status = unsafe { borrowed_string(event.EventData) };
        exit.send_replace(Some(status));
    }
}

/// Copies a NUL-terminated UTF-16 string that someone else owns.
///
/// # Safety
///
/// `text` is null or points to a NUL-terminated string.
unsafe fn borrowed_string(text: PCWSTR) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut len = 0;
    // SAFETY: the string is NUL-terminated, so every unit up to the NUL is
    // readable.
    unsafe {
        while *text.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    }
}

/// Why a system exited, from its `SystemExitStatus` document; empty when it
/// stopped as asked, by powering off or by being terminated.
pub(crate) fn exit_reason(status: &str) -> String {
    let Ok(status) = serde_json::from_str::<serde_json::Value>(status) else {
        return String::new();
    };
    match status["ExitType"].as_str() {
        None | Some("GracefulExit" | "ForcedExit") => String::new(),
        Some(other) => format!(
            "Hyper-V ended the VM ({other}, status 0x{:08x})",
            status["Status"].as_i64().unwrap_or_default() as u32
        ),
    }
}

/// Lets the VM with compute system id `vm_id` open `path`: its worker
/// process runs as a virtual account that is granted each file.
pub(crate) fn grant_vm_access(vm_id: &str, path: &str) -> io::Result<()> {
    let (vm_id, path) = (wide(vm_id), wide(path));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    check(
        unsafe { HcsGrantVmAccess(vm_id.as_ptr(), path.as_ptr()) },
        "",
    )
}

/// Undoes [`grant_vm_access`].
pub(crate) fn revoke_vm_access(vm_id: &str, path: &str) -> io::Result<()> {
    let (vm_id, path) = (wide(vm_id), wide(path));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    check(
        unsafe { HcsRevokeVmAccess(vm_id.as_ptr(), path.as_ptr()) },
        "",
    )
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
        // SAFETY: null or a string HCS allocated for us.
        let document = unsafe { take_local_string(document) };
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

/// The HRESULT HCS answers a caller without administrator rights with.
pub(crate) const NOT_ADMINISTRATOR: i32 = 0x8037_011B_u32 as i32;

/// Turns a failed HRESULT into an error carrying HCS's own explanation.
fn check(hr: HRESULT, document: &str) -> io::Result<()> {
    if hr >= 0 {
        return Ok(());
    }
    let detail = serde_json::from_str::<serde_json::Value>(document)
        .ok()
        .and_then(|value| value["Error"].as_str().map(str::to_owned))
        .unwrap_or_else(|| document.to_owned());
    Err(io::Error::new(
        if hr == NOT_ADMINISTRATOR {
            io::ErrorKind::PermissionDenied
        } else {
            io::ErrorKind::Other
        },
        format!("HCS call failed with 0x{hr:08x}: {detail}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_requested_exit_has_no_reason() {
        assert_eq!(exit_reason(r#"{"Status":0,"ExitType":"GracefulExit"}"#), "");
        assert_eq!(exit_reason(r#"{"Status":0,"ExitType":"ForcedExit"}"#), "");
        assert_eq!(exit_reason(r#"{"Status":0}"#), "");
        assert_eq!(exit_reason(""), "");
    }

    #[test]
    fn an_unexpected_exit_says_why() {
        let reason = exit_reason(r#"{"Status":-2147023895,"ExitType":"UnexpectedExit"}"#);
        assert_eq!(
            reason,
            "Hyper-V ended the VM (UnexpectedExit, status 0x800703e9)"
        );
    }

    #[test]
    fn borrowed_strings_are_copied_up_to_the_nul() {
        let text = wide("{\"ExitType\":\"GracefulExit\"}");
        // SAFETY: `wide` ends the string with a NUL.
        let copied = unsafe { borrowed_string(text.as_ptr()) };
        assert_eq!(copied, "{\"ExitType\":\"GracefulExit\"}");
        // SAFETY: null is allowed.
        let empty = unsafe { borrowed_string(ptr::null()) };
        assert_eq!(empty, "");
    }
}
