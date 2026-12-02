//! Job objects: child processes die with the process that started them,
//! as `PR_SET_PDEATHSIG` arranges on Linux.

use std::io;
use std::os::windows::io::AsRawHandle;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};

use crate::last_error;

/// A job whose processes are killed when the job handle closes, which
/// happens when this process exits for any reason.
#[derive(Debug)]
pub struct KillOnClose(HANDLE);

// SAFETY: job handles may be used from any thread.
unsafe impl Send for KillOnClose {}
// SAFETY: as above.
unsafe impl Sync for KillOnClose {}

impl KillOnClose {
    /// Creates an anonymous job.
    pub fn new() -> io::Result<Self> {
        // SAFETY: anonymous job, default security.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(last_error());
        }
        let job = Self(job);
        // SAFETY: plain data, zero is a valid start.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the structure matches the information class.
        let ok = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(job)
    }

    /// Puts a started process into the job.
    pub fn assign(&self, process: &impl AsRawHandle) -> io::Result<()> {
        // SAFETY: both handles are valid for the duration of the call.
        if unsafe { AssignProcessToJobObject(self.0, process.as_raw_handle()) } == 0 {
            return Err(last_error());
        }
        Ok(())
    }
}

impl Drop for KillOnClose {
    fn drop(&mut self) {
        // SAFETY: owned handle, closed once; this kills the job's processes.
        unsafe { CloseHandle(self.0) };
    }
}
