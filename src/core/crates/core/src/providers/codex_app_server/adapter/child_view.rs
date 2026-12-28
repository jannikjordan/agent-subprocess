//! The spawn that names a child thread, and what the app is shown of it.

use super::children::{Children, PATCHED_RUNS};
use super::*;
use crate::providers::codex_app_server::events::TurnEvents;
use crate::providers::session_events::Voice;
use crate::session::authority::Sender;
use crate::session::authority::reports::Card;

/// Children that are read; a chat with more agents reads no further ones.
const CHILD_READS: usize = 4096;
/// Unfinished output kept for one execution of a child and for all of them.
const AGENT_OUTPUT: usize = 1024 * 1024;
const SESSION_OUTPUT: usize = 8 * AGENT_OUTPUT;
const OTHER_PROVIDER: &str = "A Codex sub-agent uses another model provider than OpenAI.";

/// The records of a child thread that the app is shown.
pub(super) const SHOWN: [&str; 6] = [
    "item/agentMessage/delta",
    "item/started",
    "item/completed",
    "item/commandExecution/outputDelta",
    "item/fileChange/patchUpdated",
    "turn/diff/updated",
];

/// What a spawn record says about the child it names.
pub(super) fn card(item: &Value, sender: &Sender) -> Card {
    let path = item["agentPath"].as_str();
    Card {
        name: path.and_then(|path| path.rsplit('/').next()).map(str::to_owned),
        model: item["model"].as_str().map(str::to_owned),
        parent: match sender {
            Sender::Turn(_) => None,
            Sender::Run { agent, .. } => Some(agent.clone()),
        },
        ..Card::default()
    }
}

/// The state of a child's ended turn.
pub(super) fn outcome(status: &Value) -> &'static str {
    match status.as_str() {
        Some("completed") => "completed",
        Some("failed") => "failed",
        _ => "stopped",
    }
}

/// The threads a spawn or follow-up record of a parent thread names.
fn spawned(item: &Value) -> Vec<String> {
    let activity = (item["type"] == "subAgentActivity"
        && matches!(item["kind"].as_str(), Some("started" | "interacted")))
    .then(|| item["agentThreadId"].as_str())
    .flatten();
    // Older models report these as collaboration tool calls.
    let calls = (item["type"] == "collabAgentToolCall"
        && matches!(
            item["tool"].as_str(),
            Some("spawnAgent" | "sendInput" | "resumeAgent")
        ))
    .then(|| item["receiverThreadIds"].as_array())
    .flatten();
    activity
        .into_iter()
        .chain(calls.into_iter().flatten().filter_map(Value::as_str))
        .map(str::to_owned)
        .collect()
}

impl Children {
    pub(super) fn take_output(&mut self, thread: &str, execution: &str) -> TurnEvents {
        let index = self
            .output
            .iter()
            .position(|((of, run), _)| of == thread && run == execution);
        index
            .and_then(|index| self.output.remove(index))
            .map(|(_, output)| output)
            .unwrap_or_default()
    }

    fn keep_output(&mut self, thread: &str, execution: &str, output: TurnEvents) {
        if self.output.len() == PATCHED_RUNS {
            self.output.pop_front();
        }
        let key = (thread.to_owned(), execution.to_owned());
        self.output.push_back((key, output));
    }
}

impl Connection<'_> {
    /// Record what a record of the main thread or of an agent names.
    pub(super) async fn observe_spawn(
        &mut self,
        method: &str,
        params: &Value,
        sender: Option<&str>,
    ) -> Result<()> {
        if !self.tracks_agents() || !matches!(method, "item/started" | "item/completed") {
            return Ok(());
        }
        let mut children = spawned(&params["item"]);
        children.retain(|child| *child != self.thread);
        if children.is_empty() {
            return Ok(());
        }
        // The record counts for the user turn or the execution that sent it.
        let sender = match sender {
            None => self.agents.user_turn(&params["turnId"]).map(Sender::Turn),
            Some(agent) => params["turnId"].as_str().map(|run| Sender::Run {
                agent: agent.to_owned(),
                run: run.to_owned(),
            }),
        };
        let Some(sender) = sender else {
            return Ok(());
        };
        let item_started = method == "item/started";
        self.events.ledger(|ledger| {
            for child in &children {
                ledger.describe(child, card(&params["item"], &sender));
                ledger.named(child, sender.clone(), item_started, Instant::now());
            }
        });
        for child in &children {
            self.read_child(child)?;
        }
        self.agents_changed().await
    }

    /// Ask once what the CLI says about a child that the app is shown: its
    /// parent and its model provider.
    pub(super) fn read_child(&mut self, thread: &str) -> Result<()> {
        let shown = self.events.ledger(|ledger| ledger.speaker(thread)).is_some();
        if !shown || self.agents.read.len() == CHILD_READS || !self.agents.read.insert(thread.to_owned()) {
            return Ok(());
        }
        let params = json!({"threadId":thread, "includeTurns":false});
        let id = self.request("thread/read", params)?;
        self.agents.reads.insert(id, thread.to_owned());
        Ok(())
    }

    /// The answer about a child. A chat never blocks what the CLI allows, but
    /// it promises subscription sign-in: another model provider ends it. A read
    /// that fails only gets the app a notice.
    pub(super) async fn child_read(&mut self, thread: &str, result: Option<&Value>) -> Result<()> {
        let Some(read) = result.map(|result| &result["thread"]) else {
            return self.unsupported("thread/read", None).await;
        };
        if read["modelProvider"] != "openai" {
            return Err(Failure::unsupported(OTHER_PROVIDER).into());
        }
        let parent = read["parentThreadId"].as_str();
        let ours = parent.is_some_and(|parent| {
            parent == self.thread || self.events.ledger(|ledger| ledger.named_thread(parent))
        });
        if parent == Some(thread) || !ours {
            return self.unsupported("thread/read", None).await;
        }
        Ok(())
    }

    /// Show a record of a child execution. Only the record of its own turn
    /// counts, and only for an agent the app was told about.
    pub(super) async fn show_record(&mut self, thread: &str, method: &str, params: &Value) -> Result<()> {
        let Some(execution) = params["turnId"].as_str() else {
            return Ok(());
        };
        let speaker = self.events.ledger(|ledger| ledger.speaker(thread));
        let Some(speaker) = speaker else {
            return Ok(());
        };
        let item = &params["item"];
        if method == "item/completed" && item["type"] == "agentMessage" {
            let text = item["text"].as_str().map(|text| (text, false));
            self.events
                .ledger(|ledger| ledger.message(thread, None, text));
        }
        let mut output = self.agents.take_output(thread, execution);
        let others: usize = self.agents.output.iter().map(|(_, output)| output.kept()).sum();
        output.room = Some(AGENT_OUTPUT.min(SESSION_OUTPUT.saturating_sub(others)));
        let from = Voice {
            turn: speaker.turn,
            agent: Some(&speaker),
        };
        output.notification(from, method, params, self.events).await?;
        self.agents.keep_output(thread, execution, output);
        Ok(())
    }
}
