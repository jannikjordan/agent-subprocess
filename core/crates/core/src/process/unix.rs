//! POSIX containment: one process group per invocation.
//!
//! The core forks and calls `execve` itself. `execve` never searches PATH
//! and never hands a file the kernel rejects to `/bin/sh`, unlike the
//! `execvp` fallback libc applies on `ENOEXEC`.
//!
//! The group leader is the CLI process. The core observes its exit with
//! `waitid(WNOWAIT)` and reaps it only after the last group signal and the
//! confirmation that no other member is alive. An unreaped leader keeps its
//! PID, and with it the group ID, from being reused, so every signal the
//! core or its panic hook sends reaches the original group.

use super::{Child, ChildInput, ChildOutput, Spec, poll_until};
use crate::hooks;
use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;
use tokio::signal::unix::{Signal, SignalKind, signal};

/// Live provider groups, read lock-free by the panic hook.
static GROUPS: [AtomicI32; 256] = [const { AtomicI32::new(0) }; 256];

fn register(pgid: i32) -> Option<usize> {
    GROUPS.iter().position(|slot| {
        slot.compare_exchange(0, pgid, Ordering::SeqCst, Ordering::SeqCst)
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
/// that runs. It only reads atomics and sends signals. A registered group's
/// leader is never reaped before it leaves the registry, so the group ID
/// cannot name another group.
pub fn install_panic_cleanup() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        for slot in &GROUPS {
            let pgid = slot.load(Ordering::SeqCst);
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

/// Everything the forked child needs, prepared before the fork so the
/// child only makes async-signal-safe calls.
struct Exec {
    program: CString,
    argv: Vec<CString>,
    env: Vec<CString>,
    cwd: CString,
    #[cfg(target_os = "linux")]
    core: libc::pid_t,
}

/// Report `errno` on the status pipe and end the forked child.
///
/// # Safety
/// Only for the forked child; calls async-signal-safe functions only.
unsafe fn fail_child(report: i32) -> ! {
    let code = io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO);
    let bytes = code.to_ne_bytes();
    // SAFETY: the buffer is live; a short write only loses the cause.
    unsafe {
        libc::write(report, bytes.as_ptr().cast(), bytes.len());
        libc::_exit(127)
    }
}

/// Set up the forked child and replace it with the provider CLI.
///
/// # Safety
/// Only for the forked child of a multithreaded process: every call here is
/// async-signal-safe and nothing allocates.
unsafe fn exec_child(
    exec: &Exec,
    argv: &[*const libc::c_char],
    env: &[*const libc::c_char],
    stdio: [i32; 3],
    report: i32,
) -> ! {
    // SAFETY: async-signal-safe calls on prepared, NUL-terminated data.
    unsafe {
        if libc::setpgid(0, 0) != 0 {
            fail_child(report);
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
                fail_child(report);
            }
            // The core may have died before the signal was armed.
            if libc::getppid() != exec.core {
                *libc::__errno_location() = libc::ESRCH;
                fail_child(report);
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
        for (target, source) in stdio.into_iter().enumerate() {
            if libc::dup2(source, target as i32) < 0 {
                fail_child(report);
            }
        }
        if libc::chdir(exec.cwd.as_ptr()) != 0 {
            fail_child(report);
        }
        libc::execve(exec.program.as_ptr(), argv.as_ptr(), env.as_ptr());
        fail_child(report)
    }
}

/// Read the forked child's exec status: `None` once exec succeeded.
fn exec_status(report: &OwnedFd) -> Option<i32> {
    let mut bytes = [0u8; 4];
    let mut filled = 0;
    while filled < bytes.len() {
        // SAFETY: the buffer has room for the remaining bytes.
        let read = unsafe {
            libc::read(
                report.as_raw_fd(),
                bytes[filled..].as_mut_ptr().cast(),
                bytes.len() - filled,
            )
        };
        match read {
            0 => break,
            size if size > 0 => filled += size as usize,
            _ if last_error().kind() == io::ErrorKind::Interrupted => {}
            _ => return Some(libc::EIO),
        }
    }
    match filled {
        0 => None,
        4 => Some(i32::from_ne_bytes(bytes)),
        _ => Some(libc::EIO),
    }
}

fn reap_blocking(pid: i32) {
    let mut status = 0;
    // SAFETY: waits for our own child.
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0
        && last_error().kind() == io::ErrorKind::Interrupted
    {}
}

pub fn spawn(spec: &Spec) -> crate::failure::Result<Child> {
    let program = spec
        .argv
        .first()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let exec = Exec {
        program: nul_free(program)?,
        argv: spec
            .argv
            .iter()
            .map(|argument| nul_free(argument))
            .collect::<io::Result<_>>()?,
        env: spec
            .env
            .iter()
            .map(|(key, value)| nul_free(OsStr::new(&format!("{key}={value}"))))
            .collect::<io::Result<_>>()?,
        cwd: nul_free(spec.cwd.as_os_str())?,
        #[cfg(target_os = "linux")]
        // SAFETY: getpid has no preconditions.
        core: unsafe { libc::getpid() },
    };
    let argv: Vec<*const libc::c_char> = exec
        .argv
        .iter()
        .map(|argument| argument.as_ptr())
        .chain(Some(std::ptr::null()))
        .collect();
    let env: Vec<*const libc::c_char> = exec
        .env
        .iter()
        .map(|entry| entry.as_ptr())
        .chain(Some(std::ptr::null()))
        .collect();
    // Created before the fork, so no exit can be missed.
    let exits = signal(SignalKind::child()).ok();
    let (stdin_read, stdin_write) = pipe()?;
    let (stdout_read, stdout_write) = pipe()?;
    let (stderr_read, stderr_write) = pipe()?;
    let (report_read, report_write) = pipe()?;
    let stdio = [
        stdin_read.as_raw_fd(),
        stdout_write.as_raw_fd(),
        stderr_write.as_raw_fd(),
    ];
    // SAFETY: the child branch only runs `exec_child`, which is
    // async-signal-safe and never returns.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(last_error().into());
    }
    if pid == 0 {
        // SAFETY: this is the forked child.
        unsafe { exec_child(&exec, &argv, &env, stdio, report_write.as_raw_fd()) }
    }
    // Only the child sets its group: the core waits for the exec report
    // below, and the child creates the group before it execs. A concurrent
    // setpgid from the core can fail the child's call with EPERM on macOS.
    let slot = register(pid);
    drop((stdin_read, stdout_write, stderr_write, report_write));
    let mut tree = Tree {
        pid,
        slot,
        code: None,
        reaped: false,
        exits,
        label: spec.label,
    };
    if let Some(errno) = exec_status(&report_read) {
        // The child never became the CLI; it has no other group members.
        tree.release();
        return Err(io::Error::from_raw_os_error(errno).into());
    }
    if slot.is_none() {
        tree.release();
        return Err(io::Error::other("too many live provider processes").into());
    }
    let stdin = tokio::net::unix::pipe::Sender::from_owned_fd(stdin_write)?;
    let stdout = tokio::net::unix::pipe::Receiver::from_owned_fd(stdout_read)?;
    let stderr = tokio::net::unix::pipe::Receiver::from_owned_fd(stderr_read)?;
    Ok(Child {
        stdin: Some(Box::new(stdin) as ChildInput),
        stdout: Some(Box::new(stdout) as ChildOutput),
        stderr: Some(Box::new(stderr) as ChildOutput),
        tree,
    })
}

fn signal_group(pgid: i32, signal: i32) -> io::Result<()> {
    // SAFETY: killpg only sends a signal.
    if unsafe { libc::killpg(pgid, signal) } == 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}

/// True when a process other than `leader` that is not a zombie is in
/// group `pgid`. An error means the answer is unknown.
#[cfg(target_os = "linux")]
fn other_members(pgid: i32, leader: i32) -> io::Result<bool> {
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if pid == leader {
            continue;
        }
        // A process that left between listing and reading is not a member.
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // Fields after the command name: state, ppid, pgrp.
        let Some((_, rest)) = stat.rsplit_once(')') else {
            return Err(io::Error::other("unreadable process status"));
        };
        let mut fields = rest.split_whitespace();
        let state = fields.next().unwrap_or("");
        let group = fields.nth(1).and_then(|group| group.parse::<i32>().ok());
        if group == Some(pgid) && !matches!(state, "Z" | "X" | "x") {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(target_os = "macos")]
fn other_members(pgid: i32, leader: i32) -> io::Result<bool> {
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
        if filled < 0 {
            return Err(last_error());
        }
        let count = filled as usize / size_of::<libc::pid_t>();
        if count >= pids.len() {
            // The answer may be cut short; ask again with more room.
            pids.resize(pids.len() * 2, 0);
            continue;
        }
        for &pid in &pids[..count] {
            if pid == leader || pid == 0 {
                continue;
            }
            // SAFETY: a zeroed info structure is a valid output buffer.
            let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
            let size = size_of::<libc::proc_bsdshortinfo>() as i32;
            // SAFETY: the pointer and size describe `info`.
            let read = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDT_SHORTBSDINFO,
                    0,
                    (&raw mut info).cast(),
                    size,
                )
            };
            // A process that left between listing and reading is not a member.
            if read == size && info.pbsi_pgid == pgid as u32 && info.pbsi_status != libc::SZOMB {
                return Ok(true);
            }
        }
        return Ok(false);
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

    /// True once the leader exited and no other live member is left.
    fn gone(&mut self) -> bool {
        if hooks::cleanup_fault(self.label) {
            return false;
        }
        self.exited().is_some() && other_members(self.pid, self.pid).is_ok_and(|alive| !alive)
    }

    /// Signal the group. Returns true when a signal was delivered.
    pub async fn stop(&mut self, force: bool) -> bool {
        if self.reaped || hooks::cleanup_fault(self.label) {
            return false;
        }
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        signal_group(self.pid, signal).is_ok()
    }

    /// Wait until the group has left the system, at most `limit`.
    pub async fn wait_gone(&mut self, limit: Duration) -> bool {
        poll_until(limit, || self.gone()).await
    }

    /// Leave the panic registry and reap the leader.
    ///
    /// Without a confirmed cleanup the group is killed first, while its
    /// leader still pins the group ID.
    pub fn release(&mut self) {
        if self.reaped {
            return;
        }
        let exited = self.exited().is_some();
        if !exited {
            let _ = signal_group(self.pid, libc::SIGKILL);
        }
        if let Some(slot) = self.slot.take() {
            GROUPS[slot].store(0, Ordering::SeqCst);
        }
        self.reaped = true;
        let pid = self.pid;
        if exited {
            reap_blocking(pid);
        } else {
            let _ = std::thread::Builder::new()
                .name("reaper".to_owned())
                .spawn(move || reap_blocking(pid));
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        self.release();
    }
}
