//! Write a child's input and read its output streams, within their caps.

use crate::base::failure::{Error, Failure, Result};
use std::io;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
#[cfg(test)]
use super::{TEST_COMPLETION_READ, TEST_RECORD_PAUSE};
use super::{
    ChildInput, InputGate, MAX_RECORD, Prepared, RecordMode, Reply, STDERR_SAMPLE, check_deadline,
};

pub(super) enum Input {
    Data(Vec<u8>),
    /// The flag is set once the bytes are written completely.
    Announced(Vec<u8>, std::sync::Arc<std::sync::atomic::AtomicBool>),
    Guarded(Vec<u8>, InputGate, std::sync::Arc<std::sync::atomic::AtomicBool>),
    Prepared(Prepared, std::sync::Arc<std::sync::atomic::AtomicBool>),
    Close,
}

/// Reader state is separate from task scheduling and process-tree membership.
pub(super) struct ReadProgress {
    state: Mutex<ReadState>,
    pub(super) changed: Notify,
    pub(super) draining: std::sync::atomic::AtomicBool,
    pub(super) pending_is_empty: bool,
}

struct ReadState {
    last: Instant,
    empty: [Option<Instant>; 2],
    ended: [bool; 2],
}

impl ReadProgress {
    pub(super) fn new() -> Self {
        let pending_is_empty = !cfg!(windows);
        #[cfg(test)]
        let pending_is_empty = pending_is_empty && TEST_COMPLETION_READ.try_with(|_| ()).is_err();
        Self::with_pending_is_empty(pending_is_empty)
    }

    pub(super) fn with_pending_is_empty(pending_is_empty: bool) -> Self {
        Self {
            pending_is_empty,
            state: Mutex::new(ReadState {
                last: Instant::now(),
                empty: [None; 2],
                ended: [false; 2],
            }),
            changed: Notify::new(),
            draining: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(super) fn mark(&self) {
        self.state.lock().unwrap().last = Instant::now();
        self.changed.notify_one();
    }

    pub(super) fn idle_at(&self, grace: Duration) -> Option<Instant> {
        let state = self.state.lock().unwrap();
        let mut last = state.last;
        for i in 0..2 {
            if !state.ended[i] {
                last = last.max(state.empty[i]?);
            }
        }
        Some(last + grace)
    }

    pub(super) fn observed(&self, index: usize, pending: bool, ended: bool) {
        let mut state = self.state.lock().unwrap();
        if pending {
            // IOCP Pending can mean data is in flight, not that the pipe is empty.
            // Windows must drain to EOF, cancellation or the operation deadline.
            if !self.pending_is_empty {
                return;
            }
            if !self.draining.load(std::sync::atomic::Ordering::Relaxed)
                || state.empty[index].is_some()
            {
                return;
            }
            state.empty[index] = Some(Instant::now());
        } else {
            state.empty[index] = None;
            state.ended[index] = ended;
        }
        drop(state);
        self.changed.notify_one();
    }
}

/// Observe the underlying read, excluding delays before the reader is polled.
pub(super) struct ObservedRead<'a, R> {
    pub(super) inner: R,
    pub(super) progress: &'a ReadProgress,
    pub(super) index: usize,
}

impl<R: AsyncRead + Unpin> AsyncRead for ObservedRead<'_, R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let result = Pin::new(&mut this.inner).poll_read(cx, buf);
        match &result {
            std::task::Poll::Pending => this.progress.observed(this.index, true, false),
            std::task::Poll::Ready(result) => this.progress.observed(
                this.index,
                false,
                result.is_err() || buf.filled().len() == before,
            ),
        }
        result
    }
}

/// Model a completed kernel read whose completion packet has not been delivered.
#[cfg(test)]
pub(super) struct CompletionRead<R> {
    pub(super) inner: R,
    pub(super) delay: Option<Pin<Box<tokio::time::Sleep>>>,
}

