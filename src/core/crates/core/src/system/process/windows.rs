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

use super::{Child, ChildOutput, Spec, StdioMode, poll_until};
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

fn contain_error() -> Error {
    Failure::new(
        "provider_error",
        "Windows could not contain the provider process.",
    )
    .into()
}

fn create_job() -> Result<Owned> {
    #[cfg(debug_assertions)]
    if hooks::enabled(hooks::FAIL_JOB) {
        return Err(contain_error());
    }
    // SAFETY: null attributes create an unnamed job whose handle is not inheritable.
    let job = Owned(unsafe { CreateJobObjectW(ptr::null(), ptr::null()) });
    if job.0.is_null() {
        return Err(contain_error());
    }
    // SAFETY: an all-zero limit structure is valid; only the flag is set.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the pointer and size describe `limits`.
    let set = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    check(set).map_err(|_| contain_error())?;
    Ok(job)
}

static PIPE_SERIAL: AtomicU64 = AtomicU64::new(0);
const PIPE_OUTPUT_BUFFER_BYTES: u32 = 65_536;

/// A pipe whose parent end is an overlapped named pipe server and whose
/// child end is an inheritable synchronous handle.
fn pipe(child_reads: bool) -> io::Result<(NamedPipeServer, Owned)> {
    let name = format!(
        r"\\.\pipe\agent-subprocess-core-{}-{}-{}",
        std::process::id(),
        PIPE_SERIAL.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    );
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .max_instances(1)
        .pipe_mode(PipeMode::Byte)
        .access_inbound(!child_reads)
        .access_outbound(child_reads)
        .out_buffer_size(PIPE_OUTPUT_BUFFER_BYTES)
        .create(&name)?;
    let access = if child_reads {
        GENERIC_READ | FILE_WRITE_ATTRIBUTES
    } else {
        GENERIC_WRITE | FILE_READ_ATTRIBUTES
    };
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 1,
    };
    let path = wide(OsStr::new(&name));
    // SAFETY: the name is NUL terminated and the attributes outlive the call.
    let client = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            0,
            &attributes,
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if client == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let client = Owned(client);
    // The server registered while it was still listening, so no read is in
    // flight yet. Connecting with the client present finishes at once and
    // starts the first read; without it the pipe never reports data or EOF.
    let connected = {
        let mut connect = std::pin::pin!(server.connect());
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        match connect.as_mut().poll(&mut context) {
            std::task::Poll::Ready(result) => result,
            std::task::Poll::Pending => Err(io::Error::other("the pipe did not connect")),
        }
    };
    connected?;
    Ok((server, client))
}

#[cfg(test)]
pub(crate) fn stdin_pipe_for_test() -> io::Result<(NamedPipeServer, std::fs::File, usize)> {
    pipe_for_test(true)
}

#[cfg(test)]
fn pipe_for_test(child_reads: bool) -> io::Result<(NamedPipeServer, std::fs::File, usize)> {
    use std::os::windows::io::FromRawHandle;
    let (server, mut client) = pipe(child_reads)?;
    let handle = std::mem::replace(&mut client.0, ptr::null_mut());
    // SAFETY: the live client handle is now owned exclusively by the file.
    let client = unsafe { std::fs::File::from_raw_handle(handle) };
    // The write-only server handle cannot query pipe information.
    Ok((server, client, PIPE_OUTPUT_BUFFER_BYTES as usize))
}

/// Append one argument quoted the way the Microsoft C runtime parses it.
///
/// Works on UTF-16 units, so a path that is not valid Unicode survives.
fn quote_argument(argument: &OsStr, line: &mut Vec<u16>) {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let units: Vec<u16> = argument.encode_wide().collect();
    let plain = !units.is_empty()
        && !units
            .iter()
            .any(|&unit| matches!(unit, 0x20 | 0x09 | 0x0a | 0x0b | QUOTE));
    if plain {
        line.extend(units);
        return;
    }
    line.push(QUOTE);
    let mut backslashes = 0;
    for unit in units {
        if unit == BACKSLASH {
            backslashes += 1;
            continue;
        }
        let escapes = if unit == QUOTE {
            backslashes * 2 + 1
        } else {
            backslashes
        };
        line.extend(std::iter::repeat_n(BACKSLASH, escapes));
        backslashes = 0;
        line.push(unit);
    }
    line.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2));
    line.push(QUOTE);
}

fn command_line(argv: &[OsString]) -> Vec<u16> {
    let mut line = Vec::new();
    for (index, argument) in argv.iter().enumerate() {
        if index == 0 {
            // The program name is parsed without backslash escapes.
            line.push(u16::from(b'"'));
            line.extend(argument.encode_wide());
            line.push(u16::from(b'"'));
        } else {
            line.push(u16::from(b' '));
            quote_argument(argument, &mut line);
        }
    }
    line.push(0);
    line
}

