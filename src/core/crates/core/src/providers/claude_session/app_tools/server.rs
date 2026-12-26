//! The app's stdio MCP server: a child of the core, reached only through this module.

use super::fence::{Fence, Revoked};
use super::{Events, ServerConfig, ToolEvent, app_failure};
use crate::base::failure::{Failure, Result};
use crate::session::transport::{Input, Reader, poll_frame};
use crate::rules::tool_inventory::label;
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::convert::Infallible;
use std::future::poll_fn;
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncRead, BufReader};
use tokio::sync::{mpsc, oneshot};

/// Leaves room for the control envelope below the provider's frame limit.
pub(super) const MAX_FRAME: usize = 4 * 1024 * 1024;
/// Calls waiting for one app server at one time.
pub(super) const MAX_PENDING: usize = 32;
/// Calls waiting for all app servers together. One server cannot use it up.
pub(super) const MAX_PENDING_TOTAL: usize = 4 * MAX_PENDING;
const MAX_PAGES: u64 = 16;
const MAX_LISTED: usize = 1024;
/// MCP revisions whose `initialize` and tool methods the core relays, newest
/// first. They negotiate the same way on both sides of the relay.
pub(super) const PROTOCOL_VERSIONS: [&str; 4] =
    ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// What the server offered at startup. It stays fixed for the whole run.
pub(super) struct Catalog {
    /// The server's `initialize` result without its protocol version.
    pub(super) greeting: Value,
    /// Definitions of the allowlisted tools only.
    pub(super) tools: Vec<Value>,
    /// The first RPC ID the handshake did not use.
    pub(super) next_id: u64,
}

pub(super) enum Job {
    Call {
        id: u64,
        line: Vec<u8>,
        /// Published when the first byte is written.
        event: ToolEvent,
    },
    Cancel(u64),
}

/// A `result` or `error` member for one handed-over call.
pub(in crate::providers::claude_session) struct Reply {
    pub(super) id: u64,
    pub(super) outcome: Outcome,
}

pub(super) enum Outcome {
    Result(Value),
    Error(Value),
}

pub(super) struct Link {
    pub(super) catalog: oneshot::Receiver<std::result::Result<Catalog, Failure>>,
    pub(super) jobs: mpsc::Sender<Job>,
    /// Closed as soon as the server can no longer answer.
    pub(super) replies: mpsc::Receiver<Reply>,
}

/// A server loss ends the operation and revokes queued writes to its peers.
pub(super) struct Revoke<'a>(pub(super) &'a Fence);

impl Drop for Revoke<'_> {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// The replies of every server, in their configured order.
pub(super) struct Replies(pub(super) Vec<mpsc::Receiver<Reply>>);

impl Replies {
    pub(super) fn is_closed(&self) -> bool {
        self.0.iter().any(mpsc::Receiver::is_closed)
    }

    /// The next reply, or `None` once a server is lost and no reply is left.
    pub(super) async fn recv(&mut self) -> Option<(usize, Reply)> {
        poll_fn(|cx| {
            let mut lost = false;
            for (index, replies) in self.0.iter_mut().enumerate() {
                match replies.poll_recv(cx) {
                    Poll::Ready(Some(reply)) => return Poll::Ready(Some((index, reply))),
                    // A server can answer and exit. Deliver what arrived first.
                    Poll::Ready(None) => lost = true,
                    Poll::Pending => {}
                }
            }
            if lost {
                Poll::Ready(None)
            } else {
                Poll::Pending
            }
        })
        .await
    }
}

/// The server's side of a [`Link`].
pub(super) struct Port {
    catalog: oneshot::Sender<std::result::Result<Catalog, Failure>>,
    jobs: mpsc::Receiver<Job>,
    replies: mpsc::Sender<Reply>,
}

pub(super) fn channel() -> (Link, Port) {
    let (offer, catalog) = oneshot::channel();
    let (jobs, queue) = mpsc::channel(3 * MAX_PENDING);
    let (answer, replies) = mpsc::channel(1);
    (
        Link {
            catalog,
            jobs,
            replies,
        },
        Port {
            catalog: offer,
            jobs: queue,
            replies: answer,
        },
    )
}

