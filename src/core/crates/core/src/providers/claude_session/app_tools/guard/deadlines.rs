//! What the guard waits for, and what it does when that time comes.

use super::*;

impl<'a> Guard<'a> {
    pub(in super::super) fn wake(&self) -> Option<Instant> {
        let phase = match self.phase {
            Phase::Starting => Some(self.startup),
            Phase::Prompted(by) if !self.revoked => Some(by),
            _ => None,
        };
        let reply = self.control.outstanding.as_ref().map(|(_, _, by)| *by);
        [phase, reply, self.next_status].into_iter().flatten().min()
    }

    /// Apply what [`Guard::wake`] waited for and return the next request.
    /// `lost` tells whether an app server has stopped.
    pub(in super::super) fn tick(&mut self, lost: bool) -> Result<Option<Value>> {
        let now = Instant::now();
        match self.phase {
            Phase::Starting if now >= self.startup => {
                self.proven_or_refused()?;
                return Err(startup_unattested().into());
            }
            Phase::Prompted(by) if now >= by && !self.revoked => {
                return Err(Failure::protocol(
                    "Claude did not send app_tools system/init before its deadline.",
                )
                .into());
            }
            _ => {}
        }
        if self.control.overdue() {
            self.proven_or_refused()?;
        }
        self.check_overdue(lost)?;
        if self.next_status.is_none_or(|at| now < at) {
            return Ok(None);
        }
        self.next_status = None;
        let by = if self.phase == Phase::Starting {
            self.startup
        } else {
            let by = now + status_limit();
            self.deadline.map_or(by, |deadline| deadline.min(by))
        };
        if self.proof.is_some() && !self.proven {
            return Ok(Some(self.control.request("get_settings", by)));
        }
        self.status_follows_handshake = self.relay.ready();
        Ok(Some(self.control.request("mcp_status", by)))
    }

    /// While the proof is open, what is missing or wrong is its refusal.
    pub(in super::super) fn proven_or_refused(&self) -> Result<()> {
        match &self.proof {
            Some(proof) if !self.proven => Err(proof.unproven().into()),
            _ => Ok(()),
        }
    }

    /// A missing reply alone says nothing about the app servers. The core
    /// watches those itself, and their loss is the better explanation.
    pub(super) fn check_overdue(&self, lost: bool) -> Result<()> {
        if !self.control.overdue() {
            return Ok(());
        }
        Err(if !self.prompt_sent() {
            Failure::unsupported("Claude did not return the required app_tools control reply.")
        } else if self.deadline.is_some_and(|by| Instant::now() >= by) {
            Failure::timeout()
        } else if lost {
            server_error(true)
        } else {
            app_failure(
                "app_mcp_timeout",
                "Claude did not report its MCP servers in time.",
            )
        }
        .into())
    }
}
