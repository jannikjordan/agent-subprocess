//! What Claude says about its sub-agents, fed into the ledger, and what the
//! ledger asks for in return. Only a `local_agent` start creates an agent;
//! other tasks, like shell commands, stay tool calls.

use super::checked::{Checked, Kind};
use super::*;
use crate::session::authority::{Action, Origin};

/// The tools that start or resume a sub-agent.
const SPAWN_TOOLS: [&str; 3] = ["Agent", "Task", "SendMessage"];

/// Whether a call of this tool can start or resume a sub-agent.
pub(super) fn is_spawn_tool(name: &str) -> bool {
    SPAWN_TOOLS.contains(&name)
}

impl Connection<'_> {
    pub(super) fn tracks_agents(&self) -> bool {
        self.settings.configured.is_none() && self.app.is_none()
    }

    /// Record the spawning calls of an assistant record.
    pub(super) fn observe_spawns(&mut self, frame: &Checked) {
        if frame["type"] != "assistant" || !self.spawns_have_an_owner(frame) {
            return;
        }
        let Some(blocks) = frame["message"]["content"].as_array() else {
            return;
        };
        let spawning = blocks.iter().filter(|block| {
            block["type"] == "tool_use"
                && block["name"].as_str().is_some_and(is_spawn_tool)
        });
        for id in spawning.filter_map(|block| block["id"].as_str()) {
            let by_call = frame["parent_tool_use_id"].as_str();
            let by_agent = frame["agent_id"].as_str();
            self.events
                .ledger(|ledger| ledger.call(id, by_call, by_agent));
        }
    }

    /// A sub-agent's record names its parent, from which the ledger takes the
    /// owner; a message it names has to be that turn's. The main agent's belongs to the turn it works in: the CLI's own,
    /// which no message names, else the open user turn.
    fn spawns_have_an_owner(&self, frame: &Checked) -> bool {
        if !frame.own() {
            return false;
        }
        if frame.kind() == Kind::Child {
            let by_call = frame["parent_tool_use_id"].as_str();
            let by_agent = frame["agent_id"].as_str();
            if codec::prompt_match(frame, "").is_none() {
                return by_call.is_some() || by_agent.is_some();
            }
            let owner = self.events.ledger(|ledger| ledger.owner_of(by_call, by_agent));
            return owner
                .and_then(|turn| self.turns.prompt(turn))
                .is_some_and(|prompt| codec::prompt_match(frame, prompt) == Some(true));
        }
        let prompt = match self.turns.cli_turn() {
            Some(_) => "",
            None => match self.open_turn() {
                Some(turn) => &turn.prompt_id,
                None => return false,
            },
        };
        codec::prompt_match(frame, prompt) != Some(false)
    }

    pub(super) async fn observe_task(&mut self, frame: &Checked) -> Result<()> {
        let (Ok(task), Ok(run)) = (codec::id(&frame["task_id"]), codec::id(&frame["run_id"]))
        else {
            return Ok(());
        };
        let call = frame["tool_use_id"].as_str();
        let ended = match frame["subtype"].as_str() {
            Some("task_started") if frame["task_type"] == "local_agent" => false,
            Some("task_notification") => true,
            Some("task_updated")
                if matches!(
                    frame["patch"]["status"].as_str(),
                    Some("completed" | "failed" | "killed")
                ) =>
            {
                true
            }
            _ => return Ok(()),
        };
        self.events.ledger(|ledger| {
            if ended {
                ledger.ended(task, run);
            } else {
                ledger.started(task, run, Origin::Call(call), Instant::now());
            }
        });
        Ok(self.events.send(ProviderEvent::AgentsChanged).await?)
    }

    /// Do what is due: show, refuse or withdraw requests and interrupt stopped
    /// sub-agents. Every record, control and timer is followed by this.
    pub(super) async fn sweep(&mut self) -> Result<()> {
        self.expire_attribution().await?;
        let turn_running = self.turn.as_ref().is_some_and(|turn| turn.outcome.is_none())
            || self.turns.cli_turn().is_some();
        let now = Instant::now();
        let actions = self
            .events
            .ledger(|ledger| ledger.sweep(now, turn_running));
        for action in actions {
            match action {
                Action::Show {
                    request,
                    ticket,
                    turn,
                    agent_id,
                    detached,
                } => {
                    let owner = agent_id.map(|agent_id| Owner {
                        agent_id,
                        detached,
                    });
                    self.show(request, ticket, turn, owner).await?;
                }
                Action::Refuse {
                    ticket,
                    shown: true,
                    ..
                } => self.events.send(ProviderEvent::Refused(ticket)).await?,
                Action::Refuse {
                    request,
                    ticket,
                    notice,
                    ..
                } => {
                    if !self.asked.contains_key(&ticket) {
                        continue;
                    }
                    self.send(codec::deny(&request, None, false))?;
                    self.asked.remove(&ticket);
                    if notice {
                        self.report_unsupported("can_use_tool").await?;
                    }
                }
                Action::Withdraw {
                    request,
                    ticket,
                    shown,
                } => {
                    self.asked.remove(&ticket);
                    if shown {
                        self.withdraw(&request).await?;
                    }
                }
                // A failed session ends its whole process.
                Action::Interrupt { .. } if self.failed => {}
                Action::Interrupt { agent, .. } => {
                    self.send(codec::control(&format!("stop-{agent}"), "interrupt"))?;
                    let awaited = self
                        .events
                        .ledger(|ledger| ledger.interrupt_sent(None, Instant::now()));
                    if awaited {
                        self.events.send(ProviderEvent::AgentsChanged).await?;
                    }
                }
                // Claude has no start that waits for its proof.
                Action::StartNotice => {}
            }
        }
        if self.verification.is_none()
            && self
                .events
                .ledger(|ledger| ledger.held_by_verification(now))
        {
            self.attest_by
                .get_or_insert_with(|| control_deadline(hook_label!("claude-attestation")));
        }
        Ok(())
    }
}
