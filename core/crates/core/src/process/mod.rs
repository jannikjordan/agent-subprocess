//! The process runner: one provider invocation with deadline, cancellation,
//! output draining, record caps and process-tree cleanup.
//!
//! Every invocation, including version and account probes, runs in its own
//! process group on POSIX and in its own kill-on-close job on Windows. The
//! runner confirms the tree is gone before it returns, so a result is only
//! reported after cleanup.

use crate::failure::{Error, Failure, Result};
use crate::hooks;
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::mpsc as sync_mpsc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as sys;
#[cfg(unix)]
pub use unix::{install_panic_cleanup, lead_own_group};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as sys;
#[cfg(windows)]
pub use windows::{install_panic_cleanup, lead_own_group};

/// Longest native record, including its newline.
pub const MAX_RECORD: usize = 1_048_576;
const STDERR_SAMPLE: usize = 65_536;
/// Time a process tree gets between the polite and the forced stop.
pub const GRACE: Duration = Duration::from_millis(250);
/// After this long without confirmation, cleanup retries less often.
const BACKOFF_AFTER: Duration = Duration::from_secs(2);
const SLOW_POLL: Duration = Duration::from_millis(100);
const POLL: Duration = Duration::from_millis(10);

/// Why an operation was asked to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// A `cancel` frame or stdin EOF.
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
                Some(StopReason::Cancel) => reason == StopReason::Invalid,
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

    /// Resolve once a stop is requested. Never resolves if none can arrive.
    pub async fn wait(&self) {
        let mut receiver = self.0.clone();
        if receiver.wait_for(Option::is_some).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// What a record handler wants sent back to an interactive process.
pub enum Reply {
    Nothing,
    Send(Vec<u8>),
    /// Close the process's stdin.
    Close,
}

/// Receives each nonblank stdout record of a provider process.
pub type RecordHandler<'a> = dyn FnMut(&[u8]) -> std::result::Result<Reply, Failure> + 'a;

/// One provider invocation.
pub struct Invocation<'a> {
    pub argv: &'a [OsString],
    pub cwd: &'a std::path::Path,
    pub input: Vec<u8>,
    /// Keep stdin open for replies from the record handler.
    pub interactive: bool,
    /// Pass blank lines to the handler too, so it can bound all output.
    pub blank_records: bool,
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

type ChildInput = Box<dyn AsyncWrite + Send + Unpin>;
type ChildOutput = Box<dyn AsyncRead + Send + Unpin>;

/// A started provider process with its pipes and its contained tree.
pub struct Child {
    stdin: Option<ChildInput>,
    stdout: Option<ChildOutput>,
    stderr: Option<ChildOutput>,
    tree: sys::Tree,
}

type SpawnRequest = (Spec, oneshot::Sender<Result<Child>>);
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
            for (spec, reply) in receiver {
                let delay = hooks::spawn_delay(spec.label);
                let started = sys::spawn(&spec);
                if let (Ok(_), Some(delay)) = (&started, delay) {
                    std::thread::sleep(delay);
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

fn request_spawn(spec: Spec) -> io::Result<oneshot::Receiver<Result<Child>>> {
    let (reply, receiver) = oneshot::channel();
    let spawner = SPAWNER
        .get()
        .ok_or_else(|| io::Error::other("the spawner is not running"))?;
    spawner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .send((spec, reply))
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

/// Run a managed process and return its exit code and a stderr sample.
///
/// Interactive handlers return bytes to send, or [`Reply::Close`] for EOF.
/// The process tree is stopped and confirmed gone before this returns.
pub async fn run_child(
    invocation: Invocation<'_>,
    on_record: &mut RecordHandler<'_>,
    stop: &Stop,
    deadline: Instant,
    on_started: Option<&mut dyn FnMut()>,
) -> Result<(i32, String)> {
    if stop.is_set() {
        return Err(Failure::cancelled().into());
    }
    if Instant::now() >= deadline {
        return Err(Failure::timeout().into());
    }
    let spec = Spec {
        argv: invocation.argv.to_vec(),
        cwd: invocation.cwd.to_path_buf(),
        env: crate::providers::child_environment(),
        label: invocation.label,
    };
    let mut spawn = request_spawn(spec)?;
    let mut child = match before_stop(&mut spawn, stop, deadline).await {
        Ok(Ok(Ok(child))) => child,
        Ok(Ok(Err(error))) => return Err(error),
        Ok(Err(_)) => return Err(Error::Os(io::Error::other("the spawner stopped"))),
        Err(failure) => {
            // The OS may still be creating the process. Keep the handle so
            // the tree is reaped before the failure is reported.
            if let Ok(Ok(mut child)) = spawn.await {
                cleanup(&mut child).await;
            }
            return Err(failure.into());
        }
    };
    let outcome = async {
        // Start-up can hang in the child, so it yields to a stop request
        // and the deadline like the rest of the invocation.
        before_stop(child.tree.start(), stop, deadline).await??;
        if stop.is_set() {
            return Err(Failure::cancelled().into());
        }
        if let Some(started) = on_started {
            started();
        }
        let (interactive, blank_records) = (invocation.interactive, invocation.blank_records);
        before_stop(
            interact(
                &mut child,
                invocation.input,
                on_record,
                interactive,
                blank_records,
            ),
            stop,
            deadline,
        )
        .await?
    }
    .await;
    cleanup(&mut child).await;
    outcome
}

enum Input {
    Data(Vec<u8>),
    Close,
}

async fn interact(
    child: &mut Child,
    input: Vec<u8>,
    on_record: &mut RecordHandler<'_>,
    interactive: bool,
    blank_records: bool,
) -> Result<(i32, String)> {
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let (sender, receiver) = mpsc::unbounded_channel();
    let _ = sender.send(Input::Data(input));
    if !interactive {
        let _ = sender.send(Input::Close);
    }
    let replies = interactive.then(|| sender.clone());
    drop(sender);
    let pipes = async {
        tokio::try_join!(
            async {
                write_input(stdin, receiver).await;
                Ok(())
            },
            read_records(stdout, on_record, replies, blank_records),
            async { Ok(read_stderr(stderr).await) },
        )
    };
    tokio::pin!(pipes);
    let finished = tokio::select! {
        biased;
        result = &mut pipes => Some(result),
        _ = child.tree.wait() => None,
    };
    let (_, (), stderr) = match finished {
        Some(result) => result?,
        None => {
            // A descendant can hold an output stream open after the CLI exits.
            let mut drained = None;
            for force in [false, true] {
                child.tree.stop(force).await;
                if let Ok(result) = timeout(GRACE, &mut pipes).await {
                    drained = Some(result);
                    break;
                }
            }
            match drained {
                Some(result) => result?,
                None => {
                    return Err(Failure::protocol(
                        "The CLI left an output stream open after exit.",
                    )
                    .into());
                }
            }
        }
    };
    Ok((child.tree.wait().await, stderr))
}

async fn write_input(stdin: Option<ChildInput>, mut receiver: mpsc::UnboundedReceiver<Input>) {
    let Some(mut stdin) = stdin else { return };
    while let Some(Input::Data(data)) = receiver.recv().await {
        // A startup failure may close stdin before the CLI reports its cause.
        if stdin.write_all(&data).await.is_err() || stdin.flush().await.is_err() {
            break;
        }
    }
    let _ = stdin.shutdown().await;
}

fn is_blank(record: &[u8]) -> bool {
    record.iter().all(u8::is_ascii_whitespace)
}

async fn read_records(
    stdout: Option<ChildOutput>,
    on_record: &mut RecordHandler<'_>,
    replies: Option<mpsc::UnboundedSender<Input>>,
    blank_records: bool,
) -> Result<()> {
    let Some(stdout) = stdout else { return Ok(()) };
    let mut reader = BufReader::with_capacity(65_536, stdout);
    let mut record = Vec::new();
    let too_large = || Failure::protocol("The CLI sent a record larger than 1 MiB.");
    loop {
        // A read error on a closed pipe is the end of the stream.
        let available = reader.fill_buf().await.unwrap_or(&[]);
        if available.is_empty() {
            // An empty buffer after the last newline is not a record.
            if !record.is_empty() && (blank_records || !is_blank(&record)) {
                handle_record(&record, on_record, replies.as_ref())?;
            }
            return Ok(());
        }
        let (take, complete) = match available.iter().position(|&byte| byte == b'\n') {
            Some(index) => (index + 1, true),
            None => (available.len(), false),
        };
        if record.len() + take > MAX_RECORD {
            return Err(too_large().into());
        }
        record.extend_from_slice(&available[..take]);
        reader.consume(take);
        if complete {
            if blank_records || !is_blank(&record) {
                handle_record(&record, on_record, replies.as_ref())?;
            }
            record.clear();
        }
    }
}

fn handle_record(
    record: &[u8],
    on_record: &mut RecordHandler<'_>,
    replies: Option<&mpsc::UnboundedSender<Input>>,
) -> Result<()> {
    let reply = on_record(record)?;
    if let Some(replies) = replies {
        match reply {
            Reply::Nothing => {}
            Reply::Send(data) => {
                let _ = replies.send(Input::Data(data));
            }
            Reply::Close => {
                let _ = replies.send(Input::Close);
            }
        }
    }
    Ok(())
}

async fn read_stderr(stderr: Option<ChildOutput>) -> String {
    let Some(mut stderr) = stderr else {
        return String::new();
    };
    let mut sample = Vec::new();
    let mut chunk = vec![0; 16_384];
    while let Ok(size) = stderr.read(&mut chunk).await {
        if size == 0 {
            break;
        }
        let room = STDERR_SAMPLE.saturating_sub(sample.len());
        sample.extend_from_slice(&chunk[..size.min(room)]);
    }
    String::from_utf8_lossy(&sample).into_owned()
}

/// Stop the tree, confirm it has left the system, and release it.
///
/// The tree first gets a polite stop and the grace period. Every check
/// after that follows a forced stop of the whole tree, and only a positive
/// confirmation ends the loop: a failed stop or an unanswered query is
/// retried, so no result is reported while a provider process may still
/// run. The core's lifetime is therefore unbounded while a provider process
/// cannot be ended. An SDK whose watchdog expires stops waiting, but the
/// core stays the cleanup owner until the tree is gone.
async fn cleanup(child: &mut Child) {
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

/// End every descendant the core adopted during an operation.
///
/// Called once per operation, after all its provider trees were confirmed
/// and released and before `finished`. On Linux the core is a child
/// subreaper, so a descendant that left its group or lost its parent is
/// the core's child; this kills and reaps those until the core has no
/// child left. Like tree cleanup it retries without limit. Elsewhere it
/// has nothing to do.
pub async fn settle_orphans() {
    if let Some((hold, marker)) = hooks::settle_hold() {
        let _ = std::fs::write(marker, b"");
        tokio::time::sleep(hold).await;
    }
    let started = Instant::now();
    while !sys::orphans_gone() {
        let pause = if started.elapsed() < BACKOFF_AFTER {
            POLL
        } else {
            SLOW_POLL
        };
        tokio::time::sleep(pause).await;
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
    use super::{Invocation, Reply, run_child, start_spawner, stop_channel};
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::time::Duration;
    use tokio::time::Instant;

    /// The fake CLI binary: `AGENT_SUBPROCESS_FAKE_CLI`, else the executable
    /// cargo reports after building it.
    fn fake_cli() -> PathBuf {
        if let Some(path) = std::env::var_os("AGENT_SUBPROCESS_FAKE_CLI") {
            return std::fs::canonicalize(path).expect("the fake CLI named by the environment");
        }
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let output = Command::new(cargo)
            .args(["build", "--quiet", "--package", "fake-cli", "--message-format", "json"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo build for fake-cli");
        assert!(output.status.success(), "building fake-cli failed");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find_map(|message| {
                (message["reason"] == "compiler-artifact" && message["target"]["name"] == "fake-cli")
                    .then(|| message["executable"].as_str().map(PathBuf::from))
                    .flatten()
            })
            .and_then(|path| std::fs::canonicalize(path).ok())
            .expect("cargo reports the fake-cli executable")
    }

    /// Run the fake CLI, which exits with `status`, and return the exit code the runner reports.
    async fn exit_code_of(status: i32) -> i32 {
        // Every test shares one spawner thread; a second start only reports that.
        let _ = start_spawner(tokio::runtime::Handle::current());
        let directory = std::env::temp_dir().join(format!("exit-code-{}-{status}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a scenario directory");
        let scenario = directory.join("scenario.json");
        let steps = format!(r#"{{"run": {{"steps": [{{"exit": {status}}}]}}}}"#);
        std::fs::write(&scenario, steps).expect("the scenario");
        let argv: Vec<OsString> = vec![fake_cli().into(), scenario.into()];
        let invocation = Invocation {
            argv: &argv,
            cwd: &directory,
            input: Vec::new(),
            interactive: false,
            blank_records: false,
            label: "version",
        };
        let (_stop_handle, stop) = stop_channel();
        let (code, _) = run_child(
            invocation,
            &mut |_| Ok(Reply::Nothing),
            &stop,
            Instant::now() + Duration::from_secs(30),
            None,
        )
        .await
        .expect("the process ran to its end");
        std::fs::remove_dir_all(&directory).ok();
        code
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
        let mut child = super::sys::spawn(&spec).unwrap();
        child.tree.start().await.unwrap();
        let mut output = Vec::new();
        let mut stdout = child.stdout.take().unwrap();
        stdout.read_to_end(&mut output).await.unwrap();
        super::cleanup(&mut child).await;
        assert_eq!(output, b"caf\xe9");
    }
}