pub(super) fn check_argument_size(spec: &Spec) -> Result<()> {
    // CreateProcessW counts the trailing NUL. The Unicode environment is
    // a separate parameter with a separate encoding.
    const COMMAND_LINE_LIMIT: usize = 32_767;
    if command_line(&spec.argv).len() > COMMAND_LINE_LIMIT {
        return Err(super::argument_size_failure().into());
    }
    Ok(())
}

fn environment_block(env: &[(OsString, OsString)]) -> Vec<u16> {
    let mut pairs: Vec<&(OsString, OsString)> = env.iter().collect();
    // CreateProcess wants the names sorted by UTF-16 unit, ignoring case.
    pairs.sort_by_cached_key(|(key, _)| key.encode_wide().map(upcase).collect::<Vec<u16>>());
    let mut block = Vec::new();
    for (key, value) in pairs {
        block.extend(
            key.encode_wide()
                .chain([u16::from(b'=')])
                .chain(value.encode_wide()),
        );
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

/// One UTF-16 unit in upper case, when that is again one unit, as Windows
/// compares names. A surrogate unit stays as it is.
fn upcase(unit: u16) -> u16 {
    let upper = char::from_u32(u32::from(unit)).map(char::to_uppercase);
    match upper.map(|mut upper| (upper.next(), upper.next())) {
        Some((Some(single), None)) => u16::try_from(u32::from(single)).unwrap_or(unit),
        _ => unit,
    }
}

/// A process attribute list holding the job and the inherited handles.
struct Attributes {
    buffer: Vec<usize>,
}

impl Attributes {
    /// A list with the job and, unless `handles` is empty, the handles the
    /// child may inherit.
    fn new(job: &HANDLE, handles: &[HANDLE]) -> io::Result<Self> {
        let count = if handles.is_empty() { 1 } else { 2 };
        let mut size = 0;
        // SAFETY: a null list asks for the required size.
        unsafe {
            InitializeProcThreadAttributeList(ptr::null_mut(), count, 0, &mut size);
        }
        let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: the buffer has at least `size` bytes.
        check(unsafe {
            InitializeProcThreadAttributeList(buffer.as_mut_ptr().cast(), count, 0, &mut size)
        })?;
        // Only an initialized list gets the guard that deletes it.
        let mut attributes = Self { buffer };
        // SAFETY: the job and handle values outlive CreateProcessW, which
        // reads them; the list is deleted only after that call.
        unsafe {
            check(UpdateProcThreadAttribute(
                attributes.list(),
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                ptr::from_ref(job).cast(),
                size_of::<HANDLE>(),
                ptr::null_mut(),
                ptr::null(),
            ))?;
            if !handles.is_empty() {
                check(UpdateProcThreadAttribute(
                    attributes.list(),
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    handles.as_ptr().cast(),
                    size_of_val(handles),
                    ptr::null_mut(),
                    ptr::null(),
                ))?;
            }
        }
        Ok(attributes)
    }

    fn list(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buffer.as_mut_ptr().cast()
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: the list was initialized in `new`.
        unsafe { DeleteProcThreadAttributeList(self.list()) }
    }
}

/// A handle to `job` without the right to assign processes, for the
/// [`hooks::FAIL_ASSIGN`] test hook.
#[cfg(debug_assertions)]
fn query_only(job: &Owned) -> Result<Owned> {
    // winnt.h; the only job right this handle keeps.
    const JOB_OBJECT_QUERY: u32 = 0x0004;
    let mut limited: HANDLE = ptr::null_mut();
    // SAFETY: duplicates our own open handle within this process.
    let duplicated = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            job.0,
            GetCurrentProcess(),
            &mut limited,
            JOB_OBJECT_QUERY,
            0,
            0,
        )
    };
    check(duplicated).map_err(|_| contain_error())?;
    Ok(Owned(limited))
}

/// Override the job handle when a debug test exercises assignment failure.
fn assignment_override(
    #[cfg_attr(not(debug_assertions), allow(unused_variables))] job: &Owned,
) -> Result<Option<Owned>> {
    #[cfg(debug_assertions)]
    if hooks::enabled(hooks::FAIL_ASSIGN) {
        return query_only(job).map(Some);
    }
    Ok(None)
}