impl Port {
    /// Initialize the server, then exchange frames until it fails or is dropped.
    pub(super) async fn serve(
        mut self,
        input: impl Input,
        output: impl AsyncRead + Unpin,
        fence: &Fence,
        config: &ServerConfig,
        events: &dyn Events,
    ) -> Result<Infallible> {
        let mut peer = Peer {
            outbox: Outbox {
                input,
                queue: VecDeque::new(),
                offset: 0,
                closed: false,
                events,
            },
            reader: Reader::with_limit(BufReader::new(output), MAX_FRAME),
            fence,
            handed: HashSet::new(),
        };
        match peer.handshake(config).await {
            Ok(catalog) => drop(self.catalog.send(Ok(catalog))),
            Err(error) => {
                let failure = error.into_failure();
                let _ = self.catalog.send(Err(failure.clone()));
                return Err(failure.into());
            }
        }
        loop {
            tokio::select! {
                biased;
                () = fence.over(), if !peer.outbox.closed => peer.outbox.close(),
                reply = peer.step() => {
                    let Some(reply) = reply? else { continue };
                    // Every reply after the handshake settles a tool call.
                    if let Outcome::Result(result) = &reply.outcome
                        && !is_call_result(result)
                    {
                        return Err(invalid_frame().into());
                    }
                    // One slot: a slow reader holds the server back instead of
                    // collecting its replies in memory.
                    tokio::select! {
                        biased;
                        () = fence.over(), if !peer.outbox.closed => peer.outbox.close(),
                        _ = self.replies.send(reply), if !peer.outbox.closed => {}
                        else => {}
                    }
                }
                Some(job) = self.jobs.recv(), if peer.outbox.queue.is_empty() => peer.accept(job),
            }
        }
    }
}

struct Peer<'a, W: Input, R> {
    outbox: Outbox<'a, W>,
    reader: Reader<BufReader<R>, Value>,
    fence: &'a Fence,
    /// Completely written requests that still await a reply.
    handed: HashSet<u64>,
}

