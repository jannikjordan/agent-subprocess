//! Codex App Server's newline-delimited JSON-RPC transport.

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Value, json};
use std::io;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

// Thread results and escaped tool data can be larger than one capped SDK field.
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, serde::Serialize)]
#[serde(untagged)]
pub(crate) enum RequestId {
    Number(i64),
    Text(String),
}

#[derive(Deserialize)]
pub(crate) struct RemoteError {
    pub(crate) code: i64,
    pub(crate) message: String,
    pub(crate) data: Option<Value>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum Message {
    Request {
        id: RequestId,
        method: String,
        params: Option<Value>,
        #[serde(rename = "trace")]
        _trace: Option<IgnoredAny>,
    },
    Notification {
        method: String,
        params: Option<Value>,
    },
    Response {
        id: RequestId,
        result: Value,
    },
    Error {
        id: RequestId,
        error: RemoteError,
    },
}

#[derive(Debug)]
pub(crate) enum ReadError {
    Io(io::Error),
    LineTooLong,
    UnterminatedLine,
    InvalidMessage,
}

/// Read provider stdout one frame at a time, retaining partial data across cancellation.
pub(crate) struct Reader<R> {
    input: R,
    line: Vec<u8>,
}

impl<R: AsyncBufRead + Unpin> Reader<R> {
    /// Wrap a buffered provider stdout stream.
    pub(crate) fn new(input: R) -> Self {
        Self {
            input,
            line: Vec::new(),
        }
    }

    /// Read and decode one frame. A framing error ends the connection.
    pub(crate) async fn next(&mut self) -> Result<Option<Message>, ReadError> {
        let remaining = MAX_LINE_BYTES - self.line.len();
        (&mut self.input)
            .take(remaining as u64)
            .read_until(b'\n', &mut self.line)
            .await
            .map_err(ReadError::Io)?;
        match self.line.last() {
            None => Ok(None),
            Some(b'\n') => {
                let message =
                    serde_json::from_slice(&self.line).map_err(|_| ReadError::InvalidMessage);
                self.line.clear();
                message.map(Some)
            }
            Some(_) if self.line.len() == MAX_LINE_BYTES => Err(ReadError::LineTooLong),
            Some(_) => Err(ReadError::UnterminatedLine),
        }
    }
}

/// Write provider stdin from a single task so piped frames stay ordered.
pub(crate) struct Writer<W> {
    output: W,
    next_id: Option<i64>,
}

impl<W: AsyncWrite + Unpin> Writer<W> {
    /// Wrap provider stdin and start the client request ID sequence.
    pub(crate) fn new(output: W) -> Self {
        Self {
            output,
            next_id: Some(1),
        }
    }

    async fn send(&mut self, message: Value) -> io::Result<()> {
        let mut line = serde_json::to_vec(&message)?;
        line.push(b'\n');
        self.output.write_all(&line).await?;
        self.output.flush().await
    }

    /// Send a request and return the ID its response must carry.
    pub(crate) async fn request(&mut self, method: &str, params: Value) -> io::Result<RequestId> {
        let id = self
            .next_id
            .ok_or_else(|| io::Error::other("Codex RPC IDs exhausted"))?;
        self.next_id = id.checked_add(1);
        self.send(json!({ "id": id, "method": method, "params": params }))
            .await?;
        Ok(RequestId::Number(id))
    }

    /// Send a notification, which has no request ID.
    pub(crate) async fn notify(&mut self, method: &str, params: Option<Value>) -> io::Result<()> {
        let mut message = json!({ "method": method });
        if let Some(params) = params {
            message["params"] = params;
        }
        self.send(message).await
    }

    /// Reply to a server request with its original ID.
    pub(crate) async fn respond(&mut self, id: &RequestId, result: Value) -> io::Result<()> {
        self.send(json!({ "id": id, "result": result })).await
    }

    /// Decline a server request the caller does not handle.
    pub(crate) async fn method_not_found(&mut self, id: &RequestId) -> io::Result<()> {
        self.send(json!({ "id": id, "error": { "code": -32601, "message": "Method not found" } }))
            .await
    }
}

#[derive(Debug)]
pub(crate) enum ExchangeError {
    Read(ReadError),
    Write(io::Error),
    Eof,
    UnexpectedResponse,
    InvalidInitializeResult,
    InitializeRejected(i64),
}

pub(crate) enum Received {
    Message(Message),
    UnsupportedRequest { method: String },
}

/// Receive one message and answer unknown server requests before reporting them.
pub(crate) async fn receive<R, W>(
    reader: &mut Reader<R>,
    writer: &mut Writer<W>,
    handled_methods: &[&str],
) -> Result<Option<Received>, ExchangeError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let Some(message) = reader.next().await.map_err(ExchangeError::Read)? else {
        return Ok(None);
    };
    match message {
        Message::Request { id, method, .. } if !handled_methods.contains(&method.as_str()) => {
            writer
                .method_not_found(&id)
                .await
                .map_err(ExchangeError::Write)?;
            Ok(Some(Received::UnsupportedRequest { method }))
        }
        message => Ok(Some(Received::Message(message))),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitializeResult {
    pub(crate) user_agent: String,
    pub(crate) codex_home: String,
    pub(crate) platform_family: String,
    pub(crate) platform_os: String,
}

/// Complete the stable handshake within the caller's startup deadline.
pub(crate) async fn initialize<R, W>(
    reader: &mut Reader<R>,
    writer: &mut Writer<W>,
    mut on_event: impl FnMut(Received),
) -> Result<InitializeResult, ExchangeError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let init_id = writer
        .request(
            "initialize",
            json!({
                "clientInfo": { "name": "agent_subprocess", "version": env!("CARGO_PKG_VERSION") }
            }),
        )
        .await
        .map_err(ExchangeError::Write)?;

    let result = loop {
        match receive(reader, writer, &[]).await? {
            Some(Received::Message(Message::Response { id, result })) if id == init_id => {
                break result;
            }
            Some(Received::Message(Message::Error { id, error })) if id == init_id => {
                return Err(ExchangeError::InitializeRejected(error.code));
            }
            Some(
                event @ (Received::Message(Message::Notification { .. })
                | Received::UnsupportedRequest { .. }),
            ) => {
                on_event(event);
            }
            Some(_) => return Err(ExchangeError::UnexpectedResponse),
            None => return Err(ExchangeError::Eof),
        }
    };
    let result =
        serde_json::from_value(result).map_err(|_| ExchangeError::InvalidInitializeResult)?;
    writer
        .notify("initialized", None)
        .await
        .map_err(ExchangeError::Write)?;
    Ok(result)
}

#[cfg(test)]
mod tests;