/// True when `job` takes a new process through `PROC_THREAD_ATTRIBUTE_JOB_LIST`.
///
/// Starts the core's own executable suspended inside the job and ends it at
/// once; it never runs. An inconclusive probe (it cannot start, be
/// terminated or be seen to exit in time) answers false, so the launch
/// fails closed. A probe that is still alive ends when the job closes.
fn job_accepts_processes(job: HANDLE) -> bool {
    let Ok(probe) = std::env::current_exe() else {
        return false;
    };
    let Ok(mut attributes) = Attributes::new(&job, &[]) else {
        return false;
    };
    // SAFETY: an all-zero startup structure is valid before the fields are set.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.lpAttributeList = attributes.list();
    let application = wide(probe.as_os_str());
    let mut line = command_line(&[probe.into_os_string()]);
    // SAFETY: a zeroed PROCESS_INFORMATION is a valid output buffer.
    let mut information: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer refers to a live, NUL-terminated buffer, and the
    // probe inherits no handles.
    let created = unsafe {
        CreateProcessW(
            application.as_ptr(),
            line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_NO_WINDOW,
            ptr::null(),
            ptr::null(),
            &raw const startup.StartupInfo,
            &mut information,
        )
    };
    if created == 0 {
        return false;
    }
    let process = Owned(information.hProcess);
    drop(Owned(information.hThread));
    // SAFETY: the process handle stays open until the probe's exit is seen.
    unsafe {
        TerminateProcess(process.0, 1) != 0
            && WaitForSingleObject(process.0, PROBE_EXIT_MILLIS) == WAIT_OBJECT_0
    }
}

/// How long the job probe may take to end after it was terminated.
const PROBE_EXIT_MILLIS: u32 = 5_000;

/// Explain a failed `CreateProcessW`.
///
/// Errors that name the executable or its image stay OS errors, so
/// discovery can skip that candidate. So does access denied when the core
/// cannot open the executable either. For any other error the job decides:
/// if it demonstrably still takes a process, the executable is the cause;
/// otherwise the job assignment failed or cannot be ruled out, which fails
/// closed as `provider_error`.
fn creation_error(error: io::Error, program: &OsStr, job: HANDLE) -> Error {
    const IMAGE: [u32; 7] = [
        ERROR_FILE_NOT_FOUND,
        ERROR_PATH_NOT_FOUND,
        ERROR_BAD_FORMAT,
        ERROR_BAD_EXE_FORMAT,
        ERROR_EXE_MACHINE_TYPE_MISMATCH,
        ERROR_EXE_MARKED_INVALID,
        ERROR_INVALID_EXE_SIGNATURE,
    ];
    let code = error.raw_os_error().map(|code| code as u32);
    if code.is_some_and(|code| IMAGE.contains(&code)) {
        return error.into();
    }
    if code == Some(ERROR_ACCESS_DENIED)
        && let Err(open) = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_DATA | FILE_EXECUTE)
            .open(program)
    {
        return open.into();
    }
    if job_accepts_processes(job) {
        error.into()
    } else {
        contain_error()
    }
}

/// What an attempt to retain a process seen in a job found.
enum Retained {
    /// A live member, with a handle that signals once it has terminated.
    Member(Owned),
    /// The process no longer exists: its ID is free, belongs to a process
    /// outside the job (so the original was deleted), or it terminated.
    Gone,
    /// It could not be opened for lack of access.
    Denied,
    /// It could not be opened or checked; try again later.
    Unknown,
}

/// Open the process `pid` and check that it is in `job`.
fn retain(job: HANDLE, pid: u32, label: &str) -> Retained {
    if hooks::track_fault(label) {
        return Retained::Unknown;
    }
    // SAFETY: opens a new handle that `Owned` closes.
    let handle = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if handle.is_null() {
        // A process ID is freed only when the process object is deleted.
        return match io::Error::last_os_error().raw_os_error() {
            Some(code) if code == ERROR_INVALID_PARAMETER as i32 => Retained::Gone,
            Some(code) if code == ERROR_ACCESS_DENIED as i32 => Retained::Denied,
            _ => Retained::Unknown,
        };
    }
    let handle = Owned(handle);
    let mut inside = 0;
    // SAFETY: both handles are open.
    if unsafe { IsProcessInJob(handle.0, job, &mut inside) } == 0 {
        return Retained::Unknown;
    }
    if inside == 0 || handle.signaled() {
        Retained::Gone
    } else {
        Retained::Member(handle)
    }
}

/// Every process on the system with its parent's ID, from a ToolHelp
/// snapshot. `None` unless the whole snapshot was read.
///
/// `Process32NextW` reports the end of the list with `ERROR_NO_MORE_FILES`;
/// any other failure leaves the list partial
/// (<https://learn.microsoft.com/en-us/windows/win32/api/tlhelp32/nf-tlhelp32-process32nextw>).
/// A list without the core itself is not a complete snapshot either.
fn system_processes() -> Option<Vec<(u32, u32)>> {
    snapshot_processes(|entry| Some((entry.th32ProcessID, entry.th32ParentProcessID)))
}

