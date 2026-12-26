//! Answer Claude's MCP traffic for the app server over the CLI control channel.
//!
//! Claude never reaches the app server itself. Every frame arrives here in
//! stdout order, so an authorization can rely on the records before it.

use super::calls::Calls;
use super::fence::Fence;
use super::server::{
    self, Catalog, Job, MAX_FRAME, MAX_PENDING, MAX_PENDING_TOTAL, Outcome, PROTOCOL_VERSIONS, Reply,
};
use super::{Config, Events, ToolEvent, codec, qualified};
use crate::base::failure::{Failure, Result};
use crate::rules::tool_inventory::label;
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::sync::mpsc;

/// The call that Claude's tool-use record announced before the request.
const TOOL_USE_ID: &str = "claudecode/toolUseId";

/// How far Claude's MCP client got in the handshake.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd)]
enum Stage {
    Waiting,
    Greeted,
    Initialized,
    Listed,
}

pub(super) struct Call {
    /// Claude's outer control request.
    pub(super) control: String,
    pub(super) rpc: Value,
    pub(super) upstream: u64,
    pub(super) server: usize,
    pub(super) tool_use: String,
    pub(super) tool: String,
}

/// Calls the app server has not answered. Servers number their RPCs
/// independently, so only the pair of server and RPC ID is unique.
#[derive(Default)]
pub(super) struct Pending(HashMap<(String, String), Call>);

impl Pending {
    pub(super) fn insert(&mut self, server: &str, call: Call) {
        self.0
            .insert((server.to_owned(), call.rpc.to_string()), call);
    }

    /// Whether a pending call already owns the outer or the RPC ID.
    pub(super) fn collides(&self, control: &str, server: &str, rpc: Option<&Value>) -> bool {
        self.0.values().any(|call| call.control == control)
            || rpc.is_some_and(|rpc| self.0.contains_key(&(server.to_owned(), rpc.to_string())))
    }

    pub(super) fn cancelled(&mut self, server: &str, rpc: &Value) -> Option<Call> {
        self.0.remove(&(server.to_owned(), rpc.to_string()))
    }

    fn of_server(&self, server: usize) -> usize {
        self.0.values().filter(|call| call.server == server).count()
    }

    fn take(&mut self, wanted: impl Fn(&Call) -> bool) -> Option<Call> {
        let key = self.0.iter().find(|(_, call)| wanted(call))?.0.clone();
        self.0.remove(&key)
    }
}

struct Peer {
    catalog: Catalog,
    jobs: mpsc::Sender<Job>,
    stage: Stage,
}

pub(super) struct Relay<'a> {
    config: &'a Config,
    fence: &'a Fence,
    peers: Vec<Peer>,
    // The local write fence spans all servers, so each permit has a unique ID.
    next_id: u64,
    /// A valid `system/init` arrived and its turn has not ended.
    open: bool,
    pending: Pending,
}

impl Drop for Relay<'_> {
    fn drop(&mut self) {
        self.fence.end();
    }
}

impl<'a> Relay<'a> {
    pub(super) fn new(
        config: &'a Config,
        fence: &'a Fence,
        links: Vec<(Catalog, mpsc::Sender<Job>)>,
    ) -> Self {
        let next_id = links
            .iter()
            .map(|(catalog, _)| catalog.next_id)
            .max()
            .unwrap_or(1);
        let peers = links
            .into_iter()
            .map(|(catalog, jobs)| Peer {
                catalog,
                jobs,
                stage: Stage::Waiting,
            })
            .collect();
        Self {
            config,
            fence,
            peers,
            next_id,
            open: false,
            pending: Pending::default(),
        }
    }

    /// Whether Claude requested every step of the MCP handshake.
    pub(super) fn ready(&self) -> bool {
        self.peers.iter().all(|peer| peer.stage == Stage::Listed)
    }

    /// Accept calls. Only a valid `system/init` of the current turn does this.
    pub(super) fn open_turn(&mut self, calls: &mut Calls) {
        calls.begin_turn();
        self.open = true;
    }

    /// Refuse further calls, withdraw the open ones and settle Claude's requests.
    pub(super) fn end_turn(&mut self, calls: &mut Calls, events: &dyn Events) -> Vec<Value> {
        self.open = false;
        self.withdraw_where(|_, _| true, calls, events)
    }

    /// End the turn and every write to the app. A started frame stays incomplete.
    pub(super) fn finish(&mut self, calls: &mut Calls, events: &dyn Events) -> Vec<Value> {
        let answers = self.end_turn(calls, events);
        self.fence.end();
        answers
    }

    /// Withdraw calls that Claude settled itself, for example after its own timeout.
    pub(super) fn reconcile(&mut self, calls: &mut Calls, events: &dyn Events) -> Vec<Value> {
        self.withdraw_where(|call, calls| calls.settled(&call.tool_use), calls, events)
    }

