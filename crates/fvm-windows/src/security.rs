//! Who a process runs as, acting as someone else, and security descriptors.

use std::ffi::c_void;
use std::io;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, ImpersonateLoggedOnUser, PSECURITY_DESCRIPTOR,
    RevertToSelf, SECURITY_ATTRIBUTES, SecurityImpersonation, TOKEN_DUPLICATE, TOKEN_IMPERSONATE,
    TOKEN_QUERY, TOKEN_USER, TokenImpersonation, TokenUser,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::core::PWSTR;

use crate::{last_error, wide};

/// An owned access token.
#[derive(Debug)]
pub struct Token(HANDLE);

// SAFETY: a token handle may be used from any thread.
unsafe impl Send for Token {}
// SAFETY: every method only passes the handle to thread-safe calls.
unsafe impl Sync for Token {}

impl Token {
    /// The token of this process.
    pub fn current() -> io::Result<Self> {
        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: the process pseudo-handle needs no closing; `token`
        // receives a handle owned by the returned value.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(last_error());
        }
        Ok(Self(token))
    }

    /// An impersonation token for the user running process `pid`.
    pub fn of_process(pid: u32) -> io::Result<Self> {
        // SAFETY: plain OpenProcess; the handle is closed below.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(last_error());
        }
        let mut primary: HANDLE = ptr::null_mut();
        // SAFETY: `process` is valid; `primary` receives a handle closed
        // below.
        let opened =
            unsafe { OpenProcessToken(process, TOKEN_QUERY | TOKEN_DUPLICATE, &mut primary) };
        // SAFETY: opened above, closed once.
        unsafe { CloseHandle(process) };
        if opened == 0 {
            return Err(last_error());
        }
        let primary = Self(primary);
        let mut duplicate: HANDLE = ptr::null_mut();
        // SAFETY: duplicates a valid token into `duplicate`, owned below.
        let ok = unsafe {
            DuplicateTokenEx(
                primary.0,
                TOKEN_QUERY | TOKEN_IMPERSONATE,
                ptr::null(),
                SecurityImpersonation,
                TokenImpersonation,
                &mut duplicate,
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(Self(duplicate))
    }

    /// The user's SID in string form, e.g. `S-1-5-21-…-1001`.
    pub fn user_sid(&self) -> io::Result<String> {
        let mut len = 0u32;
        // SAFETY: a size query: no buffer, only `len` is written.
        unsafe { GetTokenInformation(self.0, TokenUser, ptr::null_mut(), 0, &mut len) };
        // u64 words keep TOKEN_USER aligned.
        let mut buffer = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: the buffer holds at least `len` bytes.
        let ok = unsafe {
            GetTokenInformation(self.0, TokenUser, buffer.as_mut_ptr().cast(), len, &mut len)
        };
        if ok == 0 {
            return Err(last_error());
        }
        // SAFETY: GetTokenInformation wrote a TOKEN_USER at the start.
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        let mut text: PWSTR = ptr::null_mut();
        // SAFETY: the SID lives inside `buffer`; `text` receives a LocalAlloc
        // string freed by `take_local_string`.
        if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == 0 {
            return Err(last_error());
        }
        // SAFETY: a string ConvertSidToStringSidW just allocated.
        Ok(unsafe { take_local_string(text) })
    }

    /// The raw handle, for calls this module does not wrap.
    pub fn raw(&self) -> HANDLE {
        self.0
    }

    /// Acts as this token's user on the current thread until the guard is
    /// dropped. Keep the guard on one thread: do not hold it across `.await`.
    pub fn impersonate(&self) -> io::Result<Impersonation> {
        // SAFETY: valid impersonation token.
        if unsafe { ImpersonateLoggedOnUser(self.0) } == 0 {
            return Err(last_error());
        }
        Ok(Impersonation(()))
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: owned handle, closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// The thread acts as another user while this lives.
#[derive(Debug)]
pub struct Impersonation(());

impl Drop for Impersonation {
    fn drop(&mut self) {
        // SAFETY: ends the impersonation started by `Token::impersonate`.
        unsafe { RevertToSelf() };
    }
}

/// The SID of the user running this process.
pub fn current_user_sid() -> io::Result<String> {
    Token::current()?.user_sid()
}

/// A security descriptor parsed from SDDL, with the attributes that carry it
/// to `Create*` calls.
pub struct SecurityAttributes {
    descriptor: PSECURITY_DESCRIPTOR,
    attributes: SECURITY_ATTRIBUTES,
}

impl std::fmt::Debug for SecurityAttributes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecurityAttributes").finish_non_exhaustive()
    }
}

