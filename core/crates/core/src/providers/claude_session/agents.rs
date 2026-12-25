//! The task records of Claude's sub-agents. Only a `local_agent` start creates
//! an agent; other tasks, like shell commands, stay tool calls.

use super::*;
use std::collections::VecDeque;

/// Calls kept to place a sub-agent's start in its user turn and parent.
const CALLS: usize = 1024;
/// The tools that start or resume a sub-agent.
const SPAWN_TOOLS: [&str; 3] = ["Agent", "Task", "SendMessage"];

/// A record that waits: a request for its agent's start, a start for the call
/// or the parent that places it.
pub(super) enum Held {
    Request(Value),
    Start(Value),
}

/// Who made a call: the frame names the sub-agent, or only its call.
#[derive(Clone)]
enum Sender {
    Main,
    Agent(String),
    Call(String),
}

#[derive(Clone)]
struct Call {
    id: String,
    turn: u64,
    sender: Sender,
    task: Option<String>,
}

#[derive(Default)]
pub(super) struct Spawns(VecDeque<Call>);

impl Spawns {
    fn get(&self, id: &str) -> Option<&Call> {
        self.0.iter().rev().find(|call| call.id == id)
    }

    fn record(&mut self, call: Call) {
        if self.0.len() == CALLS {
            self.0.pop_front();
        }
        self.0.push_back(call);
    }

    fn started(&mut self, id: &str, task: &str) {
        if let Some(call) = self.0.iter_mut().rev().find(|call| call.id == id) {
            call.task = Some(task.to_owned());
        }
    }

    /// The agent a sender is, as far as it is known.
    fn agent<'a>(&'a self, sender: &'a Sender) -> Option<&'a str> {
        match sender {
            Sender::Main => None,
            Sender::Agent(agent) => Some(agent),
            Sender::Call(call) => self.get(call)?.task.as_deref(),
        }
    }
}

/// Where a start record belongs.
struct Place {
    turn: u64,
    parent: Parent<'static>,
}

