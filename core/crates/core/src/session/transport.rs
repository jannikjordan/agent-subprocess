//! Framing and receipt-aware stdin for managed provider sessions.

use crate::failure::{Failure, Result};
use crate::process::{self, Stop};
use crate::session::{
    ApprovalWrite, CONTROL_QUEUE, Control, ProviderEvent, ProviderEvents, TitleControl, Transport,
    approval,
};
use serde_json::Value;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

// Thread results and escaped tool data can be larger than one capped SDK field.
pub(crate) const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum ReadError {
    Io(io::Error),
    LineTooLong,
    UnterminatedLine,
    InvalidMessage,
}

pub(crate) trait DecodeFrame: Sized {
    fn decode(line: &[u8]) -> Option<Self>;
}

/// Read provider stdout one frame at a time, retaining partial data across cancellation.
pub(crate) struct Reader<R, T> {
    pub(crate) input: R,
    line: Vec<u8>,
    limit: usize,
    budget: Option<usize>,
    frame: std::marker::PhantomData<fn() -> T>,
}

impl<R: AsyncBufRead + Unpin, T: DecodeFrame> Reader<R, T> {
    pub(crate) fn new(input: R) -> Self {
        Self::with_limit(input, MAX_LINE_BYTES)
    }

    pub(crate) fn with_limit(input: R, limit: usize) -> Self {
        Self {
            input,
            line: Vec::new(),
            limit,
            budget: None,
            frame: std::marker::PhantomData,
        }
    }

    pub(crate) fn has_partial(&self) -> bool {
        !self.line.is_empty()
    }

    /// Limit raw incoming bytes for a bounded exchange, including framing.
    pub(crate) fn set_budget(&mut self, budget: Option<usize>) {
        self.budget = budget;
    }

    /// Read and decode one frame. A framing error ends the connection.
    pub(crate) async fn next(&mut self) -> std::result::Result<Option<T>, ReadError> {
        let limit = self.limit.min(self.budget.unwrap_or(self.limit));
        let remaining = limit.saturating_sub(self.line.len());
        if remaining == 0 {
            return Err(ReadError::LineTooLong);
        }
        (&mut self.input)
            .take(remaining as u64)
            .read_until(b'\n', &mut self.line)
            .await
            .map_err(ReadError::Io)?;
        match self.line.last() {
            None => Ok(None),
            Some(b'\n') => {
                if let Some(budget) = &mut self.budget {
                    *budget -= self.line.len();
                }
                let message = T::decode(&self.line).ok_or(ReadError::InvalidMessage);
                self.line.clear();
                message.map(Some)
            }
            Some(_) if self.line.len() == limit => Err(ReadError::LineTooLong),
            Some(_) => Err(ReadError::UnterminatedLine),
        }
    }
}

type EncodeApproval = Box<dyn Fn(&approval::Reply) -> Option<Value> + Send + Sync>;

enum Outbound {
    Frame(Vec<u8>, Option<oneshot::Sender<()>>),
    Prompt(Box<GuardedPrompt>),
    TurnStart(Vec<u8>, Arc<ProviderEvents>, u64, oneshot::Sender<()>),
    Approval(Arc<ProviderEvents>, Box<approval::Dispatch>, EncodeApproval),
}

/// Queue frames for the sole owner of provider stdin.
pub(crate) struct Writer {
    queue: mpsc::Sender<Outbound>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

pub(crate) trait Input: AsyncWrite + Unpin + Send + 'static {
    const OVERLAPPED: bool = false;

    fn poll_write_completion(&mut self, _: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn cancel_write(&mut self) {}

    fn abandon_write(&self) {}
}

#[cfg(unix)]
impl Input for crate::process::ChildInput {}

#[cfg(test)]
impl Input for tokio::io::DuplexStream {}

#[cfg(windows)]
impl Input for crate::process::ChildInput {
    const OVERLAPPED: bool = true;

