//! What a caller says about one provider invocation: its command line, its
//! environment and how its records are answered.

use super::sys;
use crate::base::failure::{Error, Failure, Result};
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
#[cfg(test)]
use std::time::Duration;

/// What a record handler wants sent back to an interactive process.
pub(crate) type InputGate = Box<dyn FnMut() -> std::result::Result<(), Failure> + Send>;

/// A frame that may be sent while `gate` agrees.
pub(crate) struct Released {
    pub(crate) data: Vec<u8>,
    pub(crate) gate: InputGate,
    /// Runs once the whole frame is written.
    pub(crate) delivered: Box<dyn FnOnce() + Send>,
}

/// Decides whether to send a frame.
pub(crate) type Prepared = Pin<Box<dyn Future<Output = Result<Released>> + Send>>;

pub enum Reply {
    Nothing,
    Send(Vec<u8>),
    /// Check the admission proof at each actual write, including the JSON terminator.
    SendGuarded(Vec<u8>, InputGate, std::sync::Arc<std::sync::atomic::AtomicBool>),
    /// Wait for the decision without holding up the output, then send as `SendGuarded`.
    Prepare(Prepared, std::sync::Arc<std::sync::atomic::AtomicBool>),
    /// Close the process's stdin.
    Close,
}

/// Receives each nonblank stdout record of a provider process.
pub type RecordHandler<'a> = dyn FnMut(&[u8]) -> std::result::Result<Reply, Failure> + 'a;

/// How the provider delimits stdout records.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordMode {
    Text,
    Json,
    StrictJson,
    /// Strict JSON whose records may be this long, for replayed attachments.
    LongJson(usize),
    BoundedJson(usize),
}

/// One provider invocation.
pub struct Invocation<'a> {
    pub argv: &'a [OsString],
    pub cwd: &'a std::path::Path,
    pub input: Vec<u8>,
    /// Keep stdin open for replies from the record handler.
    pub interactive: bool,
    /// Select which record boundaries count as complete output.
    pub(crate) records: RecordMode,
    /// Names the invocation for test hooks: version, help, account, usage or run.
    pub label: &'static str,
}

/// `argv` followed by `extra`, for a provider command line.
pub fn command<T: Into<OsString>>(
    argv: &[OsString],
    extra: impl IntoIterator<Item = T>,
) -> Vec<OsString> {
    argv.iter()
        .cloned()
        .chain(extra.into_iter().map(Into::into))
        .collect()
}

/// What the spawner thread needs to start a process.
pub struct Spec {
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    pub label: &'static str,
}

impl Spec {
    /// Check the native limits against the exact argv and environment to be launched.
    pub(crate) fn check_argument_size(&self) -> Result<()> {
        sys::check_argument_size(self)
    }
}

pub(super) fn argument_size_failure() -> Failure {
    Failure::new(
        "invalid_request",
        "The provider launch arguments and environment exceed a host limit.",
    )
}

/// Keep an argument-size refusal from looking like a retryable discovery error.
pub(crate) fn map_argument_size_error(error: Error) -> Error {
    #[cfg(unix)]
    if matches!(&error, Error::Os(os) if os.raw_os_error() == Some(libc::E2BIG)) {
        return argument_size_failure().into();
    }
    // Windows also uses ERROR_FILENAME_EXCED_RANGE for paths. Only the
    // encoded command line check can attribute its length to the arguments.
    error
}

tokio::task_local! {
    /// Guard every launch in an opt-in run, including its help and account probes.
    pub(crate) static CHECK_RUN_ARGUMENTS: ();
    pub(crate) static CHILD_ENVIRONMENT: Vec<(OsString, OsString)>;
    /// Asked on the spawner thread, right before the next process starts.
    pub(crate) static SPAWN_GATE: std::cell::Cell<Option<InputGate>>;
    #[cfg(test)]
    pub(crate) static TEST_RECORD_PAUSE: std::cell::RefCell<Vec<Duration>>;
    #[cfg(test)]
    pub(crate) static TEST_FIRST_READ_DELAY: std::cell::RefCell<Option<Duration>>;
    #[cfg(test)]
    pub(crate) static TEST_DELAYED_READ_LABEL: &'static str;
    #[cfg(test)]
    pub(crate) static TEST_COMPLETION_READ: ();
}

/// Snapshot used by both the restricted process and its native store lookup.
pub(crate) fn restricted_environment() -> Vec<(OsString, OsString)> {
    if let Ok(env) = CHILD_ENVIRONMENT.try_with(Clone::clone) {
        return env;
    }
    crate::providers::child_environment()
}
