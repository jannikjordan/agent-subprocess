//! Codex App Server's newline-delimited JSON-RPC transport.

use super::approvals::Pending;
use crate::failure::Failure;
use crate::providers::{Shape, parse_object};
use crate::session::{ApprovalWrite, ProviderEvents, approval};
use serde_json::{Map, Value, json};
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Poll, ready};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

// Thread results and escaped tool data can be larger than one capped SDK field.
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const WRITE_QUEUE_CAPACITY: usize = 16;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum RequestId {
    Number(i64),
    Text(String),
}

impl RequestId {
    pub(super) fn decode(value: Value) -> Option<Self> {
        match value {
            Value::String(text) => Some(Self::Text(text)),
            Value::Number(number) => number.as_i64().map(Self::Number),
            _ => None,
        }
    }

    pub(super) fn to_json(&self) -> Value {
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

fn take_string(fields: &mut Map<String, Value>, key: &str) -> Option<String> {
    match fields.remove(key)? {
        Value::String(value) => Some(value),
        _ => None,
    }
}

impl RemoteError {
    fn decode(value: Value) -> Option<Self> {
        let Value::Object(mut fields) = value else {
            return None;
        };
        Some(Self {
            code: fields.remove("code")?.as_i64()?,
            message: take_string(&mut fields, "message")?,
            data: fields.remove("data").filter(|value| !value.is_null()),
        })
    }
}

impl Message {
    pub(super) fn decode(line: &[u8]) -> Option<Self> {
        // Provider results can authorize startup, so preserve duplicate-key
        // detection throughout the envelope and its payload.
        let mut fields = parse_object(std::str::from_utf8(line).ok()?, &Shape::Unique)?;
        let id = match fields.remove("id") {
            Some(value) => Some(RequestId::decode(value)?),
            None => None,
        };
        let message = if fields.contains_key("method") {
            let method = take_string(&mut fields, "method")?;
            let params = fields.remove("params").filter(|value| !value.is_null());
            if let Some(id) = id {
                // App Server requests can carry extension fields alongside the RPC fields.
                return (!fields.contains_key("result") && !fields.contains_key("error"))
                    .then_some(Self::Request { id, method, params });
            }
            Self::Notification { method, params }
        } else {
            let id = id?;
            match (fields.remove("result"), fields.remove("error")) {
                (Some(result), None) => Self::Response { id, result },
                (None, Some(error)) => Self::Error {
                    id,
                    error: RemoteError::decode(error)?,
                },
                _ => return None,
            }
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

enum Outbound {
    Frame(Vec<u8>, Option<oneshot::Sender<()>>),
    Approval(
        Arc<ProviderEvents>,
        Box<approval::Dispatch>,
        Option<Pending>,
    ),
}

/// Queue frames for the sole owner of provider stdin.
pub(crate) struct Writer {
    queue: mpsc::Sender<Outbound>,
    worker: Option<JoinHandle<io::Result<()>>>,
    next_id: Option<i64>,
}

pub(super) trait Input: AsyncWrite + Unpin + Send + 'static {
    #[cfg(windows)]
    fn cancel_write(&mut self) {}

    #[cfg(windows)]
    fn abandon_write(&self) {}
}

#[cfg(unix)]
impl<W: AsyncWrite + Unpin + Send + 'static> Input for W {}

#[cfg(windows)]
impl Input for crate::process::ChildInput {
    fn cancel_write(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::IO::CancelIoEx;
        // SAFETY: this is the live outbound server handle. Only this writer
        // submits writes, and Mio owns the overlapped state until completion.
        // ERROR_NOT_FOUND can mean the write already completed.
        unsafe { CancelIoEx(self.as_raw_handle(), std::ptr::null()) };
    }

    fn abandon_write(&self) {
        // Dropping a Mio pipe permits pending writes to continue. Disconnect
        // cancels them and closes the peer even if it never reads the prefix.
        let _ = self.disconnect();
    }
}

impl Writer {
    /// Start writing queued frames independently of provider stdout.
    pub(super) fn new(mut output: impl Input) -> Self {
        let (queue, mut pending) = mpsc::channel::<Outbound>(WRITE_QUEUE_CAPACITY);
        let worker = tokio::spawn(async move {
            while let Some(frame) = pending.recv().await {
                match frame {
                    Outbound::Frame(line, flushed) => {
                        output.write_all(&line).await?;
                        output.flush().await?;
                        if let Some(flushed) = flushed {
                            let _ = flushed.send(());
                        }
                    }
                    Outbound::Approval(events, dispatch, pending) => {
                        write_approval(&mut output, &events, *dispatch, pending.as_ref()).await?;
                    }
                }
            }
            Ok(())
        });
        Self {
            queue,
            worker: Some(worker),
            next_id: Some(1),
        }
    }

    fn enqueue(&self, message: Value, flushed: Option<oneshot::Sender<()>>) -> io::Result<()> {
        self.queue(Outbound::Frame(encode(message)?, flushed))
    }

    fn queue(&self, frame: Outbound) -> io::Result<()> {
        self.queue.try_send(frame).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => {
                io::Error::new(io::ErrorKind::WouldBlock, "Codex RPC write queue is full")
            }
            mpsc::error::TrySendError::Closed(_) => writer_closed(),
        })
    }

    async fn failure(&mut self) -> io::Error {
        let Some(worker) = &mut self.worker else {
            return writer_closed();
        };
        let outcome = worker.await;
        self.worker = None;
        match outcome {
            Ok(Err(error)) => error,
            _ => writer_closed(),
        }
    }

    fn enqueue_for_flush(&self, message: Value) -> io::Result<oneshot::Receiver<()>> {
        let (flushed, confirmation) = oneshot::channel();
        self.enqueue(message, Some(flushed))?;
        Ok(confirmation)
    }

    fn request_with(&mut self, frame: impl FnOnce(i64) -> Value) -> io::Result<RequestId> {
        let id = self
            .next_id
            .ok_or_else(|| io::Error::other("Codex RPC IDs exhausted"))?;
        self.enqueue(frame(id), None)?;
        self.next_id = id.checked_add(1);
        Ok(RequestId::Number(id))
    }

    /// Queue a request and return the ID its response must carry.
    pub(crate) fn request(&mut self, method: &str, params: Value) -> io::Result<RequestId> {
        self.request_with(|id| request_frame(id, method, params))
    }

    /// Queue a notification, which has no request ID.
    pub(crate) fn notify(&self, method: &str, params: Option<Value>) -> io::Result<()> {
        self.enqueue(notification_frame(method, params), None)
    }

    /// Queue a response carrying the original server request ID.
    pub(crate) fn respond(&self, id: &RequestId, result: Value) -> io::Result<()> {
        self.enqueue(json!({ "id": id.to_json(), "result": result }), None)
    }

    pub(super) fn approval(
        &self,
        events: Arc<ProviderEvents>,
        dispatch: approval::Dispatch,
        pending: Option<Pending>,
    ) -> io::Result<()> {
        self.queue(Outbound::Approval(events, Box::new(dispatch), pending))
    }

    pub(super) fn method_not_found(&self, id: &RequestId) -> io::Result<()> {
        self.enqueue(
            json!({ "id": id.to_json(), "error": { "code": -32601, "message": "Method not found" } }),
            None,
        )
    }

    /// Deliver queued refusals before closing provider stdin.
    pub(super) async fn finish(mut self) -> io::Result<()> {
        let (replacement, _) = mpsc::channel(1);
        drop(std::mem::replace(&mut self.queue, replacement));
        let worker = self.worker.as_mut().ok_or_else(writer_closed)?;
        tokio::time::timeout(crate::session::CLOSE_GRACE / 2, worker)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Codex RPC close timed out"))?
            .map_err(|_| writer_closed())?
    }
}

fn encode(message: Value) -> io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(&message)?;
    line.push(b'\n');
    if line.len() > MAX_LINE_BYTES {
        return Err(io::Error::other("Codex RPC output exceeds the frame limit"));
    }
    Ok(line)
}

async fn write_approval(
    output: &mut impl Input,
    events: &ProviderEvents,
    dispatch: approval::Dispatch,
    pending: Option<&Pending>,
) -> io::Result<()> {
    #[cfg(debug_assertions)]
    if crate::hooks::enabled(crate::hooks::EXIT_GATE) {
        tokio::task::spawn_blocking(|| crate::hooks::exit_gate("codex-approval-write"))
            .await
            .map_err(io::Error::other)?;
    }
    let mut decision = String::new();
    let mut line = Vec::new();
    let mut offset = 0;
    let mut end = 0;
    #[cfg(windows)]
    let mut cancelled = false;
    let failed = || {
        Failure::new(
            "provider_error",
            "The Codex approval reply could not be written.",
        )
    };
    events
        .dispatch_when_written(dispatch, |cx, step| {
            let reply = match step {
                ApprovalWrite::Reply(reply) => reply,
                ApprovalWrite::Complete { cancel } => {
                    #[cfg(windows)]
                    {
                        if cancel && !cancelled {
                            output.cancel_write();
                            cancelled = true;
                        }
                        // Mio reports the completion status on the next write.
                        // A zero-byte probe observes it after CancelIoEx as well.
                        ready!(Pin::new(&mut *output).poll_write(cx, &[])).map_err(|_| failed())?;
                    }
                    #[cfg(unix)]
                    if cancel {
                        return Poll::Ready(Err(Failure::timeout()));
                    }
                    return Pin::new(&mut *output).poll_flush(cx).map_err(|_| failed());
                }
                ApprovalWrite::Abandon => {
                    return Poll::Ready(if offset == 0 {
                        Ok(())
                    } else {
                        #[cfg(windows)]
                        output.abandon_write();
                        Err(failed())
                    });
                }
            };
            if decision != reply.decision {
                if offset != 0 {
                    return Poll::Ready(Err(failed()));
                }
                let pending = pending.ok_or_else(failed)?;
                line = encode(json!({"id":pending.id.to_json(),"result":pending.response(reply)}))
                    .map_err(|_| failed())?;
                // On Windows make the closing brace a one-byte write. A
                // cancelled short write must leave invalid JSON even at EOF.
                end = line.len() - usize::from(cfg!(windows));
                decision.clone_from(&reply.decision);
            }
            while offset < end {
                // Leave the closing brace out of a partial frame. On Windows
                // the pipe also waits for the prefix write before taking this tail.
                let tail = line.len() - 2;
                let chunk = if offset < tail { tail } else { end };
                let bytes = ready!(Pin::new(&mut *output).poll_write(cx, &line[offset..chunk]))
                    .map_err(|_| failed())?;
                if bytes == 0 {
                    return Poll::Ready(Err(failed()));
                }
                offset += bytes;
            }
            Poll::Ready(Ok(()))
        })
        .await
        .map_err(|_| writer_closed())?;
    #[cfg(windows)]
    if offset != 0 {
        // Codex reads a final unterminated line at EOF. Delimit the committed
        // object before sending another frame on this byte stream.
        output.write_all(&line[end..]).await?;
    }
    Ok(())
}

impl Drop for Writer {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

fn writer_closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "Codex RPC writer closed")
}