    fn poll_write_completion(&mut self, cx: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(self).poll_write(cx, &[]).map_ok(drop)
    }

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

// Capture the same pre-write hold used by subprocess fixtures without changing
// process-global hook variables in concurrent in-process tests.
#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_APPROVAL_HOLD: std::sync::Arc<ApprovalHold>; }
#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_PROMPT_HOLD: Arc<ApprovalHold>;
    pub(crate) static TEST_PROMPT_BYTES: Arc<std::sync::atomic::AtomicUsize>;
}
#[cfg(test)]
#[derive(Default)]
pub(crate) struct ApprovalHold {
    pub entered: tokio::sync::Notify,
    pub resume: tokio::sync::Notify,
}

impl Writer {
    /// Start writing queued frames independently of provider stdout.
    pub(crate) fn new(
        mut output: impl Input,
        capacity: usize,
        provider: &'static str,
        approval_gate: &'static str,
    ) -> Self {
        let (queue, mut pending) = mpsc::channel::<Outbound>(capacity);
        #[cfg(test)]
        let prompt_hold = TEST_PROMPT_HOLD.try_with(Arc::clone).ok();
        let worker = tokio::spawn(async move {
            let mut prompt: Option<Box<GuardedPrompt>> = None;
            loop {
                let gate = prompt.as_ref().map(|prompt| Arc::clone(&prompt.gate));
                let attempt = std::future::poll_fn(|cx| match &mut prompt {
                    Some(prompt) => prompt.poll_start(&mut output, cx),
                    None => Poll::Pending,
                });
                let frame = tokio::select! {
                    biased;
                    frame = pending.recv() => frame,
                    started = attempt => {
                        let prompt = prompt.take().expect("polled prompt");
                        if let Some(written) = started? {
                            // A pipe can accept a short write. Once started, finish
                            // the same line before handling another command.
                            output.write_all(&prompt.line[written..]).await?;
                            output.flush().await?;
                        }
                        continue;
                    }
                    () = async { gate.as_ref().unwrap().changed.notified().await }, if gate.is_some() => continue,
                };
                let Some(frame) = frame else {
                    return Ok(());
                };
                match frame {
                    Outbound::Frame(line, flushed) => {
                        output.write_all(&line).await?;
                        output.flush().await?;
                        if let Some(flushed) = flushed {
                            let _ = flushed.send(());
                        }
                    }
                    Outbound::Prompt(next) => {
                        if prompt.as_ref().is_some_and(|job| {
                            job.started
                                .as_ref()
                                .is_some_and(|sender| !sender.is_closed())
                        }) {
                            return Err(io::Error::other("A provider prompt is already queued"));
                        }
                        #[cfg(test)]
                        if let Some(hold) = &prompt_hold {
                            hold.entered.notify_one();
                            hold.resume.notified().await;
                        }
                        #[cfg(debug_assertions)]
                        crate::hooks::pause_at("claude-prompt-write").await;
                        prompt = Some(next);
                    }
                    Outbound::TurnStart(line, events, turn, revoked) => {
                        write_turn_start(&mut output, &line, &events, turn, revoked).await?;
                    }
                    Outbound::Approval(events, dispatch, encode_reply) => {
                        #[cfg(test)]
                        if let Some(hold) = &events.test_hold {
                            hold.entered.notify_one();
                            hold.resume.notified().await;
                        }
                        write_approval(
                            &mut output,
                            &events,
                            *dispatch,
                            encode_reply,
                            provider,
                            approval_gate,
                        )
                        .await?;
                    }
                }
            }
        });
        Self {
            queue,
            worker: Some(worker),
        }
    }

    fn enqueue(&self, message: Value, flushed: Option<oneshot::Sender<()>>) -> io::Result<()> {
        self.queue(Outbound::Frame(encode(message)?, flushed))
    }

