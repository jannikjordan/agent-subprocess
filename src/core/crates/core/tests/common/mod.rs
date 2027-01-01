//! A minimal SDK for tests: starts the built core, checks `hello`, sends one
//! operation and reads frames, validating each against the protocol schema.

#![allow(dead_code)]

use jsonschema::{Registry, Validator};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[path = "../../src/base/hooks/names.rs"]
pub mod hooks;

pub mod child_test;
pub mod record;
pub mod workspace;

const SCHEMA_BASE: &str = "https://agent-subprocess.invalid/protocol/v1/";
/// Largest core frame, newline included.
const MAX_CORE_FRAME: usize = 32 * 1024 * 1024;
/// The shared runner constants (docs/protocol/runner-contract.md#runner-constants), read once.
pub fn runner_constants() -> &'static Value {
    static CONSTANTS: OnceLock<Value> = OnceLock::new();
    CONSTANTS.get_or_init(|| read_json(&repository().join("tests/conformance/runner.json")))
}

/// Discovery roots besides PATH. Every process test points them into its own
/// directory so an installed CLI is never a candidate.
pub fn discovery_roots() -> impl Iterator<Item = &'static str> {
    runner_constants()["discovery_roots"]
        .as_array()
        .expect("discovery_roots")
        .iter()
        .map(|root| root.as_str().expect("a discovery root"))
}

/// A number of seconds from the shared runner constants.
pub fn runner_seconds(key: &str) -> f64 {
    runner_constants()[key]
        .as_f64()
        .unwrap_or_else(|| panic!("runner.json has no {key}"))
}

/// Names a prebuilt release core to test instead of the one cargo built.
/// Release smoke tests run the shipped core this way on hosts without Rust.
pub const RELEASE_CORE: &str = "AGENT_SUBPROCESS_RELEASE_CORE";
/// Names a checkout that holds `src/protocol/` and `tests/conformance/`, for a harness binary that runs
/// away from its source tree.
pub const REPOSITORY: &str = "AGENT_SUBPROCESS_REPOSITORY";

/// The checkout root: `AGENT_SUBPROCESS_REPOSITORY`, or the source tree
/// this harness was built from.
pub fn repository() -> PathBuf {
    std::env::var_os(REPOSITORY).map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.."),
        PathBuf::from,
    )
}

/// The prebuilt release core under test, if one is named.
pub fn release_core() -> Option<PathBuf> {
    std::env::var_os(RELEASE_CORE).map(|path| canonical(Path::new(&path)))
}

pub fn core_binary() -> PathBuf {
    release_core().unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_agent-subprocess-core")))
}

/// Locate the fake CLI: `AGENT_SUBPROCESS_FAKE_CLI`, or build it with cargo.
pub fn fake_cli() -> &'static Path {
    static FAKE: OnceLock<PathBuf> = OnceLock::new();
    FAKE.get_or_init(|| canonical(fake_cli::executable::fake_cli(&repository().join("src/core"))))
}

