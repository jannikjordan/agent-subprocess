//! Windows containment: each invocation starts inside its own job.
//!
//! The job is a non-inheritable Job Object with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. `CreateProcessW` assigns it through
//! `PROC_THREAD_ATTRIBUTE_JOB_LIST`, so the provider never runs outside the
//! job. When the core exits for any reason, the last job handle closes and
//! Windows ends the provider tree. Job creation failure fails closed with
//! `provider_error` before any process starts.

use super::{Child, ChildInput, ChildOutput, Spec, poll_until};
use crate::failure::{Error, Failure, Result};
use crate::hooks;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::net::windows::named_pipe::{NamedPipeServer, PipeMode, ServerOptions};
use tokio::sync::oneshot;
use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, ERROR_ACCESS_DENIED, ERROR_BAD_EXE_FORMAT, ERROR_BAD_FORMAT,
    ERROR_EXE_MACHINE_TYPE_MISMATCH, ERROR_EXE_MARKED_INVALID, ERROR_FILE_NOT_FOUND,
    ERROR_INVALID_EXE_SIGNATURE, ERROR_PATH_NOT_FOUND, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_EXECUTE, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_WRITE_ATTRIBUTES,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject,
};

/// The core is never a POSIX group leader on Windows; its job ties
/// provider lifetime to the core instead.
pub fn lead_own_group() {}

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

pub struct Tree {
    job: Option<Owned>,
    exited: oneshot::Receiver<i32>,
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

fn environment_block(env: &[(String, String)]) -> Vec<u16> {
    let mut pairs: Vec<&(String, String)> = env.iter().collect();
    pairs.sort_by_key(|(key, _)| key.to_uppercase());
    let mut block = Vec::new();
    for (key, value) in pairs {
        block.extend(OsStr::new(&format!("{key}={value}")).encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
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

/// True when `job` takes a new process through `PROC_THREAD_ATTRIBUTE_JOB_LIST`.
///
/// Starts the core's own executable suspended inside the job and ends it at
/// once; it never runs.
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
    // SAFETY: the process handle is open. If the probe cannot be ended or
    // does not end in time, closing the job still ends it.
    unsafe {
        if TerminateProcess(process.0, 1) != 0 {
            WaitForSingleObject(process.0, PROBE_EXIT_MILLIS);
        }
    }
    true
}

/// How long the job probe may take to end after it was terminated.
const PROBE_EXIT_MILLIS: u32 = 5_000;

/// Explain a failed `CreateProcessW`.
///
/// Errors that name the executable or its image stay OS errors, so
/// discovery can skip that candidate. So does access denied when the core
/// cannot open the executable either. For any other error the job decides:
/// if it still takes a process, the executable is the cause; otherwise the
/// job assignment failed, which fails closed as `provider_error`.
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

pub fn spawn(spec: &Spec) -> Result<Child> {
    let program = spec
        .argv
        .first()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let job = create_job()?;
    let assigned = if hooks::enabled(hooks::FAIL_ASSIGN) {
        Some(query_only(&job)?)
    } else {
        None
    };
    let (stdin_server, stdin_child) = pipe(true)?;
    let (stdout_server, stdout_child) = pipe(false)?;
    let (stderr_server, stderr_child) = pipe(false)?;
    let handles = [stdin_child.0, stdout_child.0, stderr_child.0];
    let job_handle = assigned.as_ref().unwrap_or(&job).0;
    let mut attributes = Attributes::new(&job_handle, &handles).map_err(|_| contain_error())?;

    // SAFETY: an all-zero startup structure is valid before the fields are set.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0];
    startup.StartupInfo.hStdOutput = handles[1];
    startup.StartupInfo.hStdError = handles[2];
    startup.lpAttributeList = attributes.list();
    let application = wide(program);
    let mut line = command_line(&spec.argv);
    let environment = environment_block(&spec.env);
    let directory = wide(spec.cwd.as_os_str());
    // SAFETY: a zeroed PROCESS_INFORMATION is a valid output buffer.
    let mut information: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer refers to a live, NUL-terminated buffer, and
    // only the three listed pipe handles are inherited.
    let created = unsafe {
        CreateProcessW(
            application.as_ptr(),
            line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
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
    drop(assigned);
    // The child holds its own copies; closing ours lets EOF arrive.
    drop((stdin_child, stdout_child, stderr_child));
    drop(Owned(information.hThread));
    let process = Owned(information.hProcess);
    let (report, exited) = oneshot::channel();
    std::thread::Builder::new()
        .name("provider-exit".to_owned())
        .spawn(move || {
            let process = process;
            let mut code = 1u32;
            // SAFETY: the handle stays open until this thread drops it.
            unsafe {
                if WaitForSingleObject(process.0, INFINITE) == WAIT_OBJECT_0 {
                    GetExitCodeProcess(process.0, &mut code);
                }
            }
            let _ = report.send(code as i32);
        })?;
    Ok(Child {
        stdin: Some(Box::new(stdin_server) as ChildInput),
        stdout: Some(Box::new(stdout_server) as ChildOutput),
        stderr: Some(Box::new(stderr_server) as ChildOutput),
        tree: Tree {
            job: Some(job),
            exited,
            code: None,
            label: spec.label,
        },
    })
}

impl Tree {
    /// Wait for the leader's exit code. Cancel safe.
    pub async fn wait(&mut self) -> i32 {
        if let Some(code) = self.code {
            return code;
        }
        let code = (&mut self.exited).await.unwrap_or(1);
        self.code = Some(code);
        code
    }

    fn active_processes(&self) -> Option<u32> {
        if hooks::cleanup_fault(self.label) {
            return None;
        }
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
        (ok != 0).then_some(info.ActiveProcesses)
    }

    /// Terminate every process in the job. Windows has no polite stop, so
    /// `force` changes nothing. Returns true when the job was terminated.
    pub async fn stop(&mut self, _force: bool) -> bool {
        if hooks::cleanup_fault(self.label) {
            return false;
        }
        let Some(job) = &self.job else { return false };
        // SAFETY: the job handle is open.
        unsafe { TerminateJobObject(job.0, 1) != 0 }
    }

    /// Wait until the job reports no active process, at most `limit`. A
    /// failed query is not a confirmation.
    pub async fn wait_settled(&mut self, limit: Duration) -> bool {
        poll_until(limit, || self.active_processes() == Some(0)).await
    }

    /// Terminate the job and check that it has no active process.
    pub async fn kill_and_confirm(&mut self) -> bool {
        self.stop(true).await;
        self.active_processes() == Some(0)
    }

    /// Close the job, which also ends anything still inside it.
    pub fn release(&mut self) {
        self.job = None;
    }
}
