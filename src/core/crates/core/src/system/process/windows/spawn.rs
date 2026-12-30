//! Start a process inside its job, with the handles it may inherit.

use super::*;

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

pub(super) fn standard_device(name: &str, access: u32, inherit: bool) -> io::Result<Owned> {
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

pub(super) struct Console {
    input: Owned,
    output: Owned,
    modes: [u32; 2],
}

impl Console {
    fn open(inherit: bool) -> io::Result<Self> {
        let input = standard_device("CONIN$", GENERIC_READ | GENERIC_WRITE, inherit)?;
        let output = standard_device("CONOUT$", GENERIC_READ | GENERIC_WRITE, inherit)?;
        let mut console = Self {
            input,
            output,
            modes: [0; 2],
        };
        console.save_modes()?;
        Ok(console)
    }

    /// Remember the current modes as the ones [`Self::restore`] writes back.
    pub(super) fn save_modes(&mut self) -> io::Result<()> {
        use windows_sys::Win32::System::Console::GetConsoleMode;

        let mut modes = [0; 2];
        // SAFETY: both console handles and mode output slots are live.
        unsafe {
            check(GetConsoleMode(self.input.0, &mut modes[0]))?;
            check(GetConsoleMode(self.output.0, &mut modes[1]))?;
        }
        self.modes = modes;
        Ok(())
    }

    pub(super) fn restore(&self) -> io::Result<()> {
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

/// The caller's console for a command that takes it over, with Ctrl+C left to
/// that command.
fn caller_console() -> Result<Console> {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

    let console = Console::open(true).map_err(|_| {
        Failure::unsupported("The caller has no Windows console.")
    })?;
    // SAFETY: handlers are process-local. Clearing the inheritable ignore
    // bit lets Claude receive Ctrl+C while the core keeps owning cleanup.
    unsafe {
        check(SetConsoleCtrlHandler(Some(protect_core_from_ctrl_c), 1))?;
        check(SetConsoleCtrlHandler(None, 0))?;
    }
    Ok(console)
}

/// One NUL handle per stream: with a shared one, `set /p` in a cmd.exe
/// script reads nothing from a redirected file.
fn null_devices() -> io::Result<[Owned; 3]> {
    let open = |access| standard_device("NUL", access, true);
    Ok([open(GENERIC_READ)?, open(GENERIC_WRITE)?, open(GENERIC_WRITE)?])
}

/// The console provider stays suspended until the core accepts ownership.
fn creation_flags(mode: StdioMode) -> u32 {
    match mode {
        StdioMode::Terminal => CREATE_SUSPENDED,
        // A windowless console can still be attached. GUI sign-in uses
        // NUL handles and must start without a console at all.
        StdioMode::GuiAuth => DETACHED_PROCESS | CREATE_SUSPENDED,
        StdioMode::Null => CREATE_NO_WINDOW | CREATE_SUSPENDED,
        StdioMode::Pipes => CREATE_NO_WINDOW,
    }
}

pub fn spawn(spec: &Spec, mode: StdioMode) -> Result<Child> {
    let program = spec
        .argv
        .first()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let job = create_job()?;
    let override_handle = assignment_override(&job)?;
    let pipes = (mode == StdioMode::Pipes)
        .then(|| Ok::<_, io::Error>((pipe(true)?, pipe(false)?, pipe(false)?)))
        .transpose()?;
    let console = (mode == StdioMode::Terminal)
        .then(caller_console)
        .transpose()?;
    let null = matches!(mode, StdioMode::Null | StdioMode::GuiAuth)
        .then(null_devices)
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
    let creation = creation_flags(mode);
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
