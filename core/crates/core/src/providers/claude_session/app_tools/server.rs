//! The app's stdio MCP server: a child of the core, reached only through this module.

use super::fence::{Fence, Revoked};
use super::{Config, app_failure};
use crate::failure::{Failure, Result};
use crate::session::transport::{Input, Reader, poll_frame};
use crate::tool_inventory::{label, names};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::convert::Infallible;
use std::future::poll_fn;
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncRead, BufReader};
use tokio::sync::{mpsc, oneshot};

/// Leaves room for the control envelope below the provider's frame limit.
pub(super) const MAX_FRAME: usize = 4 * 1024 * 1024;
/// Calls waiting for the app server at one time.
pub(super) const MAX_PENDING: usize = 32;
const MAX_PAGES: usize = 16;
const PROTOCOL_VERSION: &str = "2025-06-18";

/// What the server offered at startup. It stays fixed for the whole run.
pub(super) struct Catalog {
    /// The `initialize` result that Claude receives.
    pub(super) greeting: Value,
    /// Definitions of the allowlisted tools only.
    pub(super) tools: Vec<Value>,
    /// The first RPC ID the handshake did not use.
    pub(super) next_id: u64,
}

pub(super) enum Job {
    Call { id: u64, turn: u64, line: Vec<u8> },
    Cancel(u64),
}

/// A `result` or `error` member for one handed-over call.
pub(super) struct Reply {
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
    pub(super) replies: mpsc::UnboundedReceiver<Reply>,
}

/// The server's side of a [`Link`].
pub(super) struct Port {
    catalog: oneshot::Sender<std::result::Result<Catalog, Failure>>,
    jobs: mpsc::Receiver<Job>,
    replies: mpsc::UnboundedSender<Reply>,
}

pub(super) fn channel() -> (Link, Port) {
    let (offer, catalog) = oneshot::channel();
    let (jobs, queue) = mpsc::channel(3 * MAX_PENDING);
    let (answer, replies) = mpsc::unbounded_channel();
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
        config: &Config,
    ) -> Result<Infallible> {
        let mut peer = Peer {
            outbox: Outbox {
                input,
                queue: VecDeque::new(),
                offset: 0,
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
                reply = peer.step() => {
                    if let Some(reply) = reply? {
                        let _ = self.replies.send(reply);
                    }
                }
                Some(job) = self.jobs.recv(), if peer.outbox.queue.is_empty() => peer.accept(job),
            }
        }
    }
}

struct Peer<'a, W: Input, R> {
    outbox: Outbox<W>,
    reader: Reader<BufReader<R>, Value>,
    fence: &'a Fence,
    /// Written calls that still await a reply.
    handed: HashSet<u64>,
}

