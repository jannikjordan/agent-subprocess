//! `/clear` in a chat: the CLI goes on in a new session. Every native session is
//! one generation. A reset opens the next one, which counts once its `init`
//! passes the whole attestation and the claim; nothing of an earlier one acts
//! or shows again. A frame is checked for its generation here, before anything
//! else reads it.

use super::replay::ReplayWindow;
use super::*;

/// Sub-agents kept by name in one generation and as retired.
const AGENTS: usize = 4096;

#[derive(Default, Clone, Copy, PartialEq)]
enum Phase {
    #[default]
    Settled,
    /// The reset is accepted; the identity is unknown.
    AwaitingInit,
    Attesting,
}

/// What a frame may still do.
#[derive(Debug, PartialEq)]
enum Admission {
    Pass,
    /// Kept until the new session is attested and claimed.
    Hold,
    /// A question that no one is asked.
    Deny,
    Drop,
}

#[derive(Default)]
pub(super) struct Cleared {
    phase: Phase,
    /// The native sessions a reset left. None of them is current again.
    sessions: HashSet<String>,
    /// The last one left, whose claim the new one replaces.
    left: Option<String>,
    /// The sub-agents with a start record in this generation.
    started: HashSet<String>,
    /// Those of earlier generations.
    retired: ReplayWindow<String, AGENTS>,
}

impl Cleared {
    /// Whether the next `init` names the session after a reset.
    pub(super) fn awaits_init(&self) -> bool {
        self.phase == Phase::AwaitingInit
    }

    /// The `init` of the new session is being attested. Returns the session
    /// that was left.
    pub(super) fn attesting(&mut self) -> Option<String> {
        self.phase = Phase::Attesting;
        self.left.clone()
    }

    /// The attestation is complete. True when it followed a reset.
    pub(super) fn settled(&mut self) -> bool {
        std::mem::take(&mut self.phase) == Phase::Attesting
    }

    fn is_retired_session(&self, id: Option<&str>) -> bool {
        id.is_some_and(|id| self.sessions.contains(id))
    }

    /// After a reset an agent counts only with a start record of its generation.
    fn is_current_agent(&self, id: &str) -> bool {
        self.sessions.is_empty() || self.started.contains(id)
    }

    /// What `frame` may do; `native` is the ID of the current session.
    fn admit(&mut self, frame: &Value, native: Option<&str>, closing: bool) -> Admission {
        let session = frame["session_id"].as_str();
        let kind = frame["type"].as_str();
        let request = kind == Some("control_request");
        let asks = request && frame["request"]["subtype"] == "can_use_tool";
        let task = frame["task_id"].as_str().filter(|_| kind == Some("system"));
        let unknown = frame["request"]["agent_id"]
            .as_str()
            .is_some_and(|agent| asks && !self.is_current_agent(agent));
        if self.is_retired_session(session)
            || unknown
            || task.is_some_and(|task| self.retired.contains(task))
        {
            return if request { Admission::Deny } else { Admission::Drop };
        }
        if frame["subtype"] == "task_started"
            && frame["task_type"] == "local_agent"
            && session.is_some()
            && session == native
            && self.started.len() < AGENTS
            && let Some(task) = task
        {
            self.started.insert(task.to_owned());
        }
        match (self.phase, kind) {
            (Phase::Settled, _) | (_, Some("control_response" | "control_cancel_request")) => {
                Admission::Pass
            }
            (_, Some("control_request")) => Admission::Deny,
            (_, Some("system")) if frame["subtype"] == "commands_changed" => Admission::Pass,
            (Phase::Attesting, _) if !closing => Admission::Hold,
            _ => Admission::Drop,
        }
    }

    fn accept(&mut self, old: &str) {
        self.phase = Phase::AwaitingInit;
        self.sessions.insert(old.to_owned());
        self.left = Some(old.to_owned());
        for agent in self.started.drain() {
            self.retired.insert(agent);
        }
    }
}

