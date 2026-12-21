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
//! child exits without running the CLI. The core waits for both reports
//! asynchronously, so cancellation and the deadline interrupt start-up; a
//! child that never passed the gate is killed and reaped directly.
//!
//! The descriptors to mark are listed before the fork: `/proc/self/fd` on
//! Linux, `proc_pidinfo` on macOS. Linux also applies
//! `close_range(CLOSE_RANGE_CLOEXEC)` in the child, which covers the whole
//! table at exec time. Without a complete list (and, on Linux, without
//! `close_range`) the spawn fails closed with `provider_error`.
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
//!   The group is empty when a scan of `/proc` shows only zombies without a
//!   live thread besides the leader. A process that left the system during
//!   the scan is gone. Command names are read as bytes, so no process name
//!   can break a scan.
//! - macOS: a dying member may still finish a fork, so a scan has to list
//!   the leader and nothing else, zombies included. A process forked after
//!   the listing needs a parent that was listed.
//!
//! A scan that cannot read the process table, or that does not list the
//! leader, confirms nothing. The core checks once that it can see its own
//! group before it starts any provider.

use super::{Child, ChildInput, ChildOutput, Spec, StdioMode, poll_until};
use crate::failure::Failure;
use crate::hooks;
use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe::Receiver;
use tokio::signal::unix::{Signal, SignalKind, signal};

/// Live provider groups, read lock-free by the panic hook. A slot is 0 when
/// free, [`RESERVED`] while a spawn is starting, or the group ID.
static GROUPS: [AtomicI32; 256] = [const { AtomicI32::new(0) }; 256];
const RESERVED: i32 = -1;
/// Set by the panic hook before it claims the registry.
static PANICKING: AtomicBool = AtomicBool::new(false);
/// Every child the core forked and has not reaped yet. A spawn holds the
/// lock across its fork, so the stray check never mistakes a new leader for
/// an orphan.
static HELD: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());
/// True when the core is a child subreaper and can list its children
/// (Linux), so descendants that left their group are still observed.
#[cfg(target_os = "linux")]
static ADOPTS_ORPHANS: AtomicBool = AtomicBool::new(false);
static CALLER_GROUP: OnceLock<libc::pid_t> = OnceLock::new();

fn held() -> std::sync::MutexGuard<'static, Vec<i32>> {
    HELD.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Child status messages on the status pipe. A failure tag is followed by
/// the errno.
const READY: u8 = b'R';
const FAILED: u8 = b'E';
/// An inherited descriptor could not be marked close-on-exec.
const UNMARKED: u8 = b'D';

