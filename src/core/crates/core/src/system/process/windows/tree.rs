//! Wait for, terminate and confirm the processes of one job.

use super::*;

impl Tree {
    /// Release the console launch only after the core accepts the child.
    pub async fn start(&mut self) -> Result<()> {
        if let Some(thread) = self.suspended_thread.as_ref() {
            // What the provider may change is what the console holds now.
            if let Some(console) = self.console.as_mut() {
                console.save_modes()?;
            }
            // SAFETY: the thread is owned by this invocation and is still suspended.
            if unsafe { ResumeThread(thread.0) } != 1 {
                return Err(io::Error::other("could not resume the console process").into());
            }
        }
        self.suspended_thread = None;
        Ok(())
    }

    pub(in crate::system::process) fn execution_possible(&self) -> bool {
        self.suspended_thread.is_none()
    }

    /// The leader's exit code once it has terminated.
    fn exited(&mut self) -> Option<i32> {
        if self.code.is_none()
            && let Some((_, leader)) = self.members.first()
            && leader.signaled()
        {
            let mut code = 1u32;
            // SAFETY: the handle is open and the process has terminated.
            unsafe {
                GetExitCodeProcess(leader.0, &mut code);
            }
            self.code = Some(code as i32);
        }
        self.code
    }

    /// Wait for the leader's exit code. Cancel safe.
    pub async fn wait(&mut self) -> i32 {
        loop {
            if let Some(code) = self.exited() {
                return code;
            }
            tokio::time::sleep(super::POLL).await;
        }
    }

    /// The job's total and active process counts.
    fn accounting(&self) -> Option<(u32, u32)> {
        let job = self.job.as_ref()?;
        // SAFETY: a zeroed accounting structure is a valid output buffer.
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the pointer and size describe `info`.
        let ok = unsafe {
            QueryInformationJobObject(
                job.0,
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                ptr::null_mut(),
            )
        };
        let active = if hooks::hide_members(self.label) {
            0
        } else {
            info.ActiveProcesses
        };
        (ok != 0).then_some((info.TotalProcesses, active))
    }

    /// Open a handle to every process the job lists that has no live handle
    /// here yet, and retry every PID that could not be retained before.
    ///
    /// False while the job cannot be read or any process seen in it is
    /// unresolved. A PID stays unresolved until a later attempt opens it or
    /// shows that its process no longer exists, so the uncertainty
    /// persists across attempts.
    fn track(&mut self) -> bool {
        let Some(job) = self.job.as_ref() else {
            return false;
        };
        let listed = if hooks::list_fault(self.label) {
            None
        } else if hooks::hide_members(self.label) {
            // The first read fails, later ones show an empty job.
            static FAILED: AtomicBool = AtomicBool::new(false);
            FAILED.swap(true, Ordering::Relaxed).then(Vec::new)
        } else {
            process_ids(job.0)
        };
        self.blind |= listed.is_none();
        let mut candidates: Vec<u32> = listed.iter().flatten().copied().collect();
        candidates.append(&mut self.unresolved);
        candidates.sort_unstable();
        candidates.dedup();
        for pid in candidates {
            if self
                .members
                .iter()
                .any(|(known, handle)| *known == pid && !handle.signaled())
            {
                continue;
            }
            match retain(job.0, pid, self.label) {
                Retained::Member(handle) => self.members.push((pid, handle)),
                Retained::Gone => {}
                Retained::Denied | Retained::Unknown => self.unresolved.push(pid),
            }
        }
        listed.is_some() && self.unresolved.is_empty()
    }

