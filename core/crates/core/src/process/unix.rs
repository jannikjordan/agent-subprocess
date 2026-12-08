//! POSIX containment: one process group per invocation.
//!
//! The core forks and calls `execve` itself. `execve` never searches PATH
//! and never hands a file the kernel rejects to `/bin/sh`, unlike the
//! `execvp` fallback libc applies on `ENOEXEC`.
//!
//! Start-up runs in four steps. The forked child creates its own process
//! group and reports that it is ready. The core then registers the group for
//! the panic hook and opens an exec gate. Only then does the child mark every
//! inherited descriptor above stderr close-on-exec and exec the CLI. If the
//! core dies before it opens the gate, the gate pipe reaches EOF and the
//! child exits without running the CLI.
//!
//! The group leader is the CLI process. The core observes its exit with
//! `waitid(WNOWAIT)` and reaps it only after the group is confirmed empty
//! and has left the panic registry. An unreaped leader keeps its PID, and
//! with it the group ID, from being reused, so every signal reaches the
//! original group.
//!
//! Confirmation always follows a SIGKILL to the whole group:
//! - Linux: the kernel delivers a group signal and completes a fork
//!   atomically, so a member killed by it cannot add a member afterwards.
//!   The group is empty when a scan of `/proc` shows only zombies besides
//!   the leader. A process that left the system during the scan is gone.
//! - macOS: a dying member may still finish a fork, so a scan has to list
//!   the leader and nothing else, zombies included. A process forked after
//!   the listing needs a parent that was listed.
//!
//! A scan that cannot read the process table, or that does not list the
//! leader, confirms nothing. The core checks once that it can see its own
//! group before it starts any provider.

use super::{Child, ChildInput, ChildOutput, Spec, poll_until};
use crate::failure::Failure;
use crate::hooks;
use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;
use tokio::signal::unix::{Signal, SignalKind, signal};

/// Live provider groups, read lock-free by the panic hook. A slot is 0 when
/// free, [`RESERVED`] while a spawn is starting, or the group ID.
static GROUPS: [AtomicI32; 256] = [const { AtomicI32::new(0) }; 256];
const RESERVED: i32 = -1;
/// Set by the panic hook before it claims the registry.
static PANICKING: AtomicBool = AtomicBool::new(false);

/// Child status messages on the status pipe.
const READY: u8 = b'R';
const FAILED: u8 = b'E';

/// Reserve a registry slot before a spawn starts.
fn reserve() -> Option<usize> {
    GROUPS.iter().position(|slot| {
        slot.compare_exchange(0, RESERVED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    })
}

/// Make the core the leader of its own process group.
///
/// The core then never shares a group with its host, and signals the host
/// sends to its own group do not depend on the core's descendants. A core
/// that already leads a session cannot change groups, which is harmless.
pub fn lead_own_group() {
    // SAFETY: setpgid on the calling process has no memory effects.
    unsafe {
        libc::setpgid(0, 0);
    }
}

/// Install a panic hook that kills every live provider group.
///
/// The core builds with `panic = "abort"`, so this hook is the last code
/// that runs. It only touches atomics and sends signals. It claims each
/// slot before it signals, so the operation can no longer reap that leader
/// and the group ID stays pinned. A spawn that registers after the claim
/// sees [`PANICKING`] and never opens its exec gate.
pub fn install_panic_cleanup() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        PANICKING.store(true, Ordering::SeqCst);
        for slot in &GROUPS {
            let pgid = slot.swap(0, Ordering::SeqCst);
            if pgid > 0 {
                // SAFETY: killpg only sends a signal.
                unsafe {
                    libc::killpg(pgid, libc::SIGKILL);
                }
            }
        }
        previous(info);
    }));
}