pub(super) fn provider_writer_detected(matches: impl Fn(&str) -> bool) -> bool {
    let own = std::process::id();
    snapshot_processes(|entry| {
        if entry.th32ParentProcessID == own {
            return None;
        }
        let end = entry
            .szExeFile
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(entry.szExeFile.len());
        matches(&String::from_utf16_lossy(&entry.szExeFile[..end])).then_some(())
    })
    .is_none_or(|found| !found.is_empty())
}

fn snapshot_processes<T>(select: impl Fn(&PROCESSENTRY32W) -> Option<T>) -> Option<Vec<T>> {
    // SAFETY: a process snapshot takes no process ID.
    let snapshot = Owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) });
    if snapshot.0 == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: an all-zero entry is valid once its size is set.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut processes = Vec::new();
    // SAFETY: the snapshot is open and the entry's size is set.
    if unsafe { Process32FirstW(snapshot.0, &mut entry) } == 0 {
        return None;
    }
    let mut own_seen = false;
    loop {
        own_seen |= entry.th32ProcessID == std::process::id();
        processes.extend(select(&entry));
        // SAFETY: as above.
        if unsafe { Process32NextW(snapshot.0, &mut entry) } == 0 {
            break;
        }
    }
    if io::Error::last_os_error().raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
        return None;
    }
    own_seen.then_some(processes)
}

/// True when any of the `denied` processes descends from one of `roots`.
fn refuses_a_descendant(denied: &[u32], parents: &HashMap<u32, u32>, roots: &[u32]) -> bool {
    denied.iter().any(|&pid| descends_from(pid, parents, roots))
}

/// True when `pid`'s chain of parents reaches one of `roots`.
///
/// A snapshot entry records the ID of the process that created it
/// (<https://learn.microsoft.com/en-us/windows/win32/api/tlhelp32/ns-tlhelp32-processentry32w>).
/// The walk stops at a parent that is not in the snapshot, and at a cycle,
/// which a reused ID can form.
fn descends_from(pid: u32, parents: &HashMap<u32, u32>, roots: &[u32]) -> bool {
    let mut seen = HashSet::new();
    let mut current = pid;
    loop {
        if roots.contains(&current) {
            return true;
        }
        if !seen.insert(current) {
            return false;
        }
        match parents.get(&current) {
            Some(&parent) => current = parent,
            None => return false,
        }
    }
}

/// The process IDs the job lists now.
fn process_ids(job: HANDLE) -> Option<Vec<u32>> {
    let header =
        std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList) / size_of::<usize>();
    let mut capacity = 64;
    loop {
        let mut buffer = vec![0usize; header + capacity];
        // SAFETY: the buffer is aligned for the list and its size is passed.
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicProcessIdList,
                buffer.as_mut_ptr().cast(),
                size_of_val(buffer.as_slice()) as u32,
                ptr::null_mut(),
            )
        };
        // SAFETY: the buffer starts with the list header.
        let list = unsafe { &*buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
        let assigned = list.NumberOfAssignedProcesses as usize;
        let listed = (list.NumberOfProcessIdsInList as usize).min(capacity);
        if ok == 0 {
            if io::Error::last_os_error().raw_os_error() != Some(ERROR_MORE_DATA as i32) {
                return None;
            }
        } else if assigned <= listed {
            return Some(
                buffer[header..header + listed]
                    .iter()
                    .map(|&pid| pid as u32)
                    .collect(),
            );
        }
        // The list was cut short; ask again with more room.
        capacity = assigned.max(capacity * 2);
    }
}

fn standard_device(name: &str, access: u32, inherit: bool) -> io::Result<Owned> {
    let path = wide(OsStr::new(name));
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: i32::from(inherit),
    };
    // SAFETY: the name and security attributes are live through CreateFileW.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &security,
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(Owned(handle))
}

struct Console {
    input: Owned,
    output: Owned,
    modes: [u32; 2],
}

impl Console {
    fn open(inherit: bool) -> io::Result<Self> {
        use windows_sys::Win32::System::Console::GetConsoleMode;

        let input = standard_device("CONIN$", GENERIC_READ | GENERIC_WRITE, inherit)?;
        let output = standard_device("CONOUT$", GENERIC_READ | GENERIC_WRITE, inherit)?;
        let mut modes = [0; 2];
        // SAFETY: both console handles and mode output slots are live.
        unsafe {
            check(GetConsoleMode(input.0, &mut modes[0]))?;
            check(GetConsoleMode(output.0, &mut modes[1]))?;
        }
        Ok(Self {
            input,
            output,
            modes,
        })
    }

    fn restore(&self) -> io::Result<()> {
        use windows_sys::Win32::System::Console::SetConsoleMode;

        // SAFETY: both handles are still open and the modes came from GetConsoleMode.
        unsafe {
            let input = check(SetConsoleMode(self.input.0, self.modes[0]));
            let output = check(SetConsoleMode(self.output.0, self.modes[1]));
            input.and(output)
        }
    }
}

