//! Administrator rights: whether this process has them, and asking the
//! user for them (the UAC prompt).

use std::io;
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TokenElevation};
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows_sys::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::security::Token;
use crate::{last_error, wide};

/// Whether this process runs with administrator rights (elevated).
pub fn is_elevated() -> bool {
    let Ok(token) = Token::current() else {
        return false;
    };
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    // SAFETY: the buffer is a TOKEN_ELEVATION of the size given.
    let ok = unsafe {
        GetTokenInformation(
            token.raw(),
            TokenElevation,
            (&raw mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    ok != 0 && elevation.TokenIsElevated != 0
}

/// Runs `program` with `arguments` elevated, which shows the UAC prompt,
/// and waits for it. Returns its exit code.
pub fn run_elevated(program: &Path, arguments: &str) -> io::Result<u32> {
    let (verb, file, parameters) = (
        wide("runas"),
        wide(&program.to_string_lossy()),
        wide(arguments),
    );
    // SAFETY: plain data; zero is a valid start.
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = parameters.as_ptr();
    info.nShow = SW_SHOWNORMAL;
    // SAFETY: every pointer refers to a NUL-terminated string that outlives
    // the call.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(last_error());
    }
    let process = info.hProcess;
    // SAFETY: `process` is the new process, closed below.
    let waited = unsafe { WaitForSingleObject(process, INFINITE) };
    let mut code = 0u32;
    // SAFETY: as above.
    let ok = unsafe { GetExitCodeProcess(process, &mut code) };
    // SAFETY: owned handle, closed once.
    unsafe { CloseHandle(process) };
    if waited != WAIT_OBJECT_0 || ok == 0 {
        return Err(last_error());
    }
    Ok(code)
}