pub struct Tree {
    /// The leader's PID, which is also the group ID.
    pid: i32,
    /// The registry slot, once the group is registered.
    slot: Option<usize>,
    /// The leader's exit code, observed without reaping it.
    code: Option<i32>,
    reaped: bool,
    /// SIGCHLD deliveries, which wake `wait` early.
    exits: Option<Signal>,
    /// The invocation label, for test hooks.
    label: &'static str,
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn nul_free(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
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

/// The highest descriptor number the fallback close loop covers.
fn descriptor_limit() -> i32 {
    // SAFETY: a zeroed rlimit is a valid output buffer.
    let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
    // SAFETY: getrlimit writes into `limit`.
    let known = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0;
    if known && limit.rlim_cur != libc::RLIM_INFINITY {
        i32::try_from(limit.rlim_cur)
            .unwrap_or(i32::MAX)
            .min(1 << 20)
    } else {
        1 << 20
    }
}

/// Everything the forked child needs, prepared before the fork so the
/// child only makes async-signal-safe calls and never allocates.
struct Exec {
    program: CString,
    argv: Vec<*const libc::c_char>,
    env: Vec<*const libc::c_char>,
    cwd: CString,
    /// The child's ends: stdin, stdout and stderr.
    stdio: [i32; 3],
    status: i32,
    gate: i32,
    /// The core's end of the gate, which the child closes so it sees EOF.
    gate_writer: i32,
    descriptor_limit: i32,
    #[cfg(target_os = "macos")]
    descriptors: Vec<libc::proc_fdinfo>,
    #[cfg(target_os = "linux")]
    core: libc::pid_t,
}

/// Write `bytes` to a pipe from the forked child, ignoring errors.
///
/// # Safety
/// Async-signal-safe; for the forked child.
unsafe fn child_write(descriptor: i32, bytes: &[u8]) {
    // SAFETY: the buffer is live; a short write only loses the report.
    unsafe {
        libc::write(descriptor, bytes.as_ptr().cast(), bytes.len());
    }
}

/// Report `errno` on the status pipe and end the forked child.
///
/// # Safety
/// Async-signal-safe; for the forked child.
unsafe fn fail_child(status: i32) -> ! {
    let code = io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO);
    let [a, b, c, d] = code.to_ne_bytes();
    // SAFETY: async-signal-safe calls.
    unsafe {
        child_write(status, &[FAILED, a, b, c, d]);
        libc::_exit(127)
    }
}

/// Mark every descriptor above stderr close-on-exec.
///
/// # Safety
/// Async-signal-safe; for the forked child.
unsafe fn close_inherited(exec: &mut Exec) {
    // SAFETY: fcntl and the listing calls only touch the descriptor table
    // and the preallocated buffer.
    unsafe {
        #[cfg(target_os = "linux")]
        if libc::syscall(
            libc::SYS_close_range,
            3 as libc::c_uint,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        ) == 0
        {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            let entry = size_of::<libc::proc_fdinfo>();
            let capacity = (exec.descriptors.len() * entry) as i32;
            let filled = libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                exec.descriptors.as_mut_ptr().cast(),
                capacity,
            );
            // A full buffer may be cut short; fall back to the loop.
            if filled > 0 && filled < capacity {
                for info in &exec.descriptors[..filled as usize / entry] {
                    if info.proc_fd > 2 {
                        libc::fcntl(info.proc_fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    }
                }
                return;
            }
        }
        for descriptor in 3..exec.descriptor_limit {
            libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
}

/// Set up the forked child, wait for the gate and exec the provider CLI.
///
/// # Safety
/// Only for the forked child of a multithreaded process: every call here is
/// async-signal-safe and nothing allocates.
unsafe fn exec_child(exec: &mut Exec) -> ! {
    // SAFETY: async-signal-safe calls on prepared, NUL-terminated data.
    unsafe {
        libc::close(exec.gate_writer);
        if libc::setpgid(0, 0) != 0 {
            fail_child(exec.status);
        }
        #[cfg(target_os = "linux")]
        {
            // The direct CLI process dies with the spawning thread, which
            // lives as long as the core.
            let armed = libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGKILL as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            );
            if armed != 0 {
                fail_child(exec.status);
            }
            // The core may have died before the signal was armed.
            if libc::getppid() != exec.core {
                *libc::__errno_location() = libc::ESRCH;
                fail_child(exec.status);
            }
        }
        child_write(exec.status, &[READY]);
        let mut open = [0u8; 1];
        loop {
            let read = libc::read(exec.gate, open.as_mut_ptr().cast(), 1);
            if read == 1 {
                break;
            }
            // EOF: the core died or gave up before registering the group.
            if read == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                libc::_exit(127);
            }
        }
        // Undo what the core changed for itself: Rust ignores SIGPIPE, and
        // an ignored disposition and the signal mask survive exec.
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        libc::pthread_sigmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
        let mut default: libc::sigaction = std::mem::zeroed();
        default.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(libc::SIGPIPE, &default, std::ptr::null_mut());
        close_inherited(exec);
        for (target, source) in exec.stdio.into_iter().enumerate() {
            if libc::dup2(source, target as i32) < 0 {
                fail_child(exec.status);
            }
        }
        if libc::chdir(exec.cwd.as_ptr()) != 0 {
            fail_child(exec.status);
        }
        libc::execve(exec.program.as_ptr(), exec.argv.as_ptr(), exec.env.as_ptr());
        fail_child(exec.status)
    }
}

/// What the child reported on its status pipe.
enum Status {
    Ready,
    /// The pipe closed: after `Ready`, the exec succeeded.
    Closed,
    Failed(i32),
}

/// Fill `buffer` from `descriptor`; returns the bytes read before EOF.
fn read_full(descriptor: &OwnedFd, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        // SAFETY: the buffer has room for the remaining bytes.
        let read = unsafe {
            libc::read(
                descriptor.as_raw_fd(),
                buffer[filled..].as_mut_ptr().cast(),
                buffer.len() - filled,
            )
        };
        match read {
            0 => break,
            size if size > 0 => filled += size as usize,
            _ if last_error().kind() == io::ErrorKind::Interrupted => {}
            _ => return Err(last_error()),
        }
    }
    Ok(filled)
}