    fn withdraw_where(
        &mut self,
        wanted: impl Fn(&Call, &Calls) -> bool,
        calls: &mut Calls,
        events: &dyn Events,
    ) -> Vec<Value> {
        let mut answers = Vec::new();
        while let Some(call) = self.pending.take(|call| wanted(call, calls)) {
            answers.push(self.cancel(call, calls, events));
        }
        answers
    }

    /// Handle one `mcp_message` request and return the frames to send back now.
    /// A forwarded call is answered later through [`Relay::reply`].
    pub(super) fn request(
        &mut self,
        frame: &Value,
        calls: &mut Calls,
        events: &dyn Events,
    ) -> Result<Vec<Value>> {
        let malformed = || Failure::protocol("Claude sent a malformed app MCP message.");
        let control = codec::id(&frame["request_id"])?;
        let request = &frame["request"];
        let server = label(&request["server_name"]).ok_or_else(malformed)?;
        let message = &request["message"];
        let rpc = message.get("id");
        let method = match message.get("method") {
            Some(method) => Some(method.as_str().ok_or_else(malformed)?),
            None => None,
        };
        let outcomes = ["result", "error"].map(|key| message.get(key).is_some());
        if message["jsonrpc"] != "2.0"
            || outcomes.into_iter().filter(|present| *present).count()
                != usize::from(method.is_none())
            || message
                .get("params")
                .is_some_and(|params| !params.is_object())
            || rpc.is_some_and(|id| !server::is_request_id(id))
        {
            return Err(malformed().into());
        }
        let requested = rpc.filter(|_| method.is_some());
        if self.pending.collides(control, server, requested) {
            return Err(
                Failure::protocol("Claude reused the ID of a pending app MCP call.").into(),
            );
        }
        let Some(method) = method else {
            // The relay sends Claude no requests, so a reply answers nothing.
            return Ok(vec![acknowledge(control)]);
        };
        let params = &message["params"];
        let Some(rpc) = rpc else {
            let mut replies = vec![acknowledge(control)];
            if let Some(call) = self.notified(server, method, params) {
                replies.push(self.cancel(call, calls, events));
            }
            return Ok(replies);
        };
        let Some(index) = self.server_index(server) else {
            return Ok(vec![deliver(
                control,
                error(rpc, -32601, "Unknown MCP server"),
            )]);
        };
        let peer = &mut self.peers[index];
        let answer = match method {
            "initialize" if peer.stage != Stage::Waiting => {
                error(rpc, -32600, "The MCP session is already initialized.")
            }
            "initialize" => match Self::greet(&peer.catalog, params) {
                Some(greeting) => {
                    peer.stage = Stage::Greeted;
                    result(rpc, greeting)
                }
                None => error(rpc, -32602, "Invalid initialize parameters."),
            },
            "ping" => result(rpc, json!({})),
            "tools/list" if params.get("cursor").is_some_and(|cursor| !cursor.is_null()) => {
                error(rpc, -32602, "Unknown cursor.")
            }
            "tools/list" if peer.stage >= Stage::Initialized => {
                peer.stage = Stage::Listed;
                result(rpc, json!({"tools": peer.catalog.tools}))
            }
            "tools/call" => match self.forward(control, index, rpc, params, calls, events)? {
                Some(refused) => error(rpc, -32602, refused),
                None => return Ok(Vec::new()),
            },
            _ => error(rpc, -32601, "Method not found"),
        };
        Ok(vec![deliver(control, answer)])
    }

    /// Claude gave up on a control request and expects no response to it.
    pub(super) fn withdraw(
        &mut self,
        frame: &Value,
        calls: &mut Calls,
        events: &dyn Events,
    ) -> Result<()> {
        let control = codec::id(&frame["request_id"])?;
        if let Some(call) = self.pending.take(|call| call.control == control) {
            self.cancel(call, calls, events);
        }
        Ok(())
    }

    /// Return the app server's reply for Claude, unless the call is already over.
    pub(super) fn reply(
        &mut self,
        (server, reply): (usize, Reply),
        calls: &mut Calls,
        events: &dyn Events,
    ) -> Option<Value> {
        let call = self
            .pending
            .take(|call| call.server == server && call.upstream == reply.id)?;
        let (failed, answer) = match reply.outcome {
            Outcome::Result(value) => (value["isError"] == true, result(&call.rpc, value)),
            Outcome::Error(value) => (true, json!({"jsonrpc":"2.0", "id":call.rpc, "error":value})),
        };
        calls.answered(&call.tool_use, &call.tool, failed, self.config, events);
        Some(deliver(&call.control, answer))
    }

