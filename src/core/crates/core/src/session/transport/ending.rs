//! How a writer's connection ends, and which stops reached the CLI before that.

use crate::session::{ProviderEvents, ProviderState};
use serde_json::Value;
use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Shared between a writer and its task.
#[derive(Clone, Default)]
pub(super) struct Ending {
    session: Arc<OnceLock<Arc<Mutex<ProviderState>>>>,
    pipe_broke: Arc<AtomicBool>,
}

impl Ending {
    /// Tell the session of `events` about the stops of its close.
    pub(super) fn watch(&self, events: &ProviderEvents) {
        let _ = self.session.set(Arc::clone(&events.gate));
    }

    /// Whether a message stops work for the session's own close; an earlier stop
    /// of the app does not count.
    pub(super) fn is_stop_of_close(&self, message: &Value) -> bool {
        let stops = message["method"] == "turn/interrupt"
            || matches!(message["request"]["subtype"].as_str(), Some("interrupt" | "stop_task"));
        stops && self.session.get().is_some_and(|session| {
            session.lock().unwrap().graceful_close_deadline.is_some()
        })
    }

    /// A stop of the close was written completely.
    pub(super) fn stop_written(&self) {
        if let Some(session) = self.session.get() {
            session.lock().unwrap().close_stop_written = true;
        }
    }

    /// Run the writer and remember a pipe that broke under it.
    pub(super) async fn noting_broken_pipe(
        self,
        work: impl Future<Output = io::Result<()>>,
    ) -> io::Result<()> {
        let outcome = work.await;
        if matches!(&outcome, Err(error) if error.kind() == io::ErrorKind::BrokenPipe) {
            self.pipe_broke.store(true, Ordering::SeqCst);
        }
        outcome
    }

    /// Why nothing more can be written: a pipe that broke stays one.
    pub(super) fn closed(&self) -> io::Error {
        closed_writer(self.pipe_broke.load(Ordering::SeqCst))
    }
}

/// `broken` says that the system reported the pipe as broken.
pub(super) fn closed_writer(broken: bool) -> io::Error {
    match broken {
        true => io::ErrorKind::BrokenPipe.into(),
        false => writer_closed(),
    }
}

pub(super) fn writer_closed() -> io::Error {
    io::Error::other("Provider writer closed")
}
