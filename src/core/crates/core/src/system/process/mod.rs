//! The process runner: one provider invocation with deadline, cancellation,
//! output draining, record caps and process-tree cleanup.
//!
//! Every invocation, including version and account probes, runs in its own
//! process group on POSIX and in its own kill-on-close job on Windows. The
//! runner confirms the tree is gone before it returns, so a result is only
//! reported after cleanup.

use crate::base::failure::{Error, Failure, Result};
use crate::base::hooks;
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::mpsc as sync_mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};

#[cfg(test)]
mod contract_tests;
#[cfg(test)]
pub(crate) mod test_cleanup;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as sys;
#[cfg(all(test, unix))]
pub(crate) use unix::argument_limit;
#[cfg(unix)]
pub use unix::{install_panic_cleanup, lead_own_group};
#[cfg(all(debug_assertions, target_os = "linux"))]
pub(crate) fn diagnostic_adoption_available() -> bool {
    sys::orphan_adoption_available()
}

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as sys;
#[cfg(all(test, windows))]
pub(crate) use windows::stdin_pipe_for_test;
#[cfg(windows)]
pub use windows::{install_panic_cleanup, lead_own_group};

/// Set to `1` by an SDK that starts the core as a plain child and wants it to
/// stay in the caller's session, so that terminal sign-in can use the terminal.
pub(crate) const INHERIT_TERMINAL: &str = "AGENT_SUBPROCESS_CORE_INHERIT_TERMINAL";

/// Longest native record, including its newline.
pub const MAX_RECORD: usize = 1_048_576;
const STDERR_SAMPLE: usize = 65_536;
/// Cleanup grace and the reader idle window between polite and forced stops.
pub const GRACE: Duration = Duration::from_millis(250);
/// Allow Claude exit and settlement, or a failed Codex session close.
pub(crate) const ONE_TURN_CLOSE: Duration = Duration::from_secs(2);
/// Codex shares this allowance across stdout EOF, exit and settlement.
pub(crate) const CODEX_ONE_TURN_CLOSE: Duration = Duration::from_secs(15);
pub(crate) const CODEX_CLOSE_OBSERVATION: Duration = Duration::from_secs(60);

/// Timing-only observation of the child the core already owns.
pub(crate) struct CloseDiagnostic {
    started: Instant,
    wrapped: bool,
    timings: Mutex<Vec<(&'static str, u128, Option<i32>)>>,
}

impl CloseDiagnostic {
    pub(crate) fn new(wrapped: bool) -> Self {
        Self {
            started: Instant::now(),
            wrapped,
            timings: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn record(&self, stage: &'static str, status: Option<i32>) {
        self.timings.lock().unwrap().push((stage, self.started.elapsed().as_millis(), status));
    }

    fn child_exited(&self, code: i32) {
        self.record(if self.wrapped { "wrapper_exit" } else { "native_exit" }, Some(code));
    }
}

impl Drop for CloseDiagnostic {
    fn drop(&mut self) {
        // Writing to the observer's pipe must not block child containment.
        use std::io::Write;
        if let Ok(timings) = self.timings.get_mut() {
            let mut stderr = std::io::stderr().lock();
            for &(stage, elapsed_ms, status) in timings.iter() {
                let frame = serde_json::json!({
                    "stage": stage, "elapsed_ms": elapsed_ms, "status": status, "wrapped": self.wrapped,
                });
                let _ = writeln!(stderr, "codex-close {frame}");
            }
        }
    }
}
/// After this long without confirmation, cleanup retries less often.
const BACKOFF_AFTER: Duration = Duration::from_secs(2);
const SLOW_POLL: Duration = Duration::from_millis(100);
const POLL: Duration = Duration::from_millis(10);

/// Why an operation was asked to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// The SDK closed stdin without a command.
    Eof,
    /// A `cancel` frame.
    Cancel,
    /// An invalid SDK frame after the operation frame. It overrides an
    /// earlier cancellation: invalid input decides the result until the
    /// result is committed.
    Invalid,
}

/// The receiving side of an operation's stop request.
#[derive(Clone)]
pub struct Stop(watch::Receiver<Option<StopReason>>);

/// Sets the stop request. A later request only replaces a cancellation
/// with [`StopReason::Invalid`].
#[derive(Clone)]
pub struct StopHandle(watch::Sender<Option<StopReason>>);

pub fn stop_channel() -> (StopHandle, Stop) {
    let (sender, receiver) = watch::channel(None);
    (StopHandle(sender), Stop(receiver))
}

impl StopHandle {
    pub fn request(&self, reason: StopReason) {
        self.0.send_if_modified(|current| {
            let replace = match *current {
                None => true,
                Some(StopReason::Cancel | StopReason::Eof) => reason == StopReason::Invalid,
                Some(StopReason::Invalid) => false,
            };
            if replace {
                *current = Some(reason);
            }
            replace
        });
    }
}

impl Stop {
    pub fn is_set(&self) -> bool {
        self.0.borrow().is_some()
    }

    pub fn reason(&self) -> Option<StopReason> {
        *self.0.borrow()
    }

    pub(crate) fn with_reason<T>(&self, read: impl FnOnce(Option<StopReason>) -> T) -> T {
        let reason = self.0.borrow();
        read(*reason)
    }

    /// Resolve once a stop is requested. Never resolves if none can arrive.
    pub async fn wait(&self) {
        let mut receiver = self.0.clone();
        if receiver.wait_for(Option::is_some).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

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

fn argument_size_failure() -> Failure {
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

#[cfg(unix)]
pub(crate) type ChildInput = Box<dyn AsyncWrite + Send + Unpin>;
#[cfg(windows)]
pub(crate) type ChildInput = tokio::net::windows::named_pipe::NamedPipeServer;
pub(crate) type ChildOutput = Box<dyn AsyncRead + Send + Unpin>;

/// A started provider process with its pipes and its contained tree.
pub struct Child {
    stdin: Option<ChildInput>,
    stdout: Option<ChildOutput>,
    stderr: Option<ChildOutput>,
    tree: sys::Tree,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StdioMode {
    Pipes,
    #[cfg(target_os = "macos")]
    ObservedPipes,
    #[cfg(target_os = "macos")]
    ObservedNull,
    Null,
    GuiAuth,
    Terminal,
}

type SpawnRequest = (
    Spec,
    StdioMode,
    Stop,
    Instant,
    Option<InputGate>,
    oneshot::Sender<Result<Child>>,
);
static SPAWNER: OnceLock<std::sync::Mutex<sync_mpsc::Sender<SpawnRequest>>> = OnceLock::new();

/// Start the thread that creates every provider process.
///
/// One long-lived thread spawns all children. On Linux the parent-death
/// signal follows the thread that forked the child, so a short-lived worker
/// thread would kill its children when it exits.
pub fn start_spawner(runtime: tokio::runtime::Handle) -> io::Result<()> {
    let (sender, receiver) = sync_mpsc::channel::<SpawnRequest>();
    std::thread::Builder::new()
        .name("spawner".to_owned())
        .spawn(move || {
            let _context = runtime.enter();
            for (spec, mode, stop, deadline, gate, reply) in receiver {
                #[cfg(debug_assertions)]
                let delay = hooks::spawn_delay(spec.label);
                #[cfg(debug_assertions)]
                if mode == StdioMode::Terminal {
                    hooks::exit_gate("claude-terminal-before-spawn");
                }
                let started = if mode != StdioMode::Pipes && stop.is_set() {
                    Err(Failure::cancelled().into())
                } else if mode != StdioMode::Pipes && Instant::now() >= deadline {
                    Err(Failure::timeout().into())
                } else if let Some(Err(failure)) = gate.map(|mut gate| gate()) {
                    Err(failure.into())
                } else {
                    sys::spawn(&spec, mode)
                };
                #[cfg(debug_assertions)]
                if started.is_ok() {
                    if mode == StdioMode::Terminal {
                        hooks::exit_gate("claude-terminal-after-spawn");
                    }
                    if let Some(delay) = delay {
                        std::thread::sleep(delay);
                    }
                }
                // Nobody waits for an unclaimed process; dropping its tree
                // kills and reaps it.
                drop(reply.send(started));
            }
        })?;
    SPAWNER
        .set(std::sync::Mutex::new(sender))
        .map_err(|_| io::Error::other("the spawner is already running"))
}

/// Keep the reactor used by the shared spawner alive across test runtimes.
#[cfg(test)]
pub(crate) fn start_test_spawner() {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        let (ready, wait) = sync_mpsc::sync_channel(0);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            ready.send(start_spawner(runtime.handle().clone())).unwrap();
            runtime.block_on(std::future::pending::<()>());
        });
        wait.recv().unwrap().unwrap();
    });
}

fn request_spawn(
    spec: Spec,
    mode: StdioMode,
    stop: Stop,
    deadline: Instant,
) -> io::Result<oneshot::Receiver<Result<Child>>> {
    let (reply, receiver) = oneshot::channel();
    let gate = SPAWN_GATE.try_with(std::cell::Cell::take).ok().flatten();
    let spawner = SPAWNER
        .get()
        .ok_or_else(|| io::Error::other("the spawner is not running"))?;
    spawner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .send((spec, mode, stop, deadline, gate, reply))
        .map_err(|_| io::Error::other("the spawner stopped"))?;
    Ok(receiver)
}

/// Await `task` unless the stop request or the deadline comes first.
pub async fn before_stop<T>(
    task: impl Future<Output = T>,
    stop: &Stop,
    deadline: Instant,
) -> std::result::Result<T, Failure> {
    tokio::select! {
        biased;
        value = task => Ok(value),
        () = stop.wait() => Err(Failure::cancelled()),
        () = sleep_until(deadline) => Err(Failure::timeout()),
    }
}

/// How the output of a provider process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    /// Every stream ended within the budget.
    Complete,
    /// The deadline ended decoding; later output was not read.
    CutOff,
    /// A descendant still held a stream open after the forced stop.
    LeftOpen,
}

/// How a provider process ended.
#[derive(Clone, Debug)]
pub struct Exit {
    /// The CLI's exit code, observed within the budget.
    pub code: i32,
    /// The start of stderr, at most 64 KiB.
    pub stderr: String,
    pub output: Output,
}

impl Exit {
    /// The failure that output missing at the end means, if any. A caller
    /// whose result was already earned may keep it instead.
    pub fn incomplete(&self) -> Option<Failure> {
        match self.output {
            Output::Complete => None,
            Output::CutOff => Some(Failure::timeout()),
            Output::LeftOpen => Some(Failure::protocol(
                "The CLI left an output stream open after exit.",
            )),
        }
    }

