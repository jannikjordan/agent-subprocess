//! POSIX containment: one process group per invocation.

use super::{Child, ChildInput, ChildOutput, GRACE, Spec, poll_until};
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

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
/// that runs. It only reads atomics and sends signals.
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
    child: tokio::process::Child,
    pgid: i32,
    slot: Option<usize>,
    code: Option<i32>,
}

pub fn spawn(spec: &Spec) -> crate::failure::Result<Child> {
    let (program, args) = spec
        .argv
        .split_first()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .current_dir(&spec.cwd)
        .env_clear()
        .envs(spec.env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(false);
    #[cfg(target_os = "linux")]
    {
        // SAFETY: getpid is async-signal-safe and has no preconditions.
        let core = unsafe { libc::getpid() };
        // SAFETY: the hook only calls async-signal-safe functions.
        unsafe {
            command.pre_exec(move || {
                // The direct CLI process dies with the spawning thread, which
                // lives as long as the core.
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                // The core may have died before the signal was armed.
                if libc::getppid() != core {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
    let mut child = command.spawn()?;
    let pgid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .ok_or_else(|| io::Error::other("the provider process has no PID"))?;
    let slot = register(pgid);
    let stdin = child.stdin.take().map(|pipe| Box::new(pipe) as ChildInput);
    let stdout = child
        .stdout
        .take()
        .map(|pipe| Box::new(pipe) as ChildOutput);
    let stderr = child
        .stderr
        .take()
        .map(|pipe| Box::new(pipe) as ChildOutput);
    let mut tree = Tree {
        child,
        pgid,
        slot,
        code: None,
    };
    if slot.is_none() {
        tree.kill_now();
        return Err(io::Error::other("too many live provider processes").into());
    }
    Ok(Child {
        stdin,
        stdout,
        stderr,
        tree,
    })
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| -status.signal().unwrap_or(1))
}

fn signal_group(pgid: i32, signal: i32) -> io::Result<()> {
    // SAFETY: killpg only sends a signal.
    if unsafe { libc::killpg(pgid, signal) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl Tree {
    /// Wait for the leader's exit code. Cancel safe.
    pub async fn wait(&mut self) -> i32 {
        if let Some(code) = self.code {
            return code;
        }
        let code = self.child.wait().await.map_or(-1, exit_code);
        self.code = Some(code);
        code
    }

    fn reaped(&mut self) -> bool {
        if self.code.is_none()
            && let Ok(Some(status)) = self.child.try_wait()
        {
            self.code = Some(exit_code(status));
        }
        self.code.is_some()
    }

    /// True once the leader is reaped and no group member is left.
    fn gone(&mut self) -> bool {
        self.reaped()
            && signal_group(self.pgid, 0).is_err_and(|error| {
                error.raw_os_error() == Some(libc::ESRCH)
                    || error.raw_os_error() == Some(libc::EPERM)
            })
    }

    /// Signal the group. Returns true when a signal was delivered.
    pub async fn stop(&mut self, force: bool) -> io::Result<bool> {
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        match signal_group(self.pgid, signal) {
            Ok(()) => Ok(true),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(false),
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                if self.group_gone().await {
                    Ok(false)
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Tell a macOS EPERM for an exited group from a real denial.
    ///
    /// macOS answers EPERM instead of ESRCH while the leader is a zombie.
    /// Wait for the leader to be reaped, then probe the group: only ESRCH
    /// proves it is empty.
    async fn group_gone(&mut self) -> bool {
        if !cfg!(target_os = "macos") {
            return false;
        }
        if tokio::time::timeout(GRACE, self.wait()).await.is_err() {
            return false;
        }
        signal_group(self.pgid, 0).is_err_and(|error| error.raw_os_error() == Some(libc::ESRCH))
    }

    /// Wait until the group has left the system, at most `limit`.
    pub async fn wait_gone(&mut self, limit: Duration) -> bool {
        poll_until(limit, || self.gone()).await
    }

    /// Kill the group without waiting, for a child nobody will reap.
    pub fn kill_now(&mut self) {
        let _ = signal_group(self.pgid, libc::SIGKILL);
        let _ = self.child.start_kill();
    }

    /// Forget the group in the panic registry once it is gone.
    pub fn release(&mut self) {
        if let Some(slot) = self.slot.take() {
            GROUPS[slot].store(0, Ordering::SeqCst);
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        self.release();
    }
}
