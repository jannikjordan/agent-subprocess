//! The state every provider write is ordered against, and the session claim.

use super::*;

/// Cancel ends one Codex sub-agent. Claude's interrupt stops the whole tree.
pub(super) fn cancels_one(provider: Option<Provider>, key: &approval::Key) -> bool {
    provider == Some(Provider::Codex) && key.owner.is_some()
}

// The adapter serializes native request publication, dispatch and input cutoff.
pub(super) struct ProviderState {
    pub(super) live: Vec<approval::Live>,
    pub(super) policy: Option<String>,
    pub(super) approvals_changed: watch::Sender<()>,
    pub(super) writing: Option<WritingApproval>,
    pub(super) next_instance: u64,
    /// The user turns, and what may be granted to whom.
    pub(super) ledger: authority::Ledger,
    /// Which CLI it is: a Codex cancel ends one sub-agent only.
    pub(super) provider: Option<Provider>,
    pub(super) app_turn_deadline: Option<(u64, Instant)>,
    pub(super) connected: bool,
    pub(super) draining: bool,
    pub(super) input_closed: bool,
    pub(super) graceful_close_deadline: Option<Instant>,
    /// A stop of a close that nothing had failed before was written completely.
    pub(super) close_stop_written: bool,
    pub(super) account: crate::account::auth::Evidence,
}

impl Default for ProviderState {
    fn default() -> Self {
        Self {
            live: Vec::new(),
            policy: None,
            approvals_changed: watch::channel(()).0,
            writing: None,
            next_instance: 0,
            ledger: authority::Ledger::new(
                Provider::Claude,
                authority::ChildRequests::AsBefore,
                false,
            ),
            provider: None,
            app_turn_deadline: None,
            connected: true,
            draining: false,
            input_closed: false,
            graceful_close_deadline: None,
            close_stop_written: false,
            account: crate::account::auth::Evidence::default(),
        }
    }
}

impl ProviderState {
    /// Adapter tests send turns without the driver that opens them.
    #[cfg(test)]
    pub(super) fn with_open_turns(turns: u64) -> Self {
        let mut state = Self::default();
        (1..=turns).for_each(|turn| state.ledger.turn_opened(turn));
        state
    }

    /// End what the user turn grants. `u64::MAX` revokes every grant.
    pub(super) fn stop_grants(&mut self, turn: u64) {
        if turn == u64::MAX {
            self.ledger.close();
        } else {
            self.ledger.turn_closed(turn);
        }
        self.approvals_changed.send_replace(());
    }

    pub(super) fn turn_closed(&self, turn: u64) -> bool {
        self.ledger.is_turn_closed(turn)
    }

    /// The ledger judges the request it knows. The others last as long as
    /// their user turn.
    pub(super) fn closed(&self, key: &approval::Key) -> bool {
        match key.ticket {
            Some(ticket) => !self.ledger.verdict(ticket, Instant::now()),
            None => self.turn_closed(key.turn),
        }
    }

    /// A reply could not be written. A sub-agent's own request closes no turn.
    pub(super) fn stop_turn_grants(&mut self, key: &approval::Key) {
        if key.detached() {
            self.approvals_changed.send_replace(());
        } else {
            self.stop_grants(key.turn);
        }
    }

    /// Revoke every sub-agent of the turns so far, also those reported later.
    pub(super) fn revoke_agents(&mut self) {
        if self.ledger.stop() {
            self.approvals_changed.send_replace(());
        }
    }

    /// A cancel or an accepted plan is about to reach the CLI: revoke what it
    /// ends before another reply can be written.
    pub(super) fn end_authority(&mut self, key: &approval::Key) {
        if cancels_one(self.provider, key) {
            // The ledger ended that one run at the answer.
            self.stop_turn_grants(key);
        } else {
            // The whole tree ends, so no open turn grants anything either.
            self.revoke_agents();
            self.ledger.close_turns();
            self.approvals_changed.send_replace(());
        }
    }

    pub(super) fn check_replacement(&self, matches: impl Fn(&approval::Key) -> bool) -> Result<()> {
        if self.live.iter().any(|key| {
            self.writing
                .as_ref()
                .is_some_and(|write| write.instance == key.key.instance)
                && matches(&key.key)
        }) {
            return Err(Failure::protocol(
                "The provider reused an approval being written.",
            ));
        }
        Ok(())
    }
}

/// The driver owns the claims until the adapter and its process tree have
/// stopped. The last one is the current session's; earlier ones are only left
/// while a new session is being published.
pub(super) struct WriterClaim {
    pub(super) store: Store,
    pub(super) held: Arc<Mutex<Vec<Claim>>>,
}

impl WriterClaim {
    pub(super) fn new(store: Store, held: Option<Claim>) -> Self {
        Self {
            store,
            held: Arc::new(Mutex::new(held.into_iter().collect())),
        }
    }