    /// Check Claude's `initialize` and answer with a revision both sides support.
    fn greet(catalog: &Catalog, params: &Value) -> Option<Value> {
        let requested = label(&params["protocolVersion"])?;
        label(&params["clientInfo"]["name"])?;
        params["capabilities"].as_object()?;
        let version = PROTOCOL_VERSIONS
            .into_iter()
            .find(|version| *version == requested)
            .unwrap_or(PROTOCOL_VERSIONS[0]);
        let mut greeting = catalog.greeting.clone();
        greeting["protocolVersion"] = version.into();
        Some(greeting)
    }

    fn server_index(&self, server: &str) -> Option<usize> {
        self.config
            .servers
            .iter()
            .position(|(name, _)| name == server)
    }

    /// Apply a notification and return the call it cancels.
    fn notified(&mut self, server: &str, method: &str, params: &Value) -> Option<Call> {
        let index = self.server_index(server)?;
        let peer = &mut self.peers[index];
        match method {
            "notifications/initialized" if peer.stage == Stage::Greeted => {
                peer.stage = Stage::Initialized;
                None
            }
            "notifications/cancelled" => self.pending.cancelled(server, &params["requestId"]),
            _ => None,
        }
    }

    /// Queue an authorized call for the app server, or name the refusal.
    fn forward(
        &mut self,
        control: &str,
        index: usize,
        rpc: &Value,
        params: &Value,
        calls: &mut Calls,
        events: &dyn Events,
    ) -> Result<Option<&'static str>> {
        let name = params["name"].as_str().unwrap_or_default();
        let tool_use = label(&params["_meta"][TOOL_USE_ID]);
        let (server, config) = &self.config.servers[index];
        let peer = &self.peers[index];
        let tool = qualified(server, name);
        let waiting = self.pending.of_server(index);
        let upstream = self.next_id;
        let line = server::encode(&json!({
            "jsonrpc":"2.0", "id":upstream, "method":"tools/call",
            "params":{
                "name":name, "arguments":params.get("arguments").unwrap_or(&json!({})),
                "_meta":{TOOL_USE_ID:tool_use},
            },
        }));
        let refusal = if !config.allows(name) {
            Some("This tool is not available.")
        } else if !self.ready() || !self.open || self.fence.is_over() {
            Some("No turn is open for this tool call.")
        } else if params
            .get("arguments")
            .is_some_and(|value| !value.is_object())
        {
            Some("Tool arguments must be an object.")
        } else if line.len() > MAX_FRAME {
            Some("The tool call is too large.")
        } else if waiting >= MAX_PENDING
            || self.pending.0.len() >= MAX_PENDING_TOTAL
            // Keep a slot to cancel this and every other call of the server.
            || peer.jobs.capacity() < waiting + 2
        {
            Some("Too many tool calls are waiting for the app.")
        } else if !tool_use.is_some_and(|id| calls.claim(id, &tool)) {
            Some("This tool call does not belong to the open turn.")
        } else {
            None
        };
        let Some(tool_use) = tool_use.filter(|_| refusal.is_none()) else {
            if let Some(id) = tool_use {
                calls.refuse_request(id, &tool, self.config, events)?;
            }
            return Ok(refusal);
        };
        let call = Call {
            control: control.to_owned(),
            rpc: rpc.clone(),
            upstream,
            server: index,
            tool_use: tool_use.to_owned(),
            tool,
        };
        self.pending.insert(server, call);
        self.next_id += 1;
        self.fence.permit(upstream);
        // A closed queue means the server is gone. The driver learns that from
        // the reply channel and ends the run.
        let _ = peer.jobs.try_send(Job::Call {
            id: upstream,
            line,
            event: ToolEvent::handed_over(self.config.named.then_some(server), name, tool_use),
        });
        Ok(None)
    }

    fn cancel(&self, call: Call, calls: &mut Calls, events: &dyn Events) -> Value {
        if self.fence.revoke(call.upstream) {
            // The app never saw a byte of this call.
            calls.refused(&call.tool_use, &call.tool, self.config, events);
        } else {
            let _ = self.peers[call.server]
                .jobs
                .try_send(Job::Cancel(call.upstream));
            calls.answered(&call.tool_use, &call.tool, true, self.config, events);
        }
        deliver(
            &call.control,
            error(&call.rpc, -32800, "The tool call was cancelled."),
        )
    }
}

fn result(rpc: &Value, value: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":rpc, "result":value})
}

fn error(rpc: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":rpc, "error":{"code":code, "message":message}})
}

fn deliver(control: &str, message: Value) -> Value {
    codec::response(control, json!({"mcp_response":message}))
}

/// The control channel answers every request, even one without an RPC reply.
fn acknowledge(control: &str) -> Value {
    deliver(control, json!({"jsonrpc":"2.0", "result":{}}))
}