    /// This exit, or the failure its incomplete output means. For
    /// invocations whose result depends on all of their output.
    pub fn complete(self) -> Result<Self> {
        match self.incomplete() {
            Some(failure) => Err(failure.into()),
            None => Ok(self),
        }
    }
}

/// A timeout once the deadline has passed. The clock decides, not a timer,
/// so a late check never counts as in time.
pub fn check_deadline(deadline: Instant) -> std::result::Result<(), Failure> {
    if Instant::now() >= deadline {
        return Err(Failure::timeout());
    }
    Ok(())
}

/// Run filesystem work off the session runtime, within the caller's budget.
pub(crate) async fn bounded_fs<T: Send + 'static>(
    #[cfg_attr(not(debug_assertions), allow(unused_variables))] stage: &'static str,
    deadline: Instant,
    failure_message: &'static str,
    check: impl FnOnce() -> std::result::Result<T, Failure> + Send + 'static,
) -> Result<T> {
    let task = tokio::task::spawn_blocking(move || {
        #[cfg(debug_assertions)]
        crate::base::hooks::exit_gate(stage);
        check()
    });
    tokio::time::timeout_at(deadline, task)
        .await
        .map_err(|_| Failure::timeout())?
        .map_err(|_| Failure::new("core_error", failure_message))?
        .map_err(Into::into)
}

/// Run a managed process and return how it ended.
///
/// Interactive handlers return bytes to send, or [`Reply::Close`] for EOF.
/// The process tree is stopped and confirmed gone before this returns.
pub async fn run_child(
    invocation: Invocation<'_>,
    on_record: &mut RecordHandler<'_>,
    stop: &Stop,
    deadline: Instant,
    on_started: Option<&mut dyn FnMut()>,
) -> Result<Exit> {
    run_child_in(
        invocation,
        on_record,
        stop,
        deadline,
        on_started,
        restricted_environment(),
        std::convert::identity,
    )
    .await
}

type CleanupNotice<'a> = dyn Fn(Option<&Failure>, Option<&Exit>) + Sync + 'a;

/// Report delayed cleanup while still holding the process tree.
pub(crate) async fn run_child_with_settlement(
    invocation: Invocation<'_>,
    on_record: &mut RecordHandler<'_>,
    stop: &Stop,
    deadline: Instant,
    on_started: Option<&mut dyn FnMut()>,
    notice: &CleanupNotice<'_>,
) -> Result<Exit> {
    run_child_observed(
        invocation, on_record, stop, deadline, on_started,
        restricted_environment(), std::convert::identity, Some(notice),
    ).await
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_UNCONFIRMED_CLEANUP: (&'static str, std::sync::Arc<Notify>);
    pub(crate) static TEST_SPAWN_REPLY_DELAY: (&'static str, std::sync::Arc<Notify>, std::sync::Arc<Notify>);
}

/// Snapshot used by both the restricted process and its native store lookup.
pub(crate) fn restricted_environment() -> Vec<(OsString, OsString)> {
    if let Ok(env) = CHILD_ENVIRONMENT.try_with(Clone::clone) {
        return env;
    }
    crate::providers::child_environment()
}

/// Run a probe in the same environment as a managed provider session.
/// Publish its outcome before waiting for confirmed process cleanup.
pub(crate) async fn run_child_in<T>(
    invocation: Invocation<'_>,
    on_record: &mut (impl FnMut(&[u8]) -> std::result::Result<Reply, Failure> + ?Sized),
    stop: &Stop,
    deadline: Instant,
    on_started: Option<&mut (impl FnMut() + ?Sized)>,
    env: Vec<(OsString, OsString)>,
    on_exit: impl FnOnce(Result<Exit>) -> T,
) -> T {
    Box::pin(run_child_observed(invocation, on_record, stop, deadline, on_started, env, on_exit, None)).await
}

async fn run_child_observed<T>(
    invocation: Invocation<'_>,
    on_record: &mut (impl FnMut(&[u8]) -> std::result::Result<Reply, Failure> + ?Sized),
    stop: &Stop,
    deadline: Instant,
    on_started: Option<&mut (impl FnMut() + ?Sized)>,
    env: Vec<(OsString, OsString)>,
    on_exit: impl FnOnce(Result<Exit>) -> T,
    notice: Option<&CleanupNotice<'_>>,
) -> T {
    let spec = Spec {
        argv: invocation.argv.to_vec(),
        cwd: invocation.cwd.to_path_buf(),
        env,
        label: invocation.label,
    };
    let mut child = match start_child_with_notice(spec, stop, deadline, StdioMode::Pipes, notice).await.map_err(|failure| failure.error) {
        Ok(child) => child,
        Err(error) => {
            // Unix can report execve failures after a contained child was
            // created. Map both spawn and exec errors before probes see them.
            let error = if CHECK_RUN_ARGUMENTS.try_with(|_| ()).is_ok() {
                map_argument_size_error(error)
            } else {
                error
            };
            return on_exit(Err(error));
        }
    };
    if let Some(started) = on_started {
        started();
    }
    #[cfg(debug_assertions)]
    let label = invocation.label;
    #[cfg(test)]
    let delayed_cleanup = TEST_UNCONFIRMED_CLEANUP.try_with(|(label, permit)| {
        (*label == invocation.label).then(|| permit.clone())
    }).ok().flatten();
    let result = interact(&mut child, invocation, on_record, stop, deadline).await;
    let primary = result.as_ref().err().map(|error| match error {
        Error::Fail(failure) => failure.clone(),
        Error::Os(error) => crate::base::failure::os_failure(error),
    });
    let exit = notice.and_then(|_| result.as_ref().ok().cloned());
    let outcome = on_exit(result);
    #[cfg(debug_assertions)]
    if hooks::enabled(hooks::EXIT_GATE) {
        hooks::pause_at(&format!("{label}-cleanup")).await;
    }
    let report = || {
        if let Some(notice) = notice {
            notice(primary.as_ref(), exit.as_ref());
        }
    };
    #[cfg(test)]
    if let Some(permit) = delayed_cleanup {
        observe_settlement(permit.notified(), Some(&report)).await;
    }
    cleanup_with_notice(&mut child, notice.map(|_| &report as &(dyn Fn() + Sync))).await;
    outcome
}

async fn start_child(spec: Spec, stop: &Stop, deadline: Instant) -> Result<Child> {
    start_child_in_mode(spec, stop, deadline, StdioMode::Pipes)
        .await
        .map_err(|failure| failure.error)
}

struct StartFailure {
    error: Error,
    child_may_have_started: bool,
}

impl StartFailure {
    fn before_spawn(error: impl Into<Error>) -> Self {
        Self {
            error: error.into(),
            child_may_have_started: false,
        }
    }

    fn after_spawn(error: impl Into<Error>) -> Self {
        Self {
            error: error.into(),
            child_may_have_started: true,
        }
    }
}

async fn start_child_in_mode(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
    mode: StdioMode,
) -> std::result::Result<Child, StartFailure> {
    start_child_with_notice(spec, stop, deadline, mode, None).await
}

async fn start_child_with_notice(
    spec: Spec, stop: &Stop, deadline: Instant, mode: StdioMode, notice: Option<&CleanupNotice<'_>>,
) -> std::result::Result<Child, StartFailure> {
    let report_spawn = || {
        let primary = if stop.is_set() {
            Some(Failure::cancelled())
        } else {
            check_deadline(deadline).err()
        };
        if let Some(notice) = notice {
            notice(primary.as_ref(), None);
        }
    };
    let report_spawn = notice.map(|_| &report_spawn as &(dyn Fn() + Sync));
    if stop.is_set() {
        return Err(StartFailure::before_spawn(Failure::cancelled()));
    }
    check_deadline(deadline).map_err(StartFailure::before_spawn)?;
    if CHECK_RUN_ARGUMENTS.try_with(|_| ()).is_ok() {
        spec.check_argument_size()
            .map_err(StartFailure::before_spawn)?;
    }
    #[cfg(test)]
    crate::run_test_hooks::before_spawn(&spec).map_err(StartFailure::before_spawn)?;
    let mut child = spawn_contained_with_status(spec, stop, deadline, mode, report_spawn).await?;
    let started = before_stop(child.tree.start(), stop, deadline)
        .await
        .map_err(Error::from)
        .and_then(|started| started);
    if let Err(error) = started {
        let report = || {
            if let Some(notice) = notice {
                let primary = match &error {
                    Error::Fail(failure) => failure.clone(),
                    Error::Os(error) => crate::base::failure::os_failure(error),
                };
                notice(Some(&primary), None);
            }
        };
        cleanup_with_notice(&mut child, notice.map(|_| &report as &(dyn Fn() + Sync))).await;
        return Err(StartFailure::after_spawn(error));
    }
    if stop.is_set() {
        cleanup_with_notice(&mut child, report_spawn).await;
        return Err(StartFailure::after_spawn(Failure::cancelled()));
    }
    Ok(child)
}

/// Lend the managed child pipes to an adapter until it closes or is stopped.
pub(crate) async fn with_session_child<T, F, Fut>(
    spec: Spec,
    stop: &Stop,
    startup: Instant,
    exchange: F,
    close_deadline: impl FnOnce(&T) -> Option<Instant>,
    diagnostic: Option<&CloseDiagnostic>,
) -> Result<T>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    with_session_child_diagnostics(spec, stop, startup, exchange, close_deadline, diagnostic, |error, _| error)
    .await
}

/// Run a configuration helper and confirm settlement independently of its RPC result.
pub(crate) async fn with_observed_child<T, F, Fut>(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
    exchange: F,
) -> (Result<T>, bool)
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    #[cfg(all(target_os = "linux", not(test)))]
    if !sys::orphan_adoption_available() {
        return (
            Err(
                Failure::protocol("The core cannot observe reparented configuration helpers.")
                    .into(),
            ),
            true,
        );
    }
    #[cfg(target_os = "macos")]
    let mode = StdioMode::ObservedPipes;
    #[cfg(not(target_os = "macos"))]
    let mode = StdioMode::Pipes;
    let mut child = match start_child_in_mode(spec, stop, deadline, mode).await {
        Ok(child) => child,
        Err(failure) => return (Err(failure.error), !failure.child_may_have_started),
    };
    let input = child.stdin.take().expect("the spawner supplies stdin");
    let output = child.stdout.take().expect("the spawner supplies stdout");
    let drain = child.stderr.take().map(|mut stderr| {
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        })
    });
    let outcome = before_stop(exchange(input, output), stop, deadline);
    #[cfg(target_os = "macos")]
    let outcome = {
        tokio::pin!(outcome);
        let mut scans = tokio::time::interval(POLL);
        scans.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = scans.tick() => {
                    if child.tree.observe_descendants().is_err() {
                        break Err(Failure::protocol("The configuration helper's process group could not be verified."));
                    }
                }
                result = &mut outcome => break result,
            }
        }
    };
    #[cfg(not(target_os = "macos"))]
    let outcome = outcome.await;
    let grace = deadline
        .saturating_duration_since(Instant::now())
        .min(GRACE);
    child.tree.wait_settled(grace).await;
    cleanup(&mut child).await;
    if let Some(drain) = drain {
        drain.abort();
    }
    #[cfg(target_os = "macos")]
    let descendants_settled = child.tree.wait_for_observed_descendants(deadline).await;
    #[cfg(not(target_os = "macos"))]
    let descendants_settled = true;
    let settled = descendants_settled
        && matches!(
            timeout_at(deadline, settle_orphans(deadline)).await,
            Ok(Ok(()))
        );
    (
        outcome.map_err(Error::from).and_then(|result| result),
        settled,
    )
}