// SAFETY: the descriptor is immutable once parsed and owned by this value.
unsafe impl Send for SecurityAttributes {}
// SAFETY: as above.
unsafe impl Sync for SecurityAttributes {}

impl SecurityAttributes {
    /// Parses `sddl`, e.g. `D:P(A;;GA;;;SY)`.
    pub fn from_sddl(sddl: &str) -> io::Result<Self> {
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let text = wide(sddl);
        // SAFETY: NUL-terminated input; `descriptor` receives a LocalAlloc
        // block freed on drop.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(Self {
            descriptor,
            attributes: SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            },
        })
    }

    /// Pointer for `lpSecurityAttributes` parameters. Valid while `self`
    /// lives.
    pub fn as_ptr(&self) -> *mut c_void {
        (&raw const self.attributes).cast_mut().cast()
    }
}

impl Drop for SecurityAttributes {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptor…, freed once.
        unsafe { LocalFree(self.descriptor as HLOCAL) };
    }
}

/// Lets only the current user and SYSTEM open `path`: a protected access
/// list replaces whatever the file inherited from its directory. Tools such
/// as OpenSSH refuse configuration files others could change.
pub fn make_private(path: &std::path::Path) -> io::Result<()> {
    use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl,
        PROTECTED_DACL_SECURITY_INFORMATION,
    };

    let descriptor = SecurityAttributes::from_sddl(&format!(
        "D:P(A;;FA;;;{})(A;;FA;;;SY)",
        current_user_sid()?
    ))?;
    let mut present = 0;
    let mut defaulted = 0;
    let mut dacl: *mut ACL = ptr::null_mut();
    // SAFETY: the descriptor is valid while `descriptor` lives; the outputs
    // are plain locals.
    let ok = unsafe {
        GetSecurityDescriptorDacl(
            descriptor.descriptor,
            &mut present,
            &mut dacl,
            &mut defaulted,
        )
    };
    if ok == 0 {
        return Err(last_error());
    }
    let name = crate::wide(&path.to_string_lossy());
    // SAFETY: NUL-terminated path; `dacl` points into `descriptor`, which
    // outlives the call.
    let status = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

/// Copies a NUL-terminated UTF-16 string allocated with `LocalAlloc` and
/// frees it.
///
/// # Safety
///
/// `text` is null or a NUL-terminated string from `LocalAlloc` that nothing
/// else frees.
pub unsafe fn take_local_string(text: PWSTR) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: the caller passes a valid NUL-terminated string.
    let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
    // SAFETY: `len` units were just read.
    let value = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
    // SAFETY: allocated with LocalAlloc by the API that returned it.
    unsafe { LocalFree(text as HLOCAL) };
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_who_runs_this_process() {
        let sid = current_user_sid().expect("sid");
        assert!(sid.starts_with("S-1-"), "{sid}");
        let own = Token::of_process(std::process::id()).expect("own token");
        assert_eq!(own.user_sid().expect("sid"), sid);
        let _acting = own.impersonate().expect("impersonate self");
    }

    #[test]
    fn parses_sddl() {
        let sid = current_user_sid().expect("sid");
        SecurityAttributes::from_sddl(&format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)")).expect("valid");
        assert!(SecurityAttributes::from_sddl("not sddl").is_err());
    }
}