fn request_frame(id: i64, method: &str, params: Value) -> Value {
    json!({ "id": id, "method": method, "params": params })
}

fn notification_frame(method: &str, params: Option<Value>) -> Value {
    let mut message = json!({ "method": method });
    if let Some(params) = params {
        message["params"] = params;
    }
    message
}

/// Build the stable handshake request shared with the restricted account probe.
pub(crate) fn initialize_request(id: i64) -> Value {
    request_frame(
        id,
        "initialize",
        json!({
            "clientInfo": { "name": "agent_subprocess", "version": env!("CARGO_PKG_VERSION") }
        }),
    )
}

/// Build the notification that acknowledges a successful initialization.
pub(crate) fn initialized_notification() -> Value {
    notification_frame("initialized", None)
}

#[derive(Debug)]
pub(crate) enum ExchangeError {
    Read(ReadError),
    Write(io::Error),
    Eof,
    UnexpectedResponse,
    InvalidInitializeResult,
    InitializeRejected(i64),
    Timeout,
}

pub(crate) enum Received {
    Message(Message),
    UnsupportedRequest { method: String },
}

/// Receive one message. Unknown requests queue a reply while stdout remains readable.
pub(crate) async fn receive<R: AsyncBufRead + Unpin>(
    reader: &mut Reader<R>,
    writer: &mut Writer,
    handled_methods: &[&str],
) -> Result<Option<Received>, ExchangeError> {
    let message = receive_raw(reader, writer).await?;
    let Some(message) = message else {
        return Ok(None);
    };
    match message {
        Message::Request { id, method, .. } if !handled_methods.contains(&method.as_str()) => {
            writer.method_not_found(&id).map_err(ExchangeError::Write)?;
            Ok(Some(Received::UnsupportedRequest { method }))
        }
        message => Ok(Some(Received::Message(message))),
    }
}