fn read_status(status: &OwnedFd) -> Status {
    let mut tag = [0u8; 1];
    match read_full(status, &mut tag) {
        Ok(0) => Status::Closed,
        Ok(_) if tag[0] == READY => Status::Ready,
        Ok(_) => {
            let mut code = [0u8; 4];
            match read_full(status, &mut code) {
                Ok(4) => Status::Failed(i32::from_ne_bytes(code)),
                _ => Status::Failed(libc::EIO),
            }
        }
        Err(error) => Status::Failed(error.raw_os_error().unwrap_or(libc::EIO)),
    }
}

fn reap_blocking(pid: i32) {
    let mut status = 0;
    // SAFETY: waits for our own child.
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0
        && last_error().kind() == io::ErrorKind::Interrupted
    {}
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

/// True once the core has shown it can list the members of its own group.
fn processes_visible() -> bool {
    static VISIBLE: OnceLock<bool> = OnceLock::new();
    *VISIBLE.get_or_init(|| {
        // SAFETY: getpgrp and getpid have no preconditions.
        let (group, own) = unsafe { (libc::getpgrp(), libc::getpid()) };
        members(group).is_ok_and(|found| found.iter().any(|(pid, _)| *pid == own))
    })
}

pub fn spawn(spec: &Spec) -> crate::failure::Result<Child> {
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
    let argv: Vec<CString> = spec
        .argv
        .iter()
        .map(|argument| nul_free(argument))
        .collect::<io::Result<_>>()?;
    let env: Vec<CString> = spec
        .env
        .iter()
        .map(|(key, value)| nul_free(OsStr::new(&format!("{key}={value}"))))
        .collect::<io::Result<_>>()?;
    let reservation = Reservation(reserve());
    let Some(slot) = reservation.0 else {
        return Err(io::Error::other("too many live provider processes").into());
    };
    // Everything that can fail is set up before the fork, so a started CLI
    // is only ever handed to the confirmed cleanup.
    let exits = signal(SignalKind::child()).ok();
    let (stdin_read, stdin_write) = pipe()?;
    let (stdout_read, stdout_write) = pipe()?;
    let (stderr_read, stderr_write) = pipe()?;
    let (status_read, status_write) = pipe()?;
    let (gate_read, gate_write) = pipe()?;
    let stdin = tokio::net::unix::pipe::Sender::from_owned_fd(stdin_write)?;
    let stdout = tokio::net::unix::pipe::Receiver::from_owned_fd(stdout_read)?;
    let stderr = tokio::net::unix::pipe::Receiver::from_owned_fd(stderr_read)?;
    let mut exec = Exec {
        program: nul_free(program)?,
        argv: argv
            .iter()
            .map(|argument| argument.as_ptr())
            .chain(Some(std::ptr::null()))
            .collect(),
        env: env
            .iter()
            .map(|entry| entry.as_ptr())
            .chain(Some(std::ptr::null()))
            .collect(),
        cwd: nul_free(spec.cwd.as_os_str())?,
        stdio: [
            stdin_read.as_raw_fd(),
            stdout_write.as_raw_fd(),
            stderr_write.as_raw_fd(),
        ],
        status: status_write.as_raw_fd(),
        gate: gate_read.as_raw_fd(),
        gate_writer: gate_write.as_raw_fd(),
        descriptor_limit: descriptor_limit(),
        #[cfg(target_os = "macos")]
        descriptors: open_descriptor_buffer(),
        #[cfg(target_os = "linux")]
        // SAFETY: getpid has no preconditions.
        core: unsafe { libc::getpid() },
    };
    // SAFETY: the child branch only runs `exec_child`, which is
    // async-signal-safe and never returns.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(last_error().into());
    }
    if pid == 0 {
        // SAFETY: this is the forked child.
        unsafe { exec_child(&mut exec) }
    }
    drop((
        stdin_read,
        stdout_write,
        stderr_write,
        status_write,
        gate_read,
    ));
    let mut tree = Tree {
        pid,
        slot: None,
        code: None,
        reaped: false,
        exits,
        label: spec.label,
    };
    match read_status(&status_read) {
        Status::Ready => {}
        // The child never reached the gate and runs nothing.
        Status::Failed(errno) => {
            tree.discard();
            return Err(io::Error::from_raw_os_error(errno).into());
        }
        Status::Closed => {
            tree.discard();
            return Err(io::Error::other("the provider process ended during start-up").into());
        }
    }
    // Only the child sets its group, so the group exists now. Register it,
    // then open the gate unless the panic hook already claimed the registry.
    GROUPS[slot].store(pid, Ordering::SeqCst);
    std::mem::forget(reservation);
    tree.slot = Some(slot);
    if let Some(delay) = hooks::gate_delay(spec.label) {
        std::thread::sleep(delay);
    }
    if PANICKING.load(Ordering::SeqCst) {
        tree.discard();
        return Err(io::Error::other("the core is stopping").into());
    }
    // SAFETY: writes one byte from a live buffer.
    let opened = unsafe { libc::write(gate_write.as_raw_fd(), [1u8].as_ptr().cast(), 1) } == 1;
    drop(gate_write);
    if !opened {
        tree.discard();
        return Err(last_error().into());
    }
    match read_status(&status_read) {
        Status::Closed => {}
        Status::Failed(errno) => {
            tree.discard();
            return Err(io::Error::from_raw_os_error(errno).into());
        }
        Status::Ready => {
            tree.discard();
            return Err(io::Error::other("unexpected provider start-up report").into());
        }
    }
    Ok(Child {
        stdin: Some(Box::new(stdin) as ChildInput),
        stdout: Some(Box::new(stdout) as ChildOutput),
        stderr: Some(Box::new(stderr) as ChildOutput),
        tree,
    })
}

