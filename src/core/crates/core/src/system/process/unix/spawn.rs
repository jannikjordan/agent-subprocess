//! Fork a contained child behind its exec gate.

use super::*;

/// Reserve a registry slot before a spawn starts.
fn reserve() -> Option<usize> {
    GROUPS.iter().position(|slot| {
        slot.compare_exchange(0, RESERVED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    })
}

/// A pipe whose ends are both closed on exec.
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    #[cfg(target_os = "linux")]
    // SAFETY: `fds` has room for the two descriptors.
    let created = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    #[cfg(not(target_os = "linux"))]
    // SAFETY: `fds` has room for the two descriptors. Only the spawner
    // thread forks, so no child can inherit them before FD_CLOEXEC is set.
    let created = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if created != 0 {
        return Err(last_error());
    }
    // SAFETY: pipe returned two fresh descriptors that nothing else owns.
    let ends = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    #[cfg(not(target_os = "linux"))]
    for end in [&ends.0, &ends.1] {
        // SAFETY: the descriptor is open.
        if unsafe { libc::fcntl(end.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(last_error());
        }
    }
    Ok(ends)
}

/// Every open descriptor above stderr, listed before the fork so the child
/// only has to mark them.
#[cfg(target_os = "linux")]
fn open_descriptors() -> io::Result<Vec<i32>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd")? {
        let name = entry?.file_name();
        let descriptor = name
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
            .ok_or_else(|| io::Error::other("unreadable descriptor table"))?;
        if descriptor > 2 {
            found.push(descriptor);
        }
    }
    Ok(found)
}

/// Every open descriptor above stderr, listed before the fork so the child
/// only has to mark them.
#[cfg(target_os = "macos")]
fn open_descriptors() -> io::Result<Vec<i32>> {
    let entry = size_of::<libc::proc_fdinfo>();
    let mut capacity = 256;
    loop {
        // SAFETY: proc_fdinfo is plain data; zeroes are a valid value.
        let mut buffer: Vec<libc::proc_fdinfo> = vec![unsafe { std::mem::zeroed() }; capacity];
        let bytes = i32::try_from(capacity * entry)
            .map_err(|_| io::Error::other("too many open descriptors"))?;
        // SAFETY: the buffer holds `bytes` bytes.
        let filled = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                buffer.as_mut_ptr().cast(),
                bytes,
            )
        };
        // The core always has descriptors open, so 0 is an error too.
        if filled <= 0 {
            return Err(io::Error::other("the descriptor table could not be listed"));
        }
        let count = filled as usize / entry;
        if count < capacity {
            return Ok(buffer[..count]
                .iter()
                .map(|info| info.proc_fd)
                .filter(|&descriptor| descriptor > 2)
                .collect());
        }
        // The answer may be cut short; ask again with more room.
        capacity *= 2;
    }
}

/// True when the kernel supports `close_range(CLOSE_RANGE_CLOEXEC)`.
#[cfg(target_os = "linux")]
fn close_range_marks() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    // SAFETY: an empty range above every possible descriptor changes nothing.
    *SUPPORTED.get_or_init(|| unsafe {
        libc::syscall(
            libc::SYS_close_range,
            libc::c_uint::MAX,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        ) == 0
    })
}

#[cfg(not(target_os = "linux"))]
fn close_range_marks() -> bool {
    false
}

/// A reserved registry slot, freed unless the spawn commits it.
struct Reservation(Option<usize>);

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(slot) = self.0 {
            let _ = GROUPS[slot].compare_exchange(RESERVED, 0, Ordering::SeqCst, Ordering::SeqCst);
        }
    }
}

fn auth_console() -> io::Result<controlling_terminal::Console> {
    #[cfg(target_os = "linux")]
    if !orphan_adoption_available() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    controlling_terminal::Console::open(CALLER_GROUP.get().copied().unwrap_or(-1))
}

pub fn auth_terminal_available() -> bool {
    auth_console().is_ok()
}

/// The caller's terminal, for a command that takes it over.
fn terminal_for(mode: StdioMode) -> crate::base::failure::Result<Option<controlling_terminal::Console>> {
    if mode != StdioMode::Terminal {
        return Ok(None);
    }
    let console = auth_console().map_err(|_| {
        Failure::unsupported("A foreground terminal with supported containment is unavailable.")
    })?;
    Ok(Some(console))
}

