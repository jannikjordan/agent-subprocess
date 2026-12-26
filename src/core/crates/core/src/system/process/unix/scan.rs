//! Read the process table for the members of one group.

use std::io;
use std::sync::OnceLock;
#[cfg(target_os = "linux")]
use super::last_error;

/// True when a process vanished while it was being read.
#[cfg(target_os = "linux")]
pub(super) fn vanished(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

/// True when a group scan, taken after a confirmed exit of the leader,
/// shows no other member that counts.
///
/// The leader itself need not appear: `waitid` already proved its exit,
/// and under `hidepid` a non-dumpable leader stays hidden even as a
/// zombie. On Linux an exited zombie member does not count; macOS cannot
/// tell, so every listed member counts there.
pub(super) fn only_leader_left(found: &[(i32, bool)], leader: i32) -> bool {
    found
        .iter()
        .all(|&(pid, live)| pid == leader || (cfg!(target_os = "linux") && !live))
}

/// True once the core has shown it can list the members of its own group.
/// On Linux `/proc` must also be the core's own PID namespace: a scan of
/// another namespace's table would confirm nothing.
pub(super) fn processes_visible() -> bool {
    #[cfg(test)]
    if let Some(scan) = SCAN_OVERRIDE.take() {
        return sees_itself(scan);
    }
    static VISIBLE: OnceLock<bool> = OnceLock::new();
    *VISIBLE.get_or_init(|| sees_itself(members))
}

/// A scan's members of one group, each with whether it may still run.
pub(super) type Members = io::Result<Vec<(i32, bool)>>;

#[cfg(test)]
type ScanOverride = Option<Box<dyn FnOnce(i32) -> Members>>;

#[cfg(test)]
thread_local! {
    /// The scan the next `processes_visible` call on this test thread runs
    /// instead of `members`, uncached, so a test can drive a failed scan
    /// through the real verdict to the spawn guard.
    pub(super) static SCAN_OVERRIDE: std::cell::Cell<ScanOverride> = const { std::cell::Cell::new(None) };
}

/// True when `scan` of the core's own group succeeded and found the core.
/// A scan that failed, for example on a stat line it could not parse or a
/// refused group lookup, proves nothing.
pub(super) fn sees_itself(scan: impl FnOnce(i32) -> Members) -> bool {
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
pub(super) fn own_proc_namespace(own: i32) -> bool {
    std::fs::read_link("/proc/self")
        .is_ok_and(|target| target.to_str() == Some(own.to_string().as_str()))
        && std::fs::read_to_string("/proc/self/status")
            .is_ok_and(|status| status_in_own_namespace(&status, own))
}

/// True unless the `NStgid` line of a status file shows that the procfs
/// that produced it belongs to another PID namespace than `own`'s.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn status_in_own_namespace(status: &str, own: i32) -> bool {
    let Some(line) = status.lines().find_map(|line| line.strip_prefix("NStgid:")) else {
        return true;
    };
    let ids: Vec<&str> = line.split_whitespace().collect();
    ids.len() == 1 && ids[0].parse() == Ok(own)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn own_proc_namespace(_own: i32) -> bool {
    true
}

/// The fields of a `/proc/<pid>/stat` line that the scan reads.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Stat {
    pub(super) state: u8,
    pub(super) group: i32,
    pub(super) threads: u32,
}

impl Stat {
    /// Parse a stat line. The command name may hold any bytes, `)` and
    /// invalid UTF-8 included, so the fields are read after the last `)`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) fn parse(stat: &[u8]) -> Option<Self> {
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
    pub(super) fn exited(&self) -> bool {
        matches!(self.state, b'Z' | b'X' | b'x') && self.threads <= 1
    }
}

/// The members of group `pgid`, each with whether it may still run.
#[cfg(target_os = "linux")]
pub(super) fn members(pgid: i32) -> io::Result<Vec<(i32, bool)>> {
    members_in(std::path::Path::new("/proc"), pgid, group_of, child_exited)
}

/// True when `pid` is a child of the core that has exited and waits to be
/// reaped. Needs no `/proc` access and reaps nothing: the orphan drain or
/// the tree reaps it later. False for a process that is not the core's
/// child, since the core cannot tell then.
#[cfg(target_os = "linux")]
pub(super) fn child_exited(pid: i32) -> bool {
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
pub(super) fn group_of(pid: i32) -> io::Result<Option<i32>> {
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
pub(super) fn members_in(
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
pub(super) fn members(pgid: i32) -> io::Result<Vec<(i32, bool)>> {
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
