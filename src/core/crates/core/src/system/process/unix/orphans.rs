//! Reap what the core adopted as child subreaper (Linux).

#[cfg(target_os = "linux")]
use super::*;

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
    check_orphans(true)
}

/// Reap exited orphans while observing whether living ones exit on their own.
#[cfg(target_os = "linux")]
pub(in crate::system::process) fn orphans_settled() -> bool {
    check_orphans(false)
}

#[cfg(target_os = "linux")]
pub(super) fn check_orphans(terminate: bool) -> bool {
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
    if terminate && let Ok(children) = own_children() {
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
    pub(super) static PIDFD_DENIAL: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

#[cfg(target_os = "linux")]
pub(super) fn signal_adopted_pidfd(pid: i32) -> io::Result<()> {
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
pub(super) fn open_pidfd(pid: i32) -> io::Result<OwnedFd> {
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
