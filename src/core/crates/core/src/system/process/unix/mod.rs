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

mod arguments;
mod controlling_terminal;
#[cfg(target_os = "macos")]
mod darwin_descendants;
mod exec;
mod orphans;
mod scan;
mod spawn;
#[cfg(test)]
mod tests;
mod tree;

use super::{
    Child, ChildInput, ChildOutput, INHERIT_TERMINAL, POLL, Spec, StdioMode, argument_size_failure, poll_until,
};
use crate::base::failure::Failure;
use crate::base::hooks;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;
use tokio::net::unix::pipe::Receiver;
use tokio::signal::unix::{Signal, SignalKind, signal};

#[cfg(target_os = "linux")]
use scan::vanished;
#[cfg(all(test, target_os = "linux"))]
use {
    arguments::launch_limit,
    orphans::PIDFD_DENIAL,
    scan::{Members, members_in},
};
#[cfg(test)]
pub(crate) use arguments::argument_limit;
#[cfg(test)]
use arguments::linux_argument_limit;
use arguments::{ExecArguments, nul_free};
pub(super) use arguments::check_argument_size;
use exec::{Exec, Status, exec_child, read_status, reap_blocking};
pub use orphans::orphans_gone;
#[cfg(target_os = "linux")]
pub(super) use orphans::orphans_settled;
use scan::{members, only_leader_left, processes_visible};
#[cfg(test)]
use scan::{SCAN_OVERRIDE, Stat, status_in_own_namespace};
pub use spawn::{auth_terminal_available, spawn};
#[cfg(all(test, target_os = "macos"))]
use tree::signal_group;

/// Live provider groups, read lock-free by the panic hook. A slot is 0 when
/// free, [`RESERVED`] while a spawn is starting, or the group ID.
static GROUPS: [AtomicI32; 256] = [const { AtomicI32::new(0) }; 256];

const RESERVED: i32 = -1;

/// Set by the panic hook before it claims the registry.
static PANICKING: AtomicBool = AtomicBool::new(false);

/// A slot the panic hook took. It stays claimed until the process ends, so
/// nobody reserves or frees it while the hook signals.
const CLAIMED: i32 = -2;

/// Take a registered group for the panic hook.
fn claim(slot: &AtomicI32) -> Option<i32> {
    let group = slot.load(Ordering::SeqCst);
    let claimed = group > 0
        && slot
            .compare_exchange(group, CLAIMED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
    claimed.then_some(group)
}

/// Free the slot of `pid`. False when the panic hook claimed it.
fn vacate(slot: &AtomicI32, pid: i32) -> bool {
    let held = slot.load(Ordering::SeqCst);
    held != CLAIMED
        && slot
            .compare_exchange(held, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        && (held == pid || held == RESERVED)
}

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

/// Move the core out of its host's session and process group and, on Linux,
/// make it a child subreaper.
///
/// The core then never shares a group with its host, and signals the host
/// sends to its own group do not depend on the core's descendants. In its own
/// session neither the core nor a provider can open the host's terminal. The
/// core leads that session, so a provider, which leads only a group in it,
/// cannot get a terminal by opening a pty either.
///
/// A host that already started the core as the leader of a group or session
/// has decided this itself; the core then stays where it is. With
/// [`INHERIT_TERMINAL`] the core only leaves the group. Any failure to leave
/// the session other than that existing leadership is returned.
///
/// As a subreaper the core inherits every orphaned descendant, also one
/// that started its own session, so cleanup can wait for it without seeing
/// it in `/proc`. That needs the per-thread `children` list in `/proc`;
/// without it, or if the call fails, cleanup relies on the group scan.
pub fn lead_own_group() -> io::Result<()> {
    // SAFETY: these calls only read or change process, group and session IDs.
    unsafe {
        let _ = CALLER_GROUP.set(libc::getpgid(libc::getppid()));
        if std::env::var_os(INHERIT_TERMINAL).is_some_and(|value| value == "1") {
            // Fails only for a session leader, which leads its group already.
            libc::setpgid(0, 0);
        } else if libc::setsid() < 0 {
            let error = io::Error::last_os_error();
            // EPERM alone does not prove leadership: another process can hold a
            // group with this PID while the core is still in the host's group.
            let leads_group = libc::getpgrp() == libc::getpid();
            if error.raw_os_error() != Some(libc::EPERM) || !leads_group {
                return Err(error);
            }
        }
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
    Ok(())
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
            if let Some(pgid) = claim(slot) {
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
    /// True once the leader is no longer the core's child.
    reaped: bool,
    /// SIGCHLD deliveries, which wake `wait` early.
    exits: Option<Signal>,
    /// The invocation label, for test hooks.
    label: &'static str,
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}
