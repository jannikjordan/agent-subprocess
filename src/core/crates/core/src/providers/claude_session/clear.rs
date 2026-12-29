//! `/clear` in a chat: the CLI goes on in a new session. Every native session is
//! one generation. Accepting the reset is one step: the old claim is held, the
//! old identity is withdrawn and everything of it ends. The new session counts
//! once its `init` passes the whole attestation and the claim; until then its
//! frames wait. A frame is checked for its generation here, before anything
//! else reads it, and agent activity counts only with proof from the current
//! generation.

use super::*;

/// Sub-agents, their runs and their spawning calls kept by name in one
/// generation, and the retired agents and runs of the whole chat.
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
    /// The tasks with a start record in this generation.
    started: HashSet<String>,
    /// The calls of this generation that can start a sub-agent.
    calls: HashSet<String>,
    /// The tasks of earlier generations. None of them counts again.
    retired: HashSet<String>,
    /// The runs of the tasks of this generation, and of earlier ones.
    runs: HashSet<String>,
    retired_runs: HashSet<String>,
    /// This generation had more tasks, runs or calls than are kept by name.
    overflowed: bool,
    /// The agents of earlier generations that Claude was told to stop.
    stopping: HashSet<String>,
}

/// The ID of the request that stops an agent left behind.
fn stop_id(task: &str) -> String {
    format!("clear-{task}")
}

/// Keep one name of this generation, or note that there are too many.
fn keep(set: &mut HashSet<String>, overflowed: &mut bool, id: &Value) {
    match id.as_str() {
        Some(id) if set.len() < AGENTS => {
            set.insert(id.to_owned());
        }
        Some(id) => *overflowed |= !set.contains(id),
        None => {}
    }
}

impl Cleared {
    /// Whether the next `init` names the session after a reset.
    pub(super) fn awaits_init(&self) -> bool {
        self.phase == Phase::AwaitingInit
    }

    /// The `init` of the new session is being attested.
    pub(super) fn attesting(&mut self) {
        self.phase = Phase::Attesting;
    }

    /// The attestation is complete. True when it followed a reset.
    pub(super) fn settled(&mut self) -> bool {
        std::mem::take(&mut self.phase) == Phase::Attesting
    }

    /// The agent that this frame confirms as stopped: Claude accepted the
    /// request, or reports the agent's end.
    fn confirmed(&mut self, frame: &Value) -> Option<String> {
        let response = &frame["response"];
        let task = if frame["type"] == "control_response" && response["subtype"] == "success" {
            let id = response["request_id"].as_str()?;
            self.stopping.iter().find(|task| stop_id(task) == id)?.clone()
        } else {
            let ended = frame["subtype"] == "task_notification"
                || frame["subtype"] == "task_updated"
                    && matches!(
                        frame["patch"]["status"].as_str(),
                        Some("completed" | "failed" | "killed")
                    );
            frame["task_id"].as_str().filter(|_| frame["type"] == "system" && ended)?.to_owned()
        };
        self.stopping.remove(&task).then_some(task)
    }

    /// Whether the frame names a run of a session that a reset left, whatever
    /// its origin says it is.
    pub(super) fn left_run(&self, frame: &Value) -> bool {
        frame["origin"]["runId"]
            .as_str()
            .is_some_and(|run| self.retired_runs.contains(run))
    }

    fn is_retired_session(&self, id: Option<&str>) -> bool {
        id.is_some_and(|id| self.sessions.contains(id))
    }

    /// Whether the frame is agent activity that no start of this generation
    /// proves. Before the first reset everything is of this generation. A
    /// result of a left run passes in the current session alone: the
    /// attribution decides it first.
    fn is_unproven(&self, frame: &Value, native: Option<&str>) -> bool {
        if self.sessions.is_empty() {
            return false;
        }
        let request = &frame["request"];
        let asker = request["agent_id"]
            .as_str()
            .filter(|_| request["subtype"] == "can_use_tool");
        let task = frame["task_id"].as_str().filter(|_| frame["type"] == "system");
        let parent = frame["parent_tool_use_id"].as_str();
        let of_old_agent = frame["agent_id"].as_str().is_some_and(|agent| self.retired.contains(agent));
        of_old_agent
            || self.left_run(frame)
                && (frame["type"] != "result"
                    || native.is_none()
                    || frame["session_id"].as_str() != native)
            || asker.is_some_and(|agent| !self.started.contains(agent))
            || task.is_some_and(|task| {
                self.retired.contains(task)
                    || frame["subtype"] != "task_started" && !self.started.contains(task)
            })
            || parent.is_some_and(|call| !self.calls.contains(call))
    }

    /// Remember the starts that this frame of the current session proves.
    fn record(&mut self, frame: &Value, native: Option<&str>) {
        let replayed = frame["isReplay"] == true;
        if replayed || native.is_none() || frame["session_id"].as_str() != native {
            return;
        }
        if frame["subtype"] == "task_started" {
            keep(&mut self.started, &mut self.overflowed, &frame["task_id"]);
            keep(&mut self.calls, &mut self.overflowed, &frame["tool_use_id"]);
            keep(&mut self.runs, &mut self.overflowed, &frame["run_id"]);
        }
        let assistant = frame["type"] == "assistant";
        let blocks = frame["message"]["content"].as_array().filter(|_| assistant);
        for block in blocks.into_iter().flatten() {
            if block["type"] == "tool_use"
                && block["name"].as_str().is_some_and(agents::is_spawn_tool)
            {
                keep(&mut self.calls, &mut self.overflowed, &block["id"]);
            }
        }
    }

