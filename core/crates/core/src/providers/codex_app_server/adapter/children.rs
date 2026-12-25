//! The sub-agent threads of a chat. The App Server reports them beside the
//! main thread; this keeps the registry current, stops them and answers their
//! approval requests. Configured runs have none.

use super::*;
use crate::session::agents::{Early, Parent, Phase};
use std::collections::{HashSet, VecDeque};

/// Native turn IDs kept to place a sub-agent execution in its user turn.
const TURNS: usize = 1024;
/// Executions whose patches are kept.
const PATCHES: usize = 32;

/// What waits for another record of its thread.
pub(super) enum Held {
    /// A spawn record that no execution followed yet.
    Spawn,
    Record(Message),
}

pub(super) struct Children {
    requests: ChildRequests,
    turns: VecDeque<(String, u64)>,
    /// Patches by thread and execution.
    patches: VecDeque<((String, String), approvals::Patches)>,
    pub early: Early<Held>,
    pub interrupts: HashSet<RequestId>,
}

impl Children {
    pub fn new(requests: ChildRequests) -> Self {
        Self {
            requests,
            turns: VecDeque::new(),
            patches: VecDeque::new(),
            early: Early::default(),
            interrupts: HashSet::new(),
        }
    }

    pub fn remember_turn(&mut self, native: &str, turn: u64) {
        if self.turns.back().is_some_and(|(last, _)| last == native) {
            return;
        }
        if self.turns.len() == TURNS {
            self.turns.pop_front();
        }
        self.turns.push_back((native.to_owned(), turn));
    }

    fn user_turn(&self, native: &Value) -> Option<u64> {
        self.turns
            .iter()
            .rev()
            .find(|(id, _)| native == id)
            .map(|(_, turn)| *turn)
    }

    fn take_patches(&mut self, thread: &str, execution: &str) -> Option<approvals::Patches> {
        let index = self
            .patches
            .iter()
            .position(|((of, run), _)| of == thread && run == execution)?;
        self.patches.remove(index).map(|(_, patches)| patches)
    }

    fn keep_patches(&mut self, thread: &str, execution: &str, patches: approvals::Patches) {
        if self.patches.len() == PATCHES {
            self.patches.pop_front();
        }
        let key = (thread.to_owned(), execution.to_owned());
        self.patches.push_back((key, patches));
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

/// The thread, execution and root turn of a held `turn/started`.
fn held_start(held: &Held) -> Option<(&str, &str, &Value)> {
    let Held::Record(Message::Notification {
        method,
        params: Some(params),
    }) = held
    else {
        return None;
    };
    if method != "turn/started" {
        return None;
    }
    let thread = params["threadId"].as_str()?;
    Some((thread, turn_id(params).ok()?, &params["turn"]["rootTurnId"]))
}

impl Connection<'_> {
    pub(super) fn tracks_agents(&self) -> bool {
        !self.configured && !self.thread.is_empty()
    }

    /// Register what a record of the main thread or of a known agent's running
    /// execution names, then handle what that agent reported before it.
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
        // The record counts for the user turn of the execution that sent it.
        let turn = match sender {
            None => self.agents.user_turn(&params["turnId"]),
            Some(sender) => self.events.agents(|agents| {
                agents
                    .execution(sender)
                    .filter(|(execution, _)| params["turnId"] == *execution)
                    .map(|(_, turn)| turn)
            }),
        };
        let Some(turn) = turn else {
            return Ok(());
        };
        for child in &children {
            let parent = sender.map_or(Parent::Main, |sender| Parent::Agent(sender.into()));
            let (entered, waits) = self.events.agents(|agents| {
                let entered = agents.enter(child, parent, turn);
                let waits = entered
                    && agents.execution(child).is_none()
                    && (method == "item/started" || !agents.started(child));
                (entered, waits)
            });
            if !entered {
                continue;
            }
            if waits {
                // Past the budget a stop only loses its wait for this start.
                self.agents.early.hold(child, Held::Spawn);
            }
            self.replay_early(child).await?;
        }
        Ok(())
    }

    /// Handle again what waited for a record of this thread.
    async fn replay_early(&mut self, thread: &str) -> Result<()> {
        for (by, held) in self.agents.early.take(thread) {
            self.agents.early.replaying(Some(by));
            let handled = match held {
                Held::Record(message) => Box::pin(self.handle_confirmed(message, None)).await,
                Held::Spawn => {
                    if self.events.agents(|agents| agents.execution(thread).is_none()) {
                        self.agents.early.hold(thread, Held::Spawn);
                    }
                    Ok(())
                }
            };
            self.agents.early.replaying(None);
            handled?;
        }
        Ok(())
    }

    async fn hold(&mut self, thread: &str, message: Message) -> Result<()> {
        if let Some(held) = self.agents.early.hold(thread, Held::Record(message)) {
            self.drop_early(held).await?;
        }
        Ok(())
    }