impl<W: Input, R: AsyncRead + Unpin> Peer<'_, W, R> {
    async fn handshake(&mut self, config: &ServerConfig) -> Result<Catalog> {
        let greeting = self
            .request(
                1,
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSIONS[0], "capabilities": {},
                    "clientInfo": {"name": "agent-subprocess", "version": env!("CARGO_PKG_VERSION")},
                }),
            )
            .await?;
        if !greeting["protocolVersion"]
            .as_str()
            .is_some_and(|version| PROTOCOL_VERSIONS.contains(&version))
            || label(&greeting["serverInfo"]["name"]).is_none()
            || label(&greeting["serverInfo"]["version"]).is_none()
            || !greeting["capabilities"]["tools"].is_object()
        {
            return Err(app_failure(
                "app_server_startup",
                "The app MCP server returned an invalid initialize result.",
            )
            .into());
        }
        self.outbox.push(
            &json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
            Kind::Notice,
        );
        let (tools, next_id) = self.list_tools(config).await?;
        // Only tools are relayed, so no other server capability is announced.
        let mut announced = json!({
            "capabilities": {"tools":{}}, "serverInfo": greeting["serverInfo"],
        });
        if let Some(instructions) = greeting.get("instructions").filter(|text| text.is_string()) {
            announced["instructions"] = instructions.clone();
        }
        Ok(Catalog {
            greeting: announced,
            tools,
            next_id,
        })
    }

    /// Read every page, but keep only the allowlisted definitions.
    async fn list_tools(&mut self, config: &ServerConfig) -> Result<(Vec<Value>, u64)> {
        let refused = |message| app_failure("app_server_startup", message);
        let mut tools: Vec<Value> = Vec::new();
        let (mut listed, mut bytes) = (0, 0);
        let mut params = json!({});
        for id in 2..2 + MAX_PAGES {
            let mut page = self.request(id, "tools/list", params).await?;
            let cursor = match page["nextCursor"].take() {
                Value::Null => None,
                Value::String(cursor) => Some(cursor),
                _ => return Err(invalid_frame().into()),
            };
            let Value::Array(items) = page["tools"].take() else {
                return Err(invalid_frame().into());
            };
            listed += items.len();
            for tool in items {
                let name = label(&tool["name"]).ok_or_else(invalid_frame)?;
                if !config.allows(name) {
                    continue;
                }
                bytes += tool.to_string().len();
                if tool["inputSchema"]["type"] != "object" {
                    return Err(invalid_frame().into());
                }
                if tools.iter().any(|known| known["name"] == name) {
                    return Err(invalid_frame().into());
                }
                tools.push(tool);
            }
            if listed > MAX_LISTED || bytes > MAX_FRAME {
                return Err(refused("The app MCP server's tool list is too large.").into());
            }
            if let Some(cursor) = cursor {
                params = json!({"cursor": cursor});
                continue;
            }
            if tools.len() != config.allowed_tools.len() {
                return Err(
                    refused("The app MCP server does not offer every allowlisted tool.").into(),
                );
            }
            return Ok((tools, id + 1));
        }
        Err(refused("The app MCP server returned too many tool list pages.").into())
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.outbox.push(
            &json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}),
            Kind::Request(id),
        );
        loop {
            match self.step().await? {
                Some(Reply {
                    outcome: Outcome::Result(result),
                    ..
                }) => return Ok(result),
                Some(_) => {
                    return Err(app_failure(
                        "app_server_startup",
                        "The app MCP server refused its startup requests.",
                    )
                    .into());
                }
                None => {}
            }
        }
    }

    /// Make one unit of progress on either pipe. Cancel safe: partial frames
    /// stay in the reader and the outbox.
    async fn step(&mut self) -> Result<Option<Reply>> {
        let Self {
            outbox,
            reader,
            fence,
            ..
        } = self;
        tokio::select! {
            biased;
            frame = reader.next() => {
                let frame = frame.map_err(|_| invalid_frame())?.ok_or_else(lost)?;
                self.receive(frame)
            }
            sent = poll_fn(|cx| outbox.poll(fence, cx)) => {
                self.handed.extend(sent?);
                Ok(None)
            }
        }
    }

    fn receive(&mut self, mut frame: Value) -> Result<Option<Reply>> {
        let id = frame.get("id");
        if frame["jsonrpc"] != "2.0" || id.is_some_and(|id| !is_request_id(id)) {
            return Err(invalid_frame().into());
        }
        if let Some(method) = frame.get("method") {
            if !method.is_string() || frame.get("result").or(frame.get("error")).is_some() {
                return Err(invalid_frame().into());
            }
            // Notifications, including a changed tool list, are not relayed.
            if let Some(id) = frame.get("id") {
                self.refuse(id, frame["method"] == "ping")?;
            }
            return Ok(None);
        }
        let outcome = match (frame.get("result"), frame.get("error")) {
            (Some(result), None) if result.is_object() => Outcome::Result(frame["result"].take()),
            (None, Some(error)) if error["code"].is_i64() && error["message"].is_string() => {
                Outcome::Error(frame["error"].take())
            }
            _ => return Err(invalid_frame().into()),
        };
        // A reply to a cancelled or unknown call has no recipient any more. The
        // core numbers its requests, so another valid ID never has one.
        let Some(id) = frame.get("id").ok_or_else(invalid_frame)?.as_u64() else {
            return Ok(None);
        };
        if self.outbox.awaits_write(id) {
            return Err(app_failure(
                "app_server_lost",
                "The app MCP server answered a request before receiving it.",
            )
            .into());
        }
        Ok(self.handed.remove(&id).then_some(Reply { id, outcome }))
    }

    /// The server gets no access to Claude: sampling, roots and elicitation end here.
    fn refuse(&mut self, id: &Value, ping: bool) -> Result<()> {
        if self.outbox.queue.len() > MAX_PENDING {
            return Err(invalid_frame().into());
        }
        let mut reply = json!({"jsonrpc":"2.0", "id":id});
        if ping {
            reply["result"] = json!({});
        } else {
            reply["error"] = json!({"code":-32601, "message":"Method not found"});
        }
        self.outbox.push(&reply, Kind::Notice);
        Ok(())
    }

    fn accept(&mut self, job: Job) {
        match job {
            Job::Call { id, line, event } => {
                self.outbox.queue(line, Kind::Call(id, event));
            }
            // A call the fence dropped never reached the server.
            Job::Cancel(id) if self.handed.remove(&id) => self.outbox.push(
                &json!({
                    "jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":id},
                }),
                Kind::Notice,
            ),
            Job::Cancel(_) => {}
        }
    }
}