pub(crate) fn auth_in_session_zero() -> bool {
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let mut session = 0;
    // SAFETY: session points to writable storage for the API's output.
    unsafe { ProcessIdToSessionId(std::process::id(), &mut session) != 0 && session == 0 }
}

pub fn auth_terminal_available() -> bool {
    Console::open(false).is_ok()
}

unsafe extern "system" fn protect_core_from_ctrl_c(event: u32) -> i32 {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};

    i32::from(matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT))
}

pub fn spawn(spec: &Spec, mode: StdioMode) -> Result<Child> {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

    let terminal = mode == StdioMode::Terminal;
    let program = spec
        .argv
        .first()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let job = create_job()?;
    let override_handle = assignment_override(&job)?;
    let pipes = (mode == StdioMode::Pipes)
        .then(|| Ok::<_, io::Error>((pipe(true)?, pipe(false)?, pipe(false)?)))
        .transpose()?;
    let console = if terminal {
        let console = Console::open(true).map_err(|_| {
            Failure::new("unsupported_setting", "The caller has no Windows console.")
        })?;
        // SAFETY: handlers are process-local. Clearing the inheritable ignore
        // bit lets Claude receive Ctrl+C while the core keeps owning cleanup.
        unsafe {
            check(SetConsoleCtrlHandler(Some(protect_core_from_ctrl_c), 1))?;
            check(SetConsoleCtrlHandler(None, 0))?;
        }
        Some(console)
    } else {
        None
    };
    // One NUL handle per stream: with a shared one, `set /p` in a cmd.exe
    // script reads nothing from a redirected file.
    let null = matches!(mode, StdioMode::Null | StdioMode::GuiAuth)
        .then(|| {
            let open = |access| standard_device("NUL", access, true);
            Ok::<_, io::Error>([open(GENERIC_READ)?, open(GENERIC_WRITE)?, open(GENERIC_WRITE)?])
        })
        .transpose()?;
    let (handles, count) = if let Some(console) = &console {
        ([console.input.0, console.output.0, console.output.0], 2)
    } else if let Some([input, out, err]) = &null {
        ([input.0, out.0, err.0], 3)
    } else {
        let ((_, input), (_, out), (_, err)) = pipes.as_ref().expect("piped mode has pipes");
        ([input.0, out.0, err.0], 3)
    };
    let pass_handles = &handles[..count];
    let job_handle = override_handle.as_ref().unwrap_or(&job).0;
    let mut attributes = Attributes::new(&job_handle, pass_handles).map_err(|_| contain_error())?;

    // SAFETY: an all-zero startup structure is valid before the fields are set.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        startup.StartupInfo.hStdInput,
        startup.StartupInfo.hStdOutput,
        startup.StartupInfo.hStdError,
    ] = handles;
    // The console provider stays suspended until the core accepts ownership.
    let creation = match mode {
        StdioMode::Terminal => CREATE_SUSPENDED,
        // A windowless console can still be attached. GUI sign-in uses
        // NUL handles and must start without a console at all.
        StdioMode::GuiAuth => DETACHED_PROCESS | CREATE_SUSPENDED,
        StdioMode::Null => CREATE_NO_WINDOW | CREATE_SUSPENDED,
        StdioMode::Pipes => CREATE_NO_WINDOW,
    };
    startup.lpAttributeList = attributes.list();
    let application = wide(program);
    let mut line = command_line(&spec.argv);
    let environment = environment_block(&spec.env);
    let directory = wide(spec.cwd.as_os_str());
    // SAFETY: a zeroed PROCESS_INFORMATION is a valid output buffer.
    let mut information: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the pointers refer to live buffers and the handle list allows
    // only the explicit pipe handles in piped mode.
    let created = unsafe {
        CreateProcessW(
            application.as_ptr(),
            line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | creation,
            environment.as_ptr().cast(),
            directory.as_ptr(),
            &raw const startup.StartupInfo,
            &mut information,
        )
    };
    if let Err(error) = check(created) {
        return Err(creation_error(error, program, job_handle));
    }
    drop(attributes);
    drop(override_handle);
    let (stdin, stdout, stderr) =
        pipes.map_or((None, None, None), |((input, _), (out, _), (err, _))| {
            (
                Some(input),
                Some(Box::new(out) as ChildOutput),
                Some(Box::new(err) as ChildOutput),
            )
        });
    let thread = Owned(information.hThread);
    let leader = Owned(information.hProcess);
    Ok(Child {
        stdin,
        stdout,
        stderr,
        tree: Tree {
            console,
            suspended_thread: (mode != StdioMode::Pipes).then_some(thread),
            job: Some(job),
            members: vec![(information.dwProcessId, leader)],
            unresolved: Vec::new(),
            blind: false,
            code: None,
            label: spec.label,
        },
    })
}