impl<W: Input, R: AsyncRead + Unpin> Peer<'_, W, R> {
    async fn handshake(&mut self, config: &Config) -> Result<Catalog> {
        let greeting = self
            .request(
                1,
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION, "capabilities": {},
                    "clientInfo": {"name": "agent-subprocess", "version": env!("CARGO_PKG_VERSION")},
                }),
            )
            .await?;
        if label(&greeting["protocolVersion"]).is_none()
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
        self.outbox
            .push(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}));
        let (tools, next_id) = self.list_tools(config).await?;
        // Only tools are relayed, so no other server capability is announced.
        let mut announced = json!({
            "protocolVersion": greeting["protocolVersion"], "capabilities": {"tools":{}},
            "serverInfo": greeting["serverInfo"],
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

    async fn list_tools(&mut self, config: &Config) -> Result<(Vec<Value>, u64)> {
        let mut tools = Vec::new();
        let mut params = json!({});
        for id in 2..2 + MAX_PAGES as u64 {
            let mut page = self.request(id, "tools/list", params).await?;
            if let Value::Array(items) = page["tools"].take() {
                tools.extend(items);
            } else {
                return Err(invalid_frame().into());
            }
            if let Some(cursor) = page.get("nextCursor").filter(|cursor| !cursor.is_null()) {
                params = json!({"cursor": cursor});
                continue;
            }
            let all = Value::Array(tools);
            let offered = names(&all, |tool| label(&tool["name"])).ok_or_else(invalid_frame)?;
            if config
                .allowed_tools
                .iter()
                .any(|name| !offered.contains(name))
            {
                return Err(app_failure(
                    "app_server_startup",
                    "The app MCP server does not offer every allowlisted tool.",
                )
                .into());
            }
            let Value::Array(mut tools) = all else {
                unreachable!("built as an array")
            };
            tools.retain(|tool| config.allows(tool["name"].as_str().unwrap_or_default()));
            return Ok((tools, id + 1));
        }
        Err(app_failure(
            "app_server_startup",
            "The app MCP server returned too many tool list pages.",
        )
        .into())
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.outbox
            .push(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}));
        self.handed.insert(id);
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
        if frame["jsonrpc"] != "2.0" {
            return Err(invalid_frame().into());
        }
        if frame["method"].is_string() {
            // Notifications, including a changed tool list, are not relayed.
            if let Some(id) = frame.get("id") {
                self.refuse(id, frame["method"] == "ping")?;
            }
            return Ok(None);
        }
        let outcome = match (frame.get("result"), frame.get("error")) {
            (Some(result), None) if result.is_object() => Outcome::Result(frame["result"].take()),
            (None, Some(error)) if error.is_object() => Outcome::Error(frame["error"].take()),
            _ => return Err(invalid_frame().into()),
        };
        // A reply to a cancelled or unknown call has no recipient any more.
        Ok(frame["id"]
            .as_u64()
            .filter(|id| self.handed.remove(id))
            .map(|id| Reply { id, outcome }))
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
        self.outbox.push(&reply);
        Ok(())
    }

    fn accept(&mut self, job: Job) {
        match job {
            Job::Call { id, turn, line } => self.outbox.queue.push_back(Outgoing {
                line,
                call: Some((id, turn)),
            }),
            // A call the fence dropped never reached the server.
            Job::Cancel(id) if self.handed.remove(&id) => self.outbox.push(&json!({
                "jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":id},
            })),
            Job::Cancel(_) => {}
        }
    }
}

struct Outgoing {
    line: Vec<u8>,
    call: Option<(u64, u64)>,
}

struct Outbox<W: Input> {
    input: W,
    queue: VecDeque<Outgoing>,
    offset: usize,
}

impl<W: Input> Outbox<W> {
    fn push(&mut self, frame: &Value) {
        self.queue.push_back(Outgoing {
            line: encode(frame),
            call: None,
        });
    }

    /// Write the first queued frame. Return its call ID once it is complete.
    fn poll(&mut self, fence: &Fence, cx: &mut Context<'_>) -> Poll<Result<Option<u64>>> {
        let Self {
            input,
            queue,
            offset,
        } = self;
        let Some(frame) = queue.front() else {
            return Poll::Pending;
        };
        // The first byte hands a call over. After it, only the end of the
        // session may leave the frame incomplete.
        let turn = frame.call.filter(|_| *offset == 0).map(|(_, turn)| turn);
        let written = fence.write(turn, || {
            poll_frame(input, cx, &frame.line, offset, frame.line.len())
        });
        let sent = match written {
            Ok(attempt) => {
                ready!(attempt).map_err(|_| lost())?;
                frame.call.map(|(id, _)| id)
            }
            Err(Revoked::Turn) => None,
            Err(Revoked::Session) => return Poll::Ready(Err(lost().into())),
        };
        *offset = 0;
        queue.pop_front();
        Poll::Ready(Ok(sent))
    }
}

impl<W: Input> Drop for Outbox<W> {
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

fn invalid_frame() -> Failure {
    app_failure(
        "app_server_lost",
        "The app MCP server sent an invalid or oversized frame.",
    )
}

fn lost() -> Failure {
    app_failure("app_server_lost", "The app MCP server stopped.")
}
