//! `/clear` in a chat: the CLI goes on in a new session. A reset is followed
//! only when it names the prompt that is out; the next `init` then passes the
//! whole attestation again. Nothing of the old session acts or shows after it.

use super::*;

/// Sub-agents kept by name. Past this bound, every agent counts as old.
const AGENTS: usize = 4096;

#[derive(Default, Clone, Copy, PartialEq)]
enum Phase {
    #[default]
    Settled,
    /// The reset is accepted; the identity is unknown.
    AwaitingInit,
    Attesting,
}

#[derive(Default)]
pub(super) struct Cleared {
    phase: Phase,
    /// The IDs of the cleared sessions.
    sessions: HashSet<String>,
    /// The sub-agents seen since the last reset, and those of earlier sessions.
    agents: HashSet<String>,
    retired: HashSet<String>,
    resets: bool,
    overflow: bool,
}

impl Cleared {
    /// Whether the next `init` names the session after a reset.
    pub(super) fn awaits_init(&self) -> bool {
        self.phase == Phase::AwaitingInit
    }

    /// The `init` of the new session is being attested.
    pub(super) fn attesting(&mut self, id: &str) {
        self.sessions.remove(id);
        self.phase = Phase::Attesting;
    }

    /// The attestation is complete. True when it followed a reset.
    pub(super) fn settled(&mut self) -> bool {
        std::mem::take(&mut self.phase) == Phase::Attesting
    }

    /// Note who the frame names as a sub-agent.
    fn note_agent(&mut self, frame: &Value) {
        let started = frame["subtype"] == "task_started" && frame["task_type"] == "local_agent";
        let id = if started { &frame["task_id"] } else { &frame["request"]["agent_id"] };
        let Some(id) = id.as_str().filter(|id| !self.retired.contains(*id)) else {
            return;
        };
        if self.agents.len() < AGENTS {
            self.agents.insert(id.to_owned());
        } else {
            self.overflow = true;
        }
    }

    /// Whether the agent may belong to a cleared session.
    fn is_old_agent(&self, id: &str) -> bool {
        self.retired.contains(id) || self.overflow && self.resets && !self.agents.contains(id)
    }

    fn accept(&mut self, old: &str) {
        self.phase = Phase::AwaitingInit;
        self.resets = true;
        self.sessions.insert(old.to_owned());
        self.retired.extend(self.agents.drain());
        if self.retired.len() > AGENTS {
            self.retired.clear();
            self.overflow = true;
        }
    }
}

impl Connection<'_> {
    /// Take a frame that a reset decides about, before anything else reads it.
    /// True when nothing else may see it.
    pub(super) async fn observe_clear(&mut self, frame: &Value, closing: bool) -> Result<bool> {
        let kind = frame["type"].as_str();
        let asks = kind == Some("control_request") && frame["request"]["subtype"] == "can_use_tool";
        let agent = frame["request"]["agent_id"].as_str();
        if asks
            && (self.cleared.phase != Phase::Settled
                || agent.is_some_and(|agent| self.cleared.is_old_agent(agent)))
        {
            return self.deny_old(frame);
        }
        self.cleared.note_agent(frame);
        if kind == Some("conversation_reset") && !closing && !self.failed && self.follows(frame) {
            let old = frame["session_id"].as_str().expect("checked").to_owned();
            self.revoke_old_session(&old).await?;
            return Ok(true);
        }
        let session = frame["session_id"].as_str();
        let old = session.is_some_and(|id| {
            self.cleared.sessions.contains(id) && self.native_id.as_deref() != Some(id)
        });
        if self.cleared.awaits_init() {
            let ends_prompt = self.turn.as_ref().is_some_and(|turn| {
                codec::prompt_match(frame, &turn.prompt_id) == Some(true)
            });
            // A turn must not end while its session is unknown.
            if kind == Some("result") && (ends_prompt || !old) {
                return Err(codec::invalid().into());
            }
            if kind == Some("system") && frame["subtype"] == "init" {
                return Ok(false);
            }
        }
        if old && kind == Some("control_request") {
            return self.deny_old(frame);
        }
        Ok(old)
    }

    fn deny_old(&mut self, frame: &Value) -> Result<bool> {
        self.send(codec::deny(codec::id(&frame["request_id"])?, None, false))?;
        Ok(true)
    }

    /// Whether this reset answers the prompt that is out, in a chat with the
    /// user's own setup. The app relay never asks here.
    fn follows(&self, frame: &Value) -> bool {
        let answers = |turn: &Turn| {
            turn.outcome.is_none()
                && !turn.refused
                && frame["user_message_uuid"].as_str() == Some(turn.prompt_id.as_str())
        };
        let current = frame["session_id"].as_str().filter(|id| {
            is_session_id(id) && self.native_id.as_deref().is_none_or(|known| known == *id)
        });
        self.settings.configured.is_none()
            && self.verification.is_none()
            && self.cleared.phase == Phase::Settled
            && self.turn.as_ref().is_some_and(answers)
            && current.is_some()
    }

    /// End every authority of the old session: its requests and cards, its
    /// agents, its held frames and a turn the CLI started itself. The turn of
    /// the command stays open.
    async fn revoke_old_session(&mut self, old: &str) -> Result<()> {
        self.cleared.accept(old);
        self.native_id = None;
        self.title = None;
        self.attest_by = Some(control_deadline(hook_label!("claude-attestation")));
        self.events.ledger(|ledger| {
            ledger.verifying();
            ledger.process_ended();
        });
        // Held and unshown requests are refused before anything can place them.
        self.refuse_asked();
        let cli = self.turns.cli_turn();
        self.turns = attribution::Attribution::default();
        self.output = events::Events::default();
        if let Some(turn) = cli {
            self.events.stop_grants(turn);
        }
        self.sweep().await?;
        if let Some(turn) = cli {
            self.events.send(ProviderEvent::CliFinished(turn, "interrupted", None)).await?;
        }
        Ok(self.events.send(ProviderEvent::AgentsChanged).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn asked(agent: &str) -> Value {
        json!({"type":"control_request", "request":{"agent_id":agent}})
    }

    #[test]
    fn an_agent_of_a_cleared_session_stays_old() {
        let mut cleared = Cleared::default();
        cleared.note_agent(&asked("before"));
        cleared.accept("old-session");
        assert!(cleared.is_old_agent("before") && !cleared.is_old_agent("after"));
        // Past the bound, only an agent seen since the reset is not old.
        (0..=AGENTS).for_each(|number| cleared.note_agent(&asked(&number.to_string())));
        cleared.accept("new-session");
        cleared.note_agent(&asked("fresh"));
        assert!(cleared.is_old_agent("unknown") && !cleared.is_old_agent("fresh"));
    }
}