impl Tree {
    /// Release the console launch only after the core accepts the child.
    pub async fn start(&mut self) -> Result<()> {
        if let Some(thread) = self.suspended_thread.as_ref() {
            // SAFETY: the thread is owned by this invocation and is still suspended.
            if unsafe { ResumeThread(thread.0) } != 1 {
                return Err(io::Error::other("could not resume the console process").into());
            }
        }
        self.suspended_thread = None;
        Ok(())
    }

    pub(super) fn execution_possible(&self) -> bool {
        self.suspended_thread.is_none()
    }

    /// The leader's exit code once it has terminated.
    fn exited(&mut self) -> Option<i32> {
        if self.code.is_none()
            && let Some((_, leader)) = self.members.first()
            && leader.signaled()
        {
            let mut code = 1u32;
            // SAFETY: the handle is open and the process has terminated.
            unsafe {
                GetExitCodeProcess(leader.0, &mut code);
            }
            self.code = Some(code as i32);
        }
        self.code
    }

    /// Wait for the leader's exit code. Cancel safe.
    pub async fn wait(&mut self) -> i32 {
        loop {
            if let Some(code) = self.exited() {
                return code;
            }
            tokio::time::sleep(super::POLL).await;
        }
    }

    /// The job's total and active process counts.
    fn accounting(&self) -> Option<(u32, u32)> {
        let job = self.job.as_ref()?;
        // SAFETY: a zeroed accounting structure is a valid output buffer.
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the pointer and size describe `info`.
        let ok = unsafe {
            QueryInformationJobObject(
                job.0,
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                ptr::null_mut(),
            )
        };
        let active = if hooks::hide_members(self.label) {
            0
        } else {
            info.ActiveProcesses
        };
        (ok != 0).then_some((info.TotalProcesses, active))
    }

    /// Open a handle to every process the job lists that has no live handle
    /// here yet, and retry every PID that could not be retained before.
    ///
    /// False while the job cannot be read or any process seen in it is
    /// unresolved. A PID stays unresolved until a later attempt opens it or
    /// shows that its process no longer exists, so the uncertainty
    /// persists across attempts.
    fn track(&mut self) -> bool {
        let Some(job) = self.job.as_ref() else {
            return false;
        };
        let listed = if hooks::list_fault(self.label) {
            None
        } else if hooks::hide_members(self.label) {
            // The first read fails, later ones show an empty job.
            static FAILED: AtomicBool = AtomicBool::new(false);
            FAILED.swap(true, Ordering::Relaxed).then(Vec::new)
        } else {
            process_ids(job.0)
        };
        self.blind |= listed.is_none();
        let mut candidates: Vec<u32> = listed.iter().flatten().copied().collect();
        candidates.append(&mut self.unresolved);
        candidates.sort_unstable();
        candidates.dedup();
        for pid in candidates {
            if self
                .members
                .iter()
                .any(|(known, handle)| *known == pid && !handle.signaled())
            {
                continue;
            }
            match retain(job.0, pid, self.label) {
                Retained::Member(handle) => self.members.push((pid, handle)),
                Retained::Gone => {}
                Retained::Denied | Retained::Unknown => self.unresolved.push(pid),
            }
        }
        listed.is_some() && self.unresolved.is_empty()
    }

    /// Retain every process on the system that is in the job, for a
    /// confirmation after the job's own list could not be read.
    ///
    /// The system's process list keeps a process until its object is
    /// deleted, which is after its handle signals, so a member that the
    /// job's list or count no longer shows is still found here.
    ///
    /// Opening a process is checked against its security descriptor
    /// (<https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-openprocess>),
    /// and system and other users' processes routinely refuse it, so a
    /// refusal alone says nothing about membership. A refused process
    /// therefore keeps the sweep unconfirmed only when it descends from the
    /// tree: its chain of parents in the snapshot reaches a process that
    /// was retained as a member: the leader, an earlier member, or one this
    /// sweep found. Retained handles keep those IDs from being reused.
    /// Other refused processes are skipped.
    ///
    /// Residual: a member whose parent ended before it was ever retained
    /// breaks its chain; if the core may not open it either, the sweep
    /// cannot tell it from an unrelated process and skips it. Members run
    /// as the core's user, so that needs a member that changed its own
    /// security descriptor. Conversely, an unrelated process the core may
    /// not open whose recorded parent ID was since reused by a member counts
    /// as a descendant, and keeps cleanup retrying until it ends.
    ///
    /// False when the snapshot is incomplete, a process could not be
    /// checked, or a descendant was refused.
    fn sweep(&mut self) -> bool {
        let Some(job) = self.job.as_ref() else {
            return false;
        };
        let Some(processes) = system_processes() else {
            return false;
        };
        let mut denied = Vec::new();
        for &(pid, _) in &processes {
            if self
                .members
                .iter()
                .any(|(known, handle)| *known == pid && !handle.signaled())
            {
                continue;
            }
            match retain(job.0, pid, self.label) {
                Retained::Member(handle) => self.members.push((pid, handle)),
                Retained::Gone => {}
                Retained::Denied => denied.push(pid),
                Retained::Unknown => return false,
            }
        }
        // Ancestry is checked only now, so that a member this sweep found
        // also roots the refused processes below it.
        let parents: HashMap<u32, u32> = processes.iter().copied().collect();
        let roots: Vec<u32> = self.members.iter().map(|(pid, _)| *pid).collect();
        !refuses_a_descendant(&denied, &parents, &roots)
    }

