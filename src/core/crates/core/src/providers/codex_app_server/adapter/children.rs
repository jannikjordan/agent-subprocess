//! The sub-agent threads of a chat, which the App Server reports beside the
//! main thread. Their records become facts of the ledger. Every approval
//! request, also the main agent's, is judged there, and one sweep does what
//! the ledger asks for. Configured runs have no sub-agents.

use super::*;
use crate::session::authority::{Action, Asker, Origin, Sender};
use std::collections::{BTreeMap, HashSet, VecDeque};
use tokio::sync::oneshot;

/// Native turn IDs kept to place a sub-agent execution in its user turn.
const TURNS: usize = 1024;
/// Starts kept until the response names their root turn.
const UNROOTED: usize = 32;
/// Executions whose patches are kept, and the bytes of all of them.
const PATCHED_RUNS: usize = 32;
const PATCH_BYTES: usize = 16 * 1024 * 1024;
/// How long a failing session tries to write its last refusals.
const LAST_WRITE: std::time::Duration = std::time::Duration::from_secs(1);

/// A request that is not shown yet.
pub(super) struct Asked {
    id: RequestId,
    kind: Kind,
    item: String,
    params: Value,
    /// The sub-agent thread that asked.
    thread: Option<String>,
}

#[derive(Default)]
pub(super) struct Children {
    turns: VecDeque<(String, u64)>,
    /// Native root turn, thread and execution of starts whose root is no
    /// known user turn yet.
    unrooted: VecDeque<(String, String, String)>,
    /// Patches by thread and execution.
    patches: VecDeque<((String, String), approvals::Patches)>,
    /// Requests by their ticket in the ledger.
    asked: BTreeMap<u64, Asked>,
    pub interrupts: HashSet<RequestId>,
}

impl Children {
    /// Name a user turn by its native ID. Returns the thread and execution of
    /// each start that was waiting for this name.
    pub fn remember_turn(&mut self, native: &str, turn: u64) -> Vec<(String, String)> {
        let mut rooted = Vec::new();
        if self.turns.back().is_some_and(|(last, _)| last == native) {
            return rooted;
        }
        if self.turns.len() == TURNS {
            self.turns.pop_front();
        }
        self.turns.push_back((native.to_owned(), turn));
        self.unrooted.retain(|(root, thread, execution)| {
            let known = root == native;
            if known {
                rooted.push((thread.clone(), execution.clone()));
            }
            !known
        });
        rooted
    }

    fn user_turn(&self, native: &Value) -> Option<u64> {
        self.turns
            .iter()
            .rev()
            .find(|(id, _)| native == id)
            .map(|(_, turn)| *turn)
    }

    fn keep_unrooted(&mut self, root: &str, thread: &str, execution: &str) {
        if self.unrooted.len() == UNROOTED {
            self.unrooted.pop_front();
        }
        let entry = (root.to_owned(), thread.to_owned(), execution.to_owned());
        self.unrooted.push_back(entry);
    }

    fn take_patches(&mut self, thread: &str, execution: &str) -> approvals::Patches {
        let index = self
            .patches
            .iter()
            .position(|((of, run), _)| of == thread && run == execution);
        index
            .and_then(|index| self.patches.remove(index))
            .map(|(_, patches)| patches)
            .unwrap_or_default()
    }