/// `/dev/null`, for a command whose streams nobody reads.
fn null_for(mode: StdioMode) -> io::Result<Option<std::fs::File>> {
    let quiet = matches!(mode, StdioMode::Null | StdioMode::GuiAuth);
    #[cfg(target_os = "macos")]
    let quiet = quiet || mode == StdioMode::ObservedNull;
    if !quiet {
        return Ok(None);
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
        .map(Some)
}

/// The core's ends of the child's streams, and the child's own.
struct Streams {
    stdin: Option<ChildInput>,
    stdout: Option<ChildOutput>,
    stderr: Option<ChildOutput>,
    /// Kept open until the fork.
    child_pipes: Option<(OwnedFd, OwnedFd, OwnedFd)>,
    stdio: [i32; 3],
}

/// Three pipes, unless one descriptor serves every stream.
fn streams(shared: Option<i32>) -> io::Result<Streams> {
    if let Some(fd) = shared {
        return Ok(Streams {
            stdin: None,
            stdout: None,
            stderr: None,
            child_pipes: None,
            stdio: [fd; 3],
        });
    }
    let (stdin_read, stdin_write) = pipe()?;
    let (stdout_read, stdout_write) = pipe()?;
    let (stderr_read, stderr_write) = pipe()?;
    let stdin = tokio::net::unix::pipe::Sender::from_owned_fd(stdin_write)?;
    let stdout = Receiver::from_owned_fd(stdout_read)?;
    let stderr = Receiver::from_owned_fd(stderr_read)?;
    let stdio = [
        stdin_read.as_raw_fd(),
        stdout_write.as_raw_fd(),
        stderr_write.as_raw_fd(),
    ];
    Ok(Streams {
        stdin: Some(Box::new(stdin) as ChildInput),
        stdout: Some(Box::new(stdout) as ChildOutput),
        stderr: Some(Box::new(stderr) as ChildOutput),
        child_pipes: Some((stdin_read, stdout_write, stderr_write)),
        stdio,
    })
}

/// The descriptors the child has to mark. Without `close_range` the list has
/// to be complete.
fn inherited_descriptors(close_range: bool) -> crate::base::failure::Result<Vec<i32>> {
    match open_descriptors() {
        Ok(descriptors) => Ok(descriptors),
        Err(_) if close_range => Ok(Vec::new()),
        Err(_) => Err(Failure::new(
            "provider_error",
            "The core cannot list its open descriptors on this host.",
        )
        .into()),
    }
}

/// The NULL-terminated pointer list `execve` takes. It borrows from `list`.
fn exec_pointers(list: &[std::ffi::CString]) -> Vec<*const libc::c_char> {
    list.iter()
        .map(|entry| entry.as_ptr())
        .chain(Some(std::ptr::null()))
        .collect()
}

/// Fork the child behind its gate and list it as held.
fn fork_exec(exec: &Exec) -> io::Result<libc::pid_t> {
    let mut held = held();
    // SAFETY: the child branch only runs `exec_child`, which is
    // async-signal-safe and never returns.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(last_error());
    }
    if pid == 0 {
        // SAFETY: this is the forked child.
        unsafe { exec_child(exec) }
    }
    held.push(pid);
    Ok(pid)
}

/// What a forked child leaves the core to watch it with.
struct Forked {
    #[cfg(target_os = "macos")]
    descendants: Option<darwin_descendants::Descendants>,
    #[cfg(target_os = "macos")]
    pipe_observation_failed: Option<bool>,
    terminal: Option<controlling_terminal::Console>,
    pid: libc::pid_t,
    slot: usize,
    status: Receiver,
    gate: OwnedFd,
    exits: Option<Signal>,
}

fn tree(spec: &Spec, forked: Forked) -> Tree {
    Tree {
        #[cfg(target_os = "macos")]
        descendants: forked.descendants,
        #[cfg(target_os = "macos")]
        pipe_observation_failed: forked.pipe_observation_failed,
        terminal: forked.terminal,
        pid: forked.pid,
        slot: Some(forked.slot),
        status: Some(forked.status),
        gate: Some(forked.gate),
        gated: false,
        gate_delay: hooks::gate_delay(spec.label, &spec.argv),
        code: None,
        reaped: false,
        exits: forked.exits,
        label: spec.label,
    }
}

pub fn spawn(spec: &Spec, mode: StdioMode) -> crate::base::failure::Result<Child> {
    let terminal = terminal_for(mode)?;
    let null = null_for(mode)?;
    if !processes_visible() {
        return Err(Failure::new(
            "provider_error",
            "The core cannot observe provider processes on this host.",
        )
        .into());
    }
    let program = spec
        .argv
        .first()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let arguments = ExecArguments::encode(spec)?;
    let reservation = Reservation(reserve());
    let Some(slot) = reservation.0 else {
        return Err(io::Error::other("too many live provider processes").into());
    };
    // Everything that can fail is set up before the fork, so a started CLI
    // is only ever handed to the confirmed cleanup.
    let exits = signal(SignalKind::child()).ok();
    let terminal_fd = terminal
        .as_ref()
        .map(controlling_terminal::Console::fd)
        .or_else(|| null.as_ref().map(AsRawFd::as_raw_fd));
    let Streams {
        stdin,
        stdout,
        stderr,
        child_pipes,
        stdio,
    } = streams(terminal_fd)?;
    let (status_read, status_write) = pipe()?;
    let (gate_read, gate_write) = pipe()?;
    let status = Receiver::from_owned_fd(status_read)?;
    let close_range = close_range_marks();
    let descriptors = inherited_descriptors(close_range)?;
    let exec = Exec {
        detach_terminal: mode == StdioMode::GuiAuth,
        program: nul_free(program)?,
        argv: exec_pointers(&arguments.argv),
        env: exec_pointers(&arguments.env),
        cwd: nul_free(spec.cwd.as_os_str())?,
        stdio,
        status: status_write.as_raw_fd(),
        gate: gate_read.as_raw_fd(),
        gate_writer: gate_write.as_raw_fd(),
        descriptors,
        close_range,
        #[cfg(target_os = "linux")]
        // SAFETY: getpid has no preconditions.
        core: unsafe { libc::getpid() },
    };
    let pid = fork_exec(&exec)?;
    drop((child_pipes, status_write, gate_read));
    // The tree owns the reserved slot from here on.
    std::mem::forget(reservation);
    let forked = Forked {
        #[cfg(target_os = "macos")]
        descendants: matches!(
            mode,
            StdioMode::Terminal
                | StdioMode::GuiAuth
                | StdioMode::ObservedPipes
                | StdioMode::ObservedNull
        )
        .then(darwin_descendants::Descendants::default),
        #[cfg(target_os = "macos")]
        pipe_observation_failed: (mode == StdioMode::ObservedPipes).then_some(false),
        terminal,
        pid,
        slot,
        status,
        gate: gate_write,
        exits,
    };
    Ok(Child {
        stdin,
        stdout,
        stderr,
        tree: tree(spec, forked),
    })
}