    /// True when every process seen in the job has terminated, the job has
    /// no active process and none joined during the check.
    fn gone(&mut self) -> bool {
        if hooks::cleanup_fault(self.label) {
            return false;
        }
        let Some((total, _)) = self.accounting() else {
            return false;
        };
        if !self.track() || (self.blind && !self.sweep()) {
            return false;
        }
        if !self.members.iter().all(|(_, handle)| handle.signaled()) {
            return false;
        }
        self.accounting() == Some((total, 0))
    }

    /// Terminate every process in the job. Every termination path comes
    /// here, so handles to the job's members are always opened first and
    /// their termination can be confirmed later. Windows has no polite
    /// stop, so `force` changes nothing.
    ///
    /// Requesting termination is separate from confirming it: one
    /// best-effort tracking pass runs first, then the job is always
    /// terminated, so a member that cannot be opened never keeps the tree
    /// running. A PID that could not be retained stays unresolved, and
    /// [`Self::gone`] confirms nothing until it is resolved. Returns true
    /// when the job was terminated.
    pub async fn stop(&mut self, _force: bool) -> bool {
        if hooks::cleanup_fault(self.label) {
            return false;
        }
        self.track();
        if hooks::hide_members(self.label) {
            return true;
        }
        let Some(job) = &self.job else { return false };
        // SAFETY: the job handle is open.
        unsafe { TerminateJobObject(job.0, 1) != 0 }
    }

    /// Wait until the tree is gone, at most `limit`. A failed query is not
    /// a confirmation.
    pub async fn wait_settled(&mut self, limit: Duration) -> bool {
        poll_until(limit, || self.gone()).await
    }

    /// Terminate the job and check that every tracked process has
    /// terminated. A round whose tracking or termination failed is not a
    /// confirmation.
    pub async fn kill_and_confirm(&mut self) -> bool {
        self.stop(true).await && self.gone()
    }

    /// Restore the caller's console after confirmed job cleanup.
    pub fn restore_terminal(&mut self) -> io::Result<()> {
        self.console
            .take()
            .map_or(Ok(()), |console| console.restore())
    }

