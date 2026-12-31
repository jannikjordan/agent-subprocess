//! The usage guard's decision: the dated readings, then the admission.

use super::*;

/// What decides a guarded run, apart from the CLI's own statements.
#[derive(Clone)]
pub(crate) struct Policy {
    pub(crate) guard: Guard,
    pub(crate) route: Route,
    /// Claude's `.claude.json`.
    pub(crate) state: PathBuf,
    /// The admitted or refusing readings, for the result.
    pub(crate) readings: Arc<Mutex<Vec<Window>>>,
    pub(crate) stop: Stop,
    pub(crate) deadline: Instant,
}

impl Policy {
    pub(super) async fn snapshot(
        &self,
        login: &Login,
        sent: Clock,
        reported: Vec<Window>,
        verified: &AtomicBool,
    ) -> crate::base::failure::Result<Snapshot> {
        let wanted = reported.iter().any(|window| {
            self.route.covers(window.kind) && self.guard.threshold(window.kind).is_some()
        });
        #[cfg(test)]
        let wait = TEST_RECORD_WAIT.try_with(|wait| *wait).unwrap_or(RECORD_WAIT);
        #[cfg(not(test))]
        let wait = RECORD_WAIT;
        let until = Instant::now() + wait;
        loop {
            let path = self.state.clone();
            let (state, now) = bounded_fs(
                "claude-usage-record",
                self.deadline,
                "Claude's usage record could not be read.",
                move || Ok((State::load(&path), Clock::now())),
            ).await?;
            let named = state.names(login);
            verified.store(named, Ordering::Release);
            let sample = state.fetched(&reported).filter(|_| named);
            let snapshot = Snapshot::new(sent, now, sample, reported.clone(), &self.route);
            let settled = !wanted || !snapshot.readings(&self.guard, now).is_empty();
            if named && settled || Instant::now() >= until {
                return if named { Ok(snapshot) } else { Err(unverified().into()) };
            }
            tokio::time::sleep(RECORD_POLL).await;
        }
    }

    pub(super) fn admit(&self, snapshot: &Snapshot) -> Result<(), Failure> {
        if self.stop.is_set() {
            return Err(Failure::cancelled());
        }
        check_deadline(self.deadline)?;
        snapshot.admit(&self.guard, &mut self.readings.lock().unwrap())
    }
}
