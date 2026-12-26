//! The first prompt of a session: held until the CLI attests its session, and
//! authorized at the write.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Attestation {
    AwaitingInit,
    Pending,
    Verified,
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StdoutState {
    Reading,
    Partial,
    Drained,
}

pub(super) struct PromptGateState {
    attestation: Attestation,
    stdout: StdoutState,
    deadline: Option<Instant>,
    session_id: String,
}

/// Claude's reader publishes readiness here. The writer holds the same lock
/// through the first stdin poll, giving each whole frame a single start point.
pub(crate) struct PromptGate {
    state: Mutex<PromptGateState>,
    pub(super) changed: Notify,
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

pub(crate) struct PromptReceipt {
    pub(super) receipt: Option<oneshot::Receiver<()>>,
    pub(super) gate: Arc<PromptGate>,
}

impl PromptReceipt {
    pub(crate) fn started(&mut self, cx: &mut Context<'_>) -> Poll<bool> {
        match &mut self.receipt {
            Some(receipt) => Pin::new(receipt).poll(cx).map(|result| result.is_ok()),
            None => Poll::Pending,
        }
    }

    pub(crate) fn try_started(&mut self) -> Option<bool> {
        match self.receipt.as_mut()?.try_recv() {
            Ok(()) => Some(true),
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
            .is_some_and(|mut receipt| receipt.try_recv().is_ok());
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

pub(super) type WritePoll = Poll<io::Result<Option<usize>>>;
pub(super) type PromptWrite<'a> = dyn FnMut() -> WritePoll + 'a;
pub(super) type AuthorizePrompt = dyn Fn(&mut PromptWrite) -> Option<WritePoll> + Send + Sync;

pub(super) struct GuardedPrompt {
    pub(super) frame: Value,
    pub(super) line: Vec<u8>,
    pub(super) gate: Arc<PromptGate>,
    pub(super) authorize: Box<AuthorizePrompt>,
    pub(super) started: Option<oneshot::Sender<()>>,
    #[cfg(test)]
    pub(super) bytes: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

impl GuardedPrompt {
    pub(super) fn poll_start(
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
            if let Some(directory) = crate::base::hooks::exit_gate_directory("claude-partial-init") {
                let _ = crate::base::hooks::touch(&directory.join("partial-prompt-blocked"));
            }
        }
        if state.stdout != StdoutState::Drained
            || state.attestation == Attestation::Pending
            || state
                .deadline
                .is_none_or(|deadline| Instant::now() >= deadline)
        {
            return Poll::Pending;
        }
        if self.frame["session_id"] != state.session_id {
            self.frame["session_id"] = Value::String(state.session_id.clone());
            self.line = encode(self.frame.clone())?;
        }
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
                let _ = self.started.take().expect("prompt is starting").send(());
            }
            result
        })
    }
}