    fn queue(&self, frame: Outbound) -> io::Result<()> {
        self.queue.try_send(frame).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => {
                io::Error::new(io::ErrorKind::WouldBlock, "Provider write queue is full")
            }
            mpsc::error::TrySendError::Closed(_) => writer_closed(),
        })
    }

    pub(crate) async fn failure(&mut self) -> io::Error {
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

    pub(crate) fn enqueue_for_flush(&self, message: Value) -> io::Result<oneshot::Receiver<()>> {
        let (flushed, confirmation) = oneshot::channel();
        self.enqueue(message, Some(flushed))?;
        Ok(confirmation)
    }

    pub(crate) fn send(&self, message: Value) -> io::Result<()> {
        self.enqueue(message, None)
    }

    /// Queue a complete user frame for the writer to admit when stdout allows it.
    pub(crate) fn guarded_prompt(
        &self,
        frame: Value,
        gate: Arc<PromptGate>,
        events: Arc<ProviderEvents>,
        turn: Option<u64>,
    ) -> io::Result<PromptReceipt> {
        self.guarded_prompt_with(frame, gate, None, move |write| {
            events.while_active(turn, write)
        })
    }

    pub(crate) fn guarded_prompt_with(
        &self,
        frame: Value,
        gate: Arc<PromptGate>,
        check: Option<Box<CheckPrompt>>,
        authorize: impl Fn(&mut PromptWrite) -> Option<WritePoll> + Send + Sync + 'static,
    ) -> io::Result<PromptReceipt> {
        let line = encode(frame.clone())?;
        let (started, receipt) = oneshot::channel();
        self.queue(Outbound::Prompt(Box::new(GuardedPrompt {
            frame,
            line,
            gate: Arc::clone(&gate),
            authorize: Box::new(authorize),
            check,
            checking: None,
            started: Some(started),
            #[cfg(test)]
            bytes: TEST_PROMPT_BYTES.try_with(Arc::clone).ok(),
        })))?;
        Ok(PromptReceipt {
            receipt: Some(receipt),
            gate,
        })
    }

    pub(crate) fn turn_start(
        &self,
        message: Value,
        events: Arc<ProviderEvents>,
        turn: u64,
    ) -> io::Result<oneshot::Receiver<()>> {
        let (revoked, result) = oneshot::channel();
        self.queue(Outbound::TurnStart(encode(message)?, events, turn, revoked))?;
        Ok(result)
    }

    pub(crate) fn approval(
        &self,
        events: Arc<ProviderEvents>,
        dispatch: approval::Dispatch,
        encode_reply: impl Fn(&approval::Reply) -> Option<Value> + Send + Sync + 'static,
    ) -> io::Result<()> {
        self.queue(Outbound::Approval(
            events,
            Box::new(dispatch),
            Box::new(encode_reply),
        ))
    }

    /// Deliver queued refusals before closing provider stdin.
    pub(crate) async fn finish(mut self) -> io::Result<()> {
        let (replacement, _) = mpsc::channel(1);
        drop(std::mem::replace(&mut self.queue, replacement));
        let worker = self.worker.as_mut().ok_or_else(writer_closed)?;
        tokio::time::timeout(crate::session::CLOSE_GRACE / 2, worker)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Provider input close timed out"))?
            .map_err(|_| writer_closed())?
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Attestation {
    AwaitingInit,
    Pending,
    Verified,
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StdoutState {
    Reading,
    Partial,
    Drained,
}

struct PromptGateState {
    attestation: Attestation,
    stdout: StdoutState,
    deadline: Option<Instant>,
    session_id: String,
}

/// Claude's reader publishes readiness here. The writer holds the same lock
/// through the first stdin poll, giving each whole frame a single start point.
pub(crate) struct PromptGate {
    state: Mutex<PromptGateState>,
    changed: Notify,
}

impl PromptGate {
    pub(crate) fn new(session_id: Option<&str>) -> Self {
        Self {
            state: Mutex::new(PromptGateState {
                attestation: Attestation::AwaitingInit,
                stdout: StdoutState::Reading,
                deadline: None,
                session_id: session_id.unwrap_or("default").to_owned(),
            }),
            changed: Notify::new(),
        }
    }

    pub(crate) fn attest(&self, attestation: Attestation, session_id: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        state.attestation = attestation;
        if attestation == Attestation::Pending {
            state.deadline = None;
        }
        if let Some(id) = session_id {
            state.session_id = id.to_owned();
        }
        self.changed.notify_one();
    }

    pub(crate) fn set_deadline(&self, deadline: Instant) {
        let mut state = self.state.lock().unwrap();
        if state.deadline != Some(deadline) {
            state.deadline = Some(deadline);
            self.changed.notify_one();
        }
    }

    pub(crate) fn poll_stdout<R: AsyncRead + Unpin, T: DecodeFrame>(
        &self,
        reader: &mut Reader<BufReader<R>, T>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<Option<T>, ReadError>> {
        let mut state = self.state.lock().unwrap();
        let frame = std::pin::pin!(reader.next()).poll(cx);
        let stdout = if frame.is_ready()
            || !reader.input.buffer().is_empty()
            || !tokio::task::coop::has_budget_remaining()
        {
            StdoutState::Reading
        } else if reader.has_partial() {
            StdoutState::Partial
        } else {
            StdoutState::Drained
        };
        if state.stdout != stdout {
            state.stdout = stdout;
            self.changed.notify_one();
        }
        frame
    }
}

type PromptStart = std::result::Result<(), Failure>;

pub(crate) struct PromptReceipt {
    receipt: Option<oneshot::Receiver<PromptStart>>,
    gate: Arc<PromptGate>,
}

impl PromptReceipt {
    pub(crate) fn started(&mut self, cx: &mut Context<'_>) -> Poll<bool> {
        self.admitted(cx).map(|result| matches!(result, Ok(true)))
    }

    pub(crate) fn admitted(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<bool, Failure>> {
        match &mut self.receipt {
            Some(receipt) => Pin::new(receipt).poll(cx).map(|result| match result {
                Ok(started) => started.map(|()| true),
                Err(_) => Ok(false),
            }),
            None => Poll::Pending,
        }
    }

    pub(crate) fn try_started(&mut self) -> Option<bool> {
        match self.receipt.as_mut()?.try_recv() {
            Ok(started) => Some(started.is_ok()),
            Err(oneshot::error::TryRecvError::Closed) => Some(false),
            Err(oneshot::error::TryRecvError::Empty) => None,
        }
    }

    /// Cancel under the writer's start lock and report whether it already started.
    pub(crate) fn cancel(&mut self) -> bool {
        let _state = self.gate.state.lock().unwrap();
        let started = self
            .receipt
            .take()
            .is_some_and(|mut receipt| matches!(receipt.try_recv(), Ok(Ok(()))));
        self.gate.changed.notify_one();
        started
    }
}

impl Drop for PromptReceipt {
    fn drop(&mut self) {
        if self.receipt.is_some() {
            self.cancel();
        }
    }
}

type WritePoll = Poll<io::Result<Option<usize>>>;
type PromptWrite<'a> = dyn FnMut() -> WritePoll + 'a;
type AuthorizePrompt = dyn Fn(&mut PromptWrite) -> Option<WritePoll> + Send + Sync;
type PromptPermit = Box<dyn Send>;
type PromptCheck = Pin<Box<dyn Future<Output = std::result::Result<PromptPermit, Failure>> + Send>>;
pub(crate) type CheckPrompt = dyn Fn() -> PromptCheck + Send + Sync;

struct GuardedPrompt {
    frame: Value,
    line: Vec<u8>,
    gate: Arc<PromptGate>,
    authorize: Box<AuthorizePrompt>,
    check: Option<Box<CheckPrompt>>,
    checking: Option<PromptCheck>,
    started: Option<oneshot::Sender<PromptStart>>,
    #[cfg(test)]
    bytes: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

impl GuardedPrompt {
    fn poll_start(
        &mut self,
        output: &mut impl Input,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<Option<usize>>> {
        let state = self.gate.state.lock().unwrap();
        if self.started.as_ref().is_none_or(oneshot::Sender::is_closed)
            || state.attestation == Attestation::Failed
        {
            return Poll::Ready(Ok(None));
        }
        if state.stdout == StdoutState::Partial {
            #[cfg(debug_assertions)]
            if let Some(directory) = crate::hooks::exit_gate_directory("claude-partial-init") {
                let _ = crate::hooks::touch(&directory.join("partial-prompt-blocked"));
            }
        }
        if state.stdout != StdoutState::Drained
            || state.attestation == Attestation::Pending
            || state
                .deadline
                .is_none_or(|deadline| Instant::now() >= deadline)
        {
            self.checking = None;
            return Poll::Pending;
        }
        if self.frame["session_id"] != state.session_id {
            self.frame["session_id"] = Value::String(state.session_id.clone());
            self.line = encode(self.frame.clone())?;
        }
        let _permit = if let Some(check) = &self.check {
            let result = ready!(self.checking.get_or_insert_with(check).as_mut().poll(cx));
            self.checking = None;
            match result {
                Ok(permit) => Some(permit),
                Err(failure) => {
                    let _ = self
                        .started
                        .take()
                        .expect("prompt is queued")
                        .send(Err(failure));
                    return Poll::Ready(Ok(None));
                }
            }
        } else {
            None
        };
        // A pipe that cannot accept the first byte must get a new permit on retry.
        (self.authorize)(&mut || {
            let count = ready!(Pin::new(&mut *output).poll_write(cx, &self.line))?;
            #[cfg(test)]
            if let Some(bytes) = &self.bytes {
                bytes.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
            }
            if count == 0 {
                return Poll::Ready(Err(writer_closed()));
            }
            Poll::Ready(Ok(Some(count)))
        })
        .unwrap_or(Poll::Ready(Ok(None)))
        .map(|result| {
            if matches!(result, Ok(Some(_))) {
                // Publication must precede reader handling of any native reply.
                let _ = self.started.take().expect("prompt is starting").send(Ok(()));
            }
            result
        })
    }
}

pub(crate) fn encode(message: Value) -> io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(&message)?;
    line.push(b'\n');
    if line.len() > MAX_LINE_BYTES {
        return Err(io::Error::other("Provider output exceeds the frame limit"));
    }
    Ok(line)
}

async fn write_turn_start<W: Input>(
    output: &mut W,
    line: &[u8],
    events: &ProviderEvents,
    turn: u64,
    revoked: oneshot::Sender<()>,
) -> io::Result<()> {
    #[cfg(debug_assertions)]
    crate::hooks::pause_at("codex-turn-write").await;
    let mut changes = events.approval_changes();
    let mut offset = 0;
    #[cfg(debug_assertions)]
    if crate::hooks::exit_gate_directory("codex-turn-prefix").is_some() {
        output.write_all(&line[..1]).await?;
        offset = 1;
        crate::hooks::pause_at("codex-turn-prefix").await;
    }
    let end = line.len() - usize::from(W::OVERLAPPED);
    let written = std::future::poll_fn(|cx| {
        // A regular interrupt after the prefix needs a native turn to interrupt.
        // Drift closes grants for every turn, including this in-flight write.
        let cutoff = if offset == 0 { turn } else { u64::MAX };
        match events.while_active(Some(cutoff), || {
            ready!(poll_frame(output, cx, line, &mut offset, end))?;
            output.poll_write_completion(cx)
        }) {
            Some(attempt) => attempt.map(|result| result.map(|()| true)),
            None => Poll::Ready(Ok(false)),
        }
    });
    tokio::pin!(written);
    let mut sent = loop {
        tokio::select! {
            result = &mut written => break result?,
            Ok(()) = changes.changed() => {},
        }
    };
    if !sent && offset != 0 {
        output.cancel_write();
        // A submitted brace can complete before cancellation takes effect.
        // Preserve the RPC and let the driver interrupt the resulting turn.
        sent = offset == end
            && std::future::poll_fn(|cx| output.poll_write_completion(cx))
                .await
                .is_ok();
    }
    if sent {
        output.write_all(&line[end..]).await?;
        output.flush().await
    } else {
        let _ = revoked.send(());
        if offset == 0 {
            return Ok(());
        }
        output.abandon_write();
        Err(writer_closed())
    }
}

fn poll_frame(
    output: &mut impl Input,
    cx: &mut std::task::Context<'_>,
    line: &[u8],
    offset: &mut usize,
    end: usize,
) -> Poll<io::Result<()>> {
    while *offset < end {
        // EOF may delimit a record. Leave the closing brace out of the prefix
        // so a revoked partial write cannot be interpreted as a complete request.
        let tail = line.len() - 2;
        let chunk = if *offset < tail { tail } else { end };
        let bytes = ready!(Pin::new(&mut *output).poll_write(cx, &line[*offset..chunk]))?;
        if bytes == 0 {
            return Poll::Ready(Err(writer_closed()));
        }
        *offset += bytes;
    }
    Poll::Ready(Ok(()))
}

async fn write_approval(
    output: &mut impl Input,
    events: &ProviderEvents,
    dispatch: approval::Dispatch,
    encode_reply: EncodeApproval,
    provider: &str,
    _approval_gate: &'static str,
) -> io::Result<()> {
    #[cfg(debug_assertions)]
    if crate::hooks::enabled(crate::hooks::EXIT_GATE) {
        tokio::task::spawn_blocking(move || crate::hooks::exit_gate(_approval_gate))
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
            format!("The {provider} approval reply could not be written."),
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
                line = encode(encode_reply(reply).ok_or_else(failed)?).map_err(|_| failed())?;
                // On Windows make the closing brace a one-byte write. A
                // cancelled short write must leave invalid JSON even at EOF.
                end = line.len() - usize::from(cfg!(windows));
                decision.clone_from(&reply.decision);
            }
            poll_frame(output, cx, &line, &mut offset, end).map_err(|_| failed())
        })
        .await
        .map_err(|_| writer_closed())?;
    #[cfg(windows)]
    if offset != 0 {
        // A CLI can read a final unterminated line at EOF. Delimit the committed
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
    io::Error::new(io::ErrorKind::BrokenPipe, "Provider writer closed")
}

/// Keep control alive after a provider failure until the session driver drains.
pub(crate) fn worker(
    events: ProviderEvents,
    title_control: TitleControl,
    run: impl for<'a> FnOnce(
        &'a mut mpsc::Receiver<Control>,
        &'a Arc<ProviderEvents>,
        &'a Stop,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>
    + Send
    + 'static,
) -> Transport {
    let (control, mut controls) = mpsc::channel(CONTROL_QUEUE);
    let (shutdown, stop) = process::stop_channel();
    let worker = tokio::spawn(async move {
        let events = Arc::new(events);
        if let Err(error) = run(&mut controls, &events, &stop).await
            && !stop.is_set()
            && events
                .send(ProviderEvent::Failed(error.into_failure()))
                .await
                .is_ok()
        {
            loop {
                tokio::select! {
                    () = stop.wait() => break,
                    command = controls.recv() => match command {
                        Some(Control::Approval(dispatch)) => {
                            let _ = events.send(ProviderEvent::ApprovalDispatched(
                                dispatch.reply.key.instance,
                                approval::Outcome::Unwritable(dispatch.reason),
                            )).await;
                        }
                        Some(Control::Close) | None => {
                            let _ = events.close_input(|| {}).await;
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    });
    Transport::managed(control, title_control, async move {
        shutdown.request(process::StopReason::Cancel);
        let _ = worker.await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Default)]
    struct PendingTail<const OVERLAPPED: bool> {
        delivered: Vec<u8>,
        pending: bool,
        cancelled: bool,
        completes: bool,
    }

    impl<const O: bool> AsyncWrite for PendingTail<O> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            if !O && bytes.ends_with(b"\n") {
                return Poll::Pending;
            }
            if O && bytes == b"}" {
                self.pending = true;
            } else {
                self.delivered.extend_from_slice(bytes);
            }
            Poll::Ready(Ok(bytes.len()))
        }
        fn poll_flush(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> Poll<io::Result<()>> {
            self.poll_flush(cx)
        }
    }

    impl<const O: bool> Input for PendingTail<O> {
        const OVERLAPPED: bool = O;

        fn poll_write_completion(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> Poll<io::Result<()>> {
            if self.pending {
                Poll::Pending
            } else if self.cancelled {
                Poll::Ready(Err(writer_closed()))
            } else {
                Poll::Ready(Ok(()))
            }
        }
        fn cancel_write(&mut self) {
            if std::mem::take(&mut self.pending) {
                if self.completes {
                    self.delivered.push(b'}');
                } else {
                    self.cancelled = true;
                }
            }
        }
    }

    #[tokio::test]
    async fn drift_cancels_a_submitted_but_pending_turn_brace() {
        revoke_tail::<true>(false).await;
        revoke_tail::<true>(true).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_drift_cuts_off_the_final_pair() {
        revoke_tail::<false>(false).await;
    }

    async fn revoke_tail<const O: bool>(completes: bool) {
        let mut output = PendingTail::<O> {
            completes,
            ..Default::default()
        };
        let (events, _) = ProviderEvents::for_test();
        let (revoked, mut receipt) = oneshot::channel();
        let line = b"{\"method\":\"turn/start\"}\n";
        {
            let mut write = Box::pin(write_turn_start(&mut output, line, &events, 1, revoked));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(write.as_mut().poll(&mut cx).is_pending());
            events.stop_grants(u64::MAX);
            assert!(
                matches!(write.as_mut().poll(&mut cx), Poll::Ready(result) if result.is_ok() == completes)
            );
        }
        assert_eq!(output.cancelled, O && !completes);
        assert_eq!(
            output.delivered,
            &line[..if completes {
                line.len()
            } else {
                line.len() - 2
            }]
        );
        assert_eq!(receipt.try_recv().is_ok(), !completes);
    }

    #[tokio::test]
    async fn broken_pipe_cannot_acknowledge_a_queued_approval() {
        let (output, peer) = tokio::io::duplex(1);
        let mut writer = Writer::new(output, 1, "Claude", "transport-test-write");
        let (events, mut rx) = ProviderEvents::for_test();
        events
            .send(ProviderEvent::Approval(approval::Request {
                evidence: None,
                key: approval::Key {
                    instance: 0,
                    generation: 1,
                    turn: 1,
                    request: "native".into(),
                    item: None,
                },
                preview: json!({"kind":"tool","preview_complete":true,"decisions":["allow","deny"],
                    "action":{"tool":"Write","input":{},"paths":[]}}),
                credit: None,
            }))
            .await
            .unwrap();
        let Some(ProviderEvent::Approval(request)) = rx.recv().await else {
            panic!("expected registered approval");
        };
        let instance = request.key.instance;
        drop(peer);
        writer
            .approval(
                Arc::clone(&events),
                approval::Dispatch {
                    reply: approval::Reply {
                        key: request.key,
                        decision: "allow".into(),
                        fields: Default::default(),
                        credit: request.credit,
                    },
                    reason: "answered",
                    deadline: None,
                },
                |reply| Some(json!({"decision": reply.decision})),
            )
            .unwrap();
        assert_eq!(writer.failure().await.kind(), io::ErrorKind::BrokenPipe);
        assert!(matches!(rx.try_recv(),
            Ok(ProviderEvent::ApprovalDispatched(id, approval::Outcome::Unwritable("answered"))) if id == instance
        ));
    }
}