/// Keep the auth exchange in control of cancellation until its RPC cleanup ends.
pub(crate) async fn with_auth_child<T, F, Fut>(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
    exchange: F,
) -> Result<T>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut child = start_child(spec, stop, deadline).await?;
    let input = child.stdin.take().expect("the spawner supplies stdin");
    let output = child.stdout.take().expect("the spawner supplies stdout");
    let drain = child.stderr.take().map(|mut stderr| {
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        })
    });
    let outcome = exchange(input, output).await;
    cleanup(&mut child).await;
    if let Some(drain) = drain {
        drain.abort();
    }
    outcome
}

/// Run a helper that has to live until `stop`. Its exit is a failure, even if
/// a descendant still holds its pipes open.
pub(crate) async fn with_server_child<F, Fut>(
    spec: Spec,
    stop: &Stop,
    startup: Instant,
    exchange: F,
) -> Result<()>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<std::convert::Infallible>>,
{
    let mut child = start_child(spec, stop, startup).await?;
    let input = child.stdin.take().expect("the spawner supplies stdin");
    let output = child.stdout.take().expect("the spawner supplies stdout");
    let drain = child.stderr.take().map(|mut stderr| {
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        })
    });
    // Dropping the exchange closes the server's stdin and makes it exit, so it
    // has to outlive the check for an earlier exit.
    let mut exchange = Box::pin(exchange(input, output));
    let outcome = tokio::select! {
        biased;
        // The stop can arrive together with an exit it did not cause.
        () = stop.wait() => match tokio::time::timeout(Duration::ZERO, child.tree.wait()).await {
            Ok(_) => Err(server_exited()),
            Err(_) => Ok(()),
        },
        result = &mut exchange => result.map(|never| match never {}),
        _ = child.tree.wait() => Err(server_exited()),
    };
    drop(exchange);
    // Its stdin is closed now. Give it the usual time to exit on its own.
    child.tree.wait_settled(GRACE).await;
    cleanup(&mut child).await;
    if let Some(drain) = drain {
        drain.abort();
    }
    outcome
}

fn server_exited() -> Error {
    Failure::new("provider_error", "The server process exited.").into()
}

/// Run a session and classify a bounded stderr sample without forwarding it.
pub(crate) async fn with_session_child_diagnostics<T, F, Fut>(
    spec: Spec,
    stop: &Stop,
    startup: Instant,
    exchange: F,
    close_deadline: impl FnOnce(&T) -> Option<Instant>,
    diagnostic: Option<&CloseDiagnostic>,
    classify: impl FnOnce(Error, &str) -> Error,
) -> Result<T>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    #[cfg(test)]
    let cleanup_gate = test_cleanup::get(&spec.cwd);
    let mut child = start_child(spec, stop, startup).await?;
    let input = child.stdin.take().expect("the spawner supplies stdin");
    let output = child.stdout.take().expect("the spawner supplies stdout");
    let stderr = child.stderr.take();
    let mut drain = tokio::spawn(async move {
        let mut sample = Vec::new();
        let _ = read_stderr(stderr, &mut sample, None, None, false).await;
        sample
    });
    let mut child_exit = None;
    let outcome = {
        // Every wrapper of this future embeds it, and unoptimized code copies
        // it in each of their frames: too much for a 1 MiB main thread stack.
        let mut exchange = Box::pin(exchange(input, output));
        loop {
            tokio::select! {
                biased;
                () = stop.wait() => break Err(Failure::cancelled().into()),
                code = child.tree.wait(), if diagnostic.is_some() && child_exit.is_none() => {
                    child_exit = Some(code);
                    diagnostic.expect("diagnostic child").child_exited(code);
                }
                result = &mut exchange => break result,
            }
        }
    };
    let tree = &mut child.tree;
    let observe_exit = ONE_TURN_EXIT.try_with(|_| ()).is_ok();
    let close_deadline = outcome.as_ref().ok().and_then(close_deadline);
    let settled = wait_for_session_exit(
        stop,
        close_deadline,
        |limit| async move {
            if observe_exit {
                let until = Instant::now() + limit;
                let code = match child_exit {
                    Some(code) => Some(code),
                    None => timeout_at(until, tree.wait()).await.ok().inspect(|&code| {
                        if let Some(trace) = diagnostic {
                            trace.child_exited(code);
                        }
                    }),
                };
                if let Some(code) = code {
                    let _ = ONE_TURN_EXIT.try_with(|exit| exit.set(Some(code)));
                }
                return tree
                    .wait_settled(until.saturating_duration_since(Instant::now()))
                    .await;
            }
            tree.wait_settled(limit).await
        },
    )
    .await;
    #[cfg(not(target_os = "linux"))]
    if settled && let Some(trace) = diagnostic {
        trace.record("tree_settled", None);
    }

    // Native EOF tests must observe publication before destructive cleanup can kill its writer.
    #[cfg(test)]
    if let Some(gate) = cleanup_gate {
        gate.wait().await;
    }
    cleanup(&mut child).await;
    #[cfg(target_os = "linux")]
    let settled = if let Some(trace) = diagnostic {
        // The group leader must be reaped before checking the adopted
        // children. Keep the same close deadline for their natural exit.
        let settled = settled && wait_for_session_exit(stop, close_deadline, |limit| {
            poll_until(limit, sys::orphans_settled)
        }).await;
        if settled {
            trace.record("tree_settled", None);
        }
        // Keep ownership even when cancellation or expiry ends observation.
        while !sys::orphans_gone() {
            tokio::time::sleep(POLL).await;
        }
        settled
    } else {
        settled
    };
    let _ = ONE_TURN_SETTLED.try_with(|exit| exit.set(settled));
    if let Some(trace) = diagnostic {
        trace.record("tree_reaped", None);
    }
    let sample = match timeout(GRACE, &mut drain).await {
        Ok(result) => result.unwrap_or_default(),
        Err(_) => {
            drain.abort();
            let _ = drain.await;
            Vec::new()
        }
    };
    outcome.map_err(|error| classify(error, &String::from_utf8_lossy(&sample)))
}

