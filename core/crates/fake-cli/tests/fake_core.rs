//! Drive the fake core binary the way an SDK runner does.

mod common;

use common::{errors, private_directory, registry, validator};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

const FAKE: &str = env!("CARGO_BIN_EXE_fake-core");
const PATIENCE: Duration = Duration::from_secs(10);

fn hello() -> Value {
    json!({ "type": "hello", "protocol": 1, "core_version": "0.4.0" })
}

/// A running fake core with its scenario directory, killed and removed on drop.
struct Core {
    directory: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
}

impl Core {
    /// Write the scenario, after the schema accepted it, and start the fake.
    fn start(scenario: Value) -> Self {
        let registry = registry();
        let problems = errors(
            &validator(&registry, "fake-core-scenario.schema.json"),
            &scenario,
        );
        assert!(problems.is_empty(), "{scenario}\n{}", problems.join("\n"));
        let directory = private_directory();
        let path = directory.join("scenario.json");
        fs::write(&path, scenario.to_string()).unwrap();
        let mut child = Command::new(FAKE)
            .arg(&path)
            .current_dir(&directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().map(BufReader::new);
        Self {
            directory,
            child,
            stdin,
            stdout,
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(bytes).unwrap();
        stdin.flush().unwrap();
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// The next stdout line as JSON.
    fn frame(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.as_mut().unwrap().read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|error| panic!("{line:?}: {error}"))
    }

    fn rest_of_stdout(&mut self) -> Vec<u8> {
        let mut bytes = Vec::new();
        self.stdout
            .as_mut()
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    }

    fn exit_code(&mut self) -> Option<i32> {
        self.child.wait().unwrap().code()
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
        let started = Instant::now();
        while !self.directory.join(name).exists() {
            assert!(started.elapsed() < PATIENCE, "{name} did not appear");
            std::thread::sleep(Duration::from_millis(10));
        }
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
fn frames_raw_text_and_invalid_utf8_reach_stdout_and_the_exit_code_is_scripted() {
    let mut core = Core::start(json!({ "steps": [
        { "emit": hello() },
        { "stdout": "no line feed" },
        { "stdout": "\n" },
        { "stdout_hex": "fffe" },
        { "stderr": "diagnostic" },
        { "exit": 7 },
        { "emit": { "type": "never" } },
    ] }));
    assert_eq!(core.frame(), hello());
    let rest = core.rest_of_stdout();
    assert_eq!(rest, b"no line feed\n\xff\xfe");
    assert_eq!(core.exit_code(), Some(7));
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
fn a_scenario_without_an_exit_step_ends_with_code_zero() {
    let mut core = Core::start(json!({ "steps": [{ "emit": hello() }] }));
    assert_eq!(core.exit_code(), Some(0));
}

#[test]
fn a_delayed_hello_arrives_after_the_delay_and_early_input_is_recorded_before_it() {
    let mut core = Core::start(json!({ "steps": [
        { "sleep_ms": 400 },
        { "emit": hello() },
        { "read_stdin": {} },
    ] }));
    let started = Instant::now();
    core.send(b"early\n");
    assert_eq!(core.frame(), hello());
    assert!(started.elapsed() >= Duration::from_millis(350));
    core.send(b"late\n");
    core.close_stdin();
    assert_eq!(core.exit_code(), Some(0));
    let observed = core.observations();
    // One sequence orders the fake's writes and reads: input that arrived
    // during the delay precedes the write, input after hello follows it.
    let seq = |entry: &Value| entry["seq"].as_u64().unwrap();
    let write = events(&observed, "write")[0];
    let reads = events(&observed, "read");
    assert_eq!(reads[0]["hex"], "6561726c790a");
    assert!(seq(reads[0]) < seq(write));
    assert!(seq(reads.last().unwrap()) > seq(write));
    assert_eq!(inbound(&observed), b"early\nlate\n");
    assert_eq!(events(&observed, "eof").len(), 1);
}

#[test]
fn every_inbound_byte_is_recorded_including_invalid_utf8_and_a_missing_line_feed() {
    let mut core = Core::start(json!({ "steps": [{ "emit": hello() }, { "read_stdin": {} }] }));
    core.frame();
    core.send(&[0xff, 0x00, b'a']);
    core.close_stdin();
    assert_eq!(core.exit_code(), Some(0));
    assert_eq!(inbound(&core.observations()), [0xff, 0x00, b'a']);
}

#[test]
fn a_fake_that_does_not_read_leaves_the_input_unread() {
    let mut core = Core::start(json!({ "stdin": "on_demand", "steps": [
        { "emit": hello() },
        { "sleep_ms": 600 },
    ] }));
    core.frame();
    core.send(b"{\"type\":\"run\"}\n");
    assert_eq!(core.exit_code(), Some(0));
    let observed = core.observations();
    assert!(events(&observed, "read").is_empty(), "{observed:?}");
    assert!(events(&observed, "eof").is_empty());
}

#[test]
fn a_partial_read_stops_at_the_prefix_until_released_and_then_drains_to_eof() {
    let mut core = Core::start(json!({ "stdin": "on_demand", "steps": [
        { "emit": hello() },
        { "read_stdin": { "bytes": 5 } },
        { "touch": "ready" },
        { "wait_for_file": "release" },
        { "read_stdin": {} },
    ] }));
    core.frame();
    core.send(b"0123456789\nabcdef\n");
    core.wait_for_file("ready");
    // The prefix is on record when the fake signals readiness, and nothing
    // beyond it was taken from the pipe while the fake waited.
    assert_eq!(inbound(&core.observations()), b"01234");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(inbound(&core.observations()), b"01234");
    core.create("release");
    core.close_stdin();
    assert_eq!(core.exit_code(), Some(0));
    assert_eq!(inbound(&core.observations()), b"0123456789\nabcdef\n");
}

#[test]
fn a_flood_blocks_until_stdout_is_drained_and_then_reports_its_size() {
    let flood = 2 * 1024 * 1024;
    let mut core = Core::start(json!({ "steps": [
        { "flood": { "frame": { "type": "event", "text": "x" }, "bytes": flood } },
    ] }));
    std::thread::sleep(Duration::from_millis(300));
    let observed = core.observations();
    assert!(events(&observed, "flood_done").is_empty());
    assert_eq!(events(&observed, "write")[0]["step"], "flood");
    let drained = core.rest_of_stdout();
    assert!(drained.len() >= flood);
    assert!(drained.ends_with(b"\n"));
    assert_eq!(core.exit_code(), Some(0));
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
        { "flood": { "frame": { "type": "event" }, "bytes": 1024 * 1024 * 1024 } },
    ] }));
    core.stdout = None;
    assert_eq!(core.exit_code(), Some(0));
    assert_eq!(events(&core.observations(), "flood_stopped").len(), 1);
}

#[test]
fn stdout_closes_while_the_process_stays_alive() {
    let mut core = Core::start(json!({ "steps": [
        { "emit": hello() },
        { "close_stdout": true },
        { "touch": "closed" },
        { "wait_for_file": "release" },
    ] }));
    assert_eq!(core.frame(), hello());
    assert_eq!(core.rest_of_stdout(), b"");
    core.wait_for_file("closed");
    assert!(core.child.try_wait().unwrap().is_none());
    core.create("release");
    assert_eq!(core.exit_code(), Some(0));
}

#[test]
fn a_child_keeps_stdout_open_after_the_core_exited() {
    let mut core = Core::start(json!({ "steps": [
        { "emit": hello() },
        { "spawn": { "hold_ms": 1500 } },
        { "exit": 3 },
    ] }));
    assert_eq!(core.frame(), hello());
    assert_eq!(core.exit_code(), Some(3));
    let exited = Instant::now();
    assert_eq!(core.rest_of_stdout(), b"");
    assert!(
        exited.elapsed() >= Duration::from_millis(700),
        "stdout closed with the core instead of with its child"
    );
    let observed = core.observations();
    let child = events(&observed, "spawned")[0]["child_pid"]
        .as_u64()
        .unwrap();
    assert_ne!(child, u64::from(core.child.id()));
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

    let mut core = Core::start(json!({ "observe": "../elsewhere.jsonl", "steps": [] }));
    assert_eq!(core.exit_code(), Some(2));
    assert!(!core.directory.join("../elsewhere.jsonl").exists());
}

#[test]
fn the_sidecar_scenario_serves_a_launcher_that_passes_no_arguments() {
    let directory = private_directory();
    let binary = directory.join(Path::new(FAKE).file_name().unwrap());
    fs::copy(FAKE, &binary).unwrap();
    let mut sidecar = binary.file_name().unwrap().to_os_string();
    sidecar.push(".scenario.json");
    fs::write(
        binary.with_file_name(sidecar),
        json!({ "steps": [{ "emit": hello() }] }).to_string(),
    )
    .unwrap();
    let output = Command::new(&binary)
        .current_dir(&directory)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.stdout, format!("{}\n", hello()).as_bytes());
    fs::remove_dir_all(directory).unwrap();
}