/// Resolve links and drop the Windows verbatim prefix, as the core does.
pub fn canonical(path: &Path) -> PathBuf {
    agent_subprocess_core::platform::resolve(path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Claim directory under the selected namespace base, including confinement.
pub fn claim_directory(base: &Path) -> PathBuf {
    let private = if cfg!(target_os = "linux") {
        ".agent-subprocess"
    } else {
        "agent-subprocess"
    };
    base.join(private).join("claims")
}

/// A fresh private directory, removed on drop.
pub struct TempDir {
    pub path: PathBuf,
}

impl TempDir {
    /// Create one in the first usable base without `.codex` ancestors.
    pub fn new(label: &str) -> Self {
        let name = Self::unique_name(label);
        workspace::bases()
            .find_map(|base| Self::create(&base.join(&name)).ok())
            .expect("a writable temporary directory without .codex ancestors")
    }

    /// Create a private temporary directory under a caller-selected safe base.
    pub fn new_in(base: &Path, label: &str) -> Self {
        Self::create(&base.join(Self::unique_name(label))).expect("create test directory")
    }

    fn unique_name(label: &str) -> String {
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        format!(
            "core-test-{label}-{}-{serial}-{nanos:x}",
            std::process::id()
        )
    }

    fn create(path: &Path) -> std::io::Result<Self> {
        agent_subprocess_core::platform::create_private_directory(path)?;
        // Own cleanup before canonicalization or any later setup can panic.
        let mut directory = Self {
            path: path.to_path_buf(),
        };
        directory.path = canonical(&directory.path);
        Ok(directory)
    }
}

#[test]
fn temporary_directory_is_removed_when_setup_panics() {
    let parent = TempDir::new("panic-parent");
    let mut created = PathBuf::new();
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let directory = TempDir::new_in(&parent.path, "panic-child");
        created = directory.path.clone();
        fs::write(directory.path.join("partial-setup"), []).unwrap();
        panic!("synthetic setup failure");
    }));
    assert!(failure.is_err());
    assert!(!created.as_os_str().is_empty());
    assert!(!created.exists());
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // A leaked fake may still hold a file; retry briefly on Windows.
        for _ in 0..20 {
            if fs::remove_dir_all(&self.path).is_ok() || !self.path.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn read_json(path: &Path) -> Value {
    let text =
        fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The validator for any single protocol frame.
pub fn message_validator() -> &'static Validator {
    static VALIDATOR: OnceLock<Validator> = OnceLock::new();
    VALIDATOR.get_or_init(|| {
        let directory = repository().join("src/protocol/schema");
        let mut registry = Registry::new();
        for entry in fs::read_dir(&directory).expect("schema directory") {
            let path = entry.expect("entry").path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            registry = registry
                .add(format!("{SCHEMA_BASE}{name}"), read_json(&path))
                .expect("schema URI");
        }
        let registry = registry.prepare().expect("schemas resolve");
        jsonschema::options()
            .with_registry(&registry)
            .should_validate_formats(true)
            .build(&read_json(&directory.join("message.schema.json")))
            .expect("message schema")
    })
}

/// One line the core wrote, or the end of its stdout.
#[derive(Debug)]
pub enum Line {
    Frame(Value),
    /// An oversized, unterminated, non-JSON or schema-invalid frame.
    Invalid(String),
    Eof,
}

struct ReceivedLine {
    parsed: Line,
    size: usize,
    finished_bytes: Option<Vec<u8>>,
}

impl ReceivedLine {
    fn new(parsed: Line, size: usize) -> Self {
        Self {
            parsed,
            size,
            finished_bytes: None,
        }
    }

    fn parse(bytes: Vec<u8>, capture_finished: bool) -> Self {
        let parsed = parse_line(&bytes);
        let size = bytes.len();
        let capture = capture_finished
            && matches!(&parsed, Line::Frame(value) if value["type"] == "finished");
        Self {
            parsed,
            size,
            finished_bytes: capture.then_some(bytes),
        }
    }
}

#[test]
fn terminal_capture_preserves_raw_payload_tokens() {
    let bytes = br#"{"type":"finished","result":{"run_id":"exact","provider":"claude","status":"succeeded","text":"","error":null,"structured_output":{"n":0.1234567890123456789012345678901234,"\u006e":1}}}"#;
    let captured = ReceivedLine::parse(bytes.to_vec(), true);
    assert!(matches!(captured.parsed, Line::Frame(_)));
    assert_eq!(captured.size, bytes.len());
    assert_eq!(captured.finished_bytes.as_deref(), Some(bytes.as_slice()));
    assert!(
        ReceivedLine::parse(bytes.to_vec(), false)
            .finished_bytes
            .is_none()
    );
}

/// Lets a test stall the core's stdout reader.
#[derive(Clone, Default)]
pub struct Gate(Arc<(Mutex<bool>, Condvar)>, Arc<OnceLock<Option<usize>>>);

impl Gate {
    pub fn closed() -> Self {
        Self(Arc::new((Mutex::new(true), Condvar::new())), Arc::default())
    }

    pub fn open(&self) {
        *self.0.0.lock().unwrap() = false;
        self.0.1.notify_all();
    }

    fn pass(&self) {
        let mut closed = self.0.0.lock().unwrap();
        while *closed {
            closed = self.0.1.wait(closed).unwrap();
        }
    }

    /// Bytes in the pipe just before the held reader started reading again.
    pub fn buffered(&self) -> Option<usize> {
        self.1.get().copied().flatten()
    }
}

/// A running core with its stdin, a frame channel and captured stderr.
pub struct Core {
    pub child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<ReceivedLine>,
    stderr: Arc<Mutex<Vec<u8>>>,
    /// Asks the stdout reader to close its read handle.
    abandon: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

/// Wait until `stdout` has data or reached EOF. False once `abandon` is set.
#[cfg(unix)]
fn wait_readable(stdout: &ChildStdout, abandon: &AtomicBool) -> bool {
    use std::os::fd::AsRawFd;
    loop {
        if abandon.load(Ordering::SeqCst) {
            return false;
        }
        let mut poll = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for an open descriptor.
        if unsafe { libc::poll(&mut poll, 1, 20) } != 0 {
            return true;
        }
    }
}

#[cfg(windows)]
fn pipe_available(stdout: &ChildStdout) -> Option<usize> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    let mut available = 0u32;
    // SAFETY: peeks at an open pipe handle without reading.
    let peeked = unsafe {
        PeekNamedPipe(
            stdout.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    (peeked != 0).then_some(available as usize)
}

#[cfg(unix)]
fn pipe_available(stdout: &ChildStdout) -> Option<usize> {
    use std::os::fd::AsRawFd;
    let mut available = 0;
    // SAFETY: FIONREAD takes a pointer to an int and does not drain the pipe.
    let result = unsafe { libc::ioctl(stdout.as_raw_fd(), libc::FIONREAD, &mut available) };
    (result == 0).then_some(available as usize)
}

#[cfg(windows)]
fn wait_readable(stdout: &ChildStdout, abandon: &AtomicBool) -> bool {
    loop {
        if abandon.load(Ordering::SeqCst) {
            return false;
        }
        // A failed peek is a closed pipe, which the read reports.
        if pipe_available(stdout) != Some(0) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Check one core line against the message schema.
fn parse_line(line: &[u8]) -> Line {
    match serde_json::from_slice::<Value>(line) {
        Ok(value) => {
            let problems: Vec<String> = message_validator()
                .iter_errors(&value)
                .map(|error| format!("{error} at {}", error.instance_path()))
                .collect();
            if problems.is_empty() {
                Line::Frame(value)
            } else {
                Line::Invalid(format!("{value}: {}", problems.join("; ")))
            }
        }
        Err(error) => Line::Invalid(format!("not JSON: {error}")),
    }
}

/// Read core stdout into lines. Reads only when data is ready, so the read
/// handle closes promptly once `abandon` is set. With a [`Cap`] it reports
/// the excess and stops reading once the core wrote more frames after
/// `hello`, or more bytes in all, than the cap allows, so a core that never
/// stops writing cannot grow the channel while the runner waits. Bytes are
/// counted as they are read, before any buffering or parsing.
fn read_lines(
    mut stdout: ChildStdout,
    sender: &std::sync::mpsc::Sender<ReceivedLine>,
    gate: Option<&Gate>,
    abandon: &AtomicBool,
    cap: Option<Cap>,
    capture_finished: bool,
) {
    let mut pending = Vec::new();
    let mut chunk = vec![0u8; 65_536];
    let mut delivered = false;
    let mut lines = 0usize;
    let mut received = 0usize;
    let send = |line, size| sender.send(ReceivedLine::new(line, size));
    loop {
        if delivered && let Some(gate) = gate {
            gate.pass();
            gate.1.get_or_init(|| pipe_available(&stdout));
        }
        if !wait_readable(&stdout, abandon) {
            return;
        }
        let size = match stdout.read(&mut chunk) {
            Ok(0) | Err(_) => {
                if !pending.is_empty() {
                    let _ = send(Line::Invalid("unterminated frame".to_owned()), 0);
                }
                let _ = send(Line::Eof, 0);
                return;
            }
            Ok(size) => size,
        };
        received += size;
        if let Some(cap) = cap.filter(|cap| received > cap.bytes) {
            let _ = send(
                Line::Invalid(format!("more than {} bytes of output", cap.bytes)),
                0,
            );
            return;
        }
        pending.extend_from_slice(&chunk[..size]);
        while let Some(end) = pending.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            delivered = true;
            // The first line is hello, which the limit does not count.
            if let Some(cap) = cap.filter(|cap| lines > cap.frames) {
                let _ = send(
                    Line::Invalid(format!("more than {} frames after hello", cap.frames)),
                    0,
                );
                return;
            }
            lines += 1;
            if sender
                .send(ReceivedLine::parse(line, capture_finished))
                .is_err()
            {
                return;
            }
        }
        if pending.len() >= MAX_CORE_FRAME {
            let _ = send(
                Line::Invalid("oversized or unterminated frame".to_owned()),
                0,
            );
            return;
        }
    }
}

/// How to start a core.
#[derive(Default)]
pub struct Launch {
    pub env: Vec<(String, String)>,
    /// Variables set after `env` whose values need not be Unicode.
    pub native_env: Vec<(OsString, OsString)>,
    /// Hold stdout reads after `hello` until the gate opens.
    pub gate: Option<Gate>,
    /// A file the core inherits as descriptor [`INHERITED_DESCRIPTOR`],
    /// like an unrelated handle an SDK host leaks (POSIX only).
    pub inherit: Option<fs::File>,
}

/// The descriptor number a launched core inherits from [`Launch::inherit`].
pub const INHERITED_DESCRIPTOR: i32 = 200;

/// Give the process `command` starts `file` as [`INHERITED_DESCRIPTOR`],
/// without close-on-exec and with a soft descriptor limit of 64.
#[cfg(unix)]
pub fn inherit_descriptor(command: &mut Command, file: &fs::File) {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let source = file.as_raw_fd();
    // SAFETY: dup2 is async-signal-safe; the source stays open until spawn.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(source, INHERITED_DESCRIPTOR) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // A soft descriptor limit below the inherited descriptor: a
            // close loop bounded by the limit would miss it.
            let mut limit: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            limit.rlim_cur = 64;
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// The core with a main thread stack of `bytes`. Its children inherit the limit.
#[cfg(unix)]
fn core_with_stack(_directory: &Path, bytes: usize) -> Command {
    // macOS refuses to lower this limit in a child forked off the main thread,
    // where tests run, so a shell lowers its own limit and becomes the core.
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", r#"ulimit -S -s "$1" && exec "$2""#, "sh"])
        .arg((bytes / 1024).to_string())
        .arg(core_binary());
    command
}

/// A copy of the core in `directory` with a main thread stack of `bytes`.
/// Windows takes the size from the executable's header.
#[cfg(windows)]
fn core_with_stack(directory: &Path, bytes: usize) -> Command {
    let mut image = fs::read(core_binary()).expect("read the core");
    let header = u32::from_le_bytes(image[0x3c..0x40].try_into().unwrap()) as usize;
    assert_eq!(&image[header..header + 4], b"PE\0\0");
    // The optional header follows the signature and the 20-byte file header.
    let optional = header + 24;
    assert_eq!(image[optional..optional + 2], 0x20b_u16.to_le_bytes(), "PE32+");
    // SizeOfStackReserve.
    image[optional + 72..optional + 80].copy_from_slice(&(bytes as u64).to_le_bytes());
    let path = directory.join("small-stack-core.exe");
    fs::write(&path, image).expect("write the core copy");
    Command::new(path)
}

/// How much output a capped core's reader takes: `frames` after `hello`,
/// and `bytes` in all.
#[derive(Clone, Copy, Debug)]
pub struct Cap {
    pub frames: usize,
    pub bytes: usize,
}

/// Write `data` to `sink` on a helper thread and wait at most `limit`.
/// Returns the sink when the write finished in time; on a timeout the
/// helper keeps it until the write fails, which killing the core causes.
pub fn write_within<W: Write + Send + 'static>(
    mut sink: W,
    data: Vec<u8>,
    limit: Duration,
) -> (Option<W>, std::io::Result<()>) {
    let (sender, done) = channel();
    std::thread::spawn(move || {
        let written = sink.write_all(&data).and_then(|()| sink.flush());
        let _ = sender.send((sink, written));
    });
    match done.recv_timeout(limit) {
        Ok((sink, written)) => (Some(sink), written),
        Err(_) => (
            None,
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the core did not take the frame in time",
            )),
        ),
    }
}

impl Core {
    pub fn start(launch: Launch) -> Self {
        Self::spawn(launch, None, false)
    }

    /// Keep terminal wire bytes for assertions that need exact JSON.
    pub fn start_capturing_finished(launch: Launch, capture_finished: bool) -> Self {
        Self::spawn(launch, None, capture_finished)
    }

    /// Exercise the reader and writer before a fixture feature is activated.
    pub fn start_fake(launch: Launch, scenario: &Path, capture_finished: bool) -> Self {
        static FAKE_CORE: OnceLock<PathBuf> = OnceLock::new();
        let binary = FAKE_CORE
            .get_or_init(|| canonical(fake_cli::executable::fake_core(&repository().join("src/core"))));
        let mut command = Command::new(binary);
        command.arg(scenario);
        Self::spawn_command(command, launch, None, capture_finished)
    }

    /// Start a core whose stdout reader stops past `cap` and reports the
    /// excess as an invalid line.
    pub fn start_capped(launch: Launch, cap: Cap) -> Self {
        Self::spawn(launch, Some(cap), false)
    }

    /// Start a core whose main thread stack has `bytes`. `directory` can take
    /// a copy of the executable.
    pub fn start_with_stack(launch: Launch, directory: &Path, bytes: usize) -> Self {
        Self::spawn_command(core_with_stack(directory, bytes), launch, None, false)
    }

    fn spawn(launch: Launch, cap: Option<Cap>, capture_finished: bool) -> Self {
        Self::spawn_command(Command::new(core_binary()), launch, cap, capture_finished)
    }

    fn spawn_command(
        mut command: Command,
        launch: Launch,
        cap: Option<Cap>,
        capture_finished: bool,
    ) -> Self {
        // The core counts a request's budget from its hello, so the slow,
        // once-per-process setup (building the fake CLI, compiling the
        // schemas) must not fall between the hello and the request.
        fake_cli();
        message_validator();
        command
            .env_remove("CLAUDE_CONFIG_DIR")
            .envs(launch.env)
            .envs(launch.native_env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        if let Some(file) = &launch.inherit {
            inherit_descriptor(&mut command, file);
        }
        let mut child = command.spawn().expect("start the core");
        drop(launch.inherit);
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let mut stderr_pipe = child.stderr.take().unwrap();
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            while let Ok(size) = stderr_pipe.read(&mut chunk) {
                if size == 0 {
                    break;
                }
                sink.lock().unwrap().extend_from_slice(&chunk[..size]);
            }
        });
        let (sender, lines) = channel();
        let gate = launch.gate;
        let abandon = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&abandon);
        let reader = std::thread::spawn(move || {
            read_lines(stdout, &sender, gate.as_ref(), &flag, cap, capture_finished)
        });
        Self {
            child,
            stdin,
            lines,
            stderr,
            abandon,
            reader: Some(reader),
        }
    }

    /// The next line, or `None` when `limit` passes first.
    pub fn next_line(&self, limit: Duration) -> Option<Line> {
        self.next_line_with_size(limit).map(|(line, _)| line)
    }

    /// Include the original wire size, including the newline.
    pub fn next_line_with_size(&self, limit: Duration) -> Option<(Line, usize)> {
        self.receive(limit).map(|line| (line.parsed, line.size))
    }

    /// Include the untouched line when this reader captured a terminal frame.
    pub fn next_line_with_finished_bytes(
        &self,
        limit: Duration,
    ) -> Option<(Line, Option<Vec<u8>>)> {
        self.receive(limit)
            .map(|line| (line.parsed, line.finished_bytes))
    }

    fn receive(&self, limit: Duration) -> Option<ReceivedLine> {
        match self.lines.recv_timeout(limit) {
            Ok(line) => {
                if let Line::Frame(frame) = &line.parsed {
                    record::errors(frame);
                }
                Some(line)
            }
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(ReceivedLine::new(Line::Eof, 0)),
        }
    }

    /// Read and check `hello`.
    pub fn hello(&self) -> Value {
        match self.next_line(Duration::from_secs(10)) {
            Some(Line::Frame(frame)) if frame["type"] == "hello" => {
                assert_eq!(frame["protocol"], 1);
                let fields: Vec<&String> = frame.as_object().expect("object").keys().collect();
                assert_eq!(fields, ["core_version", "features", "protocol", "type"]);
                assert!(frame["features"].is_array(), "hello.features is a list");
                frame
            }
            other => panic!("expected hello, got {other:?}"),
        }
    }

    pub fn send_raw(&mut self, data: &[u8]) -> std::io::Result<()> {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        stdin.write_all(data)?;
        stdin.flush()
    }

    /// Write `data` to stdin within `limit`; a core that stops reading
    /// stdin fails the write instead of blocking the caller. After a
    /// timeout stdin counts as closed.
    pub fn send_within(&mut self, data: &[u8], limit: Duration) -> std::io::Result<()> {
        let stdin = self.stdin.take().expect("stdin is open");
        let (stdin, written) = write_within(stdin, data.to_vec(), limit);
        self.stdin = stdin;
        written
    }

    pub fn send(&mut self, frame: &Value) {
        let mut line = frame.to_string().into_bytes();
        line.push(b'\n');
        // The core may already have exited after a frame error.
        let _ = self.send_raw(&line);
    }

    pub fn close_stdin(&mut self) {
        self.stdin = None;
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr.lock().unwrap()).into_owned()
    }

    /// Wait for the core to exit, at most `limit`.
    pub fn wait_exit(&mut self, limit: Duration) -> Option<ExitStatus> {
        let end = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll the core") {
                return Some(status);
            }
            if Instant::now() >= end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Stop reading stdout and close the read handle, as an SDK does when
    /// its watchdog expires. Returns once the handle is closed.
    pub fn abandon_stdout(&mut self) {
        self.abandon.store(true, Ordering::SeqCst);
        if let Some(reader) = self.reader.take() {
            reader.join().expect("the stdout reader ends");
        }
        let (_, empty) = channel();
        self.lines = empty;
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The environment that confines a core's discovery to `root`.
pub fn confined_env(
    root: &Path,
    path: Option<String>,
    host_env: &[(String, String)],
) -> Vec<(String, String)> {
    let elsewhere = root.join("elsewhere").to_string_lossy().into_owned();
    let mut env: Vec<(String, String)> = discovery_roots()
        .map(|key| (key.to_owned(), elsewhere.clone()))
        .collect();
    env.push(("PATH".to_owned(), path.unwrap_or_else(|| elsewhere.clone())));
    env.extend(host_env.iter().cloned());
    env.push((hooks::SYSTEM_BIN_DIRS.to_owned(), String::new()));
    env.push((
        hooks::APPLICATIONS.to_owned(),
        root.join("Applications").to_string_lossy().into_owned(),
    ));
    env.push((
        hooks::CONFINE.to_owned(),
        root.to_string_lossy().into_owned(),
    ));
    env
}

/// Write a fake CLI scenario whose observations land at `observe`, relative to it.
pub fn write_scenario(path: &Path, scenario: &Value, observe: &str) {
    let mut scenario = scenario.clone();
    scenario["observe"] = json!(observe);
    fs::write(path, scenario.to_string()).expect("write scenario");
}

/// The executable override that runs the fake with `scenario`.
pub fn fake_override(root: &Path, provider: &str, scenario: &Value) -> Vec<String> {
    let path = root.join(format!("{provider}.scenario.json"));
    write_scenario(&path, scenario, &format!("{provider}.observations.jsonl"));
    vec![
        fake_cli().to_string_lossy().into_owned(),
        path.to_string_lossy().into_owned(),
    ]
}

/// Read a fake's observation file; a failed fake assertion is an error.
pub fn observations(path: &Path) -> Result<Vec<Value>, String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Ok(Vec::new());
    };
    let entries: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).map_err(|error| format!("{line}: {error}")))
        .collect::<Result<_, _>>()?;
    for entry in &entries {
        if let Some(failure) = entry.get("assertion_failed") {
            return Err(format!(
                "fake {} {}: {failure}",
                path.display(),
                entry["kind"]
            ));
        }
    }
    Ok(entries)
}

/// True when some process still holds the lock file at `path`. Panics when
/// that stays unclear: Windows can refuse an open for a moment.
pub fn lock_held(path: &Path) -> bool {
    let mut held = Ok(false);
    eventually(Duration::from_secs(2), || {
        held = probe_lock(path);
        held.is_ok()
    });
    held.unwrap_or_else(|error| panic!("lock file {}: {error}", path.display()))
}

fn probe_lock(path: &Path) -> std::io::Result<bool> {
    let file = match fs::OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

/// Whether the process with this ID has ended.
#[allow(dead_code)]
pub fn process_gone(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only asks whether the process exists.
        unsafe { libc::kill(pid as libc::pid_t, 0) == -1 }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        // SAFETY: the handle is closed here; a zero timeout only polls.
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return true;
            }
            let ended = WaitForSingleObject(handle, 0) == WAIT_OBJECT_0;
            CloseHandle(handle);
            ended
        }
    }
}

/// Wait until `condition` holds, at most `limit`.
pub fn eventually(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A random-enough run ID for tests.
pub fn run_id() -> String {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "run-{}-{}",
        std::process::id(),
        SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

pub type Env = HashMap<String, String>;