    /// What `frame` may do; `native` is the ID of the current session. Entries
    /// of a task list that nothing proves are taken out.
    fn admit(&mut self, frame: &mut Value, native: Option<&str>, closing: bool) -> Admission {
        let kind = frame["type"].as_str();
        let request = kind == Some("control_request");
        let refused = if request { Admission::Deny } else { Admission::Drop };
        if self.is_retired_session(frame["session_id"].as_str()) {
            return refused;
        }
        if self.phase != Phase::Settled {
            return match kind {
                Some("control_response" | "control_cancel_request") => Admission::Pass,
                _ if request => Admission::Deny,
                _ if closing => Admission::Drop,
                _ => Admission::Hold,
            };
        }
        if self.is_unproven(frame, native) {
            return refused;
        }
        self.record(frame, native);
        if !self.sessions.is_empty()
            && let Some(tasks) = frame.get_mut("tasks").and_then(Value::as_array_mut)
        {
            tasks.retain(|task| {
                task["task_id"]
                    .as_str()
                    .is_some_and(|id| self.started.contains(id))
            });
        }
        Admission::Pass
    }

    /// Open the next generation. Fails when the retired agents could not all
    /// be remembered; `old` is no current session then either.
    fn accept(&mut self, old: &str) -> Result<()> {
        self.sessions.insert(old.to_owned());
        if self.overflowed
            || self.retired.len() + self.started.len() > AGENTS
            || self.retired_runs.len() + self.runs.len() > AGENTS
        {
            return Err(Failure::unsupported(
                "The chat started too many sub-agents to be cleared.",
            )
            .into());
        }
        self.phase = Phase::AwaitingInit;
        self.retired.extend(self.started.drain());
        self.retired_runs.extend(self.runs.drain());
        self.calls.clear();
        Ok(())
    }
}

/// The state after a settled reset that left `session`.
#[cfg(all(test, unix))]
pub(super) fn left(session: &str) -> Cleared {
    let mut cleared = Cleared::default();
    cleared.accept(session).expect("no retired agents");
    cleared.attesting();
    cleared.settled();
    cleared
}