pub(super) async fn receive_raw<R: AsyncBufRead + Unpin>(
    reader: &mut Reader<R>,
    writer: &mut Writer,
) -> Result<Option<Message>, ExchangeError> {
    tokio::select! {
        biased;
        error = writer.failure() => Err(ExchangeError::Write(error)),
        result = reader.next() => result.map_err(ExchangeError::Read),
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

fn dispatch_startup_event(
    event: Received,
    on_event: &mut impl FnMut(Received),
) -> Result<(), ExchangeError> {
    match event {
        Received::Message(Message::Notification { .. }) | Received::UnsupportedRequest { .. } => {
            on_event(event);
            Ok(())
        }
        _ => Err(ExchangeError::UnexpectedResponse),
    }
}

/// Complete the handshake within the startup deadline and the RPC time limit.
/// A failed or cancelled handshake drops both pipes, including after a partial write.
pub(crate) async fn initialize<R: AsyncBufRead + Unpin>(
    mut reader: Reader<R>,
    mut writer: Writer,
    startup_deadline: Instant,
    experimental_api: bool,
    mut on_event: impl FnMut(Received),
) -> Result<(Reader<R>, Writer, InitializeResult), ExchangeError> {
    let deadline = startup_deadline.min(Instant::now() + HANDSHAKE_TIMEOUT);
    let result = tokio::time::timeout_at(deadline, async {
        let init_id = writer
            .request_with(|id| {
                let mut request = initialize_request(id);
                if experimental_api {
                    // This exposes command permission scope without enabling
                    // the separate managed human checkpoint capability.
                    request["params"]["capabilities"] = json!({"experimentalApi":true});
                }
                request
            })
            .map_err(ExchangeError::Write)?;
        let result = loop {
            match receive(&mut reader, &mut writer, &[]).await? {
                Some(Received::Message(Message::Response { id, result })) if id == init_id => {
                    break result;
                }
                Some(Received::Message(Message::Error { id, error })) if id == init_id => {
                    return Err(ExchangeError::InitializeRejected(error.code));
                }
                Some(event) => dispatch_startup_event(event, &mut on_event)?,
                None => return Err(ExchangeError::Eof),
            }
        };
        let result =
            InitializeResult::decode(&result).ok_or(ExchangeError::InvalidInitializeResult)?;
        let mut flushed = writer
            .enqueue_for_flush(initialized_notification())
            .map_err(ExchangeError::Write)?;
        // The server can finish writing stdout before it reads stdin. Keep
        // draining while earlier replies and initialized wait on the write pipe.
        let mut stdout_open = true;
        loop {
            tokio::select! {
                biased;
                confirmation = &mut flushed => {
                    if confirmation.is_err() {
                        return Err(ExchangeError::Write(writer.failure().await));
                    }
                    return Ok(result);
                }
                incoming = receive(&mut reader, &mut writer, &[]), if stdout_open => {
                    match incoming? {
                        Some(event) => dispatch_startup_event(event, &mut on_event)?,
                        None => stdout_open = false,
                    }
                }
            }
        }
    })
    .await
    .map_err(|_| ExchangeError::Timeout)??;

    Ok((reader, writer, result))
}

#[cfg(test)]
mod tests;