impl Connection<'_> {
    pub(super) fn tracks_agents(&self) -> bool {
        self.settings.configured.is_none() && self.app.is_none()
    }

    fn current_turn(&self) -> u64 {
        self.turn.as_ref().map_or(self.last_turn, |turn| turn.id)
    }

    /// Remember the spawning calls of a frame and place the starts that waited.
    pub(super) async fn observe_spawns(&mut self, frame: &Value) -> Result<()> {
        let Some(blocks) = frame["message"]["content"].as_array() else {
            return Ok(());
        };
        let text = |key: &str| frame[key].as_str().map(str::to_owned);
        let sender = text("agent_id")
            .map(Sender::Agent)
            .or_else(|| text("parent_tool_use_id").map(Sender::Call))
            .unwrap_or(Sender::Main);
        let spawning = blocks.iter().filter(|block| {
            block["type"] == "tool_use"
                && block["name"]
                    .as_str()
                    .is_some_and(|name| SPAWN_TOOLS.contains(&name))
        });
        for block in spawning {
            let Some(id) = block["id"].as_str() else {
                continue;
            };
            // A sub-agent's call counts for the turn of its execution.
            let turn = match (&sender, self.spawns.agent(&sender)) {
                (_, Some(agent)) => self.events.agents(|agents| agents.turn_of(agent)),
                (Sender::Call(call), None) => self.spawns.get(call).map(|call| call.turn),
                _ => None,
            };
            self.spawns.record(Call {
                id: id.to_owned(),
                turn: turn.unwrap_or_else(|| self.current_turn()),
                sender: sender.clone(),
                task: None,
            });
            self.replay_early(id).await?;
        }
        Ok(())
    }

    /// Handle again what waited for this call or agent.
    async fn replay_early(&mut self, key: &str) -> Result<()> {
        for (by, held) in self.early.take(key) {
            self.early.replaying(Some(by));
            let handled = match held {
                Held::Request(frame) => Box::pin(self.approval(frame, false, false)).await,
                Held::Start(frame) => Box::pin(self.start_agent(frame, false)).await,
            };
            self.early.replaying(None);
            handled?;
        }
        Ok(())
    }

    /// Stop waiting: a request goes on like the main agent's, a start opens
    /// with what is known.
    pub(super) async fn release(&mut self, held: Held) -> Result<()> {
        match held {
            Held::Request(frame) => Box::pin(self.approval(frame, false, true)).await,
            Held::Start(frame) => Box::pin(self.start_agent(frame, true)).await,
        }
    }

    pub(super) async fn release_requests(&mut self) -> Result<()> {
        let requests = self
            .early
            .take_all(|_, held| matches!(held, Held::Request(_)));
        for held in requests {
            self.release(held).await?;
        }
        Ok(())
    }

    pub(super) async fn observe_task(&mut self, frame: &Value) -> Result<()> {
        let (Ok(task), Ok(run)) = (codec::id(&frame["task_id"]), codec::id(&frame["run_id"]))
        else {
            return Ok(());
        };
        match frame["subtype"].as_str() {
            Some("task_started") if frame["task_type"] == "local_agent" => {
                self.start_agent(frame.clone(), false).await
            }
            Some("task_notification") => self.end_agent(task, run).await,
            Some("task_updated")
                if matches!(
                    frame["patch"]["status"].as_str(),
                    Some("completed" | "failed" | "killed")
                ) =>
            {
                self.end_agent(task, run).await
            }
            _ => Ok(()),
        }
    }

    async fn end_agent(&mut self, task: &str, run: &str) -> Result<()> {
        // A start that still waits ended before it could be placed.
        self.early.take_all(
            |_, held| matches!(held, Held::Start(start) if start["task_id"] == task && start["run_id"] == run),
        );
        for request in self
            .events
            .settle(self.settings.generation, |agents| agents.end(task, run))
            .await?
        {
            self.pending.remove(&request);
        }
        Ok(())
    }

    /// Where a start belongs, or the key of the record that will tell. After
    /// the wait an unknown parent stays unknown.
    fn place(&self, frame: &Value, waited: bool) -> std::result::Result<Place, String> {
        let call = frame["tool_use_id"].as_str();
        let recorded = call.and_then(|call| self.spawns.get(call));
        if let (Some(call), None, false) = (call, recorded, waited) {
            return Err(call.to_owned());
        }
        let turn = recorded.map_or_else(|| self.current_turn(), |call| call.turn);
        let named = frame["parent_task_id"].as_str();
        let sender = recorded.map(|call| &call.sender);
        let parent = named.or_else(|| self.spawns.agent(sender?));
        let parent = match parent {
            Some(parent) => {
                let turn_of = self.events.agents(|agents| agents.turn_of(parent));
                if let Some(turn) = turn_of {
                    return Ok(Place {
                        turn,
                        parent: Parent::Agent(parent.to_owned().into()),
                    });
                }
                if !waited {
                    return Err(parent.to_owned());
                }
                Parent::Unknown
            }
            // A call of a sub-agent whose own start is unknown.
            None if matches!(sender, Some(Sender::Call(_))) => Parent::Unknown,
            None if call.is_some() && recorded.is_none() => Parent::Unknown,
            None => Parent::Main,
        };
        Ok(Place { turn, parent })
    }

    async fn start_agent(&mut self, frame: Value, waited: bool) -> Result<()> {
        let (Ok(task), Ok(run)) = (codec::id(&frame["task_id"]), codec::id(&frame["run_id"]))
        else {
            return Ok(());
        };
        let (task, run) = (task.to_owned(), run.to_owned());
        let place = match self.place(&frame, waited) {
            Ok(place) => place,
            Err(key) => {
                return match self.early.hold(&key, Held::Start(frame)) {
                    // No room to wait: open it with what is known.
                    Some(Held::Start(frame)) => Box::pin(self.start_agent(frame, true)).await,
                    _ => Ok(()),
                };
            }
        };
        if let Some(call) = frame["tool_use_id"].as_str() {
            self.spawns.started(call, &task);
        }
        for request in self
            .events
            .settle(self.settings.generation, |agents| {
                if agents.phase(&task, &run) != Phase::Unproven {
                    return None;
                }
                agents.enter(&task, place.parent, place.turn);
                agents.start(&task, &run, place.turn).flatten()
            })
            .await?
        {
            self.pending.remove(&request);
        }
        self.stop_agents()?;
        self.replay_early(&task).await
    }

    /// Interrupt once for sub-agents that a stop covers and no turn does.
    pub(super) fn stop_agents(&mut self) -> Result<()> {
        if let Some((task, _)) = self.events.agents(Agents::take_stops).first() {
            self.send(codec::control(&format!("stop-{task}"), "interrupt"))?;
        }
        Ok(())
    }

    /// Tell the driver whether a start may still be on its way.
    pub(super) async fn report_unresolved(&mut self) -> Result<()> {
        let unresolved = self
            .early
            .records()
            .any(|(_, held)| matches!(held, Held::Start(_)));
        Ok(self.events.unresolved(unresolved).await?)
    }
}
