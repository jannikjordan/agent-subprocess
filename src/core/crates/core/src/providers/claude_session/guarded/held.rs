//! The records while the prompt is held, up to its release.

use super::*;
use crate::providers::claude_session::proof::{names_a_personal_account, rules_out_organization};

impl GuardedTurn {
    pub(super) fn held_record(
        &mut self,
        record: &[u8],
        on_delivery: impl FnOnce() + Send + 'static,
    ) -> Result<Reply, Failure> {
        let message = strict_record(record, MAX_RECORD).map_err(|_| self.broken())?;
        if let Some(proof) = &self.proof
            && changes_the_session(&message)
        {
            return Err(proof.refuse("Claude changed its session before the prompt"));
        }
        if let Some(proof) = &self.proof {
            proof.lifecycle(&message, &self.prompt_id)?;
        }
        if !super::codec::is_activity(&message) {
            return Ok(Reply::Nothing);
        }
        if !self.asked.load(Ordering::Acquire) {
            return Err(self.broken());
        }
        let reply = &message["response"];
        let result = &reply["response"];
        if message["type"] != "control_response" || reply["subtype"] != "success" || !result.is_object() {
            return Err(self.broken());
        }
        match (self.stage, reply["request_id"].as_str()) {
            (Stage::Initialize, Some("initialize")) => {
                // Without a prompt the proof judges a version. An account that
                // cannot show it says nothing about that.
                if self.judges_a_version() && !names_a_personal_account(result) {
                    return Err(self.broken());
                }
                if let Some(proof) = &self.proof {
                    proof.initialized(result)?;
                }
                if matches!(self.hold, Some(Hold::Usage(_))) {
                    self.login = Some(Login::read(result).ok_or_else(unverified)?);
                }
                if self.proof.as_ref().is_some_and(Proof::asks_settings) {
                    Ok(self.ask(Stage::Settings, "settings", json!({"subtype":"get_settings"})))
                } else {
                    // A key is named in this answer, so it settles the sign-in.
                    if self.proof.is_some() {
                        self.verified.store(true, Ordering::Release);
                    }
                    self.after_proof(on_delivery)
                }
            }
            (Stage::Settings, Some("settings")) => {
                if self.judges_a_version() && !rules_out_organization(result) {
                    return Err(self.broken());
                }
                self.proof.as_ref().ok_or_else(probe_failed)?.settings(result)?;
                Ok(self.ask(Stage::Servers, "mcp", json!({"subtype":"mcp_status"})))
            }
            (Stage::Servers, Some("mcp")) => {
                self.proof.as_ref().ok_or_else(probe_failed)?.no_servers(result)?;
                self.after_proof(on_delivery)
            }
            (Stage::Usage, Some("usage")) => {
                let reported = claude_readings(result)?;
                self.stage = Stage::Admission;
                let release = self.release(reported, on_delivery)?;
                Ok(Reply::Prepare(self.revocable(release), Arc::clone(&self.delivered)))
            }
            _ => Err(self.broken()),
        }
    }

    fn judges_a_version(&self) -> bool {
        matches!(self.hold, Some(Hold::Nothing))
    }

    /// What an answer that does not fit the exchange means.
    fn broken(&self) -> Failure {
        self.proof.as_ref().map_or_else(probe_failed, Proof::unproven)
    }

    /// The release of a proven prompt asks at every write whether it still holds.
    fn revocable(&self, release: Prepared) -> Prepared {
        if self.proof.is_none() {
            return release;
        }
        let phase = Arc::clone(&self.phase);
        let revoked = self.broken();
        Box::pin(async move {
            let mut released = release.await?;
            let mut gate = released.gate;
            released.gate = Box::new(move || {
                if phase.load(Ordering::Acquire) != RELEASED {
                    return Err(revoked.clone());
                }
                gate()
            });
            Ok(released)
        })
    }

    fn ask(&mut self, stage: Stage, id: &str, request: Value) -> Reply {
        self.stage = stage;
        let frame = line(&json!({
            "type":"control_request", "request_id":id, "request":request,
        }));
        if self.proof.is_none() {
            return Reply::Send(frame);
        }
        // An answer counts only after its own request was written.
        self.asked = Arc::default();
        Reply::SendGuarded(frame, Box::new(|| Ok(())), Arc::clone(&self.asked))
    }

    /// Ask for the usage, or release a prompt that only the proof held.
    fn after_proof(
        &mut self,
        on_delivery: impl FnOnce() + Send + 'static,
    ) -> Result<Reply, Failure> {
        if self.judges_a_version() {
            // Whatever the CLI says from here on contradicts the proof.
            self.stage = Stage::Finished;
            self.delivered.store(true, Ordering::Release);
            return Ok(Reply::Close);
        }
        if matches!(self.hold, Some(Hold::Usage(_))) {
            self.sent = Some(Clock::now());
            let request = json!({"subtype":"get_usage","skip_behaviors":true});
            return Ok(self.ask(Stage::Usage, "usage", request));
        }
        let Some(Hold::Gate(gate)) = self.hold.take() else {
            return Err(probe_failed());
        };
        self.stage = Stage::Admission;
        let prompt = std::mem::take(&mut self.prompt);
        let phase = Arc::clone(&self.phase);
        let release: Prepared = Box::pin(async move {
            phase.compare_exchange(HELD, RELEASED, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| probe_failed())?;
            Ok(crate::system::process::Released { data: prompt, gate, delivered: Box::new(on_delivery) })
        });
        Ok(Reply::Prepare(self.revocable(release), Arc::clone(&self.delivered)))
    }

    fn release(
        &mut self,
        reported: Vec<Window>,
        on_delivery: impl FnOnce() + Send + 'static,
    ) -> Result<Prepared, Failure> {
        let (login, sent) = self.login.take().zip(self.sent).ok_or_else(probe_failed)?;
        let Some(Hold::Usage(policy)) = &self.hold else {
            return Err(probe_failed());
        };
        let policy = Policy::clone(policy);
        let prompt = std::mem::take(&mut self.prompt);
        let (phase, verified) = (Arc::clone(&self.phase), Arc::clone(&self.verified));
        Ok(Box::pin(async move {
            let snapshot = policy.snapshot(&login, sent, reported, &verified).await?;
            policy.admit(&snapshot)?;
            phase.compare_exchange(HELD, RELEASED, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| probe_failed())?;
            let gate: InputGate = Box::new(move || policy.admit(&snapshot));
            Ok(crate::system::process::Released { data: prompt, gate, delivered: Box::new(on_delivery) })
        }))
    }
}
