//! Windows containment: each invocation starts inside its own job.
//!
//! The job is a non-inheritable Job Object with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. `CreateProcessW` assigns it through
//! `PROC_THREAD_ATTRIBUTE_JOB_LIST`, so the provider never runs outside the
//! job. When the core exits for any reason, the last job handle closes and
//! Windows ends the provider tree. Job creation failure fails closed with
//! `provider_error` before any process starts.
//!
//! A process handle signals only once its process has terminated, while the
//! job's active count can drop earlier. Cleanup therefore keeps the leader's
//! handle, opens a handle to every member the job lists before it terminates
//! the job, and confirms only when every handle has signaled, the job has no
//! active process and no process joined during the check.

mod command_line;
mod job;
mod pipe;
mod spawn;
#[cfg(test)]
mod tests;
mod tree;

use super::{Child, ChildOutput, POLL, Spec, StdioMode, argument_size_failure, poll_until};
use crate::base::failure::{Error, Failure, Result};
use crate::base::hooks;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::net::windows::named_pipe::{NamedPipeServer, PipeMode, ServerOptions};
#[cfg(debug_assertions)]
use windows_sys::Win32::Foundation::DuplicateHandle;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_BAD_EXE_FORMAT, ERROR_BAD_FORMAT,
    ERROR_EXE_MACHINE_TYPE_MISMATCH, ERROR_EXE_MARKED_INVALID, ERROR_FILE_NOT_FOUND,
    ERROR_INVALID_EXE_SIGNATURE, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, ERROR_NO_MORE_FILES,
    ERROR_PATH_NOT_FOUND, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_EXECUTE, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, OPEN_EXISTING,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_BASIC_PROCESS_ID_LIST,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};
#[cfg(debug_assertions)]
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    DETACHED_PROCESS, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    OpenProcess, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, ResumeThread,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject,
};

pub(super) use command_line::check_argument_size;
use command_line::{command_line, environment_block};
pub(super) use job::provider_writer_detected;
use job::{Retained, assignment_override, contain_error, create_job, process_ids, retain, system_processes};
use job::refuses_a_descendant;
#[cfg(test)]
use job::descends_from;
use pipe::pipe;
#[cfg(test)]
use pipe::pipe_for_test;
#[cfg(test)]
pub(crate) use pipe::stdin_pipe_for_test;
use spawn::Console;
pub(crate) use spawn::auth_in_session_zero;
pub use spawn::auth_terminal_available;
pub(super) use spawn::spawn;

/// The core is never a POSIX group leader on Windows; its job ties
/// provider lifetime to the core instead.
pub fn lead_own_group() -> io::Result<()> {
    Ok(())
}

/// Windows has no orphans: every descendant stays in its invocation's job.
pub fn orphans_gone() -> bool {
    true
}

/// Nothing to do on Windows: an aborting core closes its job handles and
/// Windows ends every provider tree.
pub fn install_panic_cleanup() {}

/// An owned Win32 handle, closed on drop.
struct Owned(HANDLE);

// SAFETY: a Win32 kernel handle may be used and closed from any thread.
unsafe impl Send for Owned {}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: the handle is owned and closed exactly once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

impl Owned {
    /// True once the process behind this handle has terminated.
    fn signaled(&self) -> bool {
        // SAFETY: the handle is open; a zero timeout only polls it.
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }
}

pub struct Tree {
    console: Option<Console>,
    suspended_thread: Option<Owned>,
    job: Option<Owned>,
    /// Every process seen in the job, by PID, with a handle that signals
    /// once it has terminated. The leader comes first.
    members: Vec<(u32, Owned)>,
    /// PIDs seen in the job that could not be retained yet. Cleanup is not
    /// confirmed while any is left.
    unresolved: Vec<u32>,
    /// True once the job's process list could not be read: a member may
    /// have gone unseen, so confirmation also needs a system-wide sweep.
    blind: bool,
    code: Option<i32>,
    /// The invocation label, for test hooks.
    label: &'static str,
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
