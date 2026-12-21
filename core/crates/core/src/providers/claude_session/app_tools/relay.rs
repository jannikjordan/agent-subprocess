//! Answer Claude's MCP traffic for the app server over the CLI control channel.
//!
//! Claude never reaches the app server itself. Every frame arrives here in
//! stdout order, so an authorization can rely on the records before it.

use super::calls::Calls;
use super::fence::Fence;
use super::server::{self, Catalog, Job, MAX_FRAME, MAX_PENDING, Outcome, Reply};
use super::{Config, SERVER, codec};
use crate::failure::{Failure, Result};
use crate::protocol::Writer;
use crate::tool_inventory::label;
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
    pub(super) tool_use: String,
}

/// Calls the app server has not answered. Servers number their RPCs
/// independently, so only the pair of server and RPC ID is unique.
#[derive(Default)]
pub(super) struct Pending(HashMap<(String, String), Call>);

impl Pending {
    pub(super) fn insert(&mut self, server: &str, call: Call) -> bool {
        let key = (server.to_owned(), call.rpc.to_string());
        let free = !self.0.contains_key(&key) && !self.uses(&call.control);
        if free {
            self.0.insert(key, call);
        }
        free
    }

    fn uses(&self, control: &str) -> bool {
        self.0.values().any(|call| call.control == control)
    }

    pub(super) fn cancelled(&mut self, server: &str, rpc: &Value) -> Option<Call> {
        self.0.remove(&(server.to_owned(), rpc.to_string()))
    }

    fn take(&mut self, wanted: impl Fn(&Call) -> bool) -> Option<Call> {
        let key = self.0.iter().find(|(_, call)| wanted(call))?.0.clone();
        self.0.remove(&key)
    }
}