enum Kind {
    Notice,
    /// A startup request of the core.
    Request(u64),
    /// A relayed call. The fence decides whether it may start.
    Call(u64, ToolEvent),
}

impl Kind {
    fn id(&self) -> Option<u64> {
        match self {
            Self::Notice => None,
            Self::Request(id) | Self::Call(id, _) => Some(*id),
        }
    }
}

struct Outbox<'a, W: Input> {
    input: W,
    queue: VecDeque<(Vec<u8>, Kind)>,
    offset: usize,
    /// The session is over. A started frame stays incomplete.
    closed: bool,
    events: &'a dyn Events,
}

impl<W: Input> Outbox<'_, W> {
    fn push(&mut self, frame: &Value, kind: Kind) {
        self.queue(encode(frame), kind);
    }

    fn queue(&mut self, line: Vec<u8>, kind: Kind) {
        if !self.closed {
            self.queue.push_back((line, kind));
        }
    }

    fn awaits_write(&self, id: u64) -> bool {
        self.queue.iter().any(|(_, kind)| kind.id() == Some(id))
    }

    fn close(&mut self) {
        self.closed = true;
        self.queue.clear();
        // Windows keeps a submitted write alive without another poll. The pipe
        // stays open: the server must not mistake settlement for its own end.
        self.input.cancel_write();
    }

    /// Write the first queued frame. Return its ID once a reply may follow.
    fn poll(&mut self, fence: &Fence, cx: &mut Context<'_>) -> Poll<Result<Option<u64>>> {
        let Some((line, kind)) = self.queue.front() else {
            return Poll::Pending;
        };
        let (input, offset, events) = (&mut self.input, &mut self.offset, self.events);
        let written = match kind {
            Kind::Call(id, event) if *offset == 0 => fence.start(*id, || {
                let attempt = poll_frame(input, cx, line, offset, line.len());
                let started = *offset > 0;
                if started {
                    // Published under the fence, so a revocation reports after it.
                    events.app_tool(event.clone());
                }
                (attempt, started)
            }),
            _ => fence.write(|| poll_frame(input, cx, line, offset, line.len())),
        };
        let sent = match written {
            Ok(attempt) => {
                ready!(attempt).map_err(|_| lost())?;
                kind.id()
            }
            Err(Revoked::Call) => None,
            Err(Revoked::Session) => {
                self.close();
                return Poll::Pending;
            }
        };
        self.offset = 0;
        self.queue.pop_front();
        Poll::Ready(Ok(sent))
    }
}

impl<W: Input> Drop for Outbox<'_, W> {
    fn drop(&mut self) {
        // Windows would otherwise finish a pending write after the pipe closes.
        self.input.abandon_write();
    }
}

pub(super) fn encode(frame: &Value) -> Vec<u8> {
    let mut line = frame.to_string().into_bytes();
    line.push(b'\n');
    line
}

/// A request ID as MCP allows it.
pub(super) fn is_request_id(id: &Value) -> bool {
    id.is_u64() || id.is_i64() || label(id).is_some()
}

/// Whether Claude can take the result. Each revision in [`PROTOCOL_VERSIONS`]
/// allows a closed set of content types. Accept the newest and largest set for
/// all of them: Claude negotiates its revision with the core, not the server.
fn is_call_result(result: &Value) -> bool {
    result["content"]
        .as_array()
        .is_some_and(|content| content.iter().all(is_content_block))
        && result.get("isError").is_none_or(Value::is_boolean)
}

fn is_content_block(block: &Value) -> bool {
    let texts =
        |value: &Value, fields: &[&str]| fields.iter().all(|field| value[field].is_string());
    match block["type"].as_str() {
        Some("text") => texts(block, &["text"]),
        Some("image" | "audio") => texts(block, &["data", "mimeType"]),
        Some("resource_link") => texts(block, &["uri", "name"]),
        Some("resource") => {
            let resource = &block["resource"];
            texts(resource, &["uri"]) && (texts(resource, &["text"]) || texts(resource, &["blob"]))
        }
        _ => false,
    }
}

fn invalid_frame() -> Failure {
    app_failure(
        "app_server_lost",
        "The app MCP server sent an invalid or oversized frame.",
    )
}

fn lost() -> Failure {
    app_failure("app_server_lost", "The app MCP server stopped.")
}