    pub(super) async fn confirm(
        &self,
        id: Option<&str>,
        stop: &Stop,
        deadline: Option<Instant>,
    ) -> Result<()> {
        if let Some(current) = self.held.lock().unwrap().last() {
            return current.verify_id(id);
        }
        match id {
            Some(id) => self.take(id, stop, deadline).await,
            None => Ok(()),
        }
    }

    /// Claim the session a reset left, if none is held yet.
    pub(super) async fn claim_left(&self, id: &str, stop: &Stop, deadline: Instant) -> Result<()> {
        if self.held.lock().unwrap().is_empty() {
            self.take(id, stop, Some(deadline)).await?;
        }
        Ok(())
    }

    /// Claim the session the CLI went on in, and keep the earlier claim.
    pub(super) async fn switch(&self, id: &str, stop: &Stop, deadline: Instant) -> Result<()> {
        let same = self.held.lock().unwrap().last().is_some_and(|held| held.verify_id(Some(id)).is_ok());
        if same {
            return Ok(());
        }
        self.take(id, stop, Some(deadline)).await
    }

    async fn take(&self, id: &str, stop: &Stop, deadline: Option<Instant>) -> Result<()> {
        let budget = crate::base::hooks::session_control_timeout(hook_label!("session-writer-claim"))
            .unwrap_or(CONTROL_TIMEOUT);
        let claim_by = Instant::now() + budget;
        let held = Arc::clone(&self.held);
        let due = deadline.map_or(claim_by, |due| due.min(claim_by));
        self.store
            .claim_into(id, stop, due, move |claim| held.lock().unwrap().push(claim))
            .await
            .map_err(crate::base::failure::Error::into_failure)?;
        Ok(())
    }

    /// Release the claims taken before the one of `id`.
    pub(super) fn release_before(&self, id: Option<&str>) -> Result<()> {
        let mut held = self.held.lock().unwrap();
        let earlier = held.iter().position(|claim| claim.verify_id(id).is_ok()).unwrap_or(0);
        for claim in held.drain(..earlier) {
            Claim::release(Some(claim))?;
        }
        Ok(())
    }

    pub(super) fn release(&self) -> Result<()> {
        let held = std::mem::take(&mut *self.held.lock().unwrap());
        for claim in held {
            Claim::release(Some(claim))?;
        }
        Ok(())
    }
}

/// The claims a new identity replaces. Who publishes the identity releases them.
pub(crate) struct Replaced(pub(super) Arc<WriterClaim>);

impl Replaced {
    pub(super) fn release(&self, current: Option<&str>) -> Result<()> {
        self.0.release_before(current)
    }
}

#[cfg(test)]
mod claim_tests {
    use super::*;
    use crate::system::platform::TemporaryDirectory;
    use crate::system::process::{StopReason, stop_channel};

    const ID: [&str; 3] = [
        "00000000-0000-4000-8000-00000000000a",
        "00000000-0000-4000-8000-00000000000b",
        "00000000-0000-4000-8000-00000000000c",
    ];

    fn writer(root: &TemporaryDirectory) -> WriterClaim {
        let path = crate::system::platform::resolve(root.path()).unwrap();
        let store = Store::new(Provider::Claude, Some(path.clone())).with_fixture_namespace(path);
        WriterClaim::new(store, None)
    }

    fn soon() -> Instant {
        Instant::now() + CONTROL_TIMEOUT
    }

    /// Whether another writer can claim `id` now.
    async fn free(root: &TemporaryDirectory, id: &str) -> bool {
        let (_signal, stop) = stop_channel();
        let other = writer(root);
        let free = other.confirm(Some(id), &stop, Some(soon())).await.is_ok();
        other.release().unwrap();
        free
    }

    #[tokio::test]
    async fn a_claim_cancelled_while_it_is_taken_stays_until_the_cleanup() {
        let root = TemporaryDirectory::for_test();
        let claims = writer(&root);
        let (cancel, stop) = stop_channel();
        let held = Arc::clone(&claims.held);
        let taken = claims.store.claim_into(ID[0], &stop, soon(), move |claim| {
            held.lock().unwrap().push(claim);
            cancel.request(StopReason::Cancel);
        });
        assert!(taken.await.is_err());
        assert!(!free(&root, ID[0]).await);
        claims.release().unwrap();
        assert!(free(&root, ID[0]).await);
    }

    #[tokio::test]
    async fn a_published_identity_releases_only_the_claims_before_its_own() {
        let root = TemporaryDirectory::for_test();
        let claims = writer(&root);
        let (_signal, stop) = stop_channel();
        // A first message `/clear`: the session that is left was never claimed.
        claims.claim_left(ID[0], &stop, soon()).await.unwrap();
        claims.switch(ID[1], &stop, soon()).await.unwrap();
        claims.switch(ID[2], &stop, soon()).await.unwrap();
        claims.release_before(Some(ID[1])).unwrap();
        assert!(free(&root, ID[0]).await);
        assert!(!free(&root, ID[1]).await && !free(&root, ID[2]).await);
        claims.release().unwrap();
        assert!(free(&root, ID[2]).await);
    }
}