    /// Close the job, which also ends anything still inside it.
    pub fn release(&mut self) {
        self.job = None;
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn duplicated_external_writer_waits_for_eof_or_deadline() {
        use crate::system::process::{
            GRACE, ObservedRead, Output, ReadProgress, Reply, drain_until_idle, read_records,
            stop_channel,
        };
        use std::future::{Future, poll_fn};
        use std::task::Poll;
        use tokio::time::Instant;

        for release in [false, true] {
            let (reader, writer, _) = super::pipe_for_test(false).unwrap();
            // File::try_clone duplicates the native handle in this unrelated process.
            let mut external_writer = Some(writer.try_clone().unwrap());
            drop(writer);
            let progress = ReadProgress::new();
            progress
                .draining
                .store(true, std::sync::atomic::Ordering::Relaxed);
            progress.observed(1, false, true);
            let (_handle, stop) = stop_channel();
            let deadline = Instant::now() + std::time::Duration::from_secs(2);
            let mut records = |_: &[u8]| Ok(Reply::Nothing);
            let read = read_records(
                Some(ObservedRead {
                    inner: reader,
                    progress: &progress,
                    index: 0,
                }),
                &mut records,
                None,
                crate::system::process::RecordMode::Text,
                deadline,
                Some(&progress),
            );
            tokio::pin!(read);
            // Establish a pending native read while the duplicate is still held.
            poll_fn(|cx| match read.as_mut().poll(cx) {
                Poll::Pending => Poll::Ready(()),
                Poll::Ready(result) => panic!("held writer unexpectedly completed: {result:?}"),
            })
            .await;
            if release {
                drop(external_writer.take());
                assert!(Instant::now() < deadline);
            }
            let output = drain_until_idle(read, &progress, GRACE, &stop, deadline)
                .await
                .unwrap();
            if release {
                assert_eq!(output, Some(Output::Complete));
                assert!(Instant::now() < deadline);
            } else {
                assert_eq!(output, Some(Output::CutOff));
                assert!(Instant::now() >= deadline);
            }
            drop(external_writer);
        }
    }

    use super::{Spec, command_line, descends_from, environment_block, refuses_a_descendant};
    use std::collections::HashMap;

    #[test]
    fn windows_guard_counts_the_quoted_command_line_in_utf16_including_its_nul() {
        let mut spec = Spec {
            argv: [
                r"C:\Program Files\provider.exe",
                r"C:\fixed launcher\",
                "--json-schema",
                "",
                "--",
            ]
            .map(std::ffi::OsString::from)
            .into(),
            cwd: ".".into(),
            env: vec![("PROBE".into(), "字".repeat(40_000).into())],
            label: "run",
        };
        assert!(environment_block(&spec.env).len() > 32_767);

        let json_prefix = r#"{"type":"object","description":"🧪"#;
        let json_quotes = r#"\""#.repeat(1000);
        let prefix = r#""C:\Program Files\provider.exe" "C:\fixed launcher\\" --json-schema "{\"type\":\"object\",\"description\":\"🧪"#;
        let quotes = r#"\\\""#.repeat(1000);
        let suffix = r#"\"}" --"#;
        let fixed = prefix.encode_utf16().count() + quotes.len() + suffix.len() + 1;
        for (size, fits) in [(32_766, true), (32_767, true), (32_768, false)] {
            let padding = "x".repeat(size - fixed);
            spec.argv[3] = format!(r#"{json_prefix}{json_quotes}{padding}"}}"#).into();
            let expected: Vec<u16> = format!("{prefix}{quotes}{padding}{suffix}\0")
                .encode_utf16()
                .collect();
            assert_eq!(expected.len(), size);
            assert_eq!(command_line(&spec.argv), expected);
            if fits {
                spec.check_argument_size().unwrap();
            } else {
                assert_eq!(
                    spec.check_argument_size().unwrap_err().into_failure(),
                    super::super::argument_size_failure(),
                );
            }
        }
    }

    /// Values keep every UTF-16 unit, names sort without case, and the
    /// block ends with two NULs.
    #[test]
    fn the_environment_block_keeps_native_values() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        let odd = OsString::from_wide(&[0x61, 0xD800, 0x62]);
        let block = environment_block(&[("b".into(), odd), ("A".into(), "1".into())]);
        let expected: Vec<u16> = "A=1\0b="
            .encode_utf16()
            .chain([0x61, 0xD800, 0x62, 0, 0])
            .collect();
        assert_eq!(block, expected);
        assert_eq!(environment_block(&[]), [0, 0]);
        // Case folds per unit, beyond ASCII too, and a lone surrogate sorts
        // by its own unit, not as the U+FFFD a lossy conversion makes of it.
        let order = |keys: [OsString; 2]| {
            let env = keys.map(|key| (key, OsString::new()));
            let block = environment_block(&env);
            let first = block.split(|&unit| unit == u16::from(b'=')).next().unwrap();
            OsString::from_wide(first)
        };
        assert_eq!(order(["B".into(), "a".into()]), "a");
        assert_eq!(order(["\u{d0}".into(), "\u{e9}".into()]), "\u{e9}");
        let surrogate = OsString::from_wide(&[0xD800]);
        assert_eq!(order(["\u{fffd}".into(), surrogate.clone()]), surrogate);
    }

    #[test]
    fn a_descendant_is_found_through_live_parents_only() {
        // 10 is the leader; 11 its child, 12 a grandchild; 20 is unrelated;
        // 31's parent 30 is not in the snapshot; 40 and 41 form a cycle.
        let parents: HashMap<u32, u32> = [
            (10, 4),
            (11, 10),
            (12, 11),
            (20, 4),
            (31, 30),
            (40, 41),
            (41, 40),
        ]
        .into_iter()
        .collect();
        let roots = [10];
        assert!(descends_from(12, &parents, &roots));
        assert!(descends_from(10, &parents, &roots));
        assert!(!descends_from(20, &parents, &roots));
        assert!(!descends_from(31, &parents, &roots));
        assert!(!descends_from(40, &parents, &roots));
        assert!(descends_from(31, &parents, &[30]));
    }

    #[test]
    fn a_member_found_in_the_same_sweep_roots_a_refused_child() {
        // The leader 10 has ended. Its child 11 was created by a process
        // that is gone from the snapshot, and is retained only by this
        // sweep; 11's child 12 refuses to be opened.
        let parents: HashMap<u32, u32> = [(11, 5), (12, 11), (20, 4)].into_iter().collect();
        assert!(!refuses_a_descendant(&[12], &parents, &[10]));
        assert!(refuses_a_descendant(&[12], &parents, &[10, 11]));
        assert!(!refuses_a_descendant(&[20], &parents, &[10, 11]));
    }
}