    /// A recycled request ID replaces a request that still waits.
    pub(super) fn discard_held_request(&mut self, id: &RequestId) {
        self.agents.early.take_all(
            |_, held| matches!(held, Held::Record(Message::Request { id: of, .. }) if of == id),
        );
    }

    /// A record of a thread other than the main one.
    pub(super) async fn child_notification(&mut self, method: String, params: Value) -> Result<()> {
        if method == "serverRequest/resolved" {
            return self.resolved(&params).await;
        }
        let execution = matches!(method.as_str(), "turn/started" | "turn/completed");
        let patch = approvals::patch_frame(&method, &params).is_some();
        if !execution && !patch && spawned(&params["item"]).is_empty() {
            return Ok(());
        }
        let thread = params["threadId"].as_str().expect("routed thread").to_owned();
        if method == "turn/started" {
            return self.child_started(&thread, params).await;
        }
        if !self.events.agents(|agents| agents.knows(&thread)) {
            let message = Message::Notification {
                method,
                params: Some(params),
            };
            return self.hold(&thread, message).await;
        }
        if method == "turn/completed" {
            let execution = turn_id(&params)?;
            self.agents.early.take_all(|_, held| {
                held_start(held)
                    .is_some_and(|(of, run, _)| of == thread && run == execution)
            });
            for request in self
                .events
                .settle(self.generation, |agents| agents.end(&thread, execution))
                .await?
            {
                self.pending.remove(&request);
            }
            self.agents.take_patches(&thread, execution);
        } else if patch {
            let execution = params["turnId"].as_str().unwrap_or_default();
            let ended = self
                .events
                .agents(|agents| agents.phase(&thread, execution) == Phase::Ended);
            if !ended {
                let mut patches = self
                    .agents
                    .take_patches(&thread, execution)
                    .unwrap_or_default();
                self.patch_notification(&mut patches, Some(&thread), &method, &params)
                    .await?;
                self.agents.keep_patches(&thread, execution, patches);
            }
        } else {
            self.observe_spawn(&method, &params, Some(&thread)).await?;
        }
        Ok(())
    }

    /// Open an execution once a record named its agent for its root turn.
    async fn child_started(&mut self, thread: &str, params: Value) -> Result<()> {
        let execution = turn_id(&params)?.to_owned();
        let named = self.agents.user_turn(&params["turn"]["rootTurnId"]);
        let known = self.events.agents(|agents| agents.knows(thread));
        let turn = named
            .filter(|turn| self.events.agents(|agents| agents.expects(thread, *turn)))
            // A stopped execution needs no proof: it is only interrupted.
            .or_else(|| self.events.stopped_turn(named).filter(|_| known));
        let Some(turn) = turn else {
            let message = Message::Notification {
                method: "turn/started".into(),
                params: Some(params),
            };
            return self.hold(thread, message).await;
        };
        self.open_execution(thread, &execution, turn).await?;
        // A child of a stopped turn is stopped as soon as it appears.
        Box::pin(self.interrupt_agents()).await?;
        self.replay_early(thread).await
    }

    async fn open_execution(&mut self, thread: &str, execution: &str, turn: u64) -> Result<()> {
        for request in self
            .events
            .settle(self.generation, |agents| {
                agents.start(thread, execution, turn).flatten()
            })
            .await?
        {
            self.pending.remove(&request);
        }
        Ok(())
    }

    /// Withdraw a request, published or still waiting. A request ID is only
    /// withdrawn by the thread that asked.
    pub(super) async fn resolved(&mut self, params: &Value) -> Result<()> {
        let Some(id) = RequestId::decode(params["requestId"].clone()) else {
            return Ok(());
        };
        let thread = params["threadId"].as_str();
        self.agents.early.take_all(|_, held| {
            matches!(held, Held::Record(Message::Request { id: of, params: Some(params), .. })
                if *of == id && params["threadId"].as_str() == thread)
        });
        let key = request_key(&id);
        let asker = thread.filter(|thread| *thread != self.thread);
        if self
            .pending
            .get(&key)
            .is_some_and(|pending| pending.thread.as_deref() == asker)
        {
            self.withdraw(&key).await?;
        }
        Ok(())
    }

    fn interrupt_thread(&mut self, thread: &str, turn: &str) -> Result<()> {
        let id = self.request("turn/interrupt", json!({"threadId":thread,"turnId":turn}))?;
        self.agents.interrupts.insert(id);
        Ok(())
    }