tokio::task_local! {
    static ONE_TURN_EXIT: std::cell::Cell<Option<i32>>;
    static ONE_TURN_SETTLED: std::cell::Cell<bool>;
}

/// One-turn completion also requires a timely zero exit and settled descendants.
pub(crate) async fn with_one_turn_child<T, F, Fut>(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
    exchange: F,
) -> Result<T>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    with_one_turn_child_diagnostics(spec, stop, deadline, exchange, |error, _| error).await
}

pub(crate) async fn with_one_turn_child_diagnostics<T, F, Fut>(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
    exchange: F,
    classify: impl FnOnce(Error, &str) -> Error,
) -> Result<T>
where
    F: FnOnce(ChildInput, ChildOutput) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let session = with_session_child_diagnostics(
        spec,
        stop,
        deadline,
        |input, output| async move { before_stop(Box::pin(exchange(input, output)), stop, deadline).await? },
        |_| Some(deadline.min(Instant::now() + ONE_TURN_CLOSE)),
        None,
        classify,
    );
    let (value, verdict) = one_turn_exit(stop, session).await?;
    verdict.map(|()| value)
}

/// Run a session helper and judge its child: a zero exit status and settled
/// descendants within the helper's close budget. The session's own result comes
/// first; the verdict is separate so a caller can report it after a clean close.
pub(crate) async fn one_turn_exit<T>(
    stop: &Stop,
    session: impl Future<Output = Result<T>>,
) -> Result<(T, Result<()>)> {
    ONE_TURN_EXIT
        .scope(
            std::cell::Cell::new(None),
            ONE_TURN_SETTLED.scope(std::cell::Cell::new(false), async {
                let value = session.await?;
                let verdict = if stop.is_set() {
                    Err(Failure::cancelled())
                } else if !ONE_TURN_SETTLED.with(|settled| settled.get()) {
                    Err(Failure::protocol(
                        "The CLI did not exit and settle within the close budget.",
                    ))
                } else {
                    match ONE_TURN_EXIT.with(|exit| exit.get()) {
                        Some(0) => Ok(()),
                        Some(_) => Err(Failure::new(
                            "provider_error",
                            "The CLI exited unsuccessfully after its answer.",
                        )),
                        None => Err(Failure::protocol(
                            "The CLI ended without an observed exit status.",
                        )),
                    }
                };
                Ok((value, verdict.map_err(Into::into)))
            }),
        )
        .await
}

async fn wait_for_session_exit<Fut: Future<Output = bool>>(
    stop: &Stop,
    close_deadline: Option<Instant>,
    wait_settled: impl FnOnce(Duration) -> Fut,
) -> bool {
    let now = Instant::now();
    // Fake CLIs may be descheduled while recording their final observations.
    let grace = hooks::session_control_timeout("session-exit").unwrap_or(GRACE);
    let deadline = close_deadline.unwrap_or(now + grace);
    // Keep the driver's deadline even if the first settlement poll runs late.
    let wait = wait_settled(deadline.saturating_duration_since(now));
    tokio::select! {
        biased;
        () = stop.wait(), if close_deadline.is_some() => false,
        result = timeout_at(deadline, wait) => result.unwrap_or(false),
    }
}

async fn spawn_contained_with_status(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
    mode: StdioMode,
    unconfirmed: Option<&(dyn Fn() + Sync)>,
) -> std::result::Result<Child, StartFailure> {
    let missing_confirmation = || {
        if mode == StdioMode::GuiAuth {
            StartFailure::after_spawn(Failure::new(
                "auth_cleanup_unsafe",
                AUTH_VERIFICATION_UNSAFE,
            ))
        } else {
            StartFailure::after_spawn(io::Error::other("the spawner stopped"))
        }
    };
    #[cfg(test)]
    let delay = TEST_SPAWN_REPLY_DELAY.try_with(|(label, ready, permit)| {
        (*label == spec.label).then(|| (ready.clone(), permit.clone()))
    }).ok().flatten();
    let reply = request_spawn(spec, mode, stop.clone(), deadline)
        .map_err(StartFailure::before_spawn)?;
    let spawn = async {
        let result = reply.await;
        #[cfg(test)]
        if let Some((ready, permit)) = delay {
            ready.notify_one();
            permit.notified().await;
        }
        result
    };
    tokio::pin!(spawn);
    match before_stop(&mut spawn, stop, deadline).await {
        Ok(Ok(Ok(child))) => Ok(child),
        Ok(Ok(Err(error))) => Err(StartFailure::before_spawn(error)),
        Ok(Err(_)) => Err(missing_confirmation()),
        Err(failure) => {
            #[cfg(debug_assertions)]
            if mode == StdioMode::Terminal {
                for stage in [
                    "claude-terminal-before-spawn",
                    "claude-terminal-after-spawn",
                ] {
                    if let Some(directory) = hooks::exit_gate_directory(stage) {
                        let _ = hooks::touch(&directory.join("cancel-observed"));
                    }
                }
            }
            // The spawner still owns a possible child. Report the bound while
            // retaining its reply and taking ownership once it arrives.
            let spawned = if let Some(notice) = unconfirmed {
                match tokio::time::timeout(GRACE, &mut spawn).await {
                    Ok(result) => result,
                    Err(_) => {
                        notice();
                        spawn.await
                    }
                }
            } else {
                spawn.await
            };
            match spawned {
                Ok(Ok(mut child)) => {
                    cleanup_with_notice(&mut child, unconfirmed).await;
                    Err(StartFailure::after_spawn(failure))
                }
                Ok(Err(_)) => Err(StartFailure::before_spawn(failure)),
                Err(_) if mode == StdioMode::GuiAuth => Err(missing_confirmation()),
                Err(_) => Err(StartFailure::after_spawn(failure)),
            }
        }
    }
}

/// Check whether the core can safely supervise a launch in the caller's terminal.
pub(crate) fn native_auth_terminal() -> bool {
    sys::auth_terminal_available()
}

#[cfg(windows)]
pub(crate) use sys::auth_in_session_zero;

#[cfg(target_os = "linux")]
pub(crate) fn auth_gui_containment_available() -> bool {
    sys::orphan_adoption_available()
}

pub(crate) const AUTH_VERIFICATION_UNSAFE: &str = "A Claude Code descendant may still be running. Verification is unsafe and the account state is unknown.";

pub(crate) enum AuthProgress<'a> {
    Quiet,
    #[cfg(target_os = "macos")]
    QuietObserved,
    Terminal(&'a dyn Fn() -> Result<()>),
    Gui {
        confirmed: &'a dyn Fn() -> Result<()>,
        execution_possible: &'a std::cell::Cell<bool>,
        cleanup_unsafe: &'a (dyn Fn(Failure) + Sync),
    },
}

