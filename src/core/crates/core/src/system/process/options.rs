//! What a caller says about one provider invocation: its command line, its
//! environment and how its records are answered.

use super::PromptWrite;
use super::sys;
use crate::base::failure::{Error, Failure, Result};
use crate::rules::local_only::refused;
use crate::system::policy::LocalOnly;
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
#[cfg(test)]
use std::time::Duration;

/// What a record handler wants sent back to an interactive process.
pub(crate) type InputGate = Box<dyn FnMut() -> std::result::Result<(), Failure> + Send>;

/// A check of a start that is given what is launched: its environment and folder.
pub(crate) type LaunchGate = Box<dyn FnMut(&Spec) -> std::result::Result<(), Failure> + Send>;

/// What a process start is asked right before its process is created, on the
/// spawner thread. Every start takes one by value, so none can lose the check
/// of "local calls only" by running somewhere else.
/// A run that sends a prompt also brings the note of its first write here.
pub struct StartGate(Option<LaunchGate>, Option<PromptWrite>);

impl StartGate {
    /// A program that is no provider, such as a system tool or the
    /// application's own tool server. "Local calls only" does not check it.
    pub(crate) fn not_a_provider() -> Self {
        Self(None, None)
    }

    /// A provider start that the mode has no check for, under the decision of
    /// this operation: open while the mode is off, refused while it is on.
    pub(crate) fn never_in_local_only(local_only: LocalOnly, function: &'static str) -> Self {
        let gate = local_only.is_on().then(|| {
            Box::new(move |_: &Spec| Err(refused(function, "this start has no check"))) as LaunchGate
        });
        Self(gate, None)
    }

    /// A Codex start of an offered operation. The mode's environment and pins
    /// close it and there is no source on disk to look at first, so it always
    /// agrees. It counts as a checked start, unlike a start without a gate.
    pub(crate) fn closed_by_launch() -> Self {
        Self(Some(Box::new(|_| Ok(()))), None)
    }

    /// A start in a test that is not about the mode.
    #[cfg(test)]
    pub(crate) fn off() -> Self {
        Self(None, None)
    }

    /// A start that only happens while `gate` agrees.
    pub(crate) fn checked(mut gate: InputGate) -> Self {
        Self(Some(Box::new(move |_| gate())), None)
    }

    /// Ask `then` too, after the checks that are already there.
    pub(crate) fn and(self, mut then: InputGate) -> Self {
        self.and_launch(Box::new(move |_| then()))
    }

    /// `and` for a check of what is launched.
    pub(crate) fn and_launch(self, mut then: LaunchGate) -> Self {
        let gate: LaunchGate = match self.0 {
            None => then,
            Some(mut first) => Box::new(move |spec| {
                first(spec)?;
                then(spec)
            }),
        };
        Self(Some(gate), self.1)
    }

    /// Note on `prompt` when the prompt of this process is first written.
    pub(crate) fn counting(self, prompt: PromptWrite) -> Self {
        Self(self.0, Some(prompt))
    }

    pub(super) fn take_prompt(&mut self) -> Option<PromptWrite> {
        self.1.take()
    }

    #[cfg(test)]
    pub(crate) fn is_open(&self) -> bool {
        self.0.is_none()
    }

    pub(super) fn ask(self, spec: &Spec) -> std::result::Result<(), Failure> {
        self.0.map_or(Ok(()), |mut gate| gate(spec))
    }
}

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
    /// `SendGuarded` for the frame that carries the prompt of a held run. Only
    /// such a frame, and a prompt that is the whole input, count as sent.
    SendPrompt(Vec<u8>, InputGate, std::sync::Arc<std::sync::atomic::AtomicBool>),
    /// Wait for the decision without holding up the output, then send the prompt
    /// it released as `SendPrompt`.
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
    Failure::invalid_request("The provider launch arguments and environment exceed a host limit.")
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
    /// What the output of the processes in this scope must not carry on.
    pub(crate) static CHILD_SECRET: super::secret::Secret;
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

/// A program that only leaves a mark where it ran, and the path of the mark.
/// The shell runs it, so a freshly written file is never executed itself.
#[cfg(all(test, unix))]
pub(crate) fn marker_program(root: &std::path::Path) -> (Vec<OsString>, PathBuf) {
    let script = root.join("program");
    std::fs::write(&script, ": > \"$0.ran\"\n").unwrap();
    (vec!["/bin/sh".into(), script.into()], root.join("program.ran"))
}

/// Copy a program for a test. `cp` writes it, so no process that this test run
/// forks meanwhile holds it open for writing, which would refuse its start.
///
/// A hard link is no substitute: its names share one file, and macOS can check
/// a start under the name another test has just removed and then kill it.
#[cfg(all(test, unix))]
pub(crate) fn copy_program(from: &std::path::Path, to: &std::path::Path) {
    let copied = std::process::Command::new("cp").arg(from).arg(to).status().unwrap();
    assert!(copied.success(), "{to:?}");
}