pub(super) struct Relay<'a> {
    config: &'a Config,
    fence: &'a Fence,
    catalog: Catalog,
    jobs: mpsc::Sender<Job>,
    stage: Stage,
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
        catalog: Catalog,
        jobs: mpsc::Sender<Job>,
    ) -> Self {
        Self {
            config,
            fence,
            catalog,
            jobs,
            stage: Stage::Waiting,
            pending: Pending::default(),
        }
    }

    /// Whether Claude completed the MCP handshake through this relay.
    pub(super) fn ready(&self) -> bool {
        self.stage == Stage::Listed
    }

    /// Accept calls. Only a valid `system/init` of the current turn does this.
    pub(super) fn open_turn(&self, calls: &mut Calls) {
        self.fence.open(calls.begin_turn());
    }

    /// Stop forwarding, cancel what is still running and settle Claude's requests.
    pub(super) fn end_turn(&mut self, calls: &Calls, events: &Writer) -> Vec<Value> {
        self.fence.close();
        let open: Vec<_> = self.pending.0.drain().map(|(_, call)| call).collect();
        open.into_iter()
            .map(|call| self.cancel(call, calls, events))
            .collect()
    }

    /// Handle one `mcp_message` request and return the frames to send back now.
    /// A forwarded call is answered later through [`Relay::reply`].
    pub(super) fn request(
        &mut self,
        frame: &Value,
        calls: &mut Calls,
        events: &Writer,
    ) -> Result<Vec<Value>> {
        let malformed = || Failure::protocol("Claude sent a malformed app MCP message.");
        let control = codec::id(&frame["request_id"])?;
        let request = &frame["request"];
        let server = label(&request["server_name"]).ok_or_else(malformed)?;
        let message = &request["message"];
        if message["jsonrpc"] != "2.0" {
            return Err(malformed().into());
        }
        let Some(method) = message.get("method") else {
            // The relay sends Claude no requests, so a reply answers nothing.
            return Ok(vec![acknowledge(control)]);
        };
        let method = method.as_str().ok_or_else(malformed)?;
        let Some(rpc) = message.get("id") else {
            let mut replies = vec![acknowledge(control)];
            if let Some(call) = self.notified(server, method, &message["params"]) {
                replies.push(self.cancel(call, calls, events));
            }
            return Ok(replies);
        };
        if !rpc.is_u64() && !rpc.is_i64() && label(rpc).is_none() {
            return Err(malformed().into());
        }
        let refusal = |message| error(rpc, -32601, message);
        let answer = match method {
            _ if server != SERVER => refusal("Unknown MCP server"),
            "initialize" => {
                self.stage = Stage::Greeted;
                result(rpc, self.catalog.greeting.clone())
            }
            "ping" => result(rpc, json!({})),
            "tools/list" if self.stage >= Stage::Initialized => {
                self.stage = Stage::Listed;
                result(rpc, json!({"tools": self.catalog.tools}))
            }
            "tools/call" => {
                match self.forward(control, server, rpc, &message["params"], calls, events)? {
                    Some(refused) => error(rpc, -32602, refused),
                    None => return Ok(Vec::new()),
                }
            }
            _ => refusal("Method not found"),
        };
        Ok(vec![deliver(control, answer)])
    }

    /// Claude gave up on a control request and expects no response to it.
    pub(super) fn withdraw(&mut self, frame: &Value, calls: &Calls, events: &Writer) -> Result<()> {
        let control = codec::id(&frame["request_id"])?;
        if let Some(call) = self.pending.take(|call| call.control == control) {
            self.cancel(call, calls, events);
        }
        Ok(())
    }

    /// Return the app server's reply for Claude, unless the call is already over.
    pub(super) fn reply(&mut self, reply: Reply, calls: &Calls, events: &Writer) -> Option<Value> {
        let call = self.pending.take(|call| call.upstream == reply.id)?;
        let (failed, answer) = match reply.outcome {
            Outcome::Result(value) => (value["isError"] == true, result(&call.rpc, value)),
            Outcome::Error(value) => (true, json!({"jsonrpc":"2.0", "id":call.rpc, "error":value})),
        };
        calls.settled(&call.tool_use, failed, events);
        Some(deliver(&call.control, answer))
    }

    /// Apply a notification and return the call it cancels.
    fn notified(&mut self, server: &str, method: &str, params: &Value) -> Option<Call> {
        match method {
            "notifications/initialized" if server == SERVER && self.stage == Stage::Greeted => {
                self.stage = Stage::Initialized;
                None
            }
            "notifications/cancelled" => self.pending.cancelled(server, &params["requestId"]),
            _ => None,
        }
    }

    /// Hand an authorized call to the app server, or name the refusal.
    fn forward(
        &mut self,
        control: &str,
        server: &str,
        rpc: &Value,
        params: &Value,
        calls: &mut Calls,
        events: &Writer,
    ) -> Result<Option<&'static str>> {
        let name = params["name"].as_str().unwrap_or_default();
        let tool_use = label(&params["_meta"][TOOL_USE_ID]);
        let upstream = self.catalog.next_id;
        let line = server::encode(&json!({
            "jsonrpc":"2.0", "id":upstream, "method":"tools/call",
            "params":{
                "name":name, "arguments":params.get("arguments").unwrap_or(&json!({})),
                "_meta":{TOOL_USE_ID:tool_use},
            },
        }));
        let turn = calls.turn();
        let refusal = if !self.config.allows(name) {
            Some("This tool is not available.")
        } else if !self.ready() || !self.fence.is_open(turn) {
            Some("No turn is open for this tool call.")
        } else if params
            .get("arguments")
            .is_some_and(|value| !value.is_object())
        {
            Some("Tool arguments must be an object.")
        } else if line.len() > MAX_FRAME {
            Some("The tool call is too large.")
        } else if self.pending.0.len() >= MAX_PENDING
            // Keep a slot to cancel this and every other pending call.
            || self.jobs.capacity() < self.pending.0.len() + 2
        {
            Some("Too many tool calls are waiting for the app.")
        } else if !tool_use.is_some_and(|id| calls.claim(id, name)) {
            Some("This tool call does not belong to the open turn.")
        } else {
            None
        };
        let Some(tool_use) = tool_use.filter(|_| refusal.is_none()) else {
            if let Some(id) = tool_use {
                calls.refused(id, name, events);
            }
            return Ok(refusal);
        };
        let call = Call {
            control: control.to_owned(),
            rpc: rpc.clone(),
            upstream,
            tool_use: tool_use.to_owned(),
        };
        if !self.pending.insert(server, call) {
            return Err(
                Failure::protocol("Claude reused the ID of a pending app MCP call.").into(),
            );
        }
        self.catalog.next_id += 1;
        calls.forwarded(tool_use, events);
        // A closed queue means the server is gone. The driver learns that from
        // the reply channel and ends the run.
        let _ = self.jobs.try_send(Job::Call {
            id: upstream,
            turn,
            line,
        });
        Ok(None)
    }

    fn cancel(&self, call: Call, calls: &Calls, events: &Writer) -> Value {
        calls.settled(&call.tool_use, true, events);
        let _ = self.jobs.try_send(Job::Cancel(call.upstream));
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
