//! What the app is told about the sub-agents: one `running` and one end state
//! per execution, and whose execution an event belongs to. Only with
//! `sub_agents`; the public ID and execution number are the only names the app
//! sees.

use crate::providers::Provider;
use crate::session::request::OpenSession;
use super::*;
use crate::providers::session_events::{TEXT, TextPrefix};
use crate::rules::sub_agents::SubAgents;
use serde_json::{Value, json};

/// What the CLI says about an agent, as its records bring it in.
#[derive(Clone, Default)]
pub(crate) struct Card {
    pub(crate) name: Option<String>,
    pub(crate) task: Option<String>,
    pub(crate) model: Option<String>,
    /// The tool call that started it.
    pub(crate) call_id: Option<String>,
    /// The native ID of the agent that started it.
    pub(crate) parent: Option<String>,
    /// It runs beside the main agent, which the CLI may answer for by itself.
    pub(crate) background: bool,
    /// The last complete message of the execution.
    pub(crate) result: Option<(String, bool)>,
}

/// Whose execution an event belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Speaker {
    pub(crate) agent_id: String,
    pub(crate) execution: u32,
    /// The user turn of the execution.
    pub(crate) turn: u64,
}

impl Speaker {
    /// Name the agent and execution on an event of its own.
    pub(crate) fn name(&self, data: &mut Value) {
        data["agent_id"] = json!(self.agent_id);
        data["execution"] = json!(self.execution);
    }
}

fn set(slot: &mut Option<String>, value: Option<String>) {
    if let Some(value) = value {
        let mut text = TextPrefix::default();
        text.append(&value);
        *slot = Some(text.text);
    }
}

impl Ledger {
    /// The ledger of a chat, with what it asked for.
    pub(crate) fn for_session(provider: Provider, request: &OpenSession) -> Self {
        let policy = request.approval_policy.is_some();
        let mut ledger = Self::new(provider, request.child_requests, policy);
        ledger.sub_agents = request.sub_agents;
        ledger
    }

    pub(crate) fn shows_agents(&self) -> bool {
        self.sub_agents.shown()
    }

    /// Add what a record says about an agent. It counts for the next report.
    pub(crate) fn describe(&mut self, native: &str, facts: Card) {
        if !self.shows_agents() {
            return;
        }
        let card = &mut self.touch(native).card;
        card.background = facts.background;
        set(&mut card.name, facts.name);
        set(&mut card.task, facts.task);
        set(&mut card.model, facts.model);
        set(&mut card.call_id, facts.call_id);
        set(&mut card.parent, facts.parent);
    }

    /// A complete message of an execution: its model, and the text that is its
    /// result if nothing follows it.
    pub(crate) fn message(&mut self, native: &str, model: Option<&str>, text: Option<(&str, bool)>) {
        let Some(agent) = self.agents.get_mut(native) else {
            return;
        };
        set(&mut agent.card.model, model.map(str::to_owned));
        if let Some((text, truncated)) = text {
            let mut kept = TextPrefix::default();
            kept.append(text);
            agent.card.result = Some((kept.text, truncated || text.len() > TEXT));
        }
    }

    /// Whose execution a record of this agent belongs to: the open one, else
    /// the last reported one. None for an agent the app does not know.
    pub(crate) fn speaker(&self, native: &str) -> Option<Speaker> {
        if !self.shows_agents() {
            return None;
        }
        let agent = self.agents.get(native)?;
        let id = agent.open.as_ref().or(agent.last.as_ref())?;
        let run = agent.runs.get(id)?;
        (run.number > 0).then(|| Speaker {
            agent_id: self.public_id(native).expect("a known agent"),
            execution: run.number,
            turn: one(run.proof).unwrap_or(run.lowest),
        })
    }

    /// The execution of a shown card's request, if the app is told about it.
    pub(super) fn execution_of(&self, native: &str, run: Option<&str>) -> Option<u32> {
        let number = self.agents.get(native)?.runs.get(run?)?.number;
        (number > 0).then_some(number)
    }

    /// Report the open execution once it is a child of this chat: Claude's
    /// records say so, a Codex thread has to be named or rooted here.
    pub(super) fn report_start(&mut self, native: &str) {
        if self.sub_agents == SubAgents::Native {
            return;
        }
        let Some(agent) = self.agents.get(native) else {
            return;
        };
        let Some((id, run)) = agent.open.as_ref().and_then(|id| Some((id.clone(), agent.runs.get(id)?)))
        else {
            return;
        };
        let ours = !self.codex || !agent.names.is_empty() || run.root.is_some_and(|(low, _)| low > 0);
        let turn = one(run.proof).unwrap_or(run.lowest);
        if run.number > 0 || !ours || turn == 0 {
            return;
        }
        let agent = self.agents.get_mut(native).expect("found above");
        agent.executions += 1;
        agent.last = Some(id.clone());
        let number = agent.executions;
        agent.runs.get_mut(&id).expect("found above").number = number;
        if self.shows_agents() {
            self.push_report(native, &id, "running");
        } else {
            self.due.push(Action::Unwanted { turn });
        }
    }

    /// Report the end of an execution that was reported as running.
    pub(super) fn report_end(&mut self, native: &str, run: &str, state: &'static str) {
        if self.shows_agents() {
            self.push_report(native, run, state);
        }
    }

    fn push_report(&mut self, native: &str, run: &str, state: &str) {
        let Some(agent) = self.agents.get(native) else {
            return;
        };
        let Some(run) = agent.runs.get(run).filter(|run| run.number > 0) else {
            return;
        };
        let (number, turn) = (run.number, one(run.proof).unwrap_or(run.lowest));
        let card = &agent.card;
        // Only an end that is not a stop is answered by a turn of the CLI's own.
        let follows = card.background && matches!(state, "completed" | "failed");
        let result = card.result.as_ref().filter(|_| state != "running");
        let data = json!({
            "agent_id": self.public_id(native),
            "parent_agent_id": card.parent.as_deref().and_then(|parent| self.public_id(parent)),
            "call_id": card.call_id,
            "name": card.name,
            "task": card.task,
            "model": card.model,
            "execution": number,
            "state": state,
            "result": result.map(|(text, _)| text),
            "truncated": result.is_some_and(|(_, truncated)| *truncated),
        });
        if state != "running" {
            let agent = self.agents.get_mut(native).expect("found above");
            agent.card.result = None;
        }
        self.due.push(Action::Update { turn, data, follows });
    }

    /// The execution of a run, by the names the app knows.
    pub(crate) fn execution_by_run(&self, run: &str) -> Option<(String, u64)> {
        self.agents.iter().find_map(|(native, agent)| {
            let number = agent.runs.get(run)?.number;
            (number > 0).then(|| (self.public_id(native).expect("a known agent"), number.into()))
        })
    }

    /// The reports that are due, taken ahead of a sweep.
    pub(crate) fn take_reports(&mut self) -> Vec<(u64, Value, bool)> {
        let mut reports = Vec::new();
        self.due.retain(|action| match action {
            Action::Update { turn, data, follows } => {
                reports.push((*turn, data.clone(), *follows));
                false
            }
            _ => true,
        });
        reports
    }
}