    /// Interrupt each sub-agent that a stop covers. A known one whose start
    /// names no user turn is taken into the registry first, so that its end is
    /// awaited like any other.
    pub(super) async fn interrupt_agents(&mut self) -> Result<()> {
        let covered: Vec<(String, String, u64)> = self
            .agents
            .early
            .records()
            .filter_map(|(_, held)| {
                let (thread, execution, root) = held_start(held)?;
                if !self.events.agents(|agents| agents.knows(thread)) {
                    return None;
                }
                let turn = self.events.stopped_turn(self.agents.user_turn(root))?;
                Some((thread.to_owned(), execution.to_owned(), turn))
            })
            .collect();
        for (thread, execution, turn) in covered {
            self.agents.early.take_all(|_, held| {
                held_start(held).is_some_and(|(of, run, _)| of == thread && run == execution)
            });
            self.open_execution(&thread, &execution, turn).await?;
            Box::pin(self.replay_early(&thread)).await?;
        }
        for (thread, turn) in self.events.agents(|agents| agents.take_stops()) {
            self.interrupt_thread(&thread, &turn)?;
        }
        Ok(())
    }

    /// `expired` marks a request that waited in vain for its execution: it
    /// passes the same checks as one that just arrived.
    pub(super) async fn child_request(
        &mut self,
        id: RequestId,
        method: &str,
        params: Value,
        turn: Option<&Turn>,
        expired: bool,
    ) -> Result<()> {
        let thread = params["threadId"].as_str().expect("routed thread").to_owned();
        let kind = Kind::from_method(method);
        // A foreign thread says nothing about this chat's mode.
        if self.events.agents(|agents| agents.knows(&thread))
            && self.refuse_drift(&id, method, kind, &params, turn).await?
        {
            return Ok(());
        }
        let key = request_key(&id);
        self.events.retain_live(self.generation, &mut self.pending);
        let answered = self.agents.requests == ChildRequests::Detached;
        let execution = params["turnId"].as_str().unwrap_or_default().to_owned();
        let (phase, user_turn, owner) = self.events.agents(|agents| {
            let phase = agents.phase(&thread, &execution);
            let owner = agents.owner(&thread, true);
            let user_turn = agents
                .execution(&thread)
                .filter(|_| owner.as_ref().is_some_and(|owner| agents.authorizes(owner.serial)))
                .map(|(_, turn)| turn);
            (phase, user_turn, owner)
        });
        if answered && phase == Phase::Unproven && !expired {
            let message = Message::Request {
                id,
                method: method.to_owned(),
                params: Some(params),
            };
            return self.hold(&thread, message).await;
        }
        let Some(kind) = kind.filter(|_| answered && phase != Phase::Unproven) else {
            // A response containing only a recycled ID can settle the live request.
            if self.pending.contains_key(&key) {
                return Ok(());
            }
            self.refuse_request(&id, method, kind, turn).await?;
            // Unknown kinds are already reported.
            if kind.is_some() {
                self.unsupported(method, turn).await?;
            }
            return Ok(());
        };
        let user_turn = user_turn.filter(|_| phase == Phase::Running && !self.drifted());
        let Some(user_turn) = user_turn else {
            return self
                .writer
                .respond(&id, kind.refusal())
                .map_err(write_failure);
        };
        let old = self.events.replace_request(self.generation, &key).await?;
        self.pending.remove(&key);
        let patches = self.agents.take_patches(&thread, &execution);
        let none = approvals::Patches::default();
        let asker = Asker {
            turn: user_turn,
            interrupted: false,
            patches: patches.as_ref().unwrap_or(&none),
            owner,
            thread: Some(&thread),
        };
        let published = self
            .publish_approval(id, kind, params, old, asker, None)
            .await;
        if let Some(patches) = patches {
            self.agents.keep_patches(&thread, &execution, patches);
        }
        published
    }

    /// A record that no execution ever claimed: refuse a request, report it.
    /// A known agent's start opens without any authority, so that a stop still
    /// reaches it.
    async fn drop_early(&mut self, held: Held) -> Result<()> {
        if let Some((thread, execution, _)) = held_start(&held)
            && self.events.agents(|agents| agents.knows(thread))
        {
            self.open_execution(thread, execution, 0).await?;
            self.events.agents(|agents| agents.revoke_execution(thread, execution));
        }
        match held {
            Held::Record(Message::Request { id, method, params }) => {
                let params = params.unwrap_or_default();
                Box::pin(self.child_request(id, &method, params, None, true)).await
            }
            Held::Record(Message::Notification { method, .. }) => {
                self.unsupported(&method, None).await
            }
            _ => Ok(()),
        }
    }

    /// Drop what waited too long for its start record.
    pub(super) async fn expire_early(&mut self) -> Result<()> {
        for held in self.agents.early.expired() {
            self.drop_early(held).await?;
        }
        Ok(())
    }

    /// Tell the driver whether a start may still be on its way.
    pub(super) async fn report_unresolved(&mut self) -> Result<()> {
        let unresolved = !self.agents.early.is_empty();
        Ok(self.events.unresolved(unresolved).await?)
    }
}