/// Run a contained authentication command without installing stream readers.
pub(crate) async fn run_auth_command(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
    progress: AuthProgress<'_>,
) -> Result<()> {
    let (mode, started, execution_possible, cleanup_unsafe) = match progress {
        AuthProgress::Quiet => (StdioMode::Null, None, None, None),
        #[cfg(target_os = "macos")]
        AuthProgress::QuietObserved => (StdioMode::ObservedNull, None, None, None),
        AuthProgress::Terminal(started) => (StdioMode::Terminal, Some(started), None, None),
        AuthProgress::Gui {
            confirmed,
            execution_possible,
            cleanup_unsafe,
        } => (
            StdioMode::GuiAuth,
            Some(confirmed),
            Some(execution_possible),
            Some(cleanup_unsafe),
        ),
    };
    let fixed = |error: Error| match error {
        Error::Fail(failure)
            if matches!(
                failure.code,
                "cancelled" | "timeout" | "unsupported_setting" | "auth_cleanup_unsafe"
            ) =>
        {
            failure
        }
        _ => Failure::new(
            "auth_flow_failed",
            "Claude Code could not run the authentication command.",
        ),
    };
    let unsafe_cleanup = || {
        #[cfg(target_os = "macos")]
        let observed_installer = mode == StdioMode::ObservedNull;
        #[cfg(not(target_os = "macos"))]
        let observed_installer = false;
        let code = if mode == StdioMode::GuiAuth || observed_installer {
            "auth_cleanup_unsafe"
        } else {
            "auth_flow_failed"
        };
        Failure::new(code, AUTH_VERIFICATION_UNSAFE)
    };
    let unsafe_reported = std::sync::atomic::AtomicBool::new(false);
    let notify = || {
        if let Some(report) = cleanup_unsafe
            && !unsafe_reported.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            report(unsafe_cleanup());
        }
    };
    let notice = cleanup_unsafe.map(|_| &notify as &(dyn Fn() + Sync));
    let settle = || async {
        if notice.is_some() {
            while settle_orphans(Instant::now()).await.is_err() {
                notify();
            }
            if unsafe_reported.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(unsafe_cleanup());
            }
            Ok(())
        } else {
            settle_orphans(deadline).await.map_err(|_| unsafe_cleanup())
        }
    };
    let mut child = match spawn_contained_with_status(spec, stop, deadline, mode, notice).await {
        Ok(child) => child,
        Err(failure) => {
            settle().await?;
            return Err(fixed(failure.error).into());
        }
    };
    let result = async {
        let check = || {
            if stop.is_set() {
                return Err(Failure::cancelled());
            }
            check_deadline(deadline)
        };
        check()?;
        before_stop(child.tree.start(), stop, deadline).await??;
        if mode != StdioMode::GuiAuth {
            check()?;
        }
        if let Some(started) = started {
            started()?;
        }
        let code = before_stop(child.tree.wait(), stop, deadline).await?;
        check()?;
        if code != 0 {
            return Err(Failure::new(
                "auth_flow_failed",
                "Claude Code authentication command exited unsuccessfully.",
            )
            .into());
        }
        Ok(())
    }
    .await;
    if let Some(possible) = execution_possible {
        possible.set(child.tree.execution_possible());
    }
    cleanup_with_notice(&mut child, notice).await;
    #[cfg(target_os = "macos")]
    let restoration = child.tree.restore_terminal();
    let orphans = settle().await;
    #[cfg(not(target_os = "macos"))]
    let restoration = child.tree.restore_terminal();
    orphans.map_err(|_| unsafe_cleanup())?;
    #[cfg(target_os = "macos")]
    let verification_safe = if mode == StdioMode::ObservedNull {
        // The installer can receive a stop while it waits on an escaped child.
        // Report unsafe cleanup before the SDK watchdog ends the core.
        tokio::select! {
            biased;
            _ = stop.wait() => {
                let until = (Instant::now() + GRACE).min(deadline + GRACE);
                child.tree.wait_for_observed_descendants(until).await
            }
            settled = child.tree.wait_for_observed_descendants(deadline + GRACE) => settled,
        }
    } else {
        child
            .tree
            .wait_for_observed_descendants(deadline + GRACE)
            .await
    };
    #[cfg(target_os = "macos")]
    if !verification_safe {
        return Err(unsafe_cleanup().into());
    }
    if restoration.is_err() {
        return Err(Failure::new(
            "auth_flow_failed",
            "The caller's terminal settings could not be restored.",
        )
        .into());
    }
    result.map_err(|error| fixed(error).into())
}

#[cfg(debug_assertions)]
pub(crate) async fn hold_contained_fake(spec: Spec, stop: &Stop, deadline: Instant) {
    if let Ok(mut child) = start_child(spec, stop, deadline).await {
        stop.wait().await;
        cleanup(&mut child).await;
    }
}

enum Input {
    Data(Vec<u8>),
    Guarded(Vec<u8>, InputGate, std::sync::Arc<std::sync::atomic::AtomicBool>),
    Prepared(Prepared, std::sync::Arc<std::sync::atomic::AtomicBool>),
    Close,
}

/// Reader state is separate from task scheduling and process-tree membership.
struct ReadProgress {
    state: Mutex<ReadState>,
    changed: Notify,
    draining: std::sync::atomic::AtomicBool,
    pending_is_empty: bool,
}

struct ReadState {
    last: Instant,
    empty: [Option<Instant>; 2],
    ended: [bool; 2],
}

impl ReadProgress {
    fn new() -> Self {
        let pending_is_empty = !cfg!(windows);
        #[cfg(test)]
        let pending_is_empty = pending_is_empty && TEST_COMPLETION_READ.try_with(|_| ()).is_err();
        Self::with_pending_is_empty(pending_is_empty)
    }

