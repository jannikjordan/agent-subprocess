//! What the forked child does before it runs the CLI, and what it reports.

use super::*;
use std::ffi::CString;
use tokio::io::AsyncReadExt;

/// Everything the forked child needs, prepared before the fork so the
/// child only makes async-signal-safe calls and never allocates.
pub(super) struct Exec {
    pub(super) detach_terminal: bool,
    pub(super) program: CString,
    pub(super) argv: Vec<*const libc::c_char>,
    pub(super) env: Vec<*const libc::c_char>,
    pub(super) cwd: CString,
    /// The child's ends: stdin, stdout and stderr.
    pub(super) stdio: [i32; 3],
    pub(super) status: i32,
    pub(super) gate: i32,
    /// The core's end of the gate, which the child closes so it sees EOF.
    pub(super) gate_writer: i32,
    /// The descriptors above stderr that were open before the fork.
    pub(super) descriptors: Vec<i32>,
    /// Also mark the whole table with `close_range` (Linux).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) close_range: bool,
    #[cfg(target_os = "linux")]
    pub(super) core: libc::pid_t,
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
    // SAFETY: as for `report_failure`.
    unsafe { report_failure(status, FAILED) }
}

/// Report `errno` with `tag` on the status pipe and end the forked child.
///
/// # Safety
/// Async-signal-safe; for the forked child.
unsafe fn report_failure(status: i32, tag: u8) -> ! {
    let code = io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO);
    let [a, b, c, d] = code.to_ne_bytes();
    // SAFETY: async-signal-safe calls.
    unsafe {
        child_write(status, &[tag, a, b, c, d]);
        libc::_exit(127)
    }
}

/// Mark every descriptor above stderr close-on-exec.
///
/// # Safety
/// Async-signal-safe; for the forked child.
unsafe fn close_inherited(exec: &Exec) {
    // SAFETY: close_range and fcntl only touch the descriptor table.
    unsafe {
        #[cfg(target_os = "linux")]
        if exec.close_range
            && libc::syscall(
                libc::SYS_close_range,
                3 as libc::c_uint,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) != 0
        {
            report_failure(exec.status, UNMARKED);
        }
        for &descriptor in &exec.descriptors {
            // A listed descriptor that was closed since fails with EBADF
            // and can no longer be inherited.
            if libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) == -1
                && io::Error::last_os_error().raw_os_error() != Some(libc::EBADF)
            {
                report_failure(exec.status, UNMARKED);
            }
        }
    }
}

/// Set up the forked child, wait for the gate and exec the provider CLI.
///
/// # Safety
/// Only for the forked child of a multithreaded process: every call here is
/// async-signal-safe and nothing allocates.
pub(super) unsafe fn exec_child(exec: &Exec) -> ! {
    // SAFETY: async-signal-safe calls on prepared, NUL-terminated data.
    unsafe {
        libc::close(exec.gate_writer);
        let group = if exec.detach_terminal {
            libc::setsid()
        } else {
            libc::setpgid(0, 0)
        };
        if group < 0 {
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
pub(super) enum Status {
    Ready,
    /// The pipe closed: after `Ready`, the exec succeeded.
    Closed,
    Failed(i32),
    /// A descriptor could not be kept from the CLI.
    Unmarked,
}

/// Read the next start-up report without blocking the runtime.
pub(super) async fn read_status(status: &mut Receiver) -> Status {
    let mut tag = [0u8; 1];
    match status.read(&mut tag).await {
        Ok(0) => Status::Closed,
        Ok(_) if tag[0] == READY => Status::Ready,
        Ok(_) => {
            let mut code = [0u8; 4];
            let code = match status.read_exact(&mut code).await {
                Ok(_) => i32::from_ne_bytes(code),
                Err(_) => libc::EIO,
            };
            if tag[0] == UNMARKED {
                Status::Unmarked
            } else {
                Status::Failed(code)
            }
        }
        Err(error) => Status::Failed(error.raw_os_error().unwrap_or(libc::EIO)),
    }
}

/// Reap `pid` and leave the registry in one step under its lock, so a
/// spawn can never register a reused PID before the old entry is gone.
pub(super) fn reap_blocking(pid: i32) {
    loop {
        let mut held = held();
        let mut status = 0;
        // SAFETY: checks our own child without blocking.
        let reaped = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if reaped == pid || (reaped < 0 && last_error().kind() != io::ErrorKind::Interrupted) {
            held.retain(|&held| held != pid);
            return;
        }
        drop(held);
        std::thread::sleep(super::POLL);
    }
}
