//! Wait for, signal and release one contained process group.

use super::*;

pub(super) fn signal_group(pgid: i32, signal: i32) -> io::Result<()> {
    // SAFETY: killpg only sends a signal.
    if unsafe { libc::killpg(pgid, signal) } == 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}

impl Tree {
    /// Look for the leader's exit without reaping it. An error means the
    /// core no longer has this child, so its number may belong to another
    /// process. With WNOHANG it never blocks, so any error counts as that.
    /// The tree then retires: a later answer could be about another child.
    fn peek_leader(&mut self) -> io::Result<Option<libc::siginfo_t>> {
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
        if found != 0 {
            let error = last_error();
            self.retire();
            return Err(error);
        }
        // SAFETY: waitid filled the SIGCHLD fields when it found the child.
        Ok((unsafe { info.si_pid() } == self.pid).then_some(info))
    }

    /// Observe the leader's exit without reaping it.
    fn exited(&mut self) -> Option<i32> {
        if self.code.is_some() || self.reaped {
            return self.code;
        }
        if let Ok(Some(info)) = self.peek_leader() {
            // SAFETY: waitid filled the SIGCHLD fields for an exit.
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
    pub(in crate::system::process) fn observe_descendants(&mut self) -> io::Result<()> {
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
    pub async fn start(&mut self) -> crate::base::failure::Result<()> {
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
            let opened = unsafe { libc::write(gate.as_raw_fd(), [1u8].as_ptr().cast(), 1) } == 1;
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

    pub(in crate::system::process) fn execution_possible(&self) -> bool {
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
        self.slot
            .take()
            .is_none_or(|slot| vacate(&GROUPS[slot], self.pid))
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

    /// Give up a leader the core lost, without a signal or a wait by number.
    fn retire(&mut self) {
        self.reaped = true;
        if self.leave_registry() {
            let mut held = held();
            if let Some(at) = held.iter().position(|&held| held == self.pid) {
                held.swap_remove(at);
            }
        }
    }

    /// Release a confirmed group: leave the registry, then reap the leader.
    /// Sends no signal.
    pub fn release(&mut self) {
        if self.reaped {
            return;
        }
        // Asked again: a cached exit code says nothing about who holds the number now.
        let Ok(child) = self.peek_leader() else {
            return;
        };
        self.reaped = true;
        if !self.leave_registry() {
            return;
        }
        let pid = self.pid;
        if child.is_some() {
            reap_blocking(pid);
        } else {
            let _ = std::thread::Builder::new()
                .name("reaper".to_owned())
                .spawn(move || reap_blocking(pid));
        }
    }

    /// Kill what a tree that was never released still holds.
    ///
    /// The unreaped leader pins the group ID, also after it exited, so the
    /// group signal reaches only this run's processes. Without that child the
    /// number may be reused, and nothing is signalled. Descendants that left
    /// the group are not reached.
    fn kill_abandoned(&mut self) {
        if self.reaped {
            return;
        }
        let Ok(exit) = self.peek_leader() else {
            return;
        };
        if self.gated {
            let _ = signal_group(self.pid, libc::SIGKILL);
        } else if exit.is_none() {
            self.kill_ungated();
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        // The group is signalled first; a process still ending may change the terminal once more.
        self.kill_abandoned();
        let _ = self.restore_terminal();
        self.release();
    }
}