/// A buffer for the child's descriptor listing, with room to spare.
#[cfg(target_os = "macos")]
fn open_descriptor_buffer() -> Vec<libc::proc_fdinfo> {
    // SAFETY: a null buffer asks for the current size.
    let needed = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            std::ptr::null_mut(),
            0,
        )
    };
    let entries = usize::try_from(needed).unwrap_or(0) / size_of::<libc::proc_fdinfo>();
    // SAFETY: proc_fdinfo is plain data; zeroes are a valid value.
    vec![unsafe { std::mem::zeroed() }; entries * 2 + 256]
}

fn signal_group(pgid: i32, signal: i32) -> io::Result<()> {
    // SAFETY: killpg only sends a signal.
    if unsafe { libc::killpg(pgid, signal) } == 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}

/// The members of group `pgid`, each with whether it may still run.
///
/// A process that leaves the system during the scan is skipped; any other
/// failure to read the process table is an error.
#[cfg(target_os = "linux")]
fn members(pgid: i32) -> io::Result<Vec<(i32, bool)>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let stat = match std::fs::read_to_string(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        // Fields after the command name: state, ppid, pgrp.
        let (_, rest) = stat
            .rsplit_once(')')
            .ok_or_else(|| io::Error::other("unreadable process status"))?;
        let mut fields = rest.split_whitespace();
        let state = fields.next().unwrap_or("");
        let group = fields
            .nth(1)
            .and_then(|group| group.parse::<i32>().ok())
            .ok_or_else(|| io::Error::other("unreadable process status"))?;
        if group == pgid {
            found.push((pid, !matches!(state, "Z" | "X" | "x")));
        }
    }
    Ok(found)
}

#[cfg(target_os = "macos")]
fn members(pgid: i32) -> io::Result<Vec<(i32, bool)>> {
    // libproc.h: list the processes of one process group.
    const PROC_PGRP_ONLY: u32 = 2;
    let mut pids = vec![0 as libc::pid_t; 64];
    loop {
        let capacity = i32::try_from(pids.len() * size_of::<libc::pid_t>())
            .map_err(|_| io::Error::other("too many processes"))?;
        // SAFETY: the buffer holds `capacity` bytes.
        let filled = unsafe {
            libc::proc_listpids(
                PROC_PGRP_ONLY,
                pgid as u32,
                pids.as_mut_ptr().cast(),
                capacity,
            )
        };
        // libproc answers 0 both for an error and for no process.
        if filled <= 0 {
            return Err(io::Error::other("the process group could not be listed"));
        }
        let count = filled as usize / size_of::<libc::pid_t>();
        if count >= pids.len() {
            // The answer may be cut short; ask again with more room.
            pids.resize(pids.len() * 2, 0);
            continue;
        }
        // Zombies are listed and count: a dying member may still fork.
        return Ok(pids[..count].iter().map(|&pid| (pid, true)).collect());
    }
}