    /// Retain every process on the system that is in the job, for a
    /// confirmation after the job's own list could not be read.
    ///
    /// The system's process list keeps a process until its object is
    /// deleted, which is after its handle signals, so a member that the
    /// job's list or count no longer shows is still found here.
    ///
    /// Opening a process is checked against its security descriptor
    /// (<https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-openprocess>),
    /// and system and other users' processes routinely refuse it, so a
    /// refusal alone says nothing about membership. A refused process
    /// therefore keeps the sweep unconfirmed only when it descends from the
    /// tree: its chain of parents in the snapshot reaches a process that
    /// was retained as a member: the leader, an earlier member, or one this
    /// sweep found. Retained handles keep those IDs from being reused.
    /// Other refused processes are skipped.
    ///
    /// Residual: a member whose parent ended before it was ever retained
    /// breaks its chain; if the core may not open it either, the sweep
    /// cannot tell it from an unrelated process and skips it. Members run
    /// as the core's user, so that needs a member that changed its own
    /// security descriptor. Conversely, an unrelated process the core may
    /// not open whose recorded parent ID was since reused by a member counts
    /// as a descendant, and keeps cleanup retrying until it ends.
    ///
    /// False when the snapshot is incomplete, a process could not be
    /// checked, or a descendant was refused.
    fn sweep(&mut self) -> bool {
        let Some(job) = self.job.as_ref() else {
            return false;
        };
        let Some(processes) = system_processes() else {
            return false;
        };
        let mut denied = Vec::new();
        for &(pid, _) in &processes {
            if self
                .members
                .iter()
                .any(|(known, handle)| *known == pid && !handle.signaled())
            {
                continue;
            }
            match retain(job.0, pid, self.label) {
                Retained::Member(handle) => self.members.push((pid, handle)),
                Retained::Gone => {}
                Retained::Denied => denied.push(pid),
                Retained::Unknown => return false,
            }
        }
        // Ancestry is checked only now, so that a member this sweep found
        // also roots the refused processes below it.
        let parents: HashMap<u32, u32> = processes.iter().copied().collect();
        let roots: Vec<u32> = self.members.iter().map(|(pid, _)| *pid).collect();
        !refuses_a_descendant(&denied, &parents, &roots)
    }

    /// True when every process seen in the job has terminated, the job has
    /// no active process and none joined during the check.
    fn gone(&mut self) -> bool {
        if hooks::cleanup_fault(self.label) {
            return false;
        }
        let Some((total, _)) = self.accounting() else {
            return false;
        };
        if !self.track() || (self.blind && !self.sweep()) {
            return false;
        }
        if !self.members.iter().all(|(_, handle)| handle.signaled()) {
            return false;
        }
        self.accounting() == Some((total, 0))
    }

    /// Terminate every process in the job. Every termination path comes
    /// here, so handles to the job's members are always opened first and
    /// their termination can be confirmed later. Windows has no polite
    /// stop, so `force` changes nothing.
    ///
    /// Requesting termination is separate from confirming it: one
    /// best-effort tracking pass runs first, then the job is always
    /// terminated, so a member that cannot be opened never keeps the tree
    /// running. A PID that could not be retained stays unresolved, and
    /// [`Self::gone`] confirms nothing until it is resolved. Returns true
    /// when the job was terminated.
    pub async fn stop(&mut self, _force: bool) -> bool {
        self.terminate()
    }

    fn terminate(&mut self) -> bool {
        if hooks::cleanup_fault(self.label) {
            return false;
        }
        self.track();
        if hooks::hide_members(self.label) {
            return true;
        }
        let Some(job) = &self.job else { return false };
        // SAFETY: the job handle is open.
        unsafe { TerminateJobObject(job.0, 1) != 0 }
    }

    /// Wait until the tree is gone, at most `limit`. A failed query is not
    /// a confirmation.
    pub async fn wait_settled(&mut self, limit: Duration) -> bool {
        poll_until(limit, || self.gone()).await
    }

    /// Terminate the job and check that every tracked process has
    /// terminated. A round whose tracking or termination failed is not a
    /// confirmation.
    pub async fn kill_and_confirm(&mut self) -> bool {
        self.stop(true).await && self.gone()
    }

    /// Restore the caller's console after confirmed job cleanup.
    pub fn restore_terminal(&mut self) -> io::Result<()> {
        // A provider that never resumed changed nothing, and the saved modes may be old.
        if self.suspended_thread.is_some() {
            // Forgotten too, so a later drop has nothing to wait for.
            self.console = None;
            return Ok(());
        }
        self.console
            .take()
            .map_or(Ok(()), |console| console.restore())
    }

    /// Close the job, which also ends anything still inside it.
    pub fn release(&mut self) {
        self.job = None;
    }
}

/// A dropped terminal run still gives the caller its console back.
impl Drop for Tree {
    fn drop(&mut self) {
        if self.console.is_none() {
            return;
        }
        // End the job first and see it gone, so nothing in it changes the console again.
        self.terminate();
        let end = std::time::Instant::now() + DROP_SETTLE;
        while !self.gone() && std::time::Instant::now() < end {
            std::thread::sleep(super::POLL);
        }
        // Closed also when not seen gone; a process still ending may change the modes once more.
        self.release();
        let _ = self.restore_terminal();
    }
}

/// How long a drop waits for the job to be gone before it restores the console.
const DROP_SETTLE: Duration = Duration::from_millis(500);
