//! Codex App Server's newline-delimited JSON-RPC transport.

use serde::Deserializer;
use serde::de::{Error as _, MapAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::{fmt, io};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

// Thread results and escaped tool data can be larger than one capped SDK field.
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum RequestId {
    Number(i64),
    Text(String),
}

impl RequestId {
    fn decode(value: Value) -> Option<Self> {
        match value {
            Value::String(text) => Some(Self::Text(text)),
            Value::Number(number) => number.as_i64().map(Self::Number),
            _ => None,
        }
    }

    fn to_json(&self) -> Value {
        match self {
            Self::Number(number) => Value::from(*number),
            Self::Text(text) => Value::from(text.as_str()),
        }
    }
}

pub(crate) struct RemoteError {
    pub(crate) code: i64,
    pub(crate) message: String,
    pub(crate) data: Option<Value>,
}

pub(crate) enum Message {
    Request {
        id: RequestId,
        method: String,
        params: Option<Value>,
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

// Reading the envelope directly keeps duplicate fields visible. Decoding it
// into a Value first would silently let the last occurrence win.
struct Members;

impl<'de> Visitor<'de> for Members {
    type Value = BTreeMap<String, &'de RawValue>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
        let mut fields = BTreeMap::new();
        while let Some((key, value)) = access.next_entry()? {
            if fields.insert(key, value).is_some() {
                return Err(A::Error::custom("duplicate JSON-RPC field"));
            }
        }
        Ok(fields)
    }
}

fn members(line: &[u8]) -> Option<BTreeMap<String, &RawValue>> {
    let mut deserializer = serde_json::Deserializer::from_slice(line);
    let fields = deserializer.deserialize_map(Members).ok()?;
    deserializer.end().ok()?;
    Some(fields)
}

fn optional_value(value: Option<&RawValue>) -> Result<Option<Value>, serde_json::Error> {
    match value {
        Some(value) => serde_json::from_str(value.get()),
        None => Ok(None),
    }
}

impl RemoteError {
    fn decode(raw: &RawValue) -> Option<Self> {
        let fields = members(raw.get().as_bytes())?;
        Some(Self {
            code: serde_json::from_str(fields.get("code")?.get()).ok()?,
            message: serde_json::from_str(fields.get("message")?.get()).ok()?,
            data: optional_value(fields.get("data").copied()).ok()?,
        })
    }
}

impl Message {
    fn decode(line: &[u8]) -> Option<Self> {
        let mut fields = members(line)?;
        let id = match fields.remove("id") {
            Some(raw) => Some(RequestId::decode(serde_json::from_str(raw.get()).ok()?)?),
            None => None,
        };
        let message = match (id, fields.remove("method")) {
            (id, Some(raw)) => {
                let method = serde_json::from_str(raw.get()).ok()?;
                let params = optional_value(fields.remove("params")).ok()?;
                match id {
                    Some(id) => {
                        fields.remove("trace");
                        Self::Request { id, method, params }
                    }
                    None => Self::Notification { method, params },
                }
            }
            (Some(id), None) => match (fields.remove("result"), fields.remove("error")) {
                (Some(raw), None) => Self::Response {
                    id,
                    result: serde_json::from_str(raw.get()).ok()?,
                },
                (None, Some(raw)) => Self::Error {
                    id,
                    error: RemoteError::decode(raw)?,
                },
                _ => return None,
            },
            (None, None) => return None,
        };
        fields.is_empty().then_some(message)
    }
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
                let message = Message::decode(&self.line).ok_or(ReadError::InvalidMessage);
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
        self.send(json!({ "id": id.to_json(), "result": result }))
            .await
    }

    /// Decline a server request the caller does not handle.
    pub(crate) async fn method_not_found(&mut self, id: &RequestId) -> io::Result<()> {
        self.send(json!({ "id": id.to_json(), "error": { "code": -32601, "message": "Method not found" } }))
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

#[derive(Debug)]
pub(crate) struct InitializeResult {
    pub(crate) user_agent: String,
    pub(crate) codex_home: String,
    pub(crate) platform_family: String,
    pub(crate) platform_os: String,
}

impl InitializeResult {
    fn decode(value: &Value) -> Option<Self> {
        let text = |field| value.get(field)?.as_str().map(str::to_owned);
        Some(Self {
            user_agent: text("userAgent")?,
            codex_home: text("codexHome")?,
            platform_family: text("platformFamily")?,
            platform_os: text("platformOs")?,
        })
    }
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
    let result = InitializeResult::decode(&result).ok_or(ExchangeError::InvalidInitializeResult)?;
    writer
        .notify("initialized", None)
        .await
        .map_err(ExchangeError::Write)?;
    Ok(result)
}

#[cfg(test)]
mod tests;