impl Connection<'_> {
    /// Take a frame that its generation decides about. True when nothing else
    /// may see it now.
    pub(super) async fn observe_clear(&mut self, frame: &mut Value, closing: bool) -> Result<bool> {
        if let Some(task) = self.cleared.confirmed(frame) {
            self.events.ledger(|ledger| ledger.stop_confirmed(&task));
            self.events.send(ProviderEvent::AgentsChanged).await?;
            return Ok(true);
        }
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
            Admission::Hold => {
                if self.deferred.len() >= CONTROL_QUEUE {
                    return Err(Failure::protocol(
                        "Claude sent too much before the new session was attested.",
                    )
                    .into());
                }
                self.hold(frame.clone())?;
            }
            Admission::Deny => {
                let id = codec::id(&frame["request_id"])?.to_owned();
                self.replace(&id).await?;
                self.send(codec::deny(&id, None, false))?;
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
            && frame["isReplay"] != true
            && self.settings.configured.is_none()
            && self.verification.is_none()
            // A turn that is being stopped as unassigned still has to end.
            && self.turns.failing.is_none()
            && self.turn.as_ref().is_some_and(answers)
            && current.is_some()
    }

    /// Accept the reset: withdraw the old identity, hold its claim and end
    /// everything of it: its requests and cards, its agents, its tool calls,
    /// its held frames and a turn the CLI started itself. The turn of the
    /// command stays open. Authority goes before the first wait, so that no
    /// answer to an old card wins meanwhile.
    pub(super) async fn revoke_old_session(&mut self, old: &str) -> Result<()> {
        let accepted = self.cleared.accept(old);
        self.context.session_reset();
        // The new session offers nothing yet and owes no verdict.
        self.compact_proof.session_reset();
        self.records = Default::default();
        self.native_id = None;
        self.title = None;
        let deadline = control_deadline(hook_label!("claude-attestation"));
        self.attest_by = Some(deadline);
        // Nothing of the old agents follows the new session, but Claude lets
        // them go on: each is stopped, and ends once Claude confirms it.
        let agents = self.events.ledger(|ledger| {
            ledger.verifying();
            ledger.new_generation(Instant::now())
        });
        // Held and unshown requests are refused before anything can place them.
        let refused = self.refuse_asked();
        let mut stopped = Ok(());
        for task in agents {
            stopped = stopped.and(self.send(codec::stop_task(&stop_id(&task), &task)));
            self.cleared.stopping.insert(task);
        }
        let cli = self.turns.cli_turn();
        self.turns = attribution::Attribution::default();
        // The command's turn goes on: its message stays known.
        if let Some(turn) = &self.turn {
            self.turns.sent(turn.id, &turn.prompt_id);
        }
        if let Some(turn) = cli {
            self.events.stop_grants(turn);
        }
        // Also when the reset cannot be followed: the app forgets the old ID.
        self.events.send(ProviderEvent::Resetting).await?;
        accepted?;
        refused?;
        stopped?;
        // A reset before any `init` leaves a session nobody claimed yet.
        self.events.claim_left_session(old, deadline).await?;
        self.output.end_calls(self.events).await?;
        self.output = events::Events::default();
        self.sweep().await?;
        if let Some(turn) = cli {
            self.events.send(ProviderEvent::CliFinished(turn, "interrupted", None, None)).await?;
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
            "task_id":task, "session_id":session, "tool_use_id":format!("call-{task}")})
    }

    fn admit(cleared: &mut Cleared, frame: Value) -> Admission {
        cleared.admit(&mut frame.clone(), Some("new"), false)
    }

    fn cleared_once() -> Cleared {
        let mut cleared = Cleared::default();
        cleared.admit(&mut started("before", "old"), Some("old"), false);
        cleared.accept("old").unwrap();
        cleared.attesting();
        cleared.settled();
        cleared
    }

    #[test]
    fn an_agent_counts_only_with_a_start_of_its_generation() {
        let mut cleared = Cleared::default();
        assert_eq!(admit(&mut cleared, asked("early")), Admission::Pass);
        let mut cleared = cleared_once();
        for agent in ["before", "early", "unseen"] {
            assert_eq!(admit(&mut cleared, asked(agent)), Admission::Deny);
        }
        assert_eq!(admit(&mut cleared, started("before", "new")), Admission::Drop);
        assert_eq!(admit(&mut cleared, started("after", "new")), Admission::Pass);
        assert_eq!(admit(&mut cleared, asked("after")), Admission::Pass);
    }

    #[test]
    fn every_kind_of_agent_activity_needs_that_proof() {
        let mut cleared = cleared_once();
        let notified = |task| json!({"type":"system", "subtype":"task_notification",
            "task_id":task, "session_id":"new"});
        let child = |call| json!({"type":"assistant", "session_id":"new", "parent_tool_use_id":call});
        assert_eq!(admit(&mut cleared, notified("ghost")), Admission::Drop);
        assert_eq!(admit(&mut cleared, child("call-ghost")), Admission::Drop);
        admit(&mut cleared, started("live", "new"));
        assert_eq!(admit(&mut cleared, notified("live")), Admission::Pass);
        assert_eq!(admit(&mut cleared, child("call-live")), Admission::Pass);
        let mut listed = json!({"type":"system", "subtype":"background_tasks_changed",
            "session_id":"new", "tasks":[{"task_id":"ghost"}, {"task_id":"live"}]});
        assert_eq!(cleared.admit(&mut listed, Some("new"), false), Admission::Pass);
        assert_eq!(listed["tasks"], json!([{"task_id":"live"}]));
    }

    #[test]
    fn a_candidate_session_waits_and_only_control_traffic_passes() {
        let mut cleared = Cleared::default();
        cleared.accept("old").unwrap();
        let text = json!({"type":"assistant", "session_id":"new"});
        let listed = json!({"type":"system", "subtype":"commands_changed"});
        let answered = json!({"type":"control_response"});
        let stale = json!({"type":"assistant", "session_id":"old"});
        for frame in [&text, &listed] {
            assert_eq!(admit(&mut cleared, frame.clone()), Admission::Hold);
        }
        assert_eq!(admit(&mut cleared, stale), Admission::Drop);
        assert_eq!(cleared.admit(&mut text.clone(), None, true), Admission::Drop);
        assert_eq!(admit(&mut cleared, asked("any")), Admission::Deny);
        assert_eq!(admit(&mut cleared, answered), Admission::Pass);
    }

    #[test]
    fn a_reset_that_cannot_remember_every_retired_run_ends_the_chat() {
        // One task and call, so that only the runs pass a bound.
        let run = |cleared: &mut Cleared, task: &str, number: usize| {
            let mut frame = started(task, "new");
            frame["run_id"] = json!(format!("run-{number}"));
            admit(cleared, frame);
        };
        let mut cleared = Cleared::default();
        for number in 0..=AGENTS {
            run(&mut cleared, "task", number);
        }
        assert!(cleared.accept("old").is_err());
        // Nor across two resets.
        let mut cleared = Cleared::default();
        run(&mut cleared, "first", 0);
        cleared.accept("old").unwrap();
        cleared.settled();
        for number in 1..=AGENTS {
            run(&mut cleared, "second", number);
        }
        assert!(cleared.accept("newer").is_err());
    }

    #[test]
    fn a_reset_that_cannot_remember_every_retired_agent_ends_the_chat() {
        let mut cleared = Cleared::default();
        for number in 0..AGENTS {
            admit(&mut cleared, started(&number.to_string(), "new"));
        }
        cleared.accept("old").unwrap();
        cleared.settled();
        admit(&mut cleared, started("next", "new"));
        assert!(cleared.accept("newer").is_err());
    }
}