    /// The oldest execution's patches leave at either limit: its file card is
    /// then incomplete and offers only a refusal.
    fn keep_patches(&mut self, thread: &str, execution: &str, patches: approvals::Patches) {
        if self.patches.len() == PATCHED_RUNS {
            self.patches.pop_front();
        }
        let key = (thread.to_owned(), execution.to_owned());
        self.patches.push_back((key, patches));
        while self
            .patches
            .iter()
            .map(|(_, kept)| kept.bytes())
            .sum::<usize>()
            > PATCH_BYTES
        {
            self.patches.pop_front();
        }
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

impl Connection<'_> {
    pub(super) fn tracks_agents(&self) -> bool {
        !self.configured && !self.thread.is_empty()
    }

    async fn agents_changed(&mut self) -> Result<()> {
        Ok(self.events.send(ProviderEvent::AgentsChanged).await?)
    }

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
                ledger.named(child, sender.clone(), item_started, Instant::now());
            }
        });
        self.agents_changed().await
    }

    /// The executions whose root turn got its name.
    pub(super) fn root_starts(&mut self, native: &str, turn: u64) {
        let rooted = self.agents.remember_turn(native, turn);
        self.events.ledger(|ledger| {
            for (thread, execution) in rooted {
                ledger.started(
                    &thread,
                    &execution,
                    Origin::Root(Some(turn)),
                    Instant::now(),
                );
            }
        });
    }

    /// A record of a thread other than the main one.
    pub(super) async fn child_notification(&mut self, method: String, params: Value) -> Result<()> {
        if method == "serverRequest/resolved" {
            return self.resolved(&params).await;
        }
        let thread = params["threadId"]
            .as_str()
            .expect("routed thread")
            .to_owned();
        match method.as_str() {
            "turn/started" => {
                let execution = turn_id(&params)?;
                let native = &params["turn"]["rootTurnId"];
                let root = self.agents.user_turn(native);
                if let Some(native) = native.as_str().filter(|_| root.is_none()) {
                    self.agents.keep_unrooted(native, &thread, execution);
                }
                self.events.ledger(|ledger| {
                    ledger.started(&thread, execution, Origin::Root(root), Instant::now());
                });
                self.agents_changed().await
            }
            "turn/completed" => {
                let execution = turn_id(&params)?;
                self.events
                    .ledger(|ledger| ledger.ended(&thread, execution));
                self.agents.take_patches(&thread, execution);
                self.agents_changed().await
            }
            _ if approvals::patch_frame(&method, &params).is_some() => {
                let execution = params["turnId"].as_str().unwrap_or_default();
                let mut patches = self.agents.take_patches(&thread, execution);
                self.patch_notification(&mut patches, Some(&thread), &method, &params)
                    .await?;
                self.agents.keep_patches(&thread, execution, patches);
                Ok(())
            }
            _ => self.observe_spawn(&method, &params, Some(&thread)).await,
        }
    }

    /// Withdraw a request, published or still waiting. A request ID is only
    /// withdrawn by the thread that asked.
    pub(super) async fn resolved(&mut self, params: &Value) -> Result<()> {
        let Some(id) = RequestId::decode(params["requestId"].clone()) else {
            return Ok(());
        };
        let asker = params["threadId"]
            .as_str()
            .filter(|thread| *thread != self.thread);
        let key = request_key(&id);
        self.events.ledger(|ledger| ledger.cancelled(&key, asker));
        if self
            .pending
            .get(&key)
            .is_some_and(|pending| pending.thread.as_deref() == asker)
        {
            self.withdraw(&key).await?;
        }
        Ok(())
    }

    pub(super) async fn child_request(
        &mut self,
        id: RequestId,
        method: &str,
        params: Value,
        turn: Option<&Turn>,
    ) -> Result<()> {
        let thread = params["threadId"]
            .as_str()
            .expect("routed thread")
            .to_owned();
        let kind = Kind::from_method(method);
        // A foreign thread says nothing about this chat's mode.
        let named = self.events.ledger(|ledger| ledger.named_thread(&thread));
        if named && self.refuse_drift(&id, method, kind, &params, turn).await? {
            return Ok(());
        }
        let key = request_key(&id);
        self.events.retain_live(self.generation, &mut self.pending);
        // Nor can it take the ID of a card that is open.
        if !named && self.pending.contains_key(&key) {
            return Ok(());
        }
        let Some(kind) = kind else {
            // A response containing only a recycled ID can settle the live request.
            if self.pending.contains_key(&key) {
                return Ok(());
            }
            self.events.ledger(|ledger| ledger.dropped(&key));
            return self.refuse_request(&id, method, None, turn).await;
        };
        let old = self.events.replace_request(self.generation, &key).await?;
        self.pending.remove(&key);
        self.ask(id, kind, params, Some(thread), old, turn).await
    }

    /// Check a request that replaced its ID and hand it to the ledger, whose
    /// sweep shows or refuses it.
    pub(super) async fn ask(
        &mut self,
        id: RequestId,
        kind: Kind,
        params: Value,
        thread: Option<String>,
        old: crate::session::Replacement,
        turn: Option<&Turn>,
    ) -> Result<()> {
        let key = request_key(&id);
        let command = kind != Kind::Command || params.get("kind").is_none_or(|of| of == "command");
        let interrupted = thread.is_none() && turn.is_some_and(|turn| turn.interrupt);
        let item = params["itemId"]
            .as_str()
            .filter(|id| crate::wire::protocol::is_wire_id(id))
            .filter(|_| command && !interrupted)
            .map(str::to_owned);
        let Some(item) = item else {
            self.events.ledger(|ledger| ledger.dropped(&key));
            self.writer
                .respond(&id, kind.refusal())
                .map_err(write_failure)?;
            return if command {
                Ok(())
            } else {
                self.unsupported(kind.method(), turn).await
            };
        };
        let execution = params["turnId"].as_str().unwrap_or_default();
        let asker = thread.as_deref().map(|agent| Asker {
            agent,
            execution: Some(execution),
        });
        // A duplicate RPC identity cannot safely refer to either action.
        let answered = old != crate::session::Replacement::Vacant;
        let ticket = self
            .events
            .ledger(|ledger| ledger.asked(&key, asker, answered, Instant::now()));
        match ticket {
            Ok(ticket) => {
                let asked = Asked {
                    id,
                    kind,
                    item,
                    params,
                    thread,
                };
                self.agents.asked.insert(ticket, asked);
            }
            // The session fails, and its end refuses everything else.
            Err(failure) => {
                self.writer
                    .respond(&id, kind.refusal())
                    .map_err(write_failure)?;
                self.events.send(ProviderEvent::Failed(failure)).await?;
            }
        }
        // Also after an error: an earlier request of this ID still gets its end.
        self.sweep(turn).await
    }

    /// Do what is due: show, refuse or withdraw requests and interrupt stopped
    /// sub-agents. `turn` is the running user turn, if any.
    pub(super) async fn sweep(&mut self, turn: Option<&Turn>) -> Result<()> {
        let now = Instant::now();
        // Until its interrupt is submitted, a stopped turn holds its children
        // back. A turn that never gets a native ID ends with its start limit.
        let running = turn.is_some_and(|turn| turn.interrupt_request.is_none() && !turn.ended());
        for action in self.events.ledger(|ledger| ledger.sweep(now, running)) {
            match action {
                Action::Show {
                    ticket,
                    turn: label,
                    agent_id,
                    detached,
                    ..
                } => {
                    let owner = agent_id.map(|agent_id| Owner { agent_id, detached });
                    self.show(ticket, label, owner, turn).await?;
                }
                Action::Refuse {
                    ticket,
                    shown: true,
                    ..
                } => self.events.send(ProviderEvent::Refused(ticket)).await?,
                Action::Refuse { ticket, notice, .. } => {
                    let Some(asked) = self.agents.asked.remove(&ticket) else {
                        continue;
                    };
                    let refused = self.refuse_waiting(&asked, turn).await;
                    let method = asked.kind.method();
                    // It stays in `asked` until its answer is queued.
                    if refused.is_err() {
                        self.agents.asked.insert(ticket, asked);
                    }
                    if refused? && notice {
                        self.unsupported(method, turn).await?;
                    }
                }
                Action::Withdraw {
                    request,
                    ticket,
                    shown,
                } => {
                    self.agents.asked.remove(&ticket);
                    if shown {
                        self.withdraw(&request).await?;
                    }
                }
                Action::Interrupt { agent, run } => {
                    let params = json!({"threadId":agent, "turnId":run});
                    let id = self.request("turn/interrupt", params)?;
                    self.agents.interrupts.insert(id);
                    self.events.ledger(|ledger| {
                        ledger.interrupt_sent(Some((&agent, &run)), Instant::now())
                    });
                    self.agents_changed().await?;
                }
                Action::StartNotice => self.unsupported("turn/started", None).await?,
            }
        }
        Ok(())
    }

    /// Refuse a request that is not shown. False when the drift check did.
    async fn refuse_waiting(&mut self, asked: &Asked, turn: Option<&Turn>) -> Result<bool> {
        if self.drifted_request(asked, turn).await? {
            return Ok(false);
        }
        self.writer
            .respond(&asked.id, asked.kind.refusal())
            .map_err(write_failure)?;
        Ok(true)
    }

    /// Answer every request that got neither a card nor an answer yet.
    /// The receiver resolves once the last of these answers is written.
    pub(super) fn refuse_asked(&mut self) -> Option<oneshot::Receiver<()>> {
        let mut last = None;
        for asked in std::mem::take(&mut self.agents.asked).into_values() {
            // A closed pipe leaves nothing to answer.
            let refused = self.writer.respond_flushed(&asked.id, asked.kind.refusal());
            last = refused.ok().or(last);
        }
        last
    }

    /// The session failed and its process ends. Nothing is granted any more,
    /// then what waits is refused and written out.
    pub(super) async fn abandon(&mut self) {
        self.events.stop_grants(u64::MAX);
        let written = self.refuse_asked();
        #[cfg(debug_assertions)]
        if let Some(directory) = crate::base::hooks::exit_gate_directory("codex-approval-write") {
            let _ = crate::base::hooks::touch(&directory.join("abandoned"));
        }
        if let Some(written) = written {
            let _ = tokio::time::timeout(LAST_WRITE, written).await;
        }
    }

    /// Fail the session for a sub-agent request that full access must not ask.
    /// The thread may only be known by now.
    async fn drifted_request(&mut self, asked: &Asked, turn: Option<&Turn>) -> Result<bool> {
        let named = asked
            .thread
            .as_deref()
            .is_some_and(|thread| self.events.ledger(|ledger| ledger.named_thread(thread)));
        if !named {
            return Ok(false);
        }
        let method = asked.kind.method();
        self.refuse_drift(&asked.id, method, Some(asked.kind), &asked.params, turn)
            .await
    }

    /// Show the request behind a ticket as a card, with the patches known now.
    async fn show(
        &mut self,
        ticket: u64,
        label: u64,
        owner: Option<Owner>,
        turn: Option<&Turn>,
    ) -> Result<()> {
        let Some(asked) = self.agents.asked.remove(&ticket) else {
            return Ok(());
        };
        let handed = self.hand_on(ticket, &asked, label, owner, turn).await;
        // What got neither a card nor an answer is refused when the session fails.
        if handed.is_err() {
            self.agents.asked.insert(ticket, asked);
        }
        handed
    }

    async fn hand_on(
        &mut self,
        ticket: u64,
        asked: &Asked,
        label: u64,
        owner: Option<Owner>,
        turn: Option<&Turn>,
    ) -> Result<()> {
        if self.drifted_request(asked, turn).await? {
            return Ok(());
        }
        let Some(thread) = asked.thread.clone() else {
            let none = approvals::Patches::default();
            let patches = turn.map_or(&none, |turn| &turn.patches);
            return self
                .publish_approval(ticket, asked, label, owner, patches)
                .await;
        };
        let execution = asked.params["turnId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let patches = self.agents.take_patches(&thread, &execution);
        let published = self
            .publish_approval(ticket, asked, label, owner, &patches)
            .await;
        self.agents.keep_patches(&thread, &execution, patches);
        published
    }

    /// Put one native approval request before the caller.
    async fn publish_approval(
        &mut self,
        ticket: u64,
        asked: &Asked,
        turn: u64,
        owner: Option<Owner>,
        patches: &approvals::Patches,
    ) -> Result<()> {
        let Asked {
            id,
            kind,
            item,
            params,
            thread,
        } = asked;
        let (kind, key) = (*kind, request_key(id));
        let preview = kind.preview(&params, patches.get(&item), self.command_scope_visible);
        let mut request = approval::Request {
            evidence: None,
            key: approval::Key {
                instance: 0,
                generation: self.generation,
                turn,
                request: key.clone(),
                item: Some(item.clone()),
                owner,
                ticket: Some(ticket),
            },
            preview,
            credit: None,
        };
        request.evidence = (!approval::over_preview_cap(&params)).then(|| {
            let evidence =
                approval::Evidence::decode("codex", &request.key, params.clone(), &request.preview);
            let proof = self
                .file_scope
                .as_ref()
                .filter(|_| kind == Kind::File)
                .zip(patches.closed(&item))
                .and_then(|(scope, patch)| scope.qualify(&params, patch, self.generation, turn));
            match proof {
                Some(proof) => evidence.with_qualification(proof),
                None => evidence,
            }
        });
        request.normalize()?;
        self.events.retain_live(self.generation, &mut self.pending);
        let pending = Pending {
            id: id.clone(),
            item: item.clone(),
            kind,
            thread: thread.clone(),
        };
        self.pending.insert(key.clone(), pending);
        if !self.events.publish(request).await? {
            self.pending.remove(&key);
            self.events.ledger(|ledger| ledger.answered(ticket, false));
            self.writer
                .respond(&id, kind.refusal())
                .map_err(write_failure)?;
        }
        Ok(())
    }
}

#[test]
fn the_oldest_patches_leave_when_all_of_them_grow_too_large() {
    // Four files of one run, each preview below the cap of one action.
    let change = json!({"path":std::env::temp_dir().join("a"), "kind":{"type":"add"},
        "diff":"x".repeat(250 * 1000)});
    let changes = json!([change, change, change, change]);
    let mut children = Children::default();
    let runs = PATCH_BYTES / (1000 * 1000) + 1;
    assert!(runs <= PATCHED_RUNS, "the byte limit is reached first");
    for run in 0..runs {
        let mut patches = approvals::Patches::default();
        patches.start("item", Some(&changes), true);
        children.keep_patches("thread", &run.to_string(), patches);
    }
    assert!(children.take_patches("thread", "0").get("item").is_none());
    assert!(children.take_patches("thread", "1").get("item").is_some());
}