/// Reserve a registry slot before a spawn starts.
fn reserve() -> Option<usize> {
    GROUPS.iter().position(|slot| {
        slot.compare_exchange(0, RESERVED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    })
}

/// Make the core the leader of its own process group and, on Linux, a
/// child subreaper.
///
/// The core then never shares a group with its host, and signals the host
/// sends to its own group do not depend on the core's descendants. A core
/// that already leads a session cannot change groups, which is harmless.
///
/// As a subreaper the core inherits every orphaned descendant, also one
/// that started its own session, so cleanup can wait for it without seeing
/// it in `/proc`. That needs the per-thread `children` list in `/proc`;
/// without it, or if the call fails, cleanup relies on the group scan.
pub fn lead_own_group() {
    // SAFETY: setpgid on the calling process has no memory effects.
    unsafe {
        let _ = CALLER_GROUP.set(libc::getpgid(libc::getppid()));
        libc::setpgid(0, 0);
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: prctl with an integer flag changes only this process.
        let adopted = unsafe {
            libc::prctl(
                libc::PR_SET_CHILD_SUBREAPER,
                1 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        } == 0;
        if adopted && own_children().is_ok() {
            ADOPTS_ORPHANS.store(true, Ordering::SeqCst);
        }
    }
}

/// The core's children, from the `children` list of each of its threads.
/// Its own `/proc` entry stays readable under `hidepid`.
#[cfg(target_os = "linux")]
fn own_children() -> io::Result<Vec<i32>> {
    // Without the calling thread's list the kernel keeps no child lists,
    // and an empty result would be wrong.
    if !is_own_thread_listed() {
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    }
    let mut found = Vec::new();
    for task in std::fs::read_dir("/proc/self/task")? {
        let text = match std::fs::read_to_string(task?.path().join("children")) {
            Ok(text) => text,
            // The thread ended since the listing.
            Err(error) if vanished(&error) => continue,
            Err(error) => return Err(error),
        };
        for pid in text.split_ascii_whitespace() {
            found.push(
                pid.parse()
                    .map_err(|_| io::Error::other("unreadable child list"))?,
            );
        }
    }
    Ok(found)
}

/// True when the calling thread's `children` list exists.
#[cfg(target_os = "linux")]
fn is_own_thread_listed() -> bool {
    // SAFETY: gettid has no preconditions.
    let thread = unsafe { libc::gettid() };
    std::path::Path::new(&format!("/proc/self/task/{thread}/children")).exists()
}

#[cfg(target_os = "linux")]
pub(super) fn orphan_adoption_available() -> bool {
    ADOPTS_ORPHANS.load(Ordering::SeqCst)
}

/// One pass over the descendants the core adopted as child subreaper.
/// True once the core has no child left at all.
///
/// Runs at the operation boundary, after every provider tree of the
/// operation was confirmed and released. Every remaining child then
/// descends from one of those trees, so the core owns it. The pass reaps
/// whatever exited, until `waitid` reports no child (`ECHILD`) or only
/// living ones; the living ones, taken from the child list, are killed
/// with any process group they lead, and a later pass reaps them. An
/// orphan adopted while a pass runs is caught by the next `waitid`.
#[cfg(target_os = "linux")]
pub fn orphans_gone() -> bool {
    if !ADOPTS_ORPHANS.load(Ordering::SeqCst) {
        return true;
    }
    // Holding the registry keeps any spawn out while the core reaps.
    let held = held();
    if !held.is_empty() {
        // A reaper thread still owns a leader.
        return false;
    }
    // Bound a pass even if new zombies arrive while it reaps.
    for _ in 0..64 {
        // SAFETY: a zeroed siginfo_t is a valid output buffer.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: reaps any exited child of the core; no tree holds one.
        let found =
            unsafe { libc::waitid(libc::P_ALL, 0, &mut info, libc::WEXITED | libc::WNOHANG) };
        if found != 0 {
            return last_error().raw_os_error() == Some(libc::ECHILD);
        }
        // SAFETY: waitid filled the SIGCHLD fields when it found a child.
        if unsafe { info.si_pid() } == 0 {
            break;
        }
    }
    if let Ok(children) = own_children() {
        for pid in children {
            // Confirm these are still direct children without reaping. The
            // held registry excludes other reapers until signalling is done.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: pid is from our child list and info is writable.
            if unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            } != 0
            {
                continue;
            }
            // SAFETY: the confirmed child's PID and its group, if it leads
            // one, are pinned by our reaping guard.
            unsafe {
                if libc::getpgid(pid) == pid {
                    libc::killpg(pid, libc::SIGKILL);
                }
                if signal_adopted_pidfd(pid).is_err() {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
    false
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    static PIDFD_DENIAL: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

#[cfg(target_os = "linux")]
fn signal_adopted_pidfd(pid: i32) -> io::Result<()> {
    #[cfg(test)]
    if PIDFD_DENIAL.with(|denial| denial.get() == 1) {
        PIDFD_DENIAL.with(|denial| denial.set(0));
        return Err(io::Error::from_raw_os_error(libc::ENOSYS));
    }
    #[cfg(test)]
    let descriptor = if PIDFD_DENIAL.with(|denial| denial.get() == 2) {
        // Exercise the send failure even on kernels without pidfd_open.
        OwnedFd::from(std::fs::File::open("/dev/null")?)
    } else {
        open_pidfd(pid)?
    };
    #[cfg(not(test))]
    let descriptor = open_pidfd(pid)?;
    #[cfg(test)]
    if PIDFD_DENIAL.with(|denial| denial.get() == 2) {
        PIDFD_DENIAL.with(|denial| denial.set(0));
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    // SAFETY: the descriptor is live and a null siginfo means a plain signal.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            descriptor.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}

#[cfg(target_os = "linux")]
fn open_pidfd(pid: i32) -> io::Result<OwnedFd> {
    // SAFETY: pidfd_open takes a numeric PID and flags.
    let descriptor = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
    if descriptor < 0 {
        return Err(last_error());
    }
    // SAFETY: a successful pidfd_open returns a newly owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor as i32) })
}

#[cfg(not(target_os = "linux"))]
pub fn orphans_gone() -> bool {
    true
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
    #[cfg(target_os = "macos")]
    descendants: Option<darwin_descendants::Descendants>,
    #[cfg(target_os = "macos")]
    pipe_observation_failed: Option<bool>,
    terminal: Option<controlling_terminal::Console>,
    /// The leader's PID, which is also the group ID.
    pid: i32,
    /// The registry slot: reserved until the group is registered.
    slot: Option<usize>,
    /// The child's start-up reports, until the exec report arrived.
    status: Option<Receiver>,
    /// The core's end of the exec gate, until it opens.
    gate: Option<OwnedFd>,
    /// True once the gate may have opened: the group exists and the CLI
    /// may run, so only a confirmed group cleanup ends the tree.
    gated: bool,
    /// The debug-only hold before opening this invocation's exec gate.
    gate_delay: Option<Duration>,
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

struct ExecArguments {
    argv: Vec<CString>,
    env: Vec<CString>,
}

impl ExecArguments {
    fn encode(spec: &Spec) -> io::Result<Self> {
        let argv = spec
            .argv
            .iter()
            .map(|argument| nul_free(argument))
            .collect::<io::Result<_>>()?;
        let env = spec
            .env
            .iter()
            .map(|(key, value)| {
                nul_free(OsStr::from_bytes(
                    &[key.as_bytes(), b"=", value.as_bytes()].concat(),
                ))
            })
            .collect::<io::Result<_>>()?;
        Ok(Self { argv, env })
    }

    fn check_size(&self, arg_max: usize) -> Result<(), Failure> {
        const HEADROOM: usize = 4 * 1024;
        const POINTER: usize = size_of::<*const libc::c_char>();
        #[cfg(target_os = "linux")]
        let string_max = 32 * launch_limit(libc::_SC_PAGESIZE)?;
        // The extra space covers OS-supplied data. Both pointer arrays end
        // in a null pointer in addition to the NUL on each string.
        let mut remaining = arg_max
            .checked_sub(HEADROOM + 2 * POINTER)
            .ok_or_else(super::argument_size_failure)?;
        for value in self.argv.iter().chain(&self.env) {
            let bytes = value.as_bytes_with_nul().len();
            #[cfg(target_os = "linux")]
            if bytes > string_max {
                return Err(super::argument_size_failure());
            }
            remaining = remaining
                .checked_sub(bytes + POINTER)
                .ok_or_else(super::argument_size_failure)?;
        }
        Ok(())
    }
}

fn launch_limit(name: libc::c_int) -> Result<usize, Failure> {
    // SAFETY: the selector is constant and sysconf takes no pointers.
    let value = unsafe { libc::sysconf(name) };
    usize::try_from(value)
        .ok()
        .filter(|&value| value > 0)
        .ok_or_else(launch_limit_failure)
}

fn launch_limit_failure() -> Failure {
    Failure::new(
        "provider_error",
        "The core could not read a host launch limit.",
    )
}

#[cfg(any(test, target_os = "linux"))]
fn linux_argument_limit(stack: u128) -> usize {
    // Linux execve uses a fixed 128 KiB floor even on hosts with larger pages.
    // Its separate per-string limit is 32 native pages.
    (stack / 4).clamp(128 * 1024, 6 * 1024 * 1024) as usize
}

pub(crate) fn argument_limit() -> Result<usize, Failure> {
    #[cfg(target_os = "linux")]
    {
        let mut stack = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        // SAFETY: getrlimit initializes the structure when it succeeds.
        if unsafe { libc::getrlimit(libc::RLIMIT_STACK, stack.as_mut_ptr()) } != 0 {
            return Err(launch_limit_failure());
        }
        // SAFETY: the successful call initialized both fields.
        Ok(linux_argument_limit(u128::from(
            unsafe { stack.assume_init() }.rlim_cur,
        )))
    }
    #[cfg(not(target_os = "linux"))]
    launch_limit(libc::_SC_ARG_MAX)
}

pub(super) fn check_argument_size(spec: &Spec) -> crate::failure::Result<()> {
    let arg_max = argument_limit()?;
    Ok(ExecArguments::encode(spec)?.check_size(arg_max)?)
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

/// True when a process vanished while it was being read.
#[cfg(target_os = "linux")]
fn vanished(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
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

/// Everything the forked child needs, prepared before the fork so the
/// child only makes async-signal-safe calls and never allocates.
struct Exec {
    detach_terminal: bool,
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
    /// The descriptors above stderr that were open before the fork.
    descriptors: Vec<i32>,
    /// Also mark the whole table with `close_range` (Linux).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    close_range: bool,
    #[cfg(target_os = "linux")]
    core: libc::pid_t,
    #[cfg(target_os = "linux")]
    executable: Option<libc::c_int>,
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
unsafe fn exec_child(exec: &Exec) -> ! {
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
        #[cfg(target_os = "linux")]
        if let Some(fd) = exec.executable {
            // execveat with AT_EMPTY_PATH binds exec to the admitted file even
            // if the selected path is replaced after the gate opens.
            libc::syscall(
                libc::SYS_execveat,
                fd,
                c"".as_ptr(),
                exec.argv.as_ptr(),
                exec.env.as_ptr(),
                libc::AT_EMPTY_PATH,
            );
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
    /// A descriptor could not be kept from the CLI.
    Unmarked,
}

/// Read the next start-up report without blocking the runtime.
async fn read_status(status: &mut Receiver) -> Status {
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
fn reap_blocking(pid: i32) {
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

/// A reserved registry slot, freed unless the spawn commits it.
struct Reservation(Option<usize>);

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(slot) = self.0 {
            let _ = GROUPS[slot].compare_exchange(RESERVED, 0, Ordering::SeqCst, Ordering::SeqCst);
        }
    }
}

/// True when a group scan, taken after a confirmed exit of the leader,
/// shows no other member that counts.
///
/// The leader itself need not appear: `waitid` already proved its exit,
/// and under `hidepid` a non-dumpable leader stays hidden even as a
/// zombie. On Linux an exited zombie member does not count; macOS cannot
/// tell, so every listed member counts there.
fn only_leader_left(found: &[(i32, bool)], leader: i32) -> bool {
    found
        .iter()
        .all(|&(pid, live)| pid == leader || (cfg!(target_os = "linux") && !live))
}

/// True once the core has shown it can list the members of its own group.
/// On Linux `/proc` must also be the core's own PID namespace: a scan of
/// another namespace's table would confirm nothing.
fn processes_visible() -> bool {
    #[cfg(test)]
    if let Some(scan) = SCAN_OVERRIDE.take() {
        return sees_itself(scan);
    }
    static VISIBLE: OnceLock<bool> = OnceLock::new();
    *VISIBLE.get_or_init(|| sees_itself(members))
}

/// A scan's members of one group, each with whether it may still run.
type Members = io::Result<Vec<(i32, bool)>>;

#[cfg(test)]
type ScanOverride = Option<Box<dyn FnOnce(i32) -> Members>>;

#[cfg(test)]
thread_local! {
    /// The scan the next `processes_visible` call on this test thread runs
    /// instead of `members`, uncached, so a test can drive a failed scan
    /// through the real verdict to the spawn guard.
    static SCAN_OVERRIDE: std::cell::Cell<ScanOverride> = const { std::cell::Cell::new(None) };
}

/// True when `scan` of the core's own group succeeded and found the core.
/// A scan that failed, for example on a stat line it could not parse or a
/// refused group lookup, proves nothing.
fn sees_itself(scan: impl FnOnce(i32) -> Members) -> bool {
    // SAFETY: getpgrp and getpid have no preconditions.
    let (group, own) = unsafe { (libc::getpgrp(), libc::getpid()) };
    own_proc_namespace(own)
        && scan(group).is_ok_and(|found| found.iter().any(|(pid, _)| *pid == own))
}

/// True when `/proc` belongs to the core's own PID namespace.
///
/// `/proc/self` must name the core's PID. That alone can pass by chance
/// with the procfs of an ancestor namespace, so the `NStgid` line of
/// `/proc/self/status` must also list exactly one PID, the core's own:
/// its leftmost entry is the PID in the namespace of the process that
/// mounted this procfs, followed by one entry per nested namespace down to
/// the core's (proc_pid_status(5), Linux 4.1 and later,
/// <https://man7.org/linux/man-pages/man5/proc_pid_status.5.html>).
/// Older kernels have no such line; there the `/proc/self` check stands
/// alone.
#[cfg(target_os = "linux")]
fn own_proc_namespace(own: i32) -> bool {
    std::fs::read_link("/proc/self")
        .is_ok_and(|target| target.to_str() == Some(own.to_string().as_str()))
        && std::fs::read_to_string("/proc/self/status")
            .is_ok_and(|status| status_in_own_namespace(&status, own))
}

/// True unless the `NStgid` line of a status file shows that the procfs
/// that produced it belongs to another PID namespace than `own`'s.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn status_in_own_namespace(status: &str, own: i32) -> bool {
    let Some(line) = status.lines().find_map(|line| line.strip_prefix("NStgid:")) else {
        return true;
    };
    let ids: Vec<&str> = line.split_whitespace().collect();
    ids.len() == 1 && ids[0].parse() == Ok(own)
}

#[cfg(not(target_os = "linux"))]
fn own_proc_namespace(_own: i32) -> bool {
    true
}

/// Attach to the caller's controlling terminal independently of the SDK pipes.
mod controlling_terminal {
    use std::fs::File;
    use std::fs::OpenOptions;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    pub(super) struct Console {
        file: File,
        foreground: libc::pid_t,
        settings: libc::termios,
        child: Option<libc::pid_t>,
    }

    impl Console {
        pub(super) fn open(foreground: libc::pid_t) -> io::Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
                .open("/dev/tty")?;
            let fd = file.as_raw_fd();
            // SAFETY: this reads the foreground group without changing the terminal.
            if foreground <= 0 || unsafe { libc::tcgetpgrp(fd) } != foreground {
                return Err(io::ErrorKind::Unsupported.into());
            }
            let mut settings = std::mem::MaybeUninit::uninit();
            // SAFETY: tcgetattr initializes the output on success.
            let settings = unsafe {
                if libc::tcgetattr(fd, settings.as_mut_ptr()) != 0 {
                    return Err(io::Error::last_os_error());
                }
                settings.assume_init()
            };
            Ok(Self {
                file,
                foreground,
                settings,
                child: None,
            })
        }

        pub(super) fn fd(&self) -> libc::c_int {
            self.file.as_raw_fd()
        }

        pub(super) fn foreground(&mut self, child: libc::pid_t) -> io::Result<()> {
            let fd = self.fd();
            if with_sigttou_blocked(|| {
                // SAFETY: the owner keeps the terminal open for both syscalls.
                unsafe { libc::tcgetpgrp(fd) == self.foreground && libc::tcsetpgrp(fd, child) == 0 }
            }) {
                self.child = Some(child);
                Ok(())
            } else {
                Err(io::ErrorKind::Unsupported.into())
            }
        }
    }

    impl Console {
        pub(super) fn restore(&mut self) -> io::Result<()> {
            let Some(child) = self.child.take() else {
                return Ok(());
            };
            let fd = self.fd();
            let mut outcome = Err(io::ErrorKind::Unsupported.into());
            with_sigttou_blocked(|| {
                // SAFETY: the owned descriptor refers to the original terminal.
                let current = unsafe { libc::tcgetpgrp(fd) };
                if current != child && current != self.foreground {
                    return false;
                }
                // Restore both parts even when one fails.
                let modes = retry(|| unsafe { libc::tcsetattr(fd, libc::TCSANOW, &self.settings) });
                let group = retry(|| unsafe { libc::tcsetpgrp(fd, self.foreground) });
                outcome = modes.and(group);
                true
            });
            outcome
        }
    }

    fn retry(mut call: impl FnMut() -> libc::c_int) -> io::Result<()> {
        loop {
            if call() == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    fn with_sigttou_blocked(operation: impl FnOnce() -> bool) -> bool {
        // SAFETY: sigemptyset and pthread_sigmask initialize their outputs.
        unsafe {
            let mut mask = std::mem::zeroed();
            let mut old = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGTTOU);
            if libc::pthread_sigmask(libc::SIG_BLOCK, &mask, &mut old) != 0 {
                return false;
            }
            let result = operation();
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
            result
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

type ExecCheck<'a> = std::pin::Pin<
    Box<dyn std::future::Future<
        Output = crate::failure::Result<Option<crate::providers::claude_session::app_tools::ExecPermit>>,
    > + Send + 'a>,
>;

pub fn spawn(spec: &Spec, mode: StdioMode) -> crate::failure::Result<Child> {
    spawn_impl(spec, mode, None)
}

#[cfg(target_os = "linux")]
pub(super) fn spawn_bound(
    spec: &Spec,
    mode: StdioMode,
    executable: &std::fs::File,
) -> crate::failure::Result<Child> {
    spawn_impl(spec, mode, Some(executable.as_raw_fd()))
}

fn spawn_impl(
    spec: &Spec,
    mode: StdioMode,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] executable: Option<libc::c_int>,
) -> crate::failure::Result<Child> {
    let terminal = if mode == StdioMode::Terminal {
        Some(auth_console().map_err(|_| {
            Failure::new(
                "unsupported_setting",
                "A foreground terminal with supported containment is unavailable.",
            )
        })?)
    } else {
        None
    };
    let null = if matches!(mode, StdioMode::Null | StdioMode::GuiAuth) {
        Some(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/null")?,
        )
    } else {
        None
    };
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
    let (stdin, stdout, stderr, child_pipes, stdio) = if let Some(fd) = terminal_fd {
        (None, None, None, None, [fd; 3])
    } else {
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
        (
            Some(Box::new(stdin) as ChildInput),
            Some(Box::new(stdout) as ChildOutput),
            Some(Box::new(stderr) as ChildOutput),
            Some((stdin_read, stdout_write, stderr_write)),
            stdio,
        )
    };
    let (status_read, status_write) = pipe()?;
    let (gate_read, gate_write) = pipe()?;
    let status = Receiver::from_owned_fd(status_read)?;
    let close_range = close_range_marks();
    let descriptors = match open_descriptors() {
        Ok(descriptors) => descriptors,
        Err(_) if close_range => Vec::new(),
        Err(_) => {
            return Err(Failure::new(
                "provider_error",
                "The core cannot list its open descriptors on this host.",
            )
            .into());
        }
    };
    let exec = Exec {
        detach_terminal: mode == StdioMode::GuiAuth,
        program: nul_free(program)?,
        argv: arguments
            .argv
            .iter()
            .map(|argument| argument.as_ptr())
            .chain(Some(std::ptr::null()))
            .collect(),
        env: arguments
            .env
            .iter()
            .map(|entry| entry.as_ptr())
            .chain(Some(std::ptr::null()))
            .collect(),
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
        #[cfg(target_os = "linux")]
        executable,
    };
    let mut held = held();
    // SAFETY: the child branch only runs `exec_child`, which is
    // async-signal-safe and never returns.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(last_error().into());
    }
    if pid == 0 {
        // SAFETY: this is the forked child.
        unsafe { exec_child(&exec) }
    }
    held.push(pid);
    drop(held);
    drop((child_pipes, status_write, gate_read));
    // The tree owns the reserved slot from here on.
    std::mem::forget(reservation);
    Ok(Child {
        stdin,
        stdout,
        stderr,
        tree: Tree {
            #[cfg(target_os = "macos")]
            descendants: matches!(
                mode,
                StdioMode::Terminal | StdioMode::GuiAuth | StdioMode::ObservedPipes
            )
            .then(darwin_descendants::Descendants::default),
            #[cfg(target_os = "macos")]
            pipe_observation_failed: (mode == StdioMode::ObservedPipes).then_some(false),
            terminal,
            pid,
            slot: Some(slot),
            status: Some(status),
            gate: Some(gate_write),
            gated: false,
            gate_delay: hooks::gate_delay(spec.label, &spec.argv),
            code: None,
            reaped: false,
            exits,
            label: spec.label,
        },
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

/// The fields of a `/proc/<pid>/stat` line that the scan reads.
#[derive(Debug, PartialEq, Eq)]
struct Stat {
    state: u8,
    group: i32,
    threads: u32,
}

impl Stat {
    /// Parse a stat line. The command name may hold any bytes, `)` and
    /// invalid UTF-8 included, so the fields are read after the last `)`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn parse(stat: &[u8]) -> Option<Self> {
        let name_end = stat.iter().rposition(|&byte| byte == b')')?;
        let fields: Vec<&[u8]> = stat[name_end + 1..]
            .split(u8::is_ascii_whitespace)
            .filter(|field| !field.is_empty())
            .collect();
        let number = |index: usize| std::str::from_utf8(fields.get(index)?).ok()?.parse().ok();
        Some(Self {
            // Fields 3, 5 and 20 of proc(5), counted from 1.
            state: *fields.first()?.first()?,
            group: number(2)?,
            threads: u32::try_from(number(17)?).ok()?,
        })
    }

    /// True when the process has exited completely. A zombie leader can
    /// still have live threads, for example one stuck in kernel I/O; the
    /// thread count includes the exited leader until it is reaped.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn exited(&self) -> bool {
        matches!(self.state, b'Z' | b'X' | b'x') && self.threads <= 1
    }
}

/// The members of group `pgid`, each with whether it may still run.
#[cfg(target_os = "linux")]
fn members(pgid: i32) -> io::Result<Vec<(i32, bool)>> {
    members_in(std::path::Path::new("/proc"), pgid, group_of, child_exited)
}

/// True when `pid` is a child of the core that has exited and waits to be
/// reaped. Needs no `/proc` access and reaps nothing: the orphan drain or
/// the tree reaps it later. False for a process that is not the core's
/// child, since the core cannot tell then.
#[cfg(target_os = "linux")]
fn child_exited(pid: i32) -> bool {
    // SAFETY: a zeroed siginfo_t is a valid output buffer.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: waits on one PID without reaping it.
    let found = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // SAFETY: waitid filled the structure.
    found == 0 && unsafe { info.si_pid() } == pid
}

/// The process group of `pid`, or `None` once the process is gone. Needs
/// no `/proc` access.
#[cfg(target_os = "linux")]
fn group_of(pid: i32) -> io::Result<Option<i32>> {
    // SAFETY: getpgid only reads the process table.
    let group = unsafe { libc::getpgid(pid) };
    if group >= 0 {
        Ok(Some(group))
    } else if last_error().raw_os_error() == Some(libc::ESRCH) {
        Ok(None)
    } else {
        Err(last_error())
    }
}

/// The members of group `pgid` in the process table at `root`.
///
/// A process that leaves the system during the scan is skipped. When its
/// status may not be read, for example under `hidepid` or for a
/// non-dumpable process, `group` decides membership: an unrelated process
/// is skipped whoever owns it. A member whose state cannot be read counts
/// as live unless `exited` shows it is a child of the core that has
/// exited, such as an orphan the core adopted as child subreaper; the
/// orphan drain reaps it after the scan. Any other failure to read the
/// table is an error.
#[cfg(target_os = "linux")]
fn members_in(
    root: &std::path::Path,
    pgid: i32,
    group: impl Fn(i32) -> io::Result<Option<i32>>,
    exited: impl Fn(i32) -> bool,
) -> io::Result<Vec<(i32, bool)>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let stat = match std::fs::read(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(error) if vanished(&error) => continue,
            Err(error) if matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM)) => {
                if group(pid)? == Some(pgid) {
                    found.push((pid, !exited(pid)));
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        let stat =
            Stat::parse(&stat).ok_or_else(|| io::Error::other("unreadable process status"))?;
        if stat.group == pgid {
            found.push((pid, !stat.exited()));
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

#[cfg(target_os = "macos")]
mod darwin_descendants {
    use super::{io, last_error};
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Clone, Copy, Eq, PartialEq)]
    struct Birth(u64, u64);

    fn info(pid: i32) -> io::Result<Option<(Birth, i32, i32)>> {
        let mut data = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = size_of::<libc::proc_bsdinfo>() as i32;
        // SAFETY: proc_pidinfo writes at most size bytes to the supplied buffer.
        let filled = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                data.as_mut_ptr().cast(),
                size,
            )
        };
        if filled == size {
            // SAFETY: libproc returned one complete proc_bsdinfo record.
            let data = unsafe { data.assume_init() };
            return Ok(Some((
                Birth(data.pbi_start_tvsec, data.pbi_start_tvusec),
                data.pbi_ppid as i32,
                data.pbi_pgid as i32,
            )));
        }
        let error = last_error();
        if filled == 0 && error.raw_os_error() == Some(libc::ESRCH) {
            Ok(None)
        } else {
            Err(error)
        }
    }

    fn children(pid: i32) -> io::Result<Vec<i32>> {
        let mut pids = vec![0i32; 32];
        loop {
            let capacity = i32::try_from(pids.len() * size_of::<i32>())
                .map_err(|_| io::Error::other("too many descendants"))?;
            // SAFETY: the PID buffer covers capacity bytes. Reset this thread's
            // errno because libproc also returns zero for an empty list.
            let filled = unsafe {
                *libc::__error() = 0;
                libc::proc_listchildpids(pid, pids.as_mut_ptr().cast(), capacity)
            };
            if filled <= 0 {
                let error = last_error();
                return match error.raw_os_error() {
                    Some(0 | libc::ESRCH) if filled == 0 => Ok(Vec::new()),
                    _ => Err(error),
                };
            }
            // Unlike proc_listpids, proc_listchildpids returns a PID count.
            if filled as usize >= pids.len() {
                pids.resize(pids.len() * 2, 0);
                continue;
            }
            pids.truncate(filled as usize);
            return Ok(pids);
        }
    }

    fn require_group(required: Option<i32>, actual: i32) -> io::Result<()> {
        if required.is_some_and(|group| group != actual) {
            return Err(io::Error::other(
                "a provider descendant left its process group",
            ));
        }
        Ok(())
    }

    /// Retain the birth identity after a known child changes group or is reparented.
    #[derive(Default)]
    pub(super) struct Descendants(BTreeMap<i32, Birth>);

    impl Descendants {
        #[cfg(test)]
        pub(super) fn observe(&mut self, leader: Option<i32>) -> io::Result<()> {
            self.observe_until(leader, None, None)
        }

        pub(super) fn observe_until(
            &mut self,
            leader: Option<i32>,
            deadline: Option<tokio::time::Instant>,
            required_group: Option<i32>,
        ) -> io::Result<()> {
            let mut work: Vec<_> = leader.into_iter().map(|pid| (pid, None)).collect();
            work.extend(self.0.iter().map(|(&pid, &birth)| (pid, Some(birth))));
            let mut walked = BTreeSet::new();
            while let Some((parent, expected)) = work.pop() {
                if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                if let Some(birth) = expected {
                    match info(parent)? {
                        Some((current, _, group)) if current == birth => {
                            require_group(required_group, group)?;
                        }
                        _ => {
                            if self.0.get(&parent) == Some(&birth) {
                                self.0.remove(&parent);
                            }
                            continue;
                        }
                    }
                }
                if !walked.insert(parent) {
                    continue;
                }
                for pid in children(parent)? {
                    if pid <= 1 || Some(pid) == leader {
                        continue;
                    }
                    if let Some((birth, ppid, group)) = info(pid)?
                        && ppid == parent
                        && (expected.is_none()
                            || info(parent)?.map(|(birth, _, _)| birth) == expected)
                    {
                        require_group(required_group, group)?;
                        self.0.insert(pid, birth);
                        work.push((pid, Some(birth)));
                    }
                }
            }
            Ok(())
        }

        pub(super) fn is_empty(&self) -> bool {
            self.0.is_empty()
        }
    }

    #[cfg(test)]
    #[test]
    fn observes_and_settles_a_live_darwin_descendant() {
        use std::os::unix::process::CommandExt;
        use std::process::{Child, Command};
        use std::time::{Duration, Instant};

        struct Leader(Child);
        impl Drop for Leader {
            fn drop(&mut self) {
                if self.0.try_wait().is_ok_and(|status| status.is_none()) {
                    let _ = super::signal_group(self.0.id() as i32, libc::SIGKILL);
                    let _ = self.0.wait();
                }
            }
        }

        let mut leader = Leader(
            Command::new("/bin/sh")
                .args(["-c", "/bin/sleep 0.4 & wait"])
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let pid = leader.0.id() as i32;
        let mut descendants = Descendants::default();
        let limit = Instant::now() + Duration::from_secs(3);
        loop {
            descendants.observe(Some(pid)).unwrap();
            if !descendants.is_empty() {
                break;
            }
            assert!(
                Instant::now() < limit,
                "the running helper was not observed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let limit = Instant::now() + Duration::from_secs(3);
        loop {
            descendants.observe(Some(pid)).unwrap();
            if descendants.is_empty() {
                break;
            }
            assert!(
                Instant::now() < limit,
                "the observed helper survived cleanup"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = leader.0.wait().unwrap();
    }

    #[cfg(test)]
    #[test]
    fn a_reused_descendant_pid_is_removed_without_signalling_the_stand_in() {
        use std::process::Command;

        let mut stand_in = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = stand_in.id() as i32;
        let (birth, _, _) = info(pid).unwrap().unwrap();
        let previous_birth = Birth(birth.0, birth.1 ^ 1);
        let mut descendants = Descendants(BTreeMap::from([(pid, previous_birth)]));
        let observed = descendants.observe(None);
        let alive = stand_in.try_wait().is_ok_and(|status| status.is_none());
        let _ = stand_in.kill();
        let _ = stand_in.wait();
        observed.unwrap();
        assert!(descendants.is_empty());
        assert!(alive);
    }
}

impl Tree {
    #[cfg(target_os = "linux")]
    pub(super) fn leader_pid(&self) -> u32 {
        self.pid as u32
    }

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
            // macOS reports the full exit() argument; waitpid and Linux keep
            // only its low byte.
            self.code = Some(if info.si_code == libc::CLD_EXITED {
                status & 0xff
            } else {
                -status
            });
        }
        self.code
    }

    #[cfg(target_os = "macos")]
    pub(super) fn observe_descendants(&mut self) -> io::Result<()> {
        let group = self.pipe_observation_failed.map(|_| self.pid);
        let result = self.descendants.as_mut().map_or(Ok(()), |descendants| {
            descendants.observe_until(Some(self.pid), None, group)
        });
        if let Some(failed) = &mut self.pipe_observation_failed {
            *failed |= result.is_err();
        }
        result
    }

    /// Wait for the leader's exit code without reaping it. Cancel safe.
    pub async fn wait(&mut self) -> i32 {
        loop {
            #[cfg(target_os = "macos")]
            let interval = if self.descendants.is_some() {
                let _ = self.observe_descendants();
                super::POLL
            } else {
                Duration::from_millis(100)
            };
            #[cfg(not(target_os = "macos"))]
            let interval = Duration::from_millis(100);
            if let Some(code) = self.exited() {
                return code;
            }
            match &mut self.exits {
                // SIGCHLD only wakes the check early; the timeout covers a
                // missed or coalesced signal.
                Some(exits) => {
                    let woken = tokio::time::timeout(interval, exits.recv()).await;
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
        #[cfg(target_os = "macos")]
        if self.pipe_observation_failed.is_some() {
            let _ = self.observe_descendants();
        }
        if hooks::cleanup_fault(self.label) || self.exited().is_none() {
            return false;
        }
        if !self.gated {
            // The child never ran the CLI, so it has no other member.
            return true;
        }
        #[cfg(target_os = "macos")]
        if self.pipe_observation_failed.is_none() {
            let _ = self.observe_descendants();
        }
        members(self.pid).is_ok_and(|found| only_leader_left(&found, self.pid))
    }

    /// Signal the group. Returns true when a signal was delivered.
    pub async fn stop(&mut self, force: bool) -> bool {
        if self.reaped || hooks::cleanup_fault(self.label) {
            return false;
        }
        if !self.gated {
            return self.kill_ungated();
        }
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        #[cfg(target_os = "macos")]
        let _ = self.observe_descendants();
        signal_group(self.pid, signal).is_ok()
    }

    /// End a child that never passed the exec gate. It runs nothing else and
    /// may not have its own group yet, so it is killed by PID; closing the
    /// gate also makes it exit.
    fn kill_ungated(&mut self) -> bool {
        self.gate = None;
        // SAFETY: kill only sends a signal to our own unreaped child.
        unsafe { libc::kill(self.pid, libc::SIGKILL) == 0 }
    }

    /// Finish start-up: wait for the child's group, register it, open the
    /// exec gate and wait for the exec report.
    ///
    /// Cancel safe. A start-up that fails or is abandoned leaves a tree that
    /// the cleanup ends: by PID before the gate opened, as a confirmed group
    /// after.
    pub async fn start(&mut self) -> crate::failure::Result<()> {
        self.start_with(None, None).await
    }

    pub(super) async fn start_with(
        &mut self,
        before_exec: Option<ExecCheck<'_>>,
        fence: Option<&crate::providers::claude_session::app_tools::Policy>,
    ) -> crate::failure::Result<()> {
        let Some(status) = self.status.as_mut() else {
            return Ok(());
        };
        if !self.gated {
            match read_status(status).await {
                Status::Ready => {}
                Status::Failed(errno) => return Err(io::Error::from_raw_os_error(errno).into()),
                Status::Unmarked => {
                    return Err(io::Error::other("unexpected provider start-up report").into());
                }
                Status::Closed => {
                    return Err(
                        io::Error::other("the provider process ended during start-up").into(),
                    );
                }
            }
            // Only the child sets its group, so the group exists now.
            // Register it, then open the gate unless the panic hook already
            // claimed the registry.
            if let Some(slot) = self.slot {
                GROUPS[slot].store(self.pid, Ordering::SeqCst);
            }
            if let Some(delay) = self.gate_delay {
                tokio::time::sleep(delay).await;
            }
            let permit = match before_exec {
                Some(check) => check.await?,
                None => None,
            };
            if PANICKING.load(Ordering::SeqCst) {
                return Err(io::Error::other("the core is stopping").into());
            }
            if let Some(terminal) = self.terminal.as_mut() {
                terminal.foreground(self.pid)?;
            }
            let Some(gate) = self.gate.take() else {
                return Err(io::Error::other("the exec gate is closed").into());
            };
            // SAFETY: writes one byte from a live buffer to an empty pipe.
            let open = || unsafe { libc::write(gate.as_raw_fd(), [1u8].as_ptr().cast(), 1) } == 1;
            let opened = match fence {
                Some(policy) => policy
                    .while_live(open)
                    .ok_or_else(crate::providers::claude_session::app_tools::revoked)?,
                None => open(),
            };
            drop(permit);
            if !opened {
                return Err(last_error().into());
            }
            self.gated = true;
            #[cfg(debug_assertions)]
            if self.label == "claude-auth-gui" {
                hooks::pause_at("claude-gui-exec-confirmation").await;
            }
        }
        let Some(status) = self.status.as_mut() else {
            return Ok(());
        };
        match read_status(status).await {
            Status::Closed => {
                self.status = None;
                Ok(())
            }
            Status::Failed(errno) => Err(io::Error::from_raw_os_error(errno).into()),
            Status::Unmarked => Err(Failure::new(
                "provider_error",
                "The core could not keep its open descriptors from the provider process.",
            )
            .into()),
            Status::Ready => Err(io::Error::other("unexpected provider start-up report").into()),
        }
    }

    pub(super) fn execution_possible(&self) -> bool {
        self.gated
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
            Some(slot) => {
                let held = GROUPS[slot].swap(0, Ordering::SeqCst);
                held == self.pid || held == RESERVED
            }
            None => true,
        }
    }

    /// Confirm escaped descendants exited without signalling a reusable PID.
    #[cfg(target_os = "macos")]
    pub async fn wait_for_observed_descendants(&mut self, deadline: tokio::time::Instant) -> bool {
        if self.pipe_observation_failed == Some(true) {
            return false;
        }
        let Some(descendants) = self.descendants.as_mut() else {
            return true;
        };
        loop {
            // The group leader has been reaped. Only follow identities already observed.
            let group = self.pipe_observation_failed.map(|_| self.pid);
            let observed = descendants.observe_until(None, Some(deadline), group);
            if observed.is_ok() && descendants.is_empty() {
                return true;
            }
            if group.is_some() && observed.is_err() {
                return false;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            tokio::time::sleep_until((now + super::POLL).min(deadline)).await;
        }
    }

    /// Restore the caller's terminal after the tree and adopted descendants exit.
    pub fn restore_terminal(&mut self) -> io::Result<()> {
        self.terminal
            .take()
            .map_or(Ok(()), |mut console| console.restore())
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
            if self.gated {
                let _ = signal_group(self.pid, libc::SIGKILL);
            } else {
                self.kill_ungated();
            }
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
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = self.restore_terminal();
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::{Spec, Stat, argument_limit};
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    #[cfg(all(target_os = "linux", debug_assertions))]
    #[test]
    fn denied_pidfd_calls_still_reap_adopted_children_and_release_the_lock() {
        use crate::claims::{Store, auth_mutation};
        use crate::providers::Provider;
        use std::process::Command;
        use std::time::{Duration, Instant};

        const WORKER: &str = "AGENT_SUBPROCESS_TEST_PIDFD_DENIAL_WORKER";
        let marker = std::env::var_os(WORKER);
        if marker.is_none() {
            // The orphan drain is process-wide. Isolate it from other tests.
            let directory = crate::platform::TemporaryDirectory::new().unwrap();
            let done = directory.path().join("pidfd-denial-verified");
            let mut worker = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "process::unix::tests::denied_pidfd_calls_still_reap_adopted_children_and_release_the_lock"])
                .env(WORKER, &done)
                .env(crate::hooks::CONFINE, directory.path())
                .env_remove(crate::hooks::CLAIM_ACCOUNT_HOME)
                .spawn().unwrap();
            let cutoff = Instant::now() + Duration::from_secs(8);
            loop {
                if let Some(status) = worker.try_wait().unwrap() {
                    assert!(status.success());
                    assert!(done.is_file(), "the isolated test did not execute");
                    return;
                }
                if Instant::now() >= cutoff {
                    let _ = worker.kill();
                    panic!("pidfd denial worker exceeded its deadline");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        super::lead_own_group();
        assert!(super::ADOPTS_ORPHANS.load(std::sync::atomic::Ordering::SeqCst));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let directory = crate::platform::TemporaryDirectory::new().unwrap();
            let store = Store::new(Provider::Claude, Some(directory.path().to_owned()));
            store.bind(false, false).unwrap();
            let (_handle, stop) = crate::process::stop_channel();
            let lock = || {
                auth_mutation(
                    &store,
                    &stop,
                    tokio::time::Instant::now() + Duration::from_secs(1),
                )
            };
            for stage in [1, 2] {
                let locks = lock().await.unwrap();
                let shell = Command::new("/bin/sh")
                    .args(["-c", "/bin/sleep 5 </dev/null >/dev/null 2>&1 & echo $!"])
                    .output()
                    .unwrap();
                assert!(shell.status.success());
                let pid: i32 = std::str::from_utf8(&shell.stdout)
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                assert!(super::own_children().unwrap().contains(&pid));
                // No group signal can make the individual fallback test pass.
                assert_ne!(unsafe { libc::getpgid(pid) }, pid);
                assert_eq!(lock().await.unwrap_err().into_failure().code, "auth_busy");
                super::PIDFD_DENIAL.with(|denial| denial.set(stage));
                let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
                crate::process::settle_orphans(deadline).await.unwrap();
                assert!(tokio::time::Instant::now() < deadline);
                assert_eq!(super::PIDFD_DENIAL.with(|denial| denial.get()), 0);
                assert!(!super::own_children().unwrap().contains(&pid));
                drop(locks);
                assert!(lock().await.is_ok());
            }
        });
        std::fs::write(marker.unwrap(), b"").unwrap();
    }

    #[test]
    fn posix_guard_counts_native_argv_environment_and_pointers_at_arg_max() {
        let mut spec = Spec {
            argv: [
                b"/provider/fake cli".as_slice(),
                b"fixed\xff",
                b"--json-schema",
                br#"{"type":"object"}"#,
                b"--",
            ]
            .map(|arg| OsString::from_vec(arg.to_vec()))
            .into(),
            cwd: ".".into(),
            env: vec![("PROBE".into(), OsString::from_vec(b"caf\xe9".to_vec()))],
            label: "run",
        };
        let pointer = size_of::<usize>();
        let used = 4096
            + (spec.argv.len() + spec.env.len() + 2) * pointer
            + spec
                .argv
                .iter()
                .map(|arg| arg.as_bytes().len() + 1)
                .sum::<usize>()
            + b"PROBE=caf\xe9\0".len();
        let mut padding = argument_limit().unwrap() - used;
        // Leave room to vary the final environment entry without any one
        // string approaching Linux's per-string cap.
        while padding > 8192 {
            spec.argv.push("x".repeat(8192 - pointer - 1).into());
            padding -= 8192;
        }
        for (total, fits) in [(padding - 1, true), (padding, true), (padding + 1, false)] {
            let mut value = b"caf\xe9".to_vec();
            value.resize(value.len() + total, b'x');
            spec.env[0].1 = OsString::from_vec(value);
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

    #[test]
    fn linux_argument_limit_uses_kernel_floor_quarter_stack_and_cap() {
        for (stack, expected) in [
            (16 * 1024, 128 * 1024),
            (8 * 1024 * 1024, 2 * 1024 * 1024),
            (u128::MAX, 6 * 1024 * 1024),
        ] {
            assert_eq!(super::linux_argument_limit(stack), expected);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_guard_checks_each_native_string_including_its_nul() {
        let string_max = 32 * super::launch_limit(libc::_SC_PAGESIZE).unwrap();
        let mut spec = Spec {
            argv: ["/provider/fake-cli", "fixed", "--json-schema", "{}", "--"]
                .map(OsString::from)
                .into(),
            cwd: ".".into(),
            env: vec![("PROBE".into(), "value".into())],
            label: "run",
        };
        let original = spec.argv[1].clone();
        // Ample aggregate space isolates each individual string limit.
        let check = |spec: &Spec| {
            super::ExecArguments::encode(spec)
                .unwrap()
                .check_size(2 * string_max)
        };
        for bytes in [string_max - 1, string_max, string_max + 1] {
            spec.argv[1] = "x".repeat(bytes - 1).into();
            assert_eq!(check(&spec).is_ok(), bytes <= string_max);
            spec.argv[1] = original.clone();
            spec.env[0].1 = "x".repeat(bytes - b"PROBE=\0".len()).into();
            assert_eq!(check(&spec).is_ok(), bytes <= string_max);
            spec.env[0].1 = "value".into();
        }
    }

    fn stat(state: u8, group: i32, threads: u32) -> Option<Stat> {
        Some(Stat {
            state,
            group,
            threads,
        })
    }

    /// Fields 7 to 19: tty through nice.
    const TAIL: &str = "0 0 0 0 0 0 0 0 0 0 0 20 0";

    #[test]
    fn stat_fields_follow_the_last_parenthesis_of_any_name() {
        let line = |name: &[u8], state: &str| {
            [
                b"42 (".as_slice(),
                name,
                format!(") {state} 1 7 7 {TAIL} 3 0").as_bytes(),
            ]
            .concat()
        };
        assert_eq!(Stat::parse(&line(b"cli", "S")), stat(b'S', 7, 3));
        assert_eq!(Stat::parse(&line(b"a) Z 1 9", "R")), stat(b'R', 7, 3));
        assert_eq!(Stat::parse(&line(b"\xff\xfe bad", "Z")), stat(b'Z', 7, 3));
        assert_eq!(Stat::parse(b"42 (cli"), None);
        assert_eq!(Stat::parse(b"42 (cli) S 1 x 0"), None);
        assert_eq!(Stat::parse(b"42 (cli) S 1 7 7"), None);
    }

    /// The core can list the members of its own group, so it may start provider processes.
    #[test]
    fn this_host_can_see_its_own_group() {
        assert!(super::processes_visible());
    }

    /// Run `spawn` with an empty argv after `scan` replaced the group scan.
    /// The empty argv fails as invalid input only once the guard let it
    /// through, so the error tells which side of the guard spawn ended on.
    fn spawn_after(
        scan: impl FnOnce(i32) -> std::io::Result<Vec<(i32, bool)>> + 'static,
    ) -> crate::failure::Error {
        super::SCAN_OVERRIDE.set(Some(Box::new(scan)));
        let spec = super::Spec {
            argv: Vec::new(),
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            label: "run",
        };
        let Err(error) = super::spawn(&spec, super::StdioMode::Pipes) else {
            panic!("spawn started a process from an empty argv");
        };
        error
    }

    fn assert_refused(scan: impl FnOnce(i32) -> std::io::Result<Vec<(i32, bool)>> + 'static) {
        assert_eq!(
            spawn_after(scan).into_failure(),
            super::Failure::new(
                "provider_error",
                "The core cannot observe provider processes on this host."
            )
        );
    }

    /// Only a scan that succeeds and lists the core lets spawn start.
    #[test]
    fn spawn_starts_only_after_a_scan_that_lists_the_core() {
        fn listed(group: i32) -> std::io::Result<Vec<(i32, bool)>> {
            // SAFETY: getpid has no preconditions.
            Ok(vec![(group, true), (unsafe { libc::getpid() }, true)])
        }
        assert_passed(spawn_after(listed));
        assert_refused(|_| Ok(Vec::new()));
        assert_refused(|_| {
            Err(std::io::Error::other(
                "the process group could not be listed",
            ))
        });
    }

    fn assert_passed(error: crate::failure::Error) {
        assert!(
            matches!(&error, crate::failure::Error::Os(error) if error.kind() == std::io::ErrorKind::InvalidInput),
            "{error:?}"
        );
    }

    /// A process table that lists the core in its own group, as a good scan
    /// sees it, plus entry 100 with the stat line `bad`. Only entry 100 can
    /// make spawn refuse, so a scan that swallowed its failure would pass.
    #[cfg(target_os = "linux")]
    /// Returns the table and the bad entry's directory, whose PID is never
    /// the core's own.
    fn table_with_bad_entry(name: &str, bad: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("core-spawn-{name}-{}", std::process::id()));
        let entry = |pid: &str, line: &str| {
            std::fs::create_dir_all(root.join(pid)).unwrap();
            std::fs::write(root.join(pid).join("stat"), line).unwrap();
        };
        // SAFETY: getpgrp and getpid have no preconditions.
        let (group, own) = unsafe { (libc::getpgrp(), libc::getpid()) };
        entry(
            &own.to_string(),
            &format!("{own} (core) S 1 {group} {group} {TAIL} 1 0"),
        );
        let other = if own == 100 { 101 } else { 100 };
        entry(&other.to_string(), bad);
        let bad_entry = root.join(other.to_string());
        (root, bad_entry)
    }

    /// Scan `root` as `members` scans `/proc`, with a refused group lookup.
    #[cfg(target_os = "linux")]
    fn scan_of(root: &std::path::Path) -> impl FnOnce(i32) -> super::Members + 'static {
        let root = root.to_path_buf();
        move |group| {
            super::members_in(
                &root,
                group,
                |_| Err(std::io::Error::from_raw_os_error(libc::EPERM)),
                |_| false,
            )
        }
    }

    /// A stat line that cannot be parsed fails the scan, so spawn refuses;
    /// without it the same table lets spawn through.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unparsable_stat_makes_spawn_refuse() {
        let (root, bad) = table_with_bad_entry("garbled", "100 (cli) S 1 x");
        assert_refused(scan_of(&root));
        std::fs::remove_dir_all(bad).unwrap();
        assert_passed(spawn_after(scan_of(&root)));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// An unreadable stat whose group lookup is refused fails the scan, so
    /// spawn refuses; without it the same table lets spawn through.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_refused_group_lookup_makes_spawn_refuse() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            // Root reads every file, so the denied entry cannot be faked.
            return;
        }
        let (root, bad) = table_with_bad_entry("denied", &format!("100 (cli) S 1 7 7 {TAIL} 1 0"));
        let stat = bad.join("stat");
        std::fs::set_permissions(&stat, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_refused(scan_of(&root));
        std::fs::set_permissions(&stat, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_dir_all(bad).unwrap();
        assert_passed(spawn_after(scan_of(&root)));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_zombie_with_a_live_thread_has_not_exited() {
        assert!(stat(b'Z', 7, 1).unwrap().exited());
        assert!(!stat(b'Z', 7, 2).unwrap().exited());
        assert!(!stat(b'S', 7, 1).unwrap().exited());
    }

    /// A fake process table: a member, a zombie member with a live thread,
    /// and an entry whose status cannot be read. The unreadable entry
    /// belongs to the test's own user, like a non-dumpable process of the
    /// core's user under `hidepid`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_scan_decides_unreadable_processes_by_their_group() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            // Root reads every file, so the denied entry cannot be faked.
            return;
        }
        let root = std::env::temp_dir().join(format!("core-proc-{}", std::process::id()));
        let entry = |pid: &str, line: &str| {
            std::fs::create_dir_all(root.join(pid)).unwrap();
            std::fs::write(root.join(pid).join("stat"), line).unwrap();
        };
        entry("100", &format!("100 (cli) S 1 7 7 {TAIL} 1 0"));
        entry("101", &format!("101 (helper) Z 100 7 7 {TAIL} 2 0"));
        entry("102", &format!("102 (other) S 1 9 9 {TAIL} 1 0"));
        std::fs::create_dir_all(root.join("self")).unwrap();
        let hidden = root.join("102").join("stat");
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
        let scan = |group: Option<i32>| {
            super::members_in(
                &root,
                7,
                |pid| {
                    assert_eq!(pid, 102, "only the unreadable entry needs its group");
                    Ok(group)
                },
                |_| false,
            )
            .map(|mut found| {
                found.sort_unstable();
                found
            })
        };

        // Outside the managed group: skipped although our own user owns it.
        assert_eq!(scan(Some(9)).unwrap(), [(100, true), (101, true)]);
        // Gone since the listing: skipped.
        assert_eq!(scan(None).unwrap(), [(100, true), (101, true)]);
        // In the managed group: counts as live, since its state is unknown.
        assert_eq!(
            scan(Some(7)).unwrap(),
            [(100, true), (101, true), (102, true)]
        );
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A `stat` that cannot be parsed makes the whole scan fail, so cleanup
    /// never confirms a group it could not read.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unparsable_stat_makes_the_scan_fail() {
        let root = std::env::temp_dir().join(format!("core-proc-garbled-{}", std::process::id()));
        std::fs::create_dir_all(root.join("100")).unwrap();
        std::fs::write(root.join("100").join("stat"), "100 (cli) S 1 x").unwrap();
        let scan = super::members_in(&root, 7, |_| Ok(Some(7)), |_| false);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(scan.is_err());
    }

    /// An unreadable `stat` whose group lookup is refused makes the scan fail
    /// too: nothing says whether the entry is a member.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_refused_group_lookup_makes_the_scan_fail() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            // Root reads every file, so the denied entry cannot be faked.
            return;
        }
        let root = std::env::temp_dir().join(format!("core-proc-denied-{}", std::process::id()));
        std::fs::create_dir_all(root.join("100")).unwrap();
        let stat = root.join("100").join("stat");
        std::fs::write(&stat, format!("100 (cli) S 1 7 7 {TAIL} 1 0")).unwrap();
        std::fs::set_permissions(&stat, std::fs::Permissions::from_mode(0o000)).unwrap();
        let scan = super::members_in(
            &root,
            7,
            |_| Err(std::io::Error::from_raw_os_error(libc::EPERM)),
            |_| false,
        );
        std::fs::set_permissions(&stat, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(scan.is_err());
    }

    /// An unreadable member, like a non-dumpable helper under `hidepid=1`,
    /// counts as exited only when `waitid` shows it is the core's exited
    /// child; otherwise it keeps cleanup retrying.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unreadable_member_counts_as_exited_only_by_waitid() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            // Root reads every file, so the denied entry cannot be faked.
            return;
        }
        let root = std::env::temp_dir().join(format!("core-adopted-{}", std::process::id()));
        std::fs::create_dir_all(root.join("101")).unwrap();
        let hidden = root.join("101").join("stat");
        std::fs::write(&hidden, format!("101 (helper) Z 1 100 100 {TAIL} 1 0")).unwrap();
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
        let scan = |exited: bool| {
            super::members_in(
                &root,
                100,
                |_| Ok(Some(100)),
                |pid| {
                    assert_eq!(pid, 101);
                    exited
                },
            )
            .unwrap()
        };
        assert_eq!(scan(true), [(101, false)]);
        assert!(super::only_leader_left(&scan(true), 100));
        assert_eq!(scan(false), [(101, true)]);
        assert!(!super::only_leader_left(&scan(false), 100));
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_status_from_another_pid_namespace_is_rejected() {
        let status = |ids: &str| format!("Name:\tcore\nTgid:\t7\nNStgid:\t{ids}\nPid:\t7\n");
        assert!(super::status_in_own_namespace(&status("7"), 7));
        // Mounted by an ancestor namespace: the leftmost entry is its view.
        assert!(!super::status_in_own_namespace(&status("4021\t7"), 7));
        assert!(!super::status_in_own_namespace(&status("7\t7"), 7));
        assert!(!super::status_in_own_namespace(&status("8"), 7));
        // Before Linux 4.1 there is no line to check.
        assert!(super::status_in_own_namespace("Name:\tcore\nPid:\t7\n", 7));
    }

    /// A leader that `waitid` reported as exited but that the scan cannot
    /// see, like a non-dumpable zombie under `hidepid=2`, still confirms an
    /// empty group; a live member does not.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_exited_leader_hidden_from_the_scan_confirms_an_empty_group() {
        let root = std::env::temp_dir().join(format!("core-hidden-{}", std::process::id()));
        let entry = |pid: &str, line: &str| {
            std::fs::create_dir_all(root.join(pid)).unwrap();
            std::fs::write(root.join(pid).join("stat"), line).unwrap();
        };
        // No entry for the leader 100; an exited member and another group.
        entry("101", &format!("101 (helper) Z 1 100 100 {TAIL} 1 0"));
        entry("102", &format!("102 (other) S 1 9 9 {TAIL} 1 0"));
        let scan = || super::members_in(&root, 100, |_| Ok(None), |_| false).unwrap();
        assert!(super::only_leader_left(&scan(), 100));
        entry("103", &format!("103 (worker) S 1 100 100 {TAIL} 1 0"));
        assert!(!super::only_leader_left(&scan(), 100));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
