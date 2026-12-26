//! Drive the fake core binary the way an SDK runner does. Nothing here waits
//! on the CI job timeout: every wait polls up to `PATIENCE` and then fails.

mod common;

use common::{errors, private_directory, registry, validator};
use fake_cli::executable::{close_stdout_reader, link_directory, spawn};
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const FAKE: &str = env!("CARGO_BIN_EXE_fake-core");
const PATIENCE: Duration = Duration::from_secs(20);
const MIB: usize = 1024 * 1024;

fn hello() -> Value {
    json!({ "type": "hello", "protocol": 1, "core_version": "0.4.0" })
}

fn poll_until(what: &str, mut ready: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < PATIENCE, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Everything a child process wrote to one of its pipes, collected on a
/// thread so a test never blocks on the pipe itself.
struct Pipe {
    data: Arc<Mutex<Vec<u8>>>,
    closed: Arc<AtomicBool>,
}

impl Pipe {
    fn collect(mut source: impl Read + Send + 'static) -> Self {
        let data = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (sink, flag) = (Arc::clone(&data), Arc::clone(&closed));
        thread::spawn(move || {
            let mut chunk = vec![0u8; 64 * 1024];
            while let Ok(count) = source.read(&mut chunk) {
                if count == 0 {
                    break;
                }
                sink.lock().unwrap().extend_from_slice(&chunk[..count]);
            }
            flag.store(true, Ordering::SeqCst);
        });
        Self { data, closed }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// The next line, LF included.
    fn line(&self) -> Vec<u8> {
        poll_until("a stdout line", || {
            self.data.lock().unwrap().contains(&b'\n') || self.is_closed()
        });
        let mut data = self.data.lock().unwrap();
        let end = data
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(data.len(), |at| at + 1);
        data.drain(..end).collect()
    }

    fn frame(&self) -> Value {
        let line = self.line();
        serde_json::from_slice(&line).unwrap_or_else(|error| panic!("{line:?}: {error}"))
    }

    /// Everything up to the end of the pipe.
    fn rest(&self) -> Vec<u8> {
        poll_until("the pipe to close", || self.is_closed());
        std::mem::take(&mut *self.data.lock().unwrap())
    }
}

/// A scenario directory holding `scenario.json`. `check` validates the
/// scenario against the schema first, as every ordinary test does.
fn scratch(scenario: &Value, check: bool) -> PathBuf {
    if check {
        let registry = registry();
        let validator = validator(&registry, "fake-core-scenario.schema.json");
        let problems = errors(&validator, scenario);
        assert!(problems.is_empty(), "{scenario}\n{}", problems.join("\n"));
    }
    scratch_text(&scenario.to_string())
}

/// A scenario directory with the scenario text exactly as given, for
/// spellings that `json!` would normalise.
fn scratch_text(text: &str) -> PathBuf {
    let directory = private_directory();
    fs::write(directory.join("scenario.json"), text).unwrap();
    directory
}

/// A running fake core, killed and removed on drop.
struct Core {
    directory: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    /// Not drained until a test looks at stdout, so a test can leave the
    /// pipe full.
    raw_stdout: Mutex<Option<ChildStdout>>,
    stdout: OnceLock<Pipe>,
    stderr: Pipe,
}

impl Core {
    fn start(scenario: Value) -> Self {
        Self::run(scratch(&scenario, true), Stdio::piped())
    }

    fn run(directory: PathBuf, stdin: Stdio) -> Self {
        let mut child = spawn(
            Command::new(FAKE)
                .arg(directory.join("scenario.json"))
                .current_dir(&directory)
                .stdin(stdin)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .unwrap();
        let stdin = child.stdin.take();
        let raw_stdout = Mutex::new(child.stdout.take());
        let stderr = Pipe::collect(child.stderr.take().unwrap());
        Self {
            directory,
            child,
            stdin,
            raw_stdout,
            stdout: OnceLock::new(),
            stderr,
        }
    }

    fn stdout(&self) -> &Pipe {
        self.stdout
            .get_or_init(|| Pipe::collect(self.raw_stdout.lock().unwrap().take().unwrap()))
    }

    /// Close the read end of stdout without ever draining it.
    fn drop_stdout(&mut self) {
        close_stdout_reader(self.raw_stdout.get_mut().unwrap().take().unwrap());
    }

    fn send(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(bytes).unwrap();
        stdin.flush().unwrap();
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn exit_code(&mut self) -> Option<i32> {
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(started.elapsed() < PATIENCE, "the fake core did not exit");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn stderr(&mut self) -> String {
        self.exit_code();
        String::from_utf8_lossy(&self.stderr.rest()).into_owned()
    }

    fn observations(&self) -> Vec<Value> {
        fs::read_to_string(self.directory.join("observations.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn create(&self, name: &str) {
        fs::write(self.directory.join(name), "").unwrap();
    }

    fn wait_for_file(&self, name: &str) {
        poll_until(name, || self.directory.join(name).exists());
    }

    fn wait_for_record(&self, event: &str) {
        poll_until(event, || !events(&self.observations(), event).is_empty());
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn events<'a>(observed: &'a [Value], event: &str) -> Vec<&'a Value> {
    observed
        .iter()
        .filter(|entry| entry["event"] == event)
        .collect()
}

fn seq(entry: &Value) -> u64 {
    entry["seq"].as_u64().unwrap()
}

/// Every byte the fake read, in order.
fn inbound(observed: &[Value]) -> Vec<u8> {
    events(observed, "read")
        .iter()
        .flat_map(|entry| {
            let hex = entry["hex"].as_str().unwrap();
            (0..hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
        })
        .collect()
}

#[test]
fn frames_raw_text_invalid_utf8_and_stderr_reach_the_runner_and_the_exit_code_is_scripted() {
    let mut core = Core::start(json!({ "steps": [
        { "emit": hello() },
        { "stdout": "no line feed" },
        { "stdout": "\n" },
        { "stdout_hex": "fffe" },
        { "stderr": "diagnostic" },
        { "exit": 7 },
        { "emit": { "type": "never" } },
    ] }));
    assert_eq!(core.stdout().frame(), hello());
    assert_eq!(core.exit_code(), Some(7));
    assert_eq!(core.stdout().rest(), b"no line feed\n\xff\xfe");
    assert_eq!(core.stderr(), "diagnostic");
    let observed = core.observations();
    let written: Vec<_> = events(&observed, "write")
        .iter()
        .map(|entry| entry["step"].clone())
        .collect();
    assert_eq!(
        written,
        [
            json!("emit"),
            json!("stdout"),
            json!("stdout"),
            json!("stdout_hex")
        ]
    );
    assert_eq!(events(&observed, "exit")[0]["code"], 7);
}

#[test]
fn a_frame_over_the_sdk_inbound_cap_arrives_whole_with_its_line_feed() {
    // 32 MiB is the SDK's cap; one stdout step stops at 16 MiB, so the line
    // is built from several steps.
    let half = json!({ "stdout": "a", "repeat": 16 * MIB });
    let mut core = Core::start(json!({ "steps": [
        half, half, { "stdout": "aa" }, { "stdout": "\n" }, { "emit": hello() },
    ] }));
    let line = core.stdout().line();
    assert_eq!(line.len(), 32 * MIB + 3);
    assert!(line[..line.len() - 1].iter().all(|&byte| byte == b'a'));
    assert_eq!(line.last(), Some(&b'\n'));
    assert_eq!(core.stdout().frame(), hello());
    assert_eq!(core.exit_code(), Some(0));
}

#[test]
fn a_scenario_without_an_exit_step_ends_with_code_zero() {
    let mut core = Core::start(json!({ "steps": [{ "emit": hello() }] }));
    assert_eq!(core.exit_code(), Some(0));
}

#[test]
fn the_checkpoint_reports_input_that_arrived_before_the_fake_wrote() {
    let mut core = Core::start(json!({ "steps": [
        { "wait_for_file": "go" },
        { "emit": hello() },
        { "read_stdin": {} },
    ] }));
    // The SDK writes before it has seen anything. Nothing reads stdin yet, so
    // the bytes are in the pipe when the fake takes its checkpoint.
    core.send(b"early\n");
    core.create("go");
    assert_eq!(core.stdout().frame(), hello());
    core.send(b"late\n");
    core.close_stdin();
    assert_eq!(core.exit_code(), Some(0));
    let observed = core.observations();
    assert_eq!(events(&observed, "checkpoint")[0]["pending"], 6);
    assert_eq!(inbound(&observed), b"early\nlate\n");
    assert_eq!(events(&observed, "eof").len(), 1);
}

#[test]
fn an_sdk_that_waits_for_hello_leaves_an_empty_checkpoint_and_reads_only_after_the_write() {
    let mut core = Core::start(json!({ "steps": [{ "emit": hello() }, { "read_stdin": {} }] }));
    assert_eq!(core.stdout().frame(), hello());
    core.send(b"request\n");
    core.close_stdin();
    assert_eq!(core.exit_code(), Some(0));
    let observed = core.observations();
    let checkpoint = events(&observed, "checkpoint")[0];
    let write = events(&observed, "write")[0];
    assert_eq!(checkpoint["pending"], 0);
    assert!(seq(checkpoint) < seq(write));
    let reads = events(&observed, "read");
    assert!(reads.iter().all(|read| seq(read) > seq(write)));
    assert_eq!(inbound(&observed), b"request\n");
}

#[test]
fn every_inbound_byte_is_recorded_including_invalid_utf8_and_a_missing_line_feed() {
    let mut core = Core::start(json!({ "steps": [{ "emit": hello() }, { "read_stdin": {} }] }));
    core.stdout().frame();
    core.send(&[0xff, 0x00, b'a']);
    core.close_stdin();
    assert_eq!(core.exit_code(), Some(0));
    assert_eq!(inbound(&core.observations()), [0xff, 0x00, b'a']);
}

#[test]
fn a_read_in_flight_at_exit_is_logged_before_the_terminal_record() {
    // Whatever the reader took from the pipe is on record, and the rest is
    // still in the pipe: together they are everything that was sent.
    for _ in 0..25 {
        let mut core = Core::start(json!({ "steps": [
            { "emit": hello() },
            { "wait_for_file": "go" },
        ] }));
        core.stdout().frame();
        for _ in 0..4 {
            core.send(&[7u8; 1024]);
        }
        core.create("go");
        assert_eq!(core.exit_code(), Some(0));
        let observed = core.observations();
        let exit = events(&observed, "exit")[0];
        assert!(observed.iter().all(|entry| seq(entry) <= seq(exit)));
        assert_eq!(
            inbound(&observed).len() as u64 + exit["unread"].as_u64().unwrap(),
            4096
        );
    }
}

#[test]
fn a_fake_that_does_not_read_leaves_the_input_unread() {
    let mut core = Core::start(json!({ "stdin": "on_demand", "steps": [
        { "emit": hello() },
        { "wait_for_file": "release" },
    ] }));
    core.stdout().frame();
    core.send(b"{\"type\":\"run\"}\n");
    core.create("release");
    assert_eq!(core.exit_code(), Some(0));
    let observed = core.observations();
    assert!(events(&observed, "read").is_empty(), "{observed:?}");
    assert_eq!(events(&observed, "exit")[0]["unread"], 15);
}

#[test]
fn a_partial_read_leaves_the_rest_in_the_pipe_and_signals_readiness_after_the_prefix() {
    // Written as 5.0: JSON Schema counts it as the integer 5.
    let mut core = Core::start(json!({ "stdin": "on_demand", "steps": [
        { "emit": hello() },
        { "read_stdin": { "bytes": 5.0 } },
        { "touch": "ready" },
        { "wait_for_file": "release" },
        { "read_stdin": {} },
    ] }));
    core.stdout().frame();
    core.send(b"0123456789\nabcdef\n");
    core.wait_for_file("ready");
    let observed = core.observations();
    assert_eq!(inbound(&observed), b"01234");
    let prefix = events(&observed, "prefix_read")[0];
    assert_eq!(
        (prefix["bytes"].as_u64(), prefix["pending"].as_u64()),
        (Some(5), Some(13))
    );
    core.create("release");
    core.close_stdin();
    assert_eq!(core.exit_code(), Some(0));
    assert_eq!(inbound(&core.observations()), b"0123456789\nabcdef\n");
}

#[test]
fn a_blocked_writer_stays_blocked_during_the_prefix_pause_and_finishes_after_release() {
    let mut core = Core::start(json!({ "stdin": "on_demand", "steps": [
        { "emit": hello() },
        { "read_stdin": { "bytes": 5 } },
        { "touch": "ready" },
        { "wait_for_file": "release", "timeout_ms": (2 * PATIENCE).as_millis() },
        { "read_stdin": {} },
    ] }));
    core.stdout().frame();
    let payload: Vec<u8> = (0..MIB).map(|at| (at % 251) as u8).collect();
    let written = Arc::new(AtomicUsize::new(0));
    let (progress, bytes, mut stdin) = (
        Arc::clone(&written),
        payload.clone(),
        core.stdin.take().unwrap(),
    );
    let writer = thread::spawn(move || {
        for chunk in bytes.chunks(4096) {
            stdin.write_all(chunk).unwrap();
            progress.fetch_add(chunk.len(), Ordering::SeqCst);
        }
        // Dropping stdin ends the input.
    });
    core.wait_for_file("ready");
    // A pipe holds far less than 1 MiB, so a reader that took more than the
    // prefix could not leave the writer blocked this long.
    assert!(written.load(Ordering::SeqCst) < payload.len());
    assert_eq!(inbound(&core.observations()), payload[..5]);
    core.create("release");
    // If the fake never reads on, kill it so the blocked writer fails and
    // can be joined, then report the hang.
    let started = Instant::now();
    while !writer.is_finished() && started.elapsed() < PATIENCE {
        thread::sleep(Duration::from_millis(5));
    }
    let finished = writer.is_finished();
    if !finished {
        let _ = core.child.kill();
    }
    let outcome = writer.join();
    assert!(finished, "the writer stayed blocked after the release");
    outcome.unwrap();
    assert_eq!(core.exit_code(), Some(0));
    assert_eq!(inbound(&core.observations()), payload);
}

#[test]
fn a_finite_read_needs_on_demand_and_a_short_end_of_input_fails() {
    let mut core = Core::start(json!({ "steps": [
        { "emit": hello() }, { "read_stdin": { "bytes": 3 } }, { "touch": "ready" },
    ] }));
    assert_eq!(core.exit_code(), Some(99));
    assert!(core.stderr().contains("on_demand"));
    assert!(!core.directory.join("ready").exists());

    let mut core = Core::start(json!({ "stdin": "on_demand", "steps": [
        { "emit": hello() }, { "read_stdin": { "bytes": 10 } }, { "touch": "ready" },
    ] }));
    core.stdout().frame();
    core.send(b"abc");
    core.close_stdin();
    assert_eq!(core.exit_code(), Some(99));
    assert!(core.stderr().contains("stdin ended before 10 bytes"));
    assert!(!core.directory.join("ready").exists());
    assert_eq!(inbound(&core.observations()), b"abc");
}

#[test]
fn numbers_are_read_as_integers_and_out_of_range_values_fail_the_step() {
    let mut core = Core::start(json!({ "steps": [
        { "flood": { "frame": { "type": "event" }, "bytes": 65536.0 } },
        { "sleep_ms": 1.0 },
        { "exit": 3.0 },
    ] }));
    // Start draining first: the flood blocks while nobody reads stdout.
    core.stdout();
    assert_eq!(core.exit_code(), Some(3));
    let observed = core.observations();
    assert!(
        events(&observed, "flood_done")[0]["bytes"]
            .as_u64()
            .unwrap()
            >= 65536
    );
    assert!(core.stdout().rest().len() >= 65536);

    let invalid = [
        json!({ "exit": 4_294_967_296u64 }),
        json!({ "exit": 1.5 }),
        json!({ "sleep_ms": -1 }),
        json!({ "flood": { "frame": {}, "bytes": 1_099_511_627_776u64 } }),
        json!({ "flood": { "frame": {} } }),
        json!({ "spawn": { "hold_ms": 700_000 } }),
    ];
    for step in invalid {
        let directory = scratch(&json!({ "steps": [step] }), false);
        let mut core = Core::run(directory, Stdio::piped());
        assert_eq!(core.exit_code(), Some(99), "{step}");
    }
}

#[test]
fn a_flood_blocks_until_stdout_is_drained_and_then_reports_its_size() {
    let flood = 2 * MIB;
    let mut core = Core::start(json!({ "steps": [
        { "flood": { "frame": { "type": "event", "text": "x" }, "bytes": flood } },
    ] }));
    core.wait_for_record("write");
    // A pipe cannot hold 2 MiB, so the step is still writing.
    assert!(events(&core.observations(), "flood_done").is_empty());
    poll_until("the flood", || {
        core.stdout().data.lock().unwrap().len() >= flood
    });
    assert_eq!(core.exit_code(), Some(0));
    let drained = core.stdout().rest();
    assert!(drained.ends_with(b"\n"));
    let observed = core.observations();
    assert_eq!(
        events(&observed, "flood_done")[0]["bytes"]
            .as_u64()
            .unwrap(),
        drained.len() as u64
    );
}

#[test]
fn a_flood_stops_when_the_reader_goes_away() {
    let mut core = Core::start(json!({ "steps": [
        { "flood": { "frame": { "type": "event" }, "bytes": 1024 * MIB } },
    ] }));
    core.drop_stdout();
    assert_eq!(core.exit_code(), Some(0));
    assert_eq!(events(&core.observations(), "flood_stopped").len(), 1);
}

#[test]
fn stdout_closes_once_however_often_it_is_closed_and_later_output_goes_nowhere() {
    let mut core = Core::start(json!({ "steps": [
        { "emit": hello() },
        { "close_stdout": true },
        { "close_stdout": true },
        { "touch": "marker" },
        { "emit": { "type": "after the close" } },
        { "touch": "closed" },
        { "wait_for_file": "release" },
    ] }));
    assert_eq!(core.stdout().frame(), hello());
    assert!(core.stdout().rest().is_empty());
    core.wait_for_file("closed");
    assert!(core.child.try_wait().unwrap().is_none());
    // The marker took the place a closed descriptor would have freed; output
    // written after the close must not have landed in it.
    assert_eq!(
        fs::metadata(core.directory.join("marker")).unwrap().len(),
        0
    );
    core.create("release");
    assert_eq!(core.exit_code(), Some(0));
    assert_eq!(events(&core.observations(), "closed_stdout").len(), 2);
}

#[test]
fn closing_stdin_after_a_read_breaks_the_pipe_while_the_core_is_alive() {
    let mut core = Core::start(json!({ "stdin": "on_demand", "steps": [
        { "read_stdin": { "bytes": 1 } },
        { "close_stdin": true },
        { "wait_for_file": "release" },
    ] }));
    core.send(b"x");
    core.wait_for_record("closed_stdin");
    assert!(core.child.try_wait().unwrap().is_none());
    let write = core.stdin.as_mut().unwrap().write_all(b"y");
    assert_eq!(write.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
    core.create("release");
    assert_eq!(core.exit_code(), Some(0));
}

#[test]
fn a_child_keeps_stdout_open_after_the_core_exited_until_it_is_released() {
    let mut core = Core::start(json!({ "steps": [
        { "emit": hello() },
        { "spawn": { "hold_ms": 60000, "ready": "holder.ready", "release": "holder.release",
                     "acknowledge": true, "done": "holder.done" } },
        { "exit": 3 },
    ] }));
    assert_eq!(core.stdout().frame(), hello());
    core.wait_for_file("holder.ready");
    assert_eq!(core.exit_code(), Some(3));
    assert!(!core.stdout().is_closed(), "stdout closed with the core");
    let observed = core.observations();
    let child = events(&observed, "spawned")[0]["child_pid"]
        .as_u64()
        .unwrap();
    assert_ne!(child, u64::from(core.child.id()));
    // The holder acknowledges over the stdout it inherited, which proves the
    // pipe was still open after the core was gone; EOF follows the ack.
    core.create("holder.release");
    assert_eq!(core.stdout().rest(), b"holder released\n");
    // Then it closes what it inherited and says so with its done file.
    core.wait_for_file("holder.done");
}

#[test]
fn scenario_paths_cannot_leave_their_directory() {
    let outside = std::env::temp_dir().join(format!("fake-core-escape-{}", std::process::id()));
    let mut core = Core::start(json!({ "steps": [{ "touch": "../fake-core-escape" }] }));
    assert_eq!(core.exit_code(), Some(99));
    let observed = core.observations();
    assert!(
        events(&observed, "assertion_failed")[0]["message"]
            .as_str()
            .unwrap()
            .contains("inside the scenario directory")
    );
    assert!(!core.directory.join("../fake-core-escape").exists());

    let absolute = outside.to_string_lossy().into_owned();
    let mut core = Core::start(json!({ "steps": [{ "touch": absolute }] }));
    assert_eq!(core.exit_code(), Some(99));
    assert!(!outside.exists());

    // The observations file cannot be placed there, so the fake refuses to start.
    let mut core = Core::start(json!({ "observe": "../elsewhere.jsonl", "steps": [] }));
    assert_eq!(core.exit_code(), Some(2));
    assert!(!core.directory.join("../elsewhere.jsonl").exists());
}

#[cfg(windows)]
#[test]
fn directory_junction_accepts_mixed_separators_and_shell_characters() {
    let root = private_directory();
    let target = root.join("mixed path/target & %SystemRoot%");
    let link = root.join("junction & %SystemRoot%");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("marker"), b"junction target").unwrap();

    link_directory(&link, &target);

    assert_eq!(fs::read(link.join("marker")).unwrap(), b"junction target");
    fs::remove_dir(&link).unwrap();
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn links_cannot_carry_a_scenario_out_of_its_directory() {
    let outside = private_directory();
    // A refused step fails the run (99); a refused observations file stops the start (2).
    for (steps, observe, code) in [
        (
            json!([{ "touch": "link/planted" }]),
            "observations.jsonl",
            99,
        ),
        (json!([{ "touch": "link" }]), "observations.jsonl", 99),
        (json!([]), "link/observations.jsonl", 2),
    ] {
        let directory = scratch(&json!({ "observe": observe, "steps": steps }), true);
        link_directory(&directory.join("link"), &outside);
        let mut core = Core::run(directory, Stdio::piped());
        assert_eq!(core.exit_code(), Some(code), "{steps} {observe}");
        assert!(core.stderr().contains("inside the scenario directory"));
        assert_eq!(
            fs::read_dir(&outside).unwrap().count(),
            0,
            "{steps} {observe}"
        );
    }
    fs::remove_dir_all(outside).unwrap();
}

#[cfg(unix)]
#[test]
fn a_linked_file_cannot_be_written_through() {
    let outside = private_directory();
    let target = outside.join("victim");
    fs::write(&target, "keep").unwrap();
    let directory = scratch(&json!({ "steps": [{ "touch": "alias" }] }), true);
    std::os::unix::fs::symlink(&target, directory.join("alias")).unwrap();
    let mut core = Core::run(directory, Stdio::piped());
    assert_eq!(core.exit_code(), Some(99));
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    fs::remove_dir_all(outside).unwrap();
}

#[test]
fn an_unwritable_observation_file_fails_the_run_instead_of_vanishing() {
    let directory = scratch(
        &json!({ "observe": "obs", "steps": [{ "emit": hello() }] }),
        true,
    );
    // A directory cannot be opened for appending.
    fs::create_dir(directory.join("obs")).unwrap();
    let mut core = Core::run(directory, Stdio::piped());
    assert_eq!(core.exit_code(), Some(99));
    assert!(core.stderr().contains("cannot write observations"));
}

#[cfg(unix)]
#[test]
fn a_stdin_read_error_fails_the_run_instead_of_looking_like_the_end_of_input() {
    // The step waits for the end of stdin, so the reader has certainly read.
    let steps = json!({ "steps": [{ "emit": hello() }, { "read_stdin": {} }] });
    let directory = scratch(&steps, true);
    // A directory is no pipe: macOS fails at the read (EISDIR), Linux already
    // when the checkpoint inspects it. Either way the run must fail loudly.
    let stdin = Stdio::from(fs::File::open(&directory).unwrap());
    let mut core = Core::run(directory, stdin);
    assert_eq!(core.exit_code(), Some(99));
    assert!(core.stderr().contains(" stdin: "));
}

/// A console stdin, where a read waits for Enter, neither blocks an
/// output-only run nor lets a read step wait: the read fails at once.
/// The test needs a console of its own, so it reruns itself in a child
/// process that gets a new one without a window.
#[cfg(windows)]
#[test]
fn a_console_stdin_is_never_read() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    const CHILD: &str = "FAKE_CORE_CONSOLE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut child = spawn(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "a_console_stdin_is_never_read", "--nocapture"])
                .env(CHILD, "1")
                .creation_flags(CREATE_NO_WINDOW),
        )
        .unwrap();
        // The child bounds each of its own waits by PATIENCE; this bounds
        // the child as a whole.
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > 3 * PATIENCE {
                let _ = child.kill();
                panic!("the console check did not finish");
            }
            thread::sleep(Duration::from_millis(20));
        };
        assert!(status.success(), "the console check failed");
        return;
    }
    let console = || {
        let input = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONIN$")
            .unwrap();
        Stdio::from(input)
    };
    unsupported_stdin_is_never_read(console);
}

/// A socket stdin cannot be waited on either, and is never duplicated, which
/// some Winsock providers refuse.
#[cfg(windows)]
#[test]
fn a_socket_stdin_is_never_read() {
    use std::os::windows::io::{AsRawSocket, BorrowedHandle};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    // Both ends stay with Winsock, which closes them with closesocket. The
    // fake gets a handle duplicate, as std makes for any inherited stdin,
    // so it never sees an end.
    let sockets = Mutex::new(Vec::new());
    unsupported_stdin_is_never_read(|| {
        // The connection waits in the backlog, so accept returns at once.
        let socket = std::net::TcpStream::connect(address).unwrap();
        // SAFETY: the socket stays open in `sockets` while the handle is used.
        let handle = unsafe { BorrowedHandle::borrow_raw(socket.as_raw_socket() as _) };
        let stdin = Stdio::from(handle.try_clone_to_owned().unwrap());
        let mut sockets = sockets.lock().unwrap();
        sockets.push(listener.accept().unwrap().0);
        sockets.push(socket);
        stdin
    });
}

/// With stdin from `stdin`, an output-only run ends normally once the reader
/// has decided against reading, and a read step fails at once. The run may
/// end only after that decision, so shutdown never races ahead of it.
#[cfg(windows)]
fn unsupported_stdin_is_never_read(stdin: impl Fn() -> Stdio) {
    let output_only = json!({ "steps": [{ "emit": hello() }, { "wait_for_file": "go" }] });
    let mut core = Core::run(scratch(&output_only, true), stdin());
    assert_eq!(core.stdout().frame(), hello());
    core.wait_for_record("stdin_unsupported");
    core.create("go");
    assert_eq!(core.exit_code(), Some(0));
    let reads = json!({ "steps": [{ "emit": hello() }, { "read_stdin": {} }] });
    let mut core = Core::run(scratch(&reads, true), stdin());
    assert_eq!(core.exit_code(), Some(99));
    assert!(core.stderr().contains("read_stdin needs a pipe"));
}

#[test]
fn the_sidecar_scenario_serves_a_launcher_that_passes_no_arguments() {
    let directory = private_directory();
    let binary = directory.join(Path::new(FAKE).file_name().unwrap());
    fake_cli::executable::copy(Path::new(FAKE), &binary).unwrap();
    let mut sidecar = binary.file_name().unwrap().to_os_string();
    sidecar.push(".scenario.json");
    fs::write(
        binary.with_file_name(sidecar),
        json!({ "steps": [{ "emit": hello() }] }).to_string(),
    )
    .unwrap();
    // An output-only scenario needs no stdin pipe, so the null device must do.
    let mut child = spawn(
        Command::new(&binary)
            .current_dir(&directory)
            .stdin(Stdio::null())
            .stdout(Stdio::piped()),
    )
    .unwrap();
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert_eq!(stdout, format!("{}\n", hello()));
    assert!(child.wait().unwrap().success());
    let observations = fs::read_to_string(directory.join("observations.jsonl")).unwrap();
    let checkpoint: Value = serde_json::from_str(observations.lines().next().unwrap()).unwrap();
    assert_eq!(checkpoint["event"], "checkpoint");
    assert_eq!(checkpoint["pending"], Value::Null);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn a_write_between_the_checkpoint_and_hello_shows_in_the_first_output_record() {
    // `read_stdin` with 0 bytes takes the checkpoint and leaves the reader
    // parked, so the window between checkpoint and hello is open on demand.
    let mut core = Core::start(json!({ "stdin": "on_demand", "steps": [
        { "read_stdin": { "bytes": 0 } },
        { "wait_for_file": "go" },
        { "emit": hello() },
    ] }));
    core.wait_for_record("checkpoint");
    core.send(b"early");
    core.create("go");
    assert_eq!(core.stdout().frame(), hello());
    assert_eq!(core.exit_code(), Some(0));
    let observed = core.observations();
    // The checkpoint could not see the bytes; the output record does.
    assert_eq!(events(&observed, "checkpoint")[0]["pending"], 0);
    assert_eq!(events(&observed, "first_output")[0]["pending"], 5);
    assert!(seq(events(&observed, "write")[0]) < seq(events(&observed, "first_output")[0]));
}

#[test]
fn a_reply_after_hello_leaves_the_first_output_record_empty() {
    let mut core = Core::start(json!({ "stdin": "on_demand", "steps": [
        { "emit": hello() },
        { "wait_for_file": "go" },
    ] }));
    assert_eq!(core.stdout().frame(), hello());
    core.wait_for_record("first_output");
    core.send(b"reply");
    core.create("go");
    assert_eq!(core.exit_code(), Some(0));
    assert_eq!(
        events(&core.observations(), "first_output")[0]["pending"],
        0
    );
}

#[test]
fn control_numbers_that_a_float_cannot_hold_exactly_fail_while_payload_numbers_pass() {
    // json! would write these as rounded floats, so the text is raw.
    let refused = [
        // Written with a plain .0, but at the point where floats skip integers.
        r#"{"steps":[{"sleep_ms":9007199254740993.0}]}"#,
        r#"{"steps":[{"emit":{"t":{"$repeat":"a","count":9007199254740993.0}}}]}"#,
    ];
    for text in refused {
        let mut core = Core::run(scratch_text(text), Stdio::piped());
        assert_eq!(core.exit_code(), Some(99), "{text}");
    }
    // Control fields take 3.0 and 2.0; the payload keeps its exponent and fraction.
    let accepted =
        r#"{"steps":[{"emit":{"t":{"$repeat":"a","count":3.0},"x":12.5,"v":1e2}},{"exit":2.0}]}"#;
    let mut core = Core::run(scratch_text(accepted), Stdio::piped());
    assert_eq!(core.exit_code(), Some(2));
    let frame = core.stdout().frame();
    assert_eq!(
        (
            frame["t"].as_str(),
            frame["x"].as_f64(),
            frame["v"].as_f64()
        ),
        (Some("aaa"), Some(12.5), Some(100.0))
    );
}

#[test]
fn first_output_needs_a_successful_nonempty_flush() {
    // An empty write puts nothing on the pipe.
    let mut core = Core::start(json!({ "steps": [{ "stdout": "" }, { "emit": hello() }] }));
    assert_eq!(core.stdout().frame(), hello());
    assert_eq!(core.exit_code(), Some(0));
    let observed = core.observations();
    let first = events(&observed, "first_output");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["step"], "emit");
    assert_eq!(first[0]["bytes"], hello().to_string().len() + 1);

    // A reader that is gone: nothing was delivered, so nothing is claimed.
    // The flood starts only after the reader is gone, so no block can slip
    // into the pipe buffer first.
    let mut core = Core::start(json!({ "steps": [
        { "wait_for_file": "release" },
        { "flood": { "frame": { "type": "event" }, "bytes": 1024 * MIB } },
    ] }));
    core.drop_stdout();
    core.create("release");
    assert_eq!(core.exit_code(), Some(0));
    assert!(events(&core.observations(), "first_output").is_empty());
}

#[test]
fn a_late_reply_to_a_closed_pipe_records_its_error_kind() {
    let mut core = Core::start(json!({ "steps": [
        { "wait_for_file": "release" },
        { "emit": hello() },
    ] }));
    core.drop_stdout();
    core.create("release");
    assert_eq!(core.exit_code(), Some(0));
    let observed = core.observations();
    let failed = events(&observed, "write_failed");
    assert_eq!(failed.len(), 1, "{observed:?}");
    assert_eq!(
        (failed[0]["step"].as_str(), failed[0]["error_kind"].as_str()),
        (Some("emit"), Some("BrokenPipe"))
    );
    assert!(events(&observed, "first_output").is_empty());
}

#[test]
fn reading_lines_stops_right_after_the_last_line_feed() {
    let mut core = Core::start(json!({ "stdin": "on_demand", "steps": [
        { "emit": hello() },
        { "read_stdin": { "lines": 2 } },
        { "touch": "done" },
        { "wait_for_file": "release" },
    ] }));
    core.stdout().frame();
    core.send(b"ab\ncd\nef\n");
    core.wait_for_file("done");
    assert_eq!(inbound(&core.observations()), b"ab\ncd\n");
    core.create("release");
    assert_eq!(core.exit_code(), Some(0));
    assert_eq!(events(&core.observations(), "exit")[0]["unread"], 3);
}

#[test]
fn line_observations_are_batched_instead_of_rewriting_per_byte() {
    for size in [1024, 4096, 65536] {
        let directory = scratch(
            &json!({"stdin":"on_demand", "steps":[
                {"read_stdin":{"lines":1}},
            ]}),
            true,
        );
        let mut payload = vec![b'x'; size - 1];
        payload.push(b'\n');
        let path = directory.join("input");
        fs::write(&path, &payload).unwrap();
        let started = Instant::now();
        let mut core = Core::run(directory, Stdio::from(fs::File::open(path).unwrap()));
        assert_eq!(core.exit_code(), Some(0), "{}", core.stderr());
        let observed = core.observations();
        assert_eq!(inbound(&observed), payload);
        // A file has all bytes ready, so only the chunk cap may split this line.
        assert_eq!(events(&observed, "read").len(), size.div_ceil(8192));
        eprintln!("line input {size} bytes: {:?}", started.elapsed());
    }
}

#[test]
fn a_lines_read_fails_when_stdin_ends_first() {
    let mut core = Core::start(json!({ "stdin": "on_demand", "steps": [
        { "emit": hello() },
        { "read_stdin": { "lines": 2 } },
    ] }));
    core.stdout().frame();
    core.send(b"ab\n");
    core.close_stdin();
    assert_eq!(core.exit_code(), Some(99));
}

#[test]
fn a_holder_that_times_out_ends_with_eof_and_no_output() {
    let mut core = Core::start(json!({ "steps": [
        { "spawn": { "hold_ms": 300, "ready": "holder.ready", "release": "holder.release",
                     "acknowledge": true } },
        { "exit": 0 },
    ] }));
    assert_eq!(core.exit_code(), Some(0));
    // Nobody releases it, so the deadline ends the holder; a timeout is not a release.
    assert!(core.stdout().rest().is_empty());
}

#[test]
fn check_frame_validates_the_first_line_read_against_the_message_schema() {
    let verdict = |request: &[u8]| {
        let mut core = Core::start(json!({ "stdin": "on_demand", "steps": [
            { "read_stdin": { "lines": 1 } },
            { "check_frame": true },
        ] }));
        core.send(request);
        assert_eq!(core.exit_code(), Some(0));
        events(&core.observations(), "frame_checked")[0].clone()
    };
    let valid =
        verdict(b"{\"type\":\"list_providers\",\"include_usage\":true,\"deadline_seconds\":15}\n");
    assert_eq!(valid["valid"], json!(true), "{valid}");
    // Zero is outside the deadline's range, so the schema itself rejects it.
    let invalid =
        verdict(b"{\"type\":\"list_providers\",\"include_usage\":true,\"deadline_seconds\":0}\n");
    assert_eq!(invalid["valid"], json!(false), "{invalid}");
    let garbled = verdict(b"\xff\n");
    assert_eq!(garbled["valid"], json!(false), "{garbled}");

    let mut core = Core::start(json!({ "steps": [{ "check_frame": true }] }));
    assert_eq!(core.exit_code(), Some(99), "no line was read");
}