    fn with_pending_is_empty(pending_is_empty: bool) -> Self {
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

    fn mark(&self) {
        self.state.lock().unwrap().last = Instant::now();
        self.changed.notify_one();
    }

    fn idle_at(&self, grace: Duration) -> Option<Instant> {
        let state = self.state.lock().unwrap();
        let mut last = state.last;
        for i in 0..2 {
            if !state.ended[i] {
                last = last.max(state.empty[i]?);
            }
        }
        Some(last + grace)
    }

    fn observed(&self, index: usize, pending: bool, ended: bool) {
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
struct ObservedRead<'a, R> {
    inner: R,
    progress: &'a ReadProgress,
    index: usize,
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
struct CompletionRead<R> {
    inner: R,
    delay: Option<Pin<Box<tokio::time::Sleep>>>,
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

/// Exchange records with the CLI until it exits and its streams end.
///
/// The deadline bounds the CLI and the output that can decide its result.
/// Readers check the clock after every read, before they accept a record,
/// stderr bytes or the end of a stream, so output that is ready only after
/// the deadline never counts, even when the core runs late. An exit
/// observed within the budget keeps its status; draining a stream a
/// descendant still holds then ends at the deadline or after the forced
/// stop, and [`Exit::output`] says which. A stop request interrupts every
/// phase.
async fn interact(
    child: &mut Child,
    invocation: Invocation<'_>,
    on_record: &mut (impl FnMut(&[u8]) -> std::result::Result<Reply, Failure> + ?Sized),
    stop: &Stop,
    deadline: Instant,
) -> Result<Exit> {
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let (sender, receiver) = mpsc::unbounded_channel();
    let _ = sender.send(Input::Data(invocation.input));
    if !invocation.interactive {
        let _ = sender.send(Input::Close);
    }
    let replies = invocation.interactive.then(|| sender.clone());
    drop(sender);
    let mut sample = Vec::new();
    let progress = ReadProgress::new();
    let (code, output) = {
        let pipes = async {
            let ((), stdout_cut, stderr_cut) = tokio::try_join!(
                async {
                    write_input(stdin, receiver).await
                },
                async {
                    #[cfg(test)]
                    let first_read_delay = TEST_FIRST_READ_DELAY
                        .try_with(|delay| {
                            let selected = TEST_DELAYED_READ_LABEL
                                .try_with(|label| *label == invocation.label)
                                .unwrap_or(true);
                            selected.then(|| delay.borrow_mut().take()).flatten()
                        })
                        .ok()
                        .flatten();
                    #[cfg(test)]
                    if TEST_RECORD_PAUSE.try_with(|_| ()).is_ok() || first_read_delay.is_some() {
                        while !progress.draining.load(std::sync::atomic::Ordering::Relaxed) {
                            tokio::task::yield_now().await;
                        }
                    }
                    #[cfg(test)]
                    let completion_read = TEST_COMPLETION_READ.try_with(|_| ()).is_ok();
                    #[cfg(test)]
                    if !completion_read && let Some(delay) = first_read_delay {
                        tokio::time::sleep(delay).await;
                    }
                    #[cfg(test)]
                    let stdout = stdout.map(|inner| CompletionRead {
                        inner,
                        delay: first_read_delay
                            .filter(|_| completion_read)
                            .map(|delay| Box::pin(tokio::time::sleep(delay))),
                    });
                    read_records(
                        stdout.map(|inner| ObservedRead {
                            inner,
                            progress: &progress,
                            index: 0,
                        }),
                        on_record,
                        replies,
                        invocation.records,
                        deadline,
                        Some(&progress),
                    )
                    .await
                },
                async {
                    Ok(read_stderr(
                        stderr.map(|inner| ObservedRead {
                            inner,
                            progress: &progress,
                            index: 1,
                        }),
                        &mut sample,
                        Some(deadline),
                        Some(&progress),
                        matches!(invocation.records, RecordMode::BoundedJson(_)),
                    )
                    .await?)
                },
            )?;
            Ok(stdout_cut || stderr_cut)
        };
        tokio::pin!(pipes);
        let exited = tokio::select! {
            biased;
            result = &mut pipes => {
                if result? {
                    return Err(Failure::timeout().into());
                }
                None
            }
            code = child.tree.wait() => Some(code),
            () = stop.wait() => return Err(Failure::cancelled().into()),
            () = sleep_until(deadline) => return Err(Failure::timeout().into()),
        };
        check_deadline(deadline)?;
        match exited {
            Some(code) => {
                #[cfg(debug_assertions)]
                hooks::exit_gate(invocation.label);
                (
                    code,
                    drain_after_exit(
                        &mut child.tree,
                        pipes,
                        stop,
                        deadline,
                        hooks::drain_grace(invocation.label),
                        &progress,
                    )
                    .await?,
                )
            }
            None => {
                // Streams that ended before the exit leave the CLI running,
                // still under the deadline.
                let code = before_stop(child.tree.wait(), stop, deadline).await?;
                check_deadline(deadline)?;
                (code, Output::Complete)
            }
        }
    };
    Ok(Exit {
        code,
        stderr: String::from_utf8_lossy(&sample).into_owned(),
        output,
    })
}

/// Drain the output streams a descendant can hold open after the CLI
/// exited, and say how the drain ended.
///
/// The readers stop accepting output at the deadline, which also ends the
/// drain. Each stop round allows one grace period without reader progress;
/// consuming stdout records or stderr bytes restarts that idle window. The
/// window starts only once every unfinished reader has observed Pending
/// after exit; an unpolled reader is bounded by the deadline and stop instead.
/// On Windows, Pending can be an undelivered IOCP completion. It never starts
/// an idle window: EOF, cancellation or the operation deadline ends the drain.
async fn drain_after_exit(
    tree: &mut sys::Tree,
    mut pipes: Pin<&mut impl Future<Output = Result<bool>>>,
    stop: &Stop,
    deadline: Instant,
    test_grace: Option<Duration>,
    progress: &ReadProgress,
) -> Result<Output> {
    let grace = test_grace.unwrap_or(GRACE);
    progress
        .draining
        .store(true, std::sync::atomic::Ordering::Relaxed);
    for force in [false, true] {
        tree.stop(force).await;
        progress.mark();
        let drain = drain_until_idle(pipes.as_mut(), progress, grace, stop, deadline);
        let output = if !progress.pending_is_empty {
            drain_with_stop_retries(drain, async {
                loop {
                    tokio::time::sleep(GRACE).await;
                    // A failed termination must not leave a contained writer alive
                    // for the whole deadline. Confirmation also runs the blind-job sweep.
                    let _ = tree.kill_and_confirm().await;
                }
            })
            .await?
        } else {
            drain.await?
        };
        if let Some(output) = output {
            #[cfg(debug_assertions)]
            if output == Output::CutOff && test_grace.is_some() {
                eprintln!("{}", hooks::DRAIN_DEADLINE_MARKER);
            }
            return Ok(output);
        }
    }
    // A grace period that ran out with the deadline ends at the deadline.
    Ok(if check_deadline(deadline).is_err() {
        Output::CutOff
    } else {
        Output::LeftOpen
    })
}

/// Retry tree cleanup without mistaking a pending completion for an empty pipe.
async fn drain_with_stop_retries<T>(
    drain: impl Future<Output = Result<T>>,
    retries: impl Future<Output = std::convert::Infallible>,
) -> Result<T> {
    tokio::select! {
        biased;
        result = drain => result,
        never = retries => match never {},
    }
}

/// Give quiet inherited pipes a bounded idle window without dropping buffered output.
async fn drain_until_idle(
    mut pipes: Pin<&mut impl Future<Output = Result<bool>>>,
    progress: &ReadProgress,
    grace: Duration,
    stop: &Stop,
    deadline: Instant,
) -> Result<Option<Output>> {
    loop {
        let idle_at = progress.idle_at(grace);
        tokio::select! {
            biased;
            drained = &mut pipes => {
                return Ok(Some(if drained? { Output::CutOff } else { Output::Complete }));
            }
            () = stop.wait() => return Err(Failure::cancelled().into()),
            () = sleep_until(deadline) => return Ok(Some(Output::CutOff)),
            () = progress.changed.notified() => {}
            () = async {
                match idle_at {
                    Some(at) => sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                // Polling a reader above may have consumed data or run a slow
                // record callback while this timer was already ready.
                if progress.idle_at(grace).is_some_and(|at| Instant::now() >= at) {
                    return Ok(None);
                }
            }
        }
    }
}

async fn write_input(stdin: Option<ChildInput>, mut receiver: mpsc::UnboundedReceiver<Input>) -> Result<()> {
    let Some(mut stdin) = stdin else { return Ok(()) };
    while let Some(input) = receiver.recv().await {
        match input {
            Input::Data(data) => {
                // A startup failure may close stdin before the CLI reports its cause.
                if stdin.write_all(&data).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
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

async fn write_guarded(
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

fn is_blank(record: &[u8]) -> bool {
    record.iter().all(u8::is_ascii_whitespace)
}

async fn read_records(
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
                    .map_err(|_| Failure::protocol("The held prompt's pipe closed."))?;
            }
            Reply::Prepare(prepared, delivered) => {
                replies.send(Input::Prepared(prepared, delivered))
                    .map_err(|_| Failure::protocol("The held prompt's pipe closed."))?;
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
async fn read_stderr(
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

/// Stop the tree, confirm it has left the system, and release it.
///
/// The tree first gets a polite stop and the grace period. Every check
/// after that follows a forced stop of the whole tree, and only a positive
/// confirmation ends the loop: a failed stop or an unanswered query is
/// retried. The core retains ownership until confirmation, even after an
/// unverified cleanup result or an SDK watchdog expiry.
async fn cleanup(child: &mut Child) {
    cleanup_with_notice(child, None).await;
}

async fn cleanup_with_notice(child: &mut Child, unconfirmed: Option<&(dyn Fn() + Sync)>) {
    observe_settlement(settle_child(child), unconfirmed).await;
}

async fn observe_settlement(settlement: impl Future<Output = ()>, unconfirmed: Option<&(dyn Fn() + Sync)>) {
    tokio::pin!(settlement);
    if let Some(notice) = unconfirmed {
        if tokio::time::timeout(GRACE + GRACE, &mut settlement).await.is_ok() {
            return;
        }
        notice();
    }
    settlement.await;
}

async fn settle_child(child: &mut Child) {
    if !child.tree.wait_settled(Duration::ZERO).await && child.tree.stop(false).await {
        child.tree.wait_settled(GRACE).await;
    }
    drop((child.stdin.take(), child.stdout.take(), child.stderr.take()));
    let started = Instant::now();
    while !child.tree.kill_and_confirm().await {
        let pause = if started.elapsed() < BACKOFF_AFTER {
            POLL
        } else {
            SLOW_POLL
        };
        tokio::time::sleep(pause).await;
    }
    child.tree.release();
}

/// Detect an independently started CLI by executable name without reading its arguments.
pub(crate) fn provider_writer_detected(
    provider: crate::providers::Provider,
    executable: &Path,
) -> bool {
    let matches = |name: &str| {
        let name = Path::new(name)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(name);
        let normalized = name.to_ascii_lowercase();
        let base = normalized.strip_suffix(".exe").unwrap_or(&normalized);
        executable
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|expected| name.eq_ignore_ascii_case(expected))
            || base == provider.name()
            || match provider {
                crate::providers::Provider::Codex => base.starts_with("codex-"),
                crate::providers::Provider::Claude => base == "claude-code",
            }
    };
    #[cfg(windows)]
    {
        sys::provider_writer_detected(matches)
    }
    #[cfg(unix)]
    {
        let own = std::process::id().to_string();
        // SAFETY: geteuid has no inputs or side effects.
        let uid = unsafe { libc::geteuid() }.to_string();
        let snapshot = std::process::Command::new("/bin/ps")
            .args(["-A", "-o", "ppid=", "-o", "uid=", "-o", "comm="])
            .env_clear()
            .output();
        snapshot
            .ok()
            .filter(|output| output.status.success())
            .is_none_or(|output| {
                String::from_utf8_lossy(&output.stdout).lines().any(|line| {
                    let mut fields = line.trim_start().splitn(2, char::is_whitespace);
                    let parent = fields.next().unwrap_or_default();
                    let mut rest = fields
                        .next()
                        .unwrap_or_default()
                        .trim_start()
                        .splitn(2, char::is_whitespace);
                    parent != own
                        && rest.next() == Some(uid.as_str())
                        && rest.next().is_some_and(|name| matches(name.trim()))
                })
            })
    }
}

/// Drain adopted children by the operation deadline plus a short cleanup grace.
pub async fn settle_orphans(deadline: Instant) -> std::result::Result<(), Failure> {
    let end = deadline + GRACE;
    #[cfg(test)]
    let _ = timeout_at(end, crate::run_test_hooks::pause_settlement()).await;
    #[cfg(debug_assertions)]
    if let Some((hold, marker)) = hooks::settle_hold() {
        let _ = std::fs::write(marker, b"");
        tokio::time::sleep_until((Instant::now() + hold).min(end)).await;
    }
    let started = Instant::now();
    loop {
        if sys::orphans_gone() {
            return Ok(());
        }
        let now = Instant::now();
        if now >= end {
            return Err(Failure::timeout());
        }
        let pause = if started.elapsed() < BACKOFF_AFTER {
            POLL
        } else {
            SLOW_POLL
        };
        tokio::time::sleep_until((now + pause).min(end)).await;
    }
}

/// Poll `gone` every few milliseconds until it holds or `limit` passes.
async fn poll_until(limit: Duration, mut gone: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    loop {
        if gone() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Exit codes through the real runner: the number the provider process
/// exited with reaches the caller as the platform keeps it.
///
/// The provider is the project's own fake CLI with an `exit` step, so no
/// shell, `AutoRun` command or interpreter takes part. These replace the
/// exit-code assertions of the removed Python process tests
/// (`test_exit_status_keeps_its_low_byte` and
/// `test_any_exit_code_belongs_to_the_provider`).
#[cfg(test)]
mod tests {
    use super::{Invocation, Reply, run_child, start_test_spawner, stop_channel};
    use std::ffi::OsString;
    use std::time::Duration;
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn unpolled_reader_is_bounded_by_deadline_and_stop() {
        use super::{Output, ReadProgress, StopReason, drain_until_idle};
        for cancel in [false, true] {
            let (handle, stop) = stop_channel();
            if cancel {
                handle.request(StopReason::Cancel);
            }
            let deadline = Instant::now() + Duration::from_secs(1);
            let held = std::future::pending::<crate::base::failure::Result<bool>>();
            tokio::pin!(held);
            let progress = ReadProgress::new();
            progress
                .draining
                .store(true, std::sync::atomic::Ordering::Relaxed);
            progress.observed(0, true, false);
            let result = drain_until_idle(held, &progress, super::GRACE, &stop, deadline).await;
            if cancel {
                assert!(
                    matches!(result, Err(crate::base::failure::Error::Fail(f)) if f.code == "cancelled")
                );
                assert!(Instant::now() < deadline);
            } else {
                assert_eq!(result.unwrap(), Some(Output::CutOff));
                assert_eq!(Instant::now(), deadline);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_stop_is_retried_while_completion_reads_wait_for_eof() {
        use super::{
            GRACE, ObservedRead, Output, ReadProgress, drain_until_idle, drain_with_stop_retries,
            read_records,
        };
        let (writer, reader) = tokio::io::duplex(16);
        let mut writer = Some(writer);
        let progress = ReadProgress::with_pending_is_empty(false);
        progress
            .draining
            .store(true, std::sync::atomic::Ordering::Relaxed);
        progress.observed(1, false, true);
        let (_handle, stop) = stop_channel();
        let start = Instant::now();
        let mut records = |_: &[u8]| Ok(Reply::Nothing);
        let read = read_records(
            Some(ObservedRead {
                inner: reader,
                progress: &progress,
                index: 0,
            }),
            &mut records,
            None,
            super::RecordMode::Text,
            start + GRACE * 8,
            Some(&progress),
        );
        tokio::pin!(read);
        let mut attempts = 0;
        let result = drain_with_stop_retries(
            drain_until_idle(read, &progress, GRACE, &stop, start + GRACE * 8),
            async {
                loop {
                    tokio::time::sleep(GRACE).await;
                    attempts += 1;
                    if attempts == 3 {
                        drop(writer.take());
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(result, Some(Output::Complete));
        assert_eq!(attempts, 3);
        assert_eq!(Instant::now() - start, GRACE * 3);
    }

    #[tokio::test(start_paused = true)]
    async fn completion_pending_keeps_deadline_and_cancellation_responsive() {
        use super::{Output, ReadProgress, StopReason, drain_until_idle};
        for cancel in [false, true] {
            let progress = ReadProgress::with_pending_is_empty(false);
            progress
                .draining
                .store(true, std::sync::atomic::Ordering::Relaxed);
            progress.observed(0, true, false);
            progress.observed(1, true, false);
            let (handle, stop) = stop_channel();
            let start = Instant::now();
            let deadline = start + Duration::from_secs(1);
            let held = std::future::pending::<crate::base::failure::Result<bool>>();
            tokio::pin!(held);
            let control = async {
                tokio::time::sleep(super::GRACE * 3).await;
                if cancel {
                    handle.request(StopReason::Cancel);
                }
            };
            let (result, ()) = tokio::join!(
                drain_until_idle(held, &progress, super::GRACE, &stop, deadline),
                control,
            );
            if cancel {
                assert!(
                    matches!(result, Err(crate::base::failure::Error::Fail(f)) if f.code == "cancelled")
                );
                assert_eq!(Instant::now() - start, super::GRACE * 3);
            } else {
                assert_eq!(result.unwrap(), Some(Output::CutOff));
                assert_eq!(Instant::now(), deadline);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn inherited_pipe_idle_progress_and_deadline_bounds() {
        use super::{Output, ReadProgress, drain_until_idle};
        use std::future::pending;
        // Both graceful and forced-stop rounds use this same drain.
        for _round in [false, true] {
            let progress = ReadProgress::with_pending_is_empty(true);
            progress
                .draining
                .store(true, std::sync::atomic::Ordering::Relaxed);
            progress.observed(0, true, false);
            progress.observed(1, true, false);
            let (_handle, stop) = stop_channel();
            let deadline = Instant::now() + Duration::from_secs(10);
            let silent = pending::<crate::base::failure::Result<bool>>();
            tokio::pin!(silent);
            let start = Instant::now();
            assert_eq!(
                drain_until_idle(silent, &progress, super::GRACE, &stop, deadline)
                    .await
                    .unwrap(),
                None
            );
            assert_eq!(Instant::now() - start, super::GRACE);

            let start = Instant::now();
            let deadline = start + Duration::from_secs(1);
            progress.mark();
            let writing = async {
                loop {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    progress.mark();
                }
                #[allow(unreachable_code)]
                Ok(false)
            };
            tokio::pin!(writing);
            assert_eq!(
                drain_until_idle(writing, &progress, super::GRACE, &stop, deadline)
                    .await
                    .unwrap(),
                Some(Output::CutOff)
            );
            assert_eq!(Instant::now(), deadline);
        }
    }

    #[tokio::test]
    async fn read_records_reassembles_a_split_utf8_scalar_before_decoding() {
        use crate::providers::{Decoder, EventKind, Permission, Provider};
        use tokio::io::AsyncReadExt;

        let native = "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"café\"}}\n";
        let (first, last) = native.as_bytes().split_at(native.find('é').unwrap() + 1);
        assert!(std::str::from_utf8(first).is_err());
        let mut decoder = Decoder::new(Provider::Codex, Permission::PromptOnly);
        let mut events = Vec::new();
        // The chain fills a read from its first slice before touching its second.
        super::read_records(
            Some(Box::new(first.chain(last))),
            &mut |record| {
                events.extend(decoder.decode(record)?);
                Ok(Reply::Nothing)
            },
            None,
            super::RecordMode::Json,
            Instant::now() + Duration::from_secs(5),
            None,
        )
        .await
        .unwrap();
        assert_eq!(events, vec![(EventKind::AnswerSnapshot, "café".into())]);
    }

    #[tokio::test(start_paused = true)]
    async fn session_exit_uses_the_drivers_remaining_grace() {
        use super::{GRACE, POLL, poll_until, wait_for_session_exit};
        use std::{
            cell::Cell,
            future::Future,
            task::{Context, Poll, Waker},
        };

        for (graceful, settles) in [(false, false), (true, true), (true, false)] {
            let close_deadline = Instant::now() + crate::session::CLOSE_GRACE;
            tokio::time::advance(crate::session::CLOSE_GRACE / 2).await;
            let settled = Cell::new(false);
            let (_signal, stop) = stop_channel();
            let waiting =
                wait_for_session_exit(&stop, graceful.then_some(close_deadline), |limit| {
                    poll_until(limit, || settled.get())
                });
            tokio::pin!(waiting);
            let mut cx = Context::from_waker(Waker::noop());
            assert!(waiting.as_mut().poll(&mut cx).is_pending());

            tokio::time::advance(GRACE + POLL).await;
            if !graceful {
                assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Ready(false));
                continue;
            }
            assert!(waiting.as_mut().poll(&mut cx).is_pending());
            if settles {
                settled.set(true);
                tokio::time::advance(POLL * 2).await;
                assert!(Instant::now() < close_deadline);
            } else {
                tokio::time::advance(close_deadline - Instant::now() + POLL).await;
            }
            assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Ready(settles));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_turn_exit_wait_is_bounded_and_respects_an_earlier_deadline() {
        use super::{GRACE, ONE_TURN_CLOSE, wait_for_session_exit};
        use std::{
            future::Future,
            task::{Context, Poll, Waker},
        };

        for budget in [GRACE / 2, ONE_TURN_CLOSE] {
            let (_signal, stop) = stop_channel();
            let start = Instant::now();
            let waiting = wait_for_session_exit(&stop, Some(start + budget), |_| {
                std::future::pending::<bool>()
            });
            tokio::pin!(waiting);
            let mut cx = Context::from_waker(Waker::noop());
            assert!(waiting.as_mut().poll(&mut cx).is_pending());
            tokio::time::advance(budget - Duration::from_millis(1)).await;
            assert!(waiting.as_mut().poll(&mut cx).is_pending());
            tokio::time::advance(Duration::from_millis(1)).await;
            assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Ready(false));
            assert_eq!(Instant::now() - start, budget);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn worker_stop_ends_the_graceful_exit_wait_early() {
        use super::{StopReason, wait_for_session_exit};
        use std::{
            future::{Future, pending},
            task::{Context, Poll, Waker},
        };

        let (shutdown, stop) = stop_channel();
        let deadline = Instant::now() + crate::session::CLOSE_GRACE;
        let waiting = wait_for_session_exit(&stop, Some(deadline), |_| pending());
        tokio::pin!(waiting);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());

        shutdown.request(StopReason::Cancel);
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Ready(false));
        assert!(Instant::now() < deadline);
    }

    #[cfg(unix)]
    #[test]
    fn feature_launch_e2big_is_an_invalid_request_without_discovery_retry() {
        // Discovery retries OS errors. The same refusal from a probe or
        // inference must remain a terminal request failure.
        let error = std::io::Error::from_raw_os_error(libc::E2BIG);
        let mapped = super::map_argument_size_error(error.into());
        assert_eq!(mapped.code(), Some("invalid_request"));
        assert_eq!(mapped.into_failure(), super::argument_size_failure());
    }

    #[test]
    fn feature_launch_preserves_unrelated_os_errors() {
        #[cfg(unix)]
        let codes = [libc::ENAMETOOLONG, libc::ENOENT, libc::EACCES];
        #[cfg(windows)]
        let codes = {
            use windows_sys::Win32::Foundation::{
                ERROR_ACCESS_DENIED, ERROR_FILENAME_EXCED_RANGE, ERROR_PATH_NOT_FOUND,
            };
            [
                ERROR_FILENAME_EXCED_RANGE as i32,
                ERROR_PATH_NOT_FOUND as i32,
                ERROR_ACCESS_DENIED as i32,
            ]
        };
        for code in codes {
            let original = std::io::Error::from_raw_os_error(code);
            let expected = crate::base::failure::os_failure(&original);
            let mapped = super::map_argument_size_error(original.into());
            assert!(matches!(&mapped, super::Error::Os(os) if os.raw_os_error() == Some(code)));
            assert_eq!(mapped.into_failure(), expected);
        }
    }

    /// Run the fake CLI, which exits with `status`, and return the exit code the runner reports.
    async fn exit_code_of(status: i32) -> i32 {
        start_test_spawner();
        let directory =
            std::env::temp_dir().join(format!("exit-code-{}-{status}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a scenario directory");
        let scenario = directory.join("scenario.json");
        let steps = format!(r#"{{"run": {{"steps": [{{"exit": {status}}}]}}}}"#);
        std::fs::write(&scenario, steps).expect("the scenario");
        let argv: Vec<OsString> = vec![crate::rules::evidence::schema_fake_cli().into(), scenario.into()];
        let invocation = Invocation {
            argv: &argv,
            cwd: &directory,
            input: Vec::new(),
            interactive: false,
            records: crate::system::process::RecordMode::Json,
            label: "version",
        };
        let (_stop_handle, stop) = stop_channel();
        let exit = run_child(
            invocation,
            &mut |_| Ok(Reply::Nothing),
            &stop,
            Instant::now() + Duration::from_secs(30),
            None,
        )
        .await
        .expect("the process ran to its end");
        std::fs::remove_dir_all(&directory).ok();
        exit.code
    }

    /// Readers given a deadline that has passed, with output already waiting.
    mod past_the_deadline {
        use super::super::{MAX_RECORD, RecordMode, Reply, read_records, read_stderr};
        use tokio::time::Instant;

        async fn read_stdout(data: Vec<u8>) -> (bool, usize) {
            let mut records = 0;
            let mut count = |_: &[u8]| {
                records += 1;
                Ok(Reply::Nothing)
            };
            let cut = read_records(
                Some(Box::new(std::io::Cursor::new(data))),
                &mut count,
                None,
                RecordMode::Json,
                Instant::now(),
                None,
            )
            .await
            .expect("output after the deadline is not judged");
            (cut, records)
        }

        /// An unfinished record over the size limit is not a protocol error.
        #[tokio::test]
        async fn an_oversized_record_is_not_read() {
            assert_eq!(read_stdout(vec![b'x'; MAX_RECORD + 1]).await, (true, 0));
        }

        /// A complete record is not handed to the decoder.
        #[tokio::test]
        async fn a_record_is_not_decoded() {
            assert_eq!(read_stdout(b"{}\n".to_vec()).await, (true, 0));
        }

        /// The end of the stream does not complete the output.
        #[tokio::test]
        async fn the_end_of_stdout_does_not_complete_it() {
            assert_eq!(read_stdout(Vec::new()).await, (true, 0));
        }

        /// Stderr bytes are not sampled, and its end does not complete it.
        #[tokio::test]
        async fn stderr_is_not_sampled() {
            for data in [&b"late"[..], b""] {
                let mut sample = Vec::new();
                assert!(
                    read_stderr(
                        Some(Box::new(data)),
                        &mut sample,
                        Some(Instant::now()),
                        None,
                        false,
                    )
                    .await
                    .unwrap()
                );
                assert!(sample.is_empty());
            }
        }
    }

    /// Windows keeps all 32 bits of the status, so any value belongs to the provider.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_exit_code_keeps_all_32_bits() {
        let status: i32 = 0x5AF0_0002;
        assert_eq!(exit_code_of(status).await, status);
    }

    /// An exit(300) keeps its low byte: macOS `waitid` reports the full
    /// argument, `waitpid` and Linux keep eight bits.
    #[cfg(unix)]
    #[tokio::test]
    async fn posix_exit_status_keeps_its_low_byte() {
        assert_eq!(exit_code_of(300).await, 44);
    }

    /// An environment value that is not UTF-8 reaches the child byte for byte.
    #[cfg(unix)]
    #[tokio::test]
    async fn posix_environment_values_reach_the_child_intact() {
        use std::os::unix::ffi::OsStrExt;
        use tokio::io::AsyncReadExt;
        let value = std::ffi::OsStr::from_bytes(b"caf\xe9");
        let spec = super::Spec {
            argv: ["/bin/sh", "-c", "printf %s \"$PROBE\""]
                .map(OsString::from)
                .into(),
            cwd: std::env::temp_dir(),
            env: vec![("PROBE".into(), value.into())],
            label: "version",
        };
        let mut child = super::sys::spawn(&spec, super::StdioMode::Pipes).unwrap();
        child.tree.start().await.unwrap();
        let mut output = Vec::new();
        let mut stdout = child.stdout.take().unwrap();
        stdout.read_to_end(&mut output).await.unwrap();
        super::cleanup(&mut child).await;
        assert_eq!(output, b"caf\xe9");
    }
}

#[cfg(test)]
mod admission_io_tests {
    use super::*;
    use std::{io::Cursor, task::{Context, Poll}};

    struct FailedRead(bool);

    impl AsyncRead for FailedRead {
        fn poll_read(
            mut self: Pin<&mut Self>, _: &mut Context<'_>, output: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if std::mem::take(&mut self.0) {
                output.put_slice(b"{}\n");
                Poll::Ready(Ok(()))
            } else {
                Poll::Ready(Err(io::Error::other("synthetic read failure")))
            }
        }
    }

    #[tokio::test]
    async fn bounded_probe_charges_blank_records_and_refuses_read_failures() {
        let mut callback = |_: &[u8]| panic!("Blank records are never sent to the parser");
        let deadline = Instant::now() + Duration::from_secs(2);
        assert!(read_records(Some(Cursor::new(b"\n\n\n\n\n")), &mut callback,
            None, RecordMode::BoundedJson(4), deadline, None).await.is_err());
        let mut replies = 0;
        let mut callback = |_: &[u8]| { replies += 1; Ok(Reply::Nothing) };
        assert!(read_records(Some(FailedRead(true)), &mut callback, None,
            RecordMode::BoundedJson(8), deadline, None).await.is_err());
        assert_eq!(replies, 1);
    }

    #[tokio::test]
    async fn strict_stderr_rejects_a_read_failure_after_output() {
        for strict in [false, true] {
            let mut sample = Vec::new();
            let result = read_stderr(Some(FailedRead(true)), &mut sample, None, None, strict).await;
            assert_eq!(result.is_err(), strict);
            assert_eq!(sample, b"{}\n");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn expired_admission_refuses_to_deliver_a_queued_trigger() {
        use tokio::io::{AsyncReadExt, duplex};
        let (mut output, mut peer) = duplex(1);
        // Keep the entire trigger blocked until the proof expires.
        output.write_all(b"x").await.unwrap();
        let proof = Instant::now() + Duration::from_millis(5);
        let mut gate = || if Instant::now() >= proof {
            Err(Failure::new("usage_unavailable", "Synthetic proof expired."))
        } else {
            Ok(())
        };
        let delivery = write_guarded(&mut output, b"{\"type\":\"user\"}\n", &mut gate);
        let unblock = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert_eq!(peer.read_u8().await.unwrap(), b'x');
        };
        let (result, ()) = tokio::join!(delivery, unblock);
        assert_eq!(result.unwrap_err().code(), Some("usage_unavailable"));
        drop(output);
        let mut leaked = Vec::new();
        peer.read_to_end(&mut leaked).await.unwrap();
        assert!(leaked.is_empty());
    }
}