#[cfg(test)]
impl<R: AsyncRead + Unpin> AsyncRead for CompletionRead<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Some(delay) = &mut this.delay {
            std::task::ready!(delay.as_mut().poll(cx));
            this.delay = None;
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

pub(super) async fn write_input(stdin: Option<ChildInput>, mut receiver: mpsc::UnboundedReceiver<Input>) -> Result<()> {
    let Some(mut stdin) = stdin else { return Ok(()) };
    while let Some(input) = receiver.recv().await {
        match input {
            Input::Data(data) => {
                // A startup failure may close stdin before the CLI reports its cause.
                if stdin.write_all(&data).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
            // The runtime has one thread and a pipe's flush never yields, so
            // the flag is set in the poll of the last write: no answer can be
            // read in between.
            Input::Announced(data, written) => {
                if stdin.write_all(&data).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
                written.store(true, std::sync::atomic::Ordering::Release);
            }
            Input::Guarded(data, mut gate, delivered) => {
                write_guarded(&mut stdin, &data, &mut gate).await?;
                delivered.store(true, std::sync::atomic::Ordering::Release);
            }
            Input::Prepared(prepared, delivered) => {
                let mut frame = prepared.await?;
                write_guarded(&mut stdin, &frame.data, &mut frame.gate).await?;
                delivered.store(true, std::sync::atomic::Ordering::Release);
                (frame.delivered)();
            }
            Input::Close => break,
        }
    }
    let _ = stdin.shutdown().await;
    Ok(())
}

pub(super) async fn write_guarded(
    stdin: &mut (impl AsyncWrite + Unpin),
    frame: &[u8],
    gate: &mut impl FnMut() -> std::result::Result<(), Failure>,
) -> Result<()> {
    let boundary = frame.len().checked_sub(2).filter(|&offset| &frame[offset..] == b"}\n")
        .ok_or_else(|| Failure::protocol("The held prompt is not a complete JSON frame."))?;
    let mut offset = 0;
    for end in [boundary, frame.len()] {
        while offset < end {
            let count = std::future::poll_fn(|cx| {
                gate()?;
                Pin::new(&mut *stdin).poll_write(cx, &frame[offset..end]).map_err(Error::from)
            }).await?;
            if count == 0 || (end == frame.len() && count != end - offset) {
                return Err(Failure::protocol("The held prompt was not written completely.").into());
            }
            offset += count;
        }
    }
    Ok(())
}

fn pipe_closed() -> Failure {
    Failure::protocol("The held prompt's pipe closed.")
}

fn is_blank(record: &[u8]) -> bool {
    record.iter().all(u8::is_ascii_whitespace)
}

pub(super) async fn read_records(
    stdout: Option<impl AsyncRead + Unpin>,
    on_record: &mut (impl FnMut(&[u8]) -> std::result::Result<Reply, Failure> + ?Sized),
    replies: Option<mpsc::UnboundedSender<Input>>,
    mode: RecordMode,
    deadline: Instant,
    progress: Option<&ReadProgress>,
) -> Result<bool> {
    let Some(stdout) = stdout else {
        return Ok(false);
    };
    let mut reader = BufReader::with_capacity(65_536, stdout);
    let mut record = Vec::new();
    let strict = matches!(mode, RecordMode::StrictJson | RecordMode::LongJson(_) | RecordMode::BoundedJson(_));
    let mut total = 0;
    let (max_record, too_large) = match mode {
        RecordMode::LongJson(limit) => (limit, "The CLI sent a record larger than the attachment limit."),
        _ => (MAX_RECORD, "The CLI sent a record larger than 1 MiB."),
    };
    loop {
        let available = reader.fill_buf().await;
        // Nothing read after the deadline counts: no record, no size
        // violation and no end of the stream.
        if check_deadline(deadline).is_err() {
            return Ok(true);
        }
        let available = match available {
            Ok(bytes) => bytes,
            Err(error) if strict => return Err(error.into()),
            Err(_) => &[],
        };
        if available.is_empty() {
            if strict && !record.is_empty() {
                return Err(Failure::protocol("The CLI left a partial JSON record.").into());
            }
            // An empty buffer after the last newline is not a record.
            if !record.is_empty() && (mode == RecordMode::Text || !is_blank(&record)) {
                handle_record(&record, on_record, replies.as_ref())?;
            }
            return Ok(false);
        }
        let (take, complete) = match available.iter().position(|&byte| byte == b'\n') {
            Some(index) => (index + 1, true),
            None => (available.len(), false),
        };
        if let RecordMode::BoundedJson(limit) = mode {
            total += take;
            if total > limit {
                return Err(Failure::protocol("The CLI exceeded the probe stdout budget.").into());
            }
        }
        if record.len() + take > max_record {
            return Err(Failure::protocol(too_large).into());
        }
        record.extend_from_slice(&available[..take]);
        reader.consume(take);
        if complete {
            if mode == RecordMode::Text || !is_blank(&record) {
                handle_record(&record, on_record, replies.as_ref())?;
            }
            record.clear();
        }
        #[cfg(test)]
        let pause = TEST_RECORD_PAUSE
            .try_with(|pause| pause.borrow_mut().pop())
            .ok()
            .flatten();
        #[cfg(test)]
        if let Some(pause) = pause {
            // Model a reader descheduled while consuming an already buffered record.
            std::thread::sleep(pause);
        }
        if let Some(progress) = progress {
            progress.mark();
        }
        #[cfg(test)]
        if pause.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn handle_record(
    record: &[u8],
    on_record: &mut (impl FnMut(&[u8]) -> std::result::Result<Reply, Failure> + ?Sized),
    replies: Option<&mpsc::UnboundedSender<Input>>,
) -> Result<()> {
    let reply = on_record(record)?;
    if let Some(replies) = replies {
        match reply {
            Reply::Nothing => {}
            Reply::Send(data) => {
                let _ = replies.send(Input::Data(data));
            }
            Reply::SendGuarded(data, gate, delivered) => {
                replies.send(Input::Guarded(data, gate, delivered))
                    .map_err(|_| pipe_closed())?;
            }
            Reply::Prepare(prepared, delivered) => {
                replies.send(Input::Prepared(prepared, delivered))
                    .map_err(|_| pipe_closed())?;
            }
            Reply::Close => {
                let _ = replies.send(Input::Close);
            }
        }
    }
    Ok(())
}

/// Read stderr to its end and keep its start in `sample`. Returns true
/// when the deadline ended the read first.
pub(super) async fn read_stderr(
    stderr: Option<impl AsyncRead + Unpin>,
    sample: &mut Vec<u8>,
    deadline: Option<Instant>,
    progress: Option<&ReadProgress>,
    strict: bool,
) -> io::Result<bool> {
    let Some(mut stderr) = stderr else {
        return Ok(false);
    };
    let mut chunk = vec![0; 16_384];
    loop {
        let read = stderr.read(&mut chunk).await;
        if deadline.is_some_and(|deadline| check_deadline(deadline).is_err()) {
            return Ok(true);
        }
        let size = if strict { read? } else { read.unwrap_or(0) };
        if size == 0 {
            return Ok(false);
        }
        let room = STDERR_SAMPLE.saturating_sub(sample.len());
        sample.extend_from_slice(&chunk[..size.min(room)]);
        if let Some(progress) = progress {
            progress.mark();
        }
    }
}