impl Connection<'_> {
    /// Take a frame that its generation decides about. True when nothing else
    /// may see it now.
    pub(super) async fn observe_clear(&mut self, frame: &Value, closing: bool) -> Result<bool> {
        let kind = frame["type"].as_str();
        if kind == Some("conversation_reset") && !closing && !self.failed {
            // Which session follows two resets is not known.
            if self.cleared.phase != Phase::Settled {
                return Err(codec::invalid().into());
            }
            if self.follows(frame) {
                let old = frame["session_id"].as_str().expect("checked").to_owned();
                self.revoke_old_session(&old).await?;
                return Ok(true);
            }
        }
        if self.cleared.awaits_init() {
            let prompt = self.turn.as_ref().map(|turn| turn.prompt_id.as_str());
            let names = prompt.and_then(|prompt| codec::prompt_match(frame, prompt));
            let retired = self.cleared.is_retired_session(frame["session_id"].as_str());
            if kind == Some("system") && frame["subtype"] == "init" {
                return if retired || names == Some(false) {
                    Err(Failure::unsupported("Claude reported a different session ID.").into())
                } else {
                    Ok(false)
                };
            }
            // A turn must not end while its session is unknown.
            if kind == Some("result") && (names == Some(true) || !retired) {
                return Err(codec::invalid().into());
            }
        }
        match self.cleared.admit(frame, self.native_id.as_deref(), closing) {
            Admission::Pass => return Ok(false),
            Admission::Hold => self.hold(frame.clone())?,
            Admission::Deny => {
                self.send(codec::deny(codec::id(&frame["request_id"])?, None, false))?
            }
            Admission::Drop => {}
        }
        Ok(true)
    }

    /// Whether this reset answers the prompt that is out, in a chat with the
    /// user's own setup. The app relay never asks here.
    fn follows(&self, frame: &Value) -> bool {
        let answers = |turn: &Turn| {
            turn.outcome.is_none()
                && !turn.refused
                && codec::prompt_match(frame, &turn.prompt_id) == Some(true)
        };
        let current = frame["session_id"].as_str().filter(|id| {
            is_session_id(id)
                && !self.cleared.sessions.contains(*id)
                && self.native_id.as_deref().is_none_or(|known| known == *id)
        });
        frame["trigger"] == "clear"
            && self.settings.configured.is_none()
            && self.verification.is_none()
            && self.turn.as_ref().is_some_and(answers)
            && current.is_some()
    }

    /// End everything of the old session: its requests and cards, its agents,
    /// its tool calls, its held frames and a turn the CLI started itself. The
    /// turn of the command stays open.
    async fn revoke_old_session(&mut self, old: &str) -> Result<()> {
        self.cleared.accept(old);
        self.native_id = None;
        self.title = None;
        self.attest_by = Some(control_deadline(hook_label!("claude-attestation")));
        self.events.ledger(|ledger| {
            ledger.verifying();
            ledger.new_generation();
        });
        // Held and unshown requests are refused before anything can place them.
        self.refuse_asked()?;
        let cli = self.turns.cli_turn();
        self.turns = attribution::Attribution::default();
        if let Some(turn) = cli {
            self.events.stop_grants(turn);
        }
        // The turn of the command still takes events.
        if let Some(turn) = &self.turn {
            self.output.end_calls(self.events, turn.id).await?;
        }
        self.output = events::Events::default();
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
        json!({"type":"control_request", "request":{"subtype":"can_use_tool", "agent_id":agent}})
    }

    fn started(task: &str, session: &str) -> Value {
        json!({"type":"system", "subtype":"task_started", "task_type":"local_agent",
            "task_id":task, "session_id":session})
    }

    #[test]
    fn an_agent_counts_only_with_a_start_of_its_generation() {
        let mut cleared = Cleared::default();
        let admit = |cleared: &mut Cleared, frame: &Value| cleared.admit(frame, Some("new"), false);
        assert_eq!(admit(&mut cleared, &asked("early")), Admission::Pass);
        cleared.admit(&started("before", "old"), Some("old"), false);
        cleared.accept("old");
        cleared.settled();
        for agent in ["before", "early", "unseen"] {
            assert_eq!(admit(&mut cleared, &asked(agent)), Admission::Deny);
        }
        assert_eq!(admit(&mut cleared, &started("before", "new")), Admission::Drop);
        assert_eq!(admit(&mut cleared, &started("after", "new")), Admission::Pass);
        assert_eq!(admit(&mut cleared, &asked("after")), Admission::Pass);
    }

    #[test]
    fn a_candidate_session_passes_only_control_traffic() {
        let mut cleared = Cleared::default();
        cleared.accept("old");
        let text = json!({"type":"assistant", "session_id":"new"});
        let answered = json!({"type":"control_response"});
        assert_eq!(cleared.admit(&text, None, false), Admission::Drop);
        cleared.attesting();
        assert_eq!(cleared.admit(&text, Some("new"), false), Admission::Hold);
        assert_eq!(cleared.admit(&text, Some("new"), true), Admission::Drop);
        assert_eq!(cleared.admit(&asked("any"), Some("new"), false), Admission::Deny);
        assert_eq!(cleared.admit(&answered, Some("new"), false), Admission::Pass);
    }

    #[tokio::test]
    async fn a_reset_whose_refusals_cannot_be_queued_fails_the_session() {
        let settings = Settings {
            child_requests: crate::session::authority::ChildRequests::AsBefore,
            provider_turns: false,
            configured: None,
            cwd: String::new(),
            selection: ModelSelection { model: None, effort: None },
            environment: vec![],
            mode: "ask".into(),
            resume: None,
            title: None,
            generation: 1,
            ephemeral: true,
        };
        let (events, _received) = ProviderEvents::for_test();
        let store = Store::new(Provider::Claude, None);
        let (input, _unread) = tokio::io::duplex(64);
        let (_stdout, output) = tokio::io::duplex(64);
        let input: crate::system::process::ChildInput = Box::new(input);
        let mut connection =
            Connection::new(&settings, &events, &store, false, input, Box::new(output));
        while connection.send(json!({"type":"keep_alive"})).is_ok() {}
        connection.asked.insert(1, json!({"request_id":"held"}));
        assert!(connection.revoke_old_session("old").await.is_err());
    }
}