impl Tree {
    /// Observe the leader's exit without reaping it.
    fn exited(&mut self) -> Option<i32> {
        if self.code.is_some() || self.reaped {
            return self.code;
        }
        // SAFETY: a zeroed siginfo_t is a valid output buffer.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waits on our own child without reaping it.
        let found = unsafe {
            libc::waitid(
                libc::P_PID,
                self.pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        // SAFETY: waitid filled the SIGCHLD fields when it found the child.
        if found == 0 && unsafe { info.si_pid() } == self.pid {
            // SAFETY: as above.
            let status = unsafe { info.si_status() };
            self.code = Some(if info.si_code == libc::CLD_EXITED {
                status
            } else {
                -status
            });
        }
        self.code
    }

    /// Wait for the leader's exit code without reaping it. Cancel safe.
    pub async fn wait(&mut self) -> i32 {
        loop {
            if let Some(code) = self.exited() {
                return code;
            }
            match &mut self.exits {
                // SIGCHLD only wakes the check early; the timeout covers a
                // missed or coalesced signal.
                Some(exits) => {
                    let woken =
                        tokio::time::timeout(Duration::from_millis(100), exits.recv()).await;
                    if matches!(woken, Ok(None)) {
                        self.exits = None;
                    }
                }
                None => tokio::time::sleep(super::POLL).await,
            }
        }
    }

    /// True when the leader exited and a scan shows no other member that
    /// counts. Conclusive only right after a SIGKILL to the group.
    fn empty(&mut self) -> bool {
        if hooks::cleanup_fault(self.label) || self.exited().is_none() {
            return false;
        }
        let leader = self.pid;
        members(leader).is_ok_and(|found| {
            found.iter().any(|&(pid, _)| pid == leader)
                && found
                    .iter()
                    .all(|&(pid, live)| pid == leader || (cfg!(target_os = "linux") && !live))
        })
    }

    /// Signal the group. Returns true when a signal was delivered.
    pub async fn stop(&mut self, force: bool) -> bool {
        if self.reaped || hooks::cleanup_fault(self.label) {
            return false;
        }
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        signal_group(self.pid, signal).is_ok()
    }

    /// Wait for the group to look empty, at most `limit`. Only shortens the
    /// grace period; it confirms nothing.
    pub async fn wait_settled(&mut self, limit: Duration) -> bool {
        poll_until(limit, || self.empty()).await
    }

    /// Kill the group and check that it is empty.
    pub async fn kill_and_confirm(&mut self) -> bool {
        self.stop(true).await;
        self.empty()
    }

    /// Leave the panic registry. Returns false when the panic hook claimed
    /// the slot first; the leader then stays unreaped.
    fn leave_registry(&mut self) -> bool {
        match self.slot.take() {
            Some(slot) => GROUPS[slot].swap(0, Ordering::SeqCst) == self.pid,
            None => true,
        }
    }

    /// Release a confirmed group: leave the registry, then reap the leader.
    ///
    /// Without a confirmed cleanup, for a tree dropped early, the group is
    /// killed first while its leader still pins the group ID, and the leader
    /// is reaped in the background.
    pub fn release(&mut self) {
        if self.reaped {
            return;
        }
        let exited = self.exited().is_some();
        if !exited {
            let _ = signal_group(self.pid, libc::SIGKILL);
        }
        self.reaped = true;
        if !self.leave_registry() {
            return;
        }
        let pid = self.pid;
        if exited {
            reap_blocking(pid);
        } else {
            let _ = std::thread::Builder::new()
                .name("reaper".to_owned())
                .spawn(move || reap_blocking(pid));
        }
    }

    /// End a child that never ran the CLI: it has no other group member and
    /// exits on its own once it fails or sees the gate close.
    fn discard(&mut self) {
        let _ = signal_group(self.pid, libc::SIGKILL);
        self.reaped = true;
        if self.leave_registry() {
            reap_blocking(self.pid);
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        self.release();
    }
}
