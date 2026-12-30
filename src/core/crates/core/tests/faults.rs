//! Fault tests from docs/architecture/containment.md: core death, SDK host death,
//! panics, held spawns, stalled stdout, Windows job failures, and the
//! handshake and frame-error rules from docs/protocol/transport.md.

mod common;

use common::{
    Core, Gate, Launch, Line, TempDir, confined_env, eventually, fake_override, hooks, lock_held,
    observations, run_id,
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// How long the test SDK waits for `finished` after it asked to stop. The
/// real SDK waits 30 seconds; tests use a shorter watchdog.
const WATCHDOG: Duration = Duration::from_secs(1);
const PATIENCE: Duration = Duration::from_secs(20);

fn account() -> Value {
    json!({ "result": { "account": { "type": "chatgpt", "planType": "prolite" }, "requiresOpenaiAuth": true } })
}

fn codex(steps: Value) -> Value {
    json!({ "version": "codex-cli 0.171.0", "account": account(), "run": { "steps": steps } })
}

fn claude_account() -> Value {
    json!({ "result": { "loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "max" } })
}

/// Steps that answer a Codex run successfully.
fn answer() -> Vec<Value> {
    vec![
        json!({ "emit": { "type": "thread.started", "thread_id": "test-thread" } }),
        json!({ "emit": { "type": "item.completed", "item": { "type": "agent_message", "text": "Ready." } } }),
        json!({ "emit": { "type": "turn.completed", "usage": { "output_tokens": 1 } } }),
    ]
}

/// Start the grandchild and wait until it holds its lock and ignores SIGTERM.
fn start_grandchild() -> [Value; 2] {
    [
        json!({ "spawn": { "steps": [
            { "ignore_sigterm": true },
            { "hold_lock": "grandchild.lock" },
            { "write_pid": "grandchild.pid" },
            { "touch": "grandchild.started" },
            { "sleep_ms": 60000 }
        ] } }),
        json!({ "wait_for_file": "grandchild.started" }),
    ]
}

/// A long-running provider that holds `leader.lock` and, optionally, a
/// grandchild that ignores SIGTERM and holds `grandchild.lock`.
fn long_run(grandchild: bool) -> Value {
    let mut steps = vec![
        json!({ "read_stdin": {} }),
        json!({ "hold_lock": "leader.lock" }),
        json!({ "write_pid": "leader.pid" }),
    ];
    if grandchild {
        steps.extend(start_grandchild());
    }
    steps.push(json!({ "emit": { "type": "turn.started" } }));
    steps.push(json!({ "sleep_ms": 60000 }));
    codex(Value::Array(steps))
}

struct Harness {
    root: TempDir,
}

impl Harness {
    fn new(label: &str) -> Self {
        Self {
            root: TempDir::new(label),
        }
    }

    fn path(&self, relative: &str) -> std::path::PathBuf {
        self.root.path.join(relative)
    }

    fn workspace(&self) -> String {
        let workspace = self.path("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        workspace.to_string_lossy().into_owned()
    }

    fn launch(&self, hook_env: &[(&str, &str)], gate: Option<Gate>) -> Core {
        let mut env = confined_env(&self.root.path, None, &[]);
        env.extend(
            hook_env
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned())),
        );
        let core = Core::start(Launch {
            env,
            native_env: Vec::new(),
            gate,
            inherit: None,
        });
        core.hello();
        core
    }

    fn run_frame(&self, scenario: &Value, prompt: &str, deadline: f64) -> Value {
        json!({
            "type": "run",
            "run_id": run_id(),
            "provider": "codex",
            "cwd": self.workspace(),
            "prompt": prompt,
            "permissions": "prompt_only",
            "deadline_seconds": deadline,
            "executable": fake_override(&self.root.path, "codex", scenario),
        })
    }

    /// Start a run and return the core once `activity` arrived.
    fn running(&self, scenario: &Value, hook_env: &[(&str, &str)]) -> Core {
        let mut core = self.launch(hook_env, None);
        core.send(&self.run_frame(scenario, "Follow the synthetic instructions.", 30.0));
        loop {
            match core.next_line(PATIENCE) {
                Some(Line::Frame(frame)) if frame["kind"] == "activity" => return core,
                Some(Line::Frame(frame)) if frame["type"] == "event" => {}
                other => panic!("expected activity, got {other:?}"),
            }
        }
    }

    fn observed(&self, provider: &str) -> Vec<Value> {
        observations(&self.path(&format!("{provider}.observations.jsonl"))).unwrap()
    }

    fn pid_of(&self, kind: &str) -> Option<i64> {
        self.observed("codex")
            .iter()
            .find(|entry| entry["kind"] == kind && entry.get("argv").is_some())
            .and_then(|entry| entry["pid"].as_i64())
    }

    fn held(&self, lock: &str) -> bool {
        lock_held(&self.path(lock))
    }

    /// Watch the processes that wrote the leader and grandchild PID files.
    fn watch_tree(&self) -> Watch {
        Watch::new(&[self.path("leader.pid"), self.path("grandchild.pid")])
    }

    /// True when no process holds `lock`. Windows releases a dead process's
    /// file locks asynchronously (see `LockFileEx`), so there the check gets
    /// a short grace after the job already reported no active process.
    fn released(&self, lock: &str) -> bool {
        let grace = if cfg!(windows) {
            Duration::from_secs(2)
        } else {
            Duration::ZERO
        };
        eventually(grace, || !self.held(lock))
    }
}

/// Handles to provider processes, opened while they run.
///
/// On Windows a process handle signals only once the process has
/// terminated, which is the check at `finished`; the job's process count
/// can drop earlier and file locks are released later. POSIX tests check the
/// locks, which the kernel releases when the process ends, so there the
/// watch holds nothing.
struct Watch {
    #[cfg(windows)]
    handles: Vec<windows_sys::Win32::Foundation::HANDLE>,
}

impl Watch {
    #[cfg_attr(not(windows), allow(unused_variables))]
    fn new(pid_files: &[std::path::PathBuf]) -> Self {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
            let handles = pid_files
                .iter()
                .map(|path| {
                    let pid: u32 = std::fs::read_to_string(path)
                        .expect("pid file")
                        .parse()
                        .expect("pid");
                    // SAFETY: opens a handle that Drop closes.
                    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
                    assert!(!handle.is_null(), "the provider process already ended");
                    handle
                })
                .collect();
            Self { handles }
        }
        #[cfg(not(windows))]
        Self {}
    }

    /// True when every watched process has terminated.
    fn terminated(&self) -> bool {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
            use windows_sys::Win32::System::Threading::WaitForSingleObject;
            // SAFETY: the handles are open; a zero timeout only polls.
            self.handles
                .iter()
                .all(|&handle| unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0)
        }
        #[cfg(not(windows))]
        true
    }
}

// SAFETY: kernel handles may be used and closed from any thread.
#[cfg(windows)]
unsafe impl Send for Watch {}

#[cfg(windows)]
impl Drop for Watch {
    fn drop(&mut self) {
        for &handle in &self.handles {
            // SAFETY: each handle is open and closed once.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(handle);
            }
        }
    }
}

/// Read frames until `finished`, returning it and the events before it.
fn finished(core: &Core, limit: Duration) -> (Value, Vec<Value>) {
    let mut events = Vec::new();
    loop {
        match core.next_line(limit) {
            Some(Line::Frame(frame)) if frame["type"] == "finished" => return (frame, events),
            Some(Line::Frame(frame)) => events.push(frame),
            other => panic!("expected finished, got {other:?}"),
        }
    }
}

fn assert_exits_cleanly(core: &mut Core) {
    let status = core.wait_exit(PATIENCE).expect("the core exits");
    assert!(status.success(), "core exit {status}");
}

/// Kill a leaked provider group so a residual-risk test leaves nothing behind.
#[cfg(unix)]
fn kill_group(pgid: i64) {
    // SAFETY: killpg only sends a signal.
    unsafe {
        libc::killpg(pgid as i32, libc::SIGKILL);
    }
}

// ---- Core death -----------------------------------------------------------

/// Assert the documented residual after the core is killed with SIGKILL
/// while `leader` (the direct CLI process) and maybe `grandchild` run.
fn assert_core_death_residual(harness: &Harness, leader_kind: &str, grandchild: bool) {
    let leader = harness.pid_of(leader_kind).expect("leader pid");
    if cfg!(windows) {
        // The job closes with the core and Windows ends the whole tree.
        assert!(eventually(PATIENCE, || harness.released("leader.lock")));
        if grandchild {
            assert!(eventually(PATIENCE, || harness.released("grandchild.lock")));
        }
        return;
    }
    if cfg!(target_os = "linux") {
        // The parent-death signal kills the direct CLI process.
        assert!(eventually(PATIENCE, || harness.released("leader.lock")));
    } else {
        // macOS: the whole group outlives a SIGKILLed core (documented residual).
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            harness.held("leader.lock"),
            "macOS leader unexpectedly gone"
        );
    }
    if grandchild {
        // Descendants of the CLI outlive the core on both POSIX systems.
        assert!(
            harness.held("grandchild.lock"),
            "grandchild unexpectedly gone"
        );
    }
    #[cfg(unix)]
    kill_group(leader);
    let _ = leader;
    assert!(eventually(PATIENCE, || harness.released("leader.lock")));
    if grandchild {
        assert!(eventually(PATIENCE, || harness.released("grandchild.lock")));
    }
}

#[test]
fn killing_the_core_during_a_run_follows_the_documented_residual() {
    let harness = Harness::new("kill-run");
    let mut core = harness.running(&long_run(true), &[]);
    core.child.kill().unwrap();
    let _ = core.child.wait();
    assert_core_death_residual(&harness, "run", true);
}

#[test]
fn killing_the_core_during_a_probe_follows_the_documented_residual() {
    let harness = Harness::new("kill-probe");
    let mut scenario = codex(json!([]));
    scenario["account"]["before"] = json!([
        { "hold_lock": "leader.lock" },
        { "touch": "probe.started" },
        { "sleep_ms": 60000 }
    ]);
    let mut core = harness.launch(&[], None);
    core.send(&harness.run_frame(&scenario, "Follow the synthetic instructions.", 30.0));
    assert!(eventually(PATIENCE, || harness
        .path("probe.started")
        .exists()));
    core.child.kill().unwrap();
    let _ = core.child.wait();
    assert_core_death_residual(&harness, "account", false);
}

// ---- SDK host death and deadlines -----------------------------------------

#[test]
fn stdin_eof_stops_the_provider_tree_and_finishes_cancelled() {
    let harness = Harness::new("stdin-eof");
    let mut core = harness.running(&long_run(true), &[]);
    let watch = harness.watch_tree();
    core.close_stdin();
    let (frame, _) = finished(&core, PATIENCE);
    assert!(watch.terminated(), "a provider process outlived finished");
    assert!(harness.released("leader.lock") && harness.released("grandchild.lock"));
    assert_eq!(frame["result"]["status"], "cancelled");
    assert_exits_cleanly(&mut core);
}

#[test]
fn a_probe_deadline_stops_a_sigterm_ignoring_probe_and_its_grandchild() {
    let harness = Harness::new("probe-deadline");
    let mut scenario = codex(json!([]));
    let mut steps = vec![
        json!({ "ignore_sigterm": true }),
        json!({ "hold_lock": "leader.lock" }),
        json!({ "write_pid": "leader.pid" }),
        json!({ "touch": "leader.started" }),
    ];
    steps.extend(start_grandchild());
    steps.push(json!({ "sleep_ms": 60000 }));
    scenario["account"]["before"] = Value::Array(steps);
    let mut core = harness.launch(&[], None);
    let watch = std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            assert!(eventually(PATIENCE, || harness
                .path("grandchild.started")
                .exists()));
            harness.watch_tree()
        });
        core.send(&json!({
            "type": "list_providers",
            "include_usage": false,
            "deadline_seconds": 2,
        "executables": {
            "codex": fake_override(&harness.root.path, "codex", &scenario),
            "claude": [harness.path("absent.exe").to_string_lossy()],
            },
        }));
        watcher.join().unwrap()
    });
    let (frame, _) = finished(&core, PATIENCE);
    // Both processes took their locks before the deadline, so released
    // locks show they were stopped rather than never started.
    assert!(harness.path("leader.started").exists());
    assert!(harness.path("grandchild.started").exists());
    assert!(watch.terminated(), "a provider process outlived finished");
    assert!(harness.released("leader.lock") && harness.released("grandchild.lock"));
    assert_eq!(frame["providers"][0]["error"]["code"], "timeout");
    assert_eq!(frame["providers"][1]["error"]["code"], "cli_missing");
    assert_exits_cleanly(&mut core);
}

// ---- Panic ----------------------------------------------------------------

#[test]
fn a_panic_stops_every_provider_group_before_the_core_ends() {
    let harness = Harness::new("panic");
    let mut core = harness.launch(&[(hooks::PANIC_ON_ACTIVITY, "1")], None);
    core.send(&harness.run_frame(&long_run(true), "Follow the synthetic instructions.", 30.0));
    let status = core.wait_exit(PATIENCE).expect("the core aborts");
    assert!(!status.success(), "a panicking core must not exit cleanly");
    let mut saw_finished = false;
    while let Some(Line::Frame(frame)) = core.next_line(Duration::from_secs(2)) {
        saw_finished |= frame["type"] == "finished";
    }
    assert!(!saw_finished, "an aborted core wrote finished");
    // The panic hook signals the groups; the kernel tears them down at once.
    assert!(eventually(Duration::from_secs(5), || harness.released("leader.lock")));
    assert!(eventually(Duration::from_secs(5), || harness
        .released("grandchild.lock")));
}

// ---- Held spawns ----------------------------------------------------------

/// Wait until the run spawn is held. On Windows `CreateProcessW` already
/// started the CLI. On POSIX the forked child waits at its exec gate, so the
/// CLI must never run.
fn await_held_spawn(harness: &Harness) {
    if cfg!(windows) {
        assert!(eventually(PATIENCE, || harness
            .path("run.started")
            .exists()));
    } else {
        assert!(eventually(PATIENCE, || harness
            .observed("codex")
            .iter()
            .any(|entry| entry["kind"] == "account")));
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// True when the held run's CLI ran, which only Windows allows.
fn held_run_ran_as_expected(harness: &Harness) -> bool {
    harness.path("run.started").exists() == cfg!(windows)
}

#[test]
fn a_spawn_held_past_cancel_is_still_reaped_before_finished() {
    let harness = Harness::new("held-cancel");
    let scenario = codex(json!([
        { "hold_lock": "leader.lock" },
        { "touch": "run.started" },
        { "sleep_ms": 60000 }
    ]));
    let mut core = harness.launch(&[(hooks::SPAWN_DELAY, "run:2000")], None);
    core.send(&harness.run_frame(&scenario, "Follow the synthetic instructions.", 30.0));
    await_held_spawn(&harness);
    core.send(&json!({ "type": "cancel" }));
    // A repeated cancel has no further effect.
    core.send(&json!({ "type": "cancel" }));
    let (frame, events) = finished(&core, PATIENCE);
    assert!(
        harness.released("leader.lock"),
        "the held spawn outlived finished"
    );
    assert_eq!(frame["result"]["status"], "cancelled");
    assert!(events.iter().all(|event| event["kind"] != "started"));
    assert!(held_run_ran_as_expected(&harness));
    assert_exits_cleanly(&mut core);
}

#[test]
fn a_spawn_held_past_the_watchdog_is_reaped_by_the_core() {
    let harness = Harness::new("held-watchdog");
    let scenario = codex(json!([
        { "hold_lock": "leader.lock" },
        { "touch": "run.started" },
        { "sleep_ms": 60000 }
    ]));
    let mut core = harness.launch(&[(hooks::SPAWN_DELAY, "run:4000")], None);
    core.send(&harness.run_frame(&scenario, "Follow the synthetic instructions.", 30.0));
    await_held_spawn(&harness);
    core.send(&json!({ "type": "cancel" }));
    // The test SDK's watchdog expires before the core can answer.
    let mut settled = false;
    while let Some(line) = core.next_line(WATCHDOG) {
        if matches!(&line, Line::Frame(frame) if frame["type"] == "finished") {
            settled = true;
        }
    }
    assert!(!settled, "the held spawn should outlast the watchdog");
    // Watchdog expiry: the SDK reports core_error, closes stdin and stops reading.
    core.close_stdin();
    core.abandon_stdout();
    if cfg!(windows) {
        // On Windows the SDK kills the core; its job ends the provider tree.
        core.child.kill().unwrap();
        assert!(eventually(PATIENCE, || harness.released("leader.lock")));
        return;
    }
    // On POSIX the core stays the cleanup owner and exits on its own.
    let status = core.wait_exit(PATIENCE).expect("the core exits on its own");
    assert!(status.success(), "core exit {status}");
    assert!(
        harness.released("leader.lock"),
        "the provider outlived the core"
    );
    assert!(held_run_ran_as_expected(&harness));
}

// ---- Concurrent probes ----------------------------------------------------

#[test]
fn a_probe_grandchild_holding_the_pipes_does_not_block_a_concurrent_probe() {
    let harness = Harness::new("probe-pipes");
    let mut scenario = codex(json!([]));
    scenario["account"]["before"] = json!([
        { "spawn": { "steps": [
            { "hold_lock": "grandchild.lock" },
            { "touch": "grandchild.started" },
            { "sleep_ms": 60000 }
        ] } },
        { "wait_for_file": "grandchild.started" }
    ]);
    let claude = json!({ "version": "2.1.330 (Claude Code)", "account": claude_account() });
    let mut core = harness.launch(&[], None);
    let started = Instant::now();
    core.send(&json!({
        "type": "list_providers",
        "include_usage": false,
        "deadline_seconds": 30,
        "executables": {
            "codex": fake_override(&harness.root.path, "codex", &scenario),
            "claude": fake_override(&harness.root.path, "claude", &claude),
        },
    }));
    let (frame, _) = finished(&core, PATIENCE);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "probes waited for the grandchild"
    );
    assert!(
        harness.released("grandchild.lock"),
        "the probe grandchild outlived finished"
    );
    for entry in frame["providers"].as_array().unwrap() {
        assert_eq!(entry["auth_status"], "signed_in", "{entry}");
    }
    assert_exits_cleanly(&mut core);
}

// ---- Output after the deadline --------------------------------------------

/// Budget of the post-exit drain runs; long enough for the probes before them.
const DRAIN_BUDGET: Duration = Duration::from_secs(8);

/// A Codex run whose CLI sends `records`, starts a grandchild that keeps
/// stdout open and runs `grandchild`, then exits. With `release`, the CLI
/// first sends an activity record after `records` and exits only once the
/// `release` file exists.
fn exiting_with_held_stdout(records: Vec<Value>, grandchild: Vec<Value>, release: bool) -> Value {
    let mut steps = vec![json!({ "read_stdin": {} })];
    steps.extend(records);
    let mut held = vec![json!({ "touch": "grandchild.started" })];
    held.extend(grandchild);
    steps.push(json!({ "spawn": { "steps": held } }));
    steps.push(json!({ "wait_for_file": "grandchild.started" }));
    if release {
        steps.push(json!({ "emit": { "type": "turn.started" } }));
        steps.push(json!({ "wait_for_file": "release", "timeout_ms": 30000 }));
    }
    steps.push(json!({ "exit": 0 }));
    codex(Value::Array(steps))
}

/// Run `scenario`, built with `release`, with the core held at the exit gate
/// across its deadline, as if it were descheduled. The CLI exits only after
/// the core forwarded the activity that follows its records, so every
/// record before it was decoded. The gate opens only for an exit observed
/// in time;
/// `late` is created only after the deadline, and the core resumes once
/// `late.sent` exists, so the deadline and any late output are ready
/// together. Stop requests are suppressed, so the grandchild outlives the
/// polite and the forced stop. Returns `finished`.
fn deschedule_across_the_deadline(harness: &Harness, scenario: &Value) -> Value {
    let gate = harness.path("gate");
    std::fs::create_dir_all(&gate).unwrap();
    let gate_hook = format!("run:{}", gate.display());
    let mut core = harness.launch(
        &[
            (hooks::CLEANUP_FAULT, "run:3000"),
            (hooks::EXIT_GATE, &gate_hook),
        ],
        None,
    );
    core.send(&harness.run_frame(scenario, "Answer.", DRAIN_BUDGET.as_secs_f64()));
    loop {
        match core.next_line(PATIENCE) {
            Some(Line::Frame(frame)) if frame["kind"] == "activity" => break,
            Some(Line::Frame(frame)) if frame["type"] == "event" => {}
            other => panic!("expected activity, got {other:?}"),
        }
    }
    std::fs::write(harness.path("release"), b"").unwrap();
    let exited = gate.join("exited");
    assert!(
        eventually(PATIENCE, || exited.exists()),
        "the core did not observe the exit in time"
    );
    // The core received the frame before it observed the exit, so one
    // budget from now its deadline has passed.
    std::thread::sleep(DRAIN_BUDGET);
    std::fs::write(harness.path("late"), b"").unwrap();
    let late_sent = harness.path("late.sent");
    assert!(
        eventually(PATIENCE, || late_sent.exists()),
        "no late output"
    );
    std::fs::write(gate.join("resume"), b"").unwrap();
    let (frame, _) = finished(&core, PATIENCE);
    assert_exits_cleanly(&mut core);
    frame
}

/// A result the CLI completed within its budget stands while the drain of
/// a descendant that holds stdout crosses the deadline.
#[test]
fn a_completed_result_survives_a_drain_past_the_deadline() {
    let harness = Harness::new("drain-completed");
    let scenario = exiting_with_held_stdout(
        answer(),
        vec![
            json!({ "wait_for_file": "late", "timeout_ms": 30000 }),
            json!({ "touch": "late.sent" }),
            json!({ "sleep_ms": 60000 }),
        ],
        true,
    );
    let frame = deschedule_across_the_deadline(&harness, &scenario);
    assert_eq!(frame["result"]["status"], "succeeded", "{frame}");
    assert_eq!(frame["result"]["text"], "Ready.", "{frame}");
}

/// A terminal record that is ready only after the deadline cannot decide
/// the run, though the CLI exited within the budget and the record is
/// waiting in the pipe when the core resumes.
#[test]
fn a_terminal_record_after_the_deadline_does_not_decide_the_run() {
    let harness = Harness::new("drain-late");
    let mut records = answer();
    let terminal = records.pop().unwrap();
    let scenario = exiting_with_held_stdout(
        records,
        vec![
            json!({ "wait_for_file": "late", "timeout_ms": 30000 }),
            terminal,
            json!({ "touch": "late.sent" }),
            json!({ "exit": 0 }),
        ],
        true,
    );
    let frame = deschedule_across_the_deadline(&harness, &scenario);
    assert_eq!(frame["result"]["status"], "timed_out", "{frame}");
    assert_eq!(frame["result"]["error"]["code"], "timeout", "{frame}");
}

/// A completed result stands when a descendant holds stdout past the polite
/// and the forced stop, long before the deadline.
#[test]
fn a_completed_result_survives_a_stream_left_open() {
    let harness = Harness::new("drain-open");
    let scenario = exiting_with_held_stdout(answer(), vec![json!({ "sleep_ms": 60000 })], false);
    let mut core = harness.launch(&[(hooks::CLEANUP_FAULT, "run:1500")], None);
    core.send(&harness.run_frame(&scenario, "Answer.", 60.0));
    let (frame, _) = finished(&core, PATIENCE);
    assert_eq!(frame["result"]["status"], "succeeded", "{frame}");
    assert_eq!(frame["result"]["text"], "Ready.", "{frame}");
    assert_exits_cleanly(&mut core);
}

/// Without a terminal record, a stream left open after the exit is still a
/// protocol error.
#[test]
fn a_stream_left_open_without_a_result_is_a_protocol_error() {
    let harness = Harness::new("drain-open-empty");
    let mut records = answer();
    records.pop();
    let scenario = exiting_with_held_stdout(records, vec![json!({ "sleep_ms": 60000 })], false);
    let mut core = harness.launch(&[(hooks::CLEANUP_FAULT, "run:1500")], None);
    core.send(&harness.run_frame(&scenario, "Answer.", 60.0));
    let (frame, _) = finished(&core, PATIENCE);
    assert_eq!(frame["result"]["status"], "failed", "{frame}");
    assert_eq!(
        frame["result"]["error"]["code"], "protocol_error",
        "{frame}"
    );
    assert_exits_cleanly(&mut core);
}

/// A quiet descendant in the contained tree is killed, then its pipes reach EOF.
#[test]
fn a_silent_contained_descendant_does_not_wait_for_the_deadline() {
    let harness = Harness::new("drain-contained-quiet");
    let scenario = exiting_with_held_stdout(
        answer(),
        vec![json!({"ignore_sigterm":true}), json!({"sleep_ms":60000})],
        false,
    );
    let start = Instant::now();
    let mut core = harness.launch(&[], None);
    core.send(&harness.run_frame(&scenario, "Answer.", 60.0));
    let (frame, _) = finished(&core, PATIENCE);
    assert_eq!(frame["result"]["status"], "succeeded", "{frame}");
    assert!(
        start.elapsed() < PATIENCE,
        "quiet descendant waited for the 60 second deadline"
    );
    assert!(harness.path("grandchild.started").exists());
    assert_exits_cleanly(&mut core);
}

/// A quiet writer outside the provider group still gets the open-stream error.
#[cfg(unix)]
#[test]
fn a_silent_setsid_descendant_keeps_the_idle_cutoff() {
    struct Release(std::path::PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, b"");
            let lock = self.0.with_file_name("escapee.lock");
            let _ = eventually(PATIENCE, || !lock_held(&lock));
        }
    }
    let harness = Harness::new("drain-escaped-quiet");
    let release = Release(harness.path("release-escapee"));
    let scenario = exiting_with_held_stdout(
        vec![],
        vec![
            json!({"setsid":true}),
            json!({"hold_lock":"escapee.lock"}),
            json!({"touch":"escapee.ready"}),
            json!({"wait_for_file":"release-escapee", "timeout_ms":60000}),
        ],
        false,
    );
    // The leader exits only after setsid and lock acquisition, not just fork.
    let mut scenario = scenario;
    let steps = scenario["run"]["steps"].as_array_mut().unwrap();
    steps.insert(steps.len() - 1, json!({"wait_for_file":"escapee.ready"}));
    let mut core = harness.launch(&[], None);
    core.send(&harness.run_frame(&scenario, "Answer.", 60.0));
    let (frame, _) = finished(&core, PATIENCE);
    drop(release);
    assert_eq!(
        frame["result"]["error"]["code"], "protocol_error",
        "{frame}"
    );
    assert_exits_cleanly(&mut core);
    assert!(eventually(PATIENCE, || harness.released("escapee.lock")));
}

/// A live inherited pipe may restart the idle grace, but cannot extend the budget.
#[test]
fn a_slowly_writing_descendant_cannot_extend_the_drain_deadline() {
    let harness = Harness::new("drain-writing");
    let mut writing = Vec::new();
    for _ in 0..200 {
        writing.extend([json!({"stdout":"\n"}), json!({"sleep_ms":100})]);
    }
    let scenario = exiting_with_held_stdout(vec![], writing, false);
    let mut core = harness.launch(
        &[
            (hooks::CLEANUP_FAULT, "run:12000"),
            (hooks::DRAIN_GRACE, "run:1000"),
        ],
        None,
    );
    core.send(&harness.run_frame(&scenario, "Answer.", DRAIN_BUDGET.as_secs_f64()));
    let (frame, _) = finished(&core, PATIENCE);
    assert_eq!(frame["result"]["error"]["code"], "timeout", "{frame}");
    assert_exits_cleanly(&mut core);
    assert!(
        eventually(PATIENCE, || core
            .stderr_text()
            .contains(hooks::DRAIN_DEADLINE_MARKER)),
        "an idle timeout ended the drain before the deadline"
    );
}

// ---- Stalled stdout -------------------------------------------------------

fn flood(count: u64, then: Vec<Value>) -> Value {
    let mut steps = vec![
        json!({ "read_stdin": {} }),
        json!({ "emit": { "type": "turn.started" }, "repeat": count }),
    ];
    steps.extend(then);
    codex(Value::Array(steps))
}

#[test]
fn a_stalled_reader_during_an_activity_flood_gets_a_truncated_complete_result() {
    let harness = Harness::new("stall-flood");
    let mut then = answer();
    then.push(json!({ "touch": "flood.done" }));
    let scenario = flood(20_000, then);
    let gate = Gate::closed();
    let mut core = harness.launch(&[], Some(gate.clone()));
    core.send(&harness.run_frame(&scenario, "Follow the synthetic instructions.", 30.0));
    assert!(eventually(PATIENCE, || harness.path("flood.done").exists()));
    // Let the core finish cleanup while its stdout is still stalled.
    std::thread::sleep(Duration::from_millis(500));
    gate.open();
    let (frame, events) = finished(&core, PATIENCE);
    assert_eq!(frame["truncated"], true);
    assert_eq!(frame["result"]["status"], "succeeded");
    assert_eq!(frame["result"]["text"], "Ready.");
    assert!(events.len() < 20_000, "nothing was dropped");
    let last = events.last().unwrap();
    assert_eq!(
        last["kind"], "answer_snapshot",
        "the newest snapshot is kept"
    );
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["sequence"], index as u64 + 1, "contiguous sequence");
    }
    assert_exits_cleanly(&mut core);
}

#[test]
fn cleanup_does_not_wait_for_a_stalled_reader() {
    let harness = Harness::new("stall-cancel");
    let scenario = flood(
        20_000,
        vec![
            json!({ "hold_lock": "leader.lock" }),
            json!({ "touch": "flood.done" }),
            json!({ "sleep_ms": 60000 }),
        ],
    );
    let gate = Gate::closed();
    let mut core = harness.launch(&[], Some(gate.clone()));
    core.send(&harness.run_frame(&scenario, "Follow the synthetic instructions.", 30.0));
    assert!(eventually(PATIENCE, || harness.path("flood.done").exists()));
    core.send(&json!({ "type": "cancel" }));
    // The provider is stopped while nobody reads the core's stdout.
    assert!(eventually(PATIENCE, || harness.released("leader.lock")));
    gate.open();
    let (frame, _) = finished(&core, PATIENCE);
    assert_eq!(frame["result"]["status"], "cancelled");
    assert_eq!(frame["truncated"], true);
    assert_exits_cleanly(&mut core);
}

// ---- Immediate exits ------------------------------------------------------

#[test]
fn a_provider_that_exits_before_reading_its_prompt_fails_promptly() {
    let harness = Harness::new("early-exit");
    let scenario = codex(json!([{ "exit": 1 }]));
    let mut core = harness.launch(&[], None);
    let started = Instant::now();
    // A 1 MiB prompt cannot fit in the pipe, so the write meets a closed pipe.
    core.send(&harness.run_frame(&scenario, &"x".repeat(1_048_576), 30.0));
    let (frame, _) = finished(&core, PATIENCE);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(frame["result"]["status"], "failed");
    assert_eq!(frame["result"]["error"]["code"], "protocol_error");
    assert_exits_cleanly(&mut core);
}

// ---- Handshake and frame errors -------------------------------------------

fn assert_no_launch(harness: &Harness) {
    assert!(
        harness.observed("codex").is_empty(),
        "a provider started after a protocol error"
    );
}

/// Send raw bytes as the first frame and expect exit status 2 without `finished`.
fn assert_unattributable(first: &[u8], close: bool) {
    let harness = Harness::new("unattributable");
    let mut core = harness.launch(&[], None);
    let _ = core.send_raw(first);
    if close {
        core.close_stdin();
    }
    let status = core.wait_exit(PATIENCE).expect("the core exits");
    assert_eq!(status.code(), Some(2));
    if let Some(line) = core.next_line(Duration::from_secs(1)) {
        assert!(
            matches!(line, Line::Eof),
            "unexpected output after a frame error: {line:?}"
        );
    }
    assert_no_launch(&harness);
}

#[test]
fn the_core_exits_without_finished_when_stdin_closes_before_an_operation() {
    let harness = Harness::new("early-eof");
    let mut core = harness.launch(&[], None);
    core.close_stdin();
    assert_exits_cleanly(&mut core);
    assert!(matches!(
        core.next_line(Duration::from_secs(5)),
        Some(Line::Eof)
    ));
}

#[test]
fn unattributable_first_frames_exit_with_status_2() {
    assert_unattributable(b"not json\n", false);
    assert_unattributable(b"{\"type\":\"cancel\"}\n", false);
    assert_unattributable(b"{\"type\":\"run\",\"provider\":\"codex\"}\n", false);
    assert_unattributable(b"{\"type\":\"list", true);
    let mut oversized = vec![b' '; 8 * 1024 * 1024 + 16];
    oversized.push(b'\n');
    assert_unattributable(&oversized, false);
}

/// A budget that has run out by the time the core acts on the frame.
const SPENT: f64 = 1e-6;

#[test]
fn a_budget_spent_in_transit_times_out_without_launch() {
    let harness = Harness::new("late-frame");
    let mut core = harness.launch(&[], None);
    // The SDK sends the budget left at its write; one that runs out before
    // the core acts on the frame times out without launching anything.
    core.send(&harness.run_frame(&codex(json!([])), "Hi", SPENT));
    let (finished, events) = finished(&core, PATIENCE);
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(finished["result"]["status"], "timed_out", "{finished}");
    assert_eq!(finished["result"]["error"]["code"], "timeout");
    assert_exits_cleanly(&mut core);
    assert_no_launch(&harness);
}

#[test]
fn a_late_run_frame_times_out_before_its_settings_are_checked() {
    let harness = Harness::new("late-settings");
    let mut core = harness.launch(&[], None);
    let mut frame = harness.run_frame(&codex(json!([])), "Hi", SPENT);
    frame["permissions"] = json!("full_access");
    frame["cwd"] = json!(harness.path("missing").to_string_lossy());
    core.send(&frame);
    let (finished, _) = finished(&core, PATIENCE);
    assert_eq!(finished["result"]["error"]["code"], "timeout", "{finished}");
    assert_exits_cleanly(&mut core);
    assert_no_launch(&harness);
}

#[test]
fn a_late_inventory_frame_times_out_before_its_overrides_are_checked() {
    let harness = Harness::new("late-inventory");
    let mut core = harness.launch(&[], None);
    core.send(&json!({
        "type": "list_providers",
        "include_usage": false,
        "deadline_seconds": SPENT,
        "executables": { "codex": ["relative-codex"], "claude": ["relative-claude"] },
    }));
    let (finished, _) = finished(&core, PATIENCE);
    let providers = finished["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 2, "{finished}");
    for entry in providers {
        assert_eq!(entry["error"]["code"], "timeout", "{finished}");
    }
    assert_exits_cleanly(&mut core);
}

#[test]
fn work_that_fits_the_budget_after_a_slow_request_succeeds() {
    // At the write, an entire budget has already passed since `hello`.
    // The fake CLI can answer immediately once the core receives the frame.
    let harness = Harness::new("slow-request");
    let mut core = harness.launch(&[], None);
    let budget = Duration::from_secs(5);
    std::thread::sleep(budget);
    let mut steps = vec![json!({ "read_stdin": {} })];
    steps.extend(answer());
    core.send(&harness.run_frame(&codex(Value::Array(steps)), "Hi", budget.as_secs_f64()));
    let (finished, _) = finished(&core, PATIENCE);
    assert_eq!(finished["result"]["status"], "succeeded", "{finished}");
    assert_exits_cleanly(&mut core);
}

/// A CLI that exits within its budget succeeds, even though a descendant
/// holding its stdout delays the drain, and so `finished`, past the deadline.
#[cfg(unix)]
#[test]
fn a_cli_that_exits_within_its_budget_succeeds_when_cleanup_crosses_the_deadline() {
    let harness = Harness::new("drain-past-deadline");
    let mut steps = vec![json!({ "read_stdin": {} })];
    steps.extend(start_grandchild());
    steps.extend(answer());
    steps.push(json!({ "exit": 0 }));
    // The leader exits as soon as its grandchild is ready. The grandchild
    // holds the pipes through SIGTERM, and the post-exit drain grace exceeds
    // the whole budget, so the core's deadline ends the drain.
    let grace = format!("run:{}", (DRAIN_BUDGET * 2).as_millis());
    let mut core = harness.launch(&[(hooks::DRAIN_GRACE, &grace)], None);
    core.send(&harness.run_frame(
        &codex(Value::Array(steps)),
        "Hi",
        DRAIN_BUDGET.as_secs_f64(),
    ));
    let (frame, _) = finished(&core, PATIENCE);
    assert!(harness.path("grandchild.started").exists());
    assert!(harness.released("grandchild.lock"));
    assert_eq!(frame["result"]["status"], "succeeded", "{frame}");
    assert_eq!(frame["result"]["text"], "Ready.", "{frame}");
    assert_exits_cleanly(&mut core);
    assert!(
        eventually(PATIENCE, || {
            core.stderr_text().contains(hooks::DRAIN_DEADLINE_MARKER)
        }),
        "the deadline did not end the drain"
    );
}

#[test]
fn a_native_image_the_os_rejects_fails_as_provider_error() {
    // Not a valid program for the platform: Windows CreateProcess refuses it
    // as a bad image, POSIX execve as ENOEXEC. No shell or interpreter runs.
    let harness = Harness::new("bad-image");
    let launcher = harness.path(if cfg!(windows) { "codex.exe" } else { "codex" });
    std::fs::write(&launcher, b"not a program\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut core = harness.launch(&[], None);
    let mut frame = harness.run_frame(&codex(json!([])), "Hi", 10.0);
    frame["executable"] = json!([launcher.to_string_lossy()]);
    core.send(&frame);
    let (finished, events) = finished(&core, PATIENCE);
    assert_exits_cleanly(&mut core);
    assert!(events.is_empty());
    assert_eq!(
        finished["result"]["error"]["code"], "provider_error",
        "{finished}"
    );
}

#[cfg(unix)]
#[test]
fn a_native_launch_without_execute_permission_fails_as_permission_denied() {
    use std::os::unix::fs::PermissionsExt;
    let harness = Harness::new("no-exec");
    let launcher = harness.path("codex");
    std::fs::write(&launcher, b"#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut core = harness.launch(&[], None);
    let mut frame = harness.run_frame(&codex(json!([])), "Hi", 10.0);
    frame["executable"] = json!([launcher.to_string_lossy()]);
    core.send(&frame);
    let (finished, _) = finished(&core, PATIENCE);
    assert_exits_cleanly(&mut core);
    assert_eq!(
        finished["result"]["error"]["code"], "permission_denied",
        "{finished}"
    );
}

#[test]
fn an_invalid_run_frame_with_an_id_gets_a_failed_finished_without_launch() {
    let harness = Harness::new("invalid-run");
    let mut frame = harness.run_frame(&codex(json!([])), "Hi", 10.0);
    frame["permissions"] = json!(7);
    let mut core = harness.launch(&[], None);
    core.send(&frame);
    let (finished, _) = finished(&core, PATIENCE);
    assert_eq!(finished["result"]["run_id"], frame["run_id"]);
    assert_eq!(finished["result"]["status"], "failed");
    assert_eq!(finished["result"]["error"]["code"], "invalid_request");
    assert_exits_cleanly(&mut core);
    assert_no_launch(&harness);
}

#[test]
fn an_invalid_inventory_frame_fails_both_entries() {
    let harness = Harness::new("invalid-inventory");
    let mut core = harness.launch(&[], None);
    core.send(&json!({ "type": "list_providers", "include_usage": "yes", "deadline_seconds": 5 }));
    let (finished, _) = finished(&core, PATIENCE);
    let providers = finished["providers"].as_array().unwrap();
    assert_eq!(providers[0]["provider"], "codex");
    assert_eq!(providers[1]["provider"], "claude");
    for entry in providers {
        assert_eq!(entry["error"]["code"], "invalid_request");
    }
    assert_exits_cleanly(&mut core);
}

#[test]
fn an_invalid_frame_during_a_run_stops_it_with_invalid_request() {
    let harness = Harness::new("invalid-later");
    let mut core = harness.running(&long_run(true), &[]);
    let watch = harness.watch_tree();
    let _ = core.send_raw(b"\xff\xfe not a frame\n");
    let (frame, _) = finished(&core, PATIENCE);
    assert!(watch.terminated(), "a provider process outlived finished");
    assert!(harness.released("leader.lock") && harness.released("grandchild.lock"));
    assert_eq!(frame["result"]["status"], "failed");
    assert_eq!(frame["result"]["error"]["code"], "invalid_request");
    assert_exits_cleanly(&mut core);
}

#[test]
fn a_frame_near_the_8_mib_cap_with_unknown_fields_is_accepted() {
    let harness = Harness::new("large-frame");
    // Control characters escape to six bytes each: about 6 MiB of JSON.
    let prompt = "\u{1}".repeat(1_048_576 - 2) + "ok";
    let mut steps = vec![json!({ "read_stdin": { "expect_prefix": "\u{1}\u{1}" } })];
    steps.extend(answer());
    let mut frame = harness.run_frame(&codex(Value::Array(steps)), &prompt, 30.0);
    frame["future_field"] = json!({ "ignored": true });
    let line = frame.to_string();
    assert!(line.len() > 6 * 1024 * 1024 && line.len() < 8 * 1024 * 1024);
    let mut core = harness.launch(&[], None);
    core.send(&frame);
    let (finished, _) = finished(&core, PATIENCE);
    assert_eq!(finished["result"]["status"], "succeeded", "{finished}");
    assert_exits_cleanly(&mut core);
}

#[test]
fn an_invalid_frame_during_cancellation_cleanup_wins_over_cancel() {
    let harness = Harness::new("cancel-then-invalid");
    // Holding cleanup open keeps the result uncommitted while the frame arrives.
    let mut core = harness.running(&long_run(false), &[(hooks::CLEANUP_FAULT, "run:1500")]);
    core.send(&json!({ "type": "cancel" }));
    let _ = core.send_raw(b"not json\n");
    let (frame, _) = finished(&core, PATIENCE);
    assert_eq!(frame["result"]["status"], "failed", "{frame}");
    assert_eq!(frame["result"]["error"]["code"], "invalid_request");
    assert!(harness.released("leader.lock"));
    assert_exits_cleanly(&mut core);
}

/// Hook value that holds the orphan drain and marks its start in `harness`.
fn settle_hold(harness: &Harness) -> (String, std::path::PathBuf) {
    let marker = harness.path("settling");
    // Long enough for a stalled machine to still deliver the frame in time.
    (format!("10000:{}", marker.display()), marker)
}

/// The operation is over but `finished` is not sent while the core drains
/// orphans; an invalid frame then still decides the result.
#[test]
fn an_invalid_frame_while_orphans_settle_fails_the_run() {
    let harness = Harness::new("invalid-settle-run");
    let (hold, marker) = settle_hold(&harness);
    let mut steps = vec![json!({ "read_stdin": {} })];
    steps.extend(answer());
    let mut core = harness.launch(&[(hooks::SETTLE_HOLD, &hold)], None);
    core.send(&harness.run_frame(&codex(Value::Array(steps)), "Answer.", 30.0));
    assert!(eventually(PATIENCE, || marker.exists()), "no drain");
    let _ = core.send_raw(b"not json\n");
    let (frame, _) = finished(&core, PATIENCE);
    assert_eq!(frame["result"]["status"], "failed", "{frame}");
    assert_eq!(frame["result"]["error"]["code"], "invalid_request");
    assert!(frame["result"]["text"].is_null());
    assert_exits_cleanly(&mut core);
}

#[test]
fn an_invalid_frame_while_orphans_settle_fails_the_inventory() {
    let harness = Harness::new("invalid-settle-inventory");
    let (hold, marker) = settle_hold(&harness);
    let claude = json!({ "version": "2.1.330 (Claude Code)", "account": claude_account() });
    let mut core = harness.launch(&[(hooks::SETTLE_HOLD, &hold)], None);
    core.send(&json!({
        "type": "list_providers",
        "include_usage": false,
        "deadline_seconds": 30,
        "executables": {
            "codex": fake_override(&harness.root.path, "codex", &codex(json!([]))),
            "claude": fake_override(&harness.root.path, "claude", &claude),
        },
    }));
    assert!(eventually(PATIENCE, || marker.exists()), "no drain");
    let _ = core.send_raw(b"not json\n");
    let (frame, _) = finished(&core, PATIENCE);
    for entry in frame["providers"].as_array().unwrap() {
        assert_eq!(entry["error"]["code"], "invalid_request", "{frame}");
    }
    assert_exits_cleanly(&mut core);
}

// ---- Cleanup confirmation ---------------------------------------------------

/// A descendant that starts its own session leaves the provider group, so
/// no group signal or scan reaches it. As the child subreaper the core
/// inherits it once its parent dies, kills it and reaps it before
/// `finished`.
#[cfg(target_os = "linux")]
#[test]
fn a_descendant_that_left_the_group_is_killed_before_finished() {
    let harness = Harness::new("setsid");
    let mut scenario = long_run(false);
    let steps = scenario["run"]["steps"].as_array_mut().unwrap();
    // A detached helper with its own detached child: the child is adopted
    // only once the helper dies, while the core confirms.
    steps.insert(
        3,
        json!({ "spawn": { "steps": [
            { "setsid": true },
            { "hold_lock": "escapee.lock" },
            { "spawn": { "steps": [
                { "setsid": true },
                { "hold_lock": "nested.lock" },
                { "touch": "nested.started" },
                { "sleep_ms": 60000 }
            ] } },
            { "wait_for_file": "nested.started" },
            { "touch": "escapee.started" },
            { "sleep_ms": 60000 }
        ] } }),
    );
    steps.insert(4, json!({ "wait_for_file": "escapee.started" }));
    let mut core = harness.running(&scenario, &[]);
    let cancelled = Instant::now();
    core.send(&json!({ "type": "cancel" }));
    let (frame, _) = finished(&core, PATIENCE);
    let waited = cancelled.elapsed();
    assert!(waited < Duration::from_secs(5), "finished after {waited:?}");
    assert!(
        harness.released("escapee.lock") && harness.released("nested.lock"),
        "a descendant outside the group outlived finished"
    );
    assert!(harness.released("leader.lock"));
    assert_eq!(frame["result"]["status"], "cancelled", "{frame}");
    assert_exits_cleanly(&mut core);
}

/// The codex probe leaves a detached helper and ends while the claude
/// probe is still held at its exec gate; the deadline then stops that probe
/// before it ever runs. The helper must still be gone at `finished`.
#[cfg(target_os = "linux")]
#[test]
fn an_inventory_kills_a_probe_helper_when_the_last_probe_never_ran() {
    let harness = Harness::new("orphan-inventory");
    let mut scenario = codex(json!([]));
    scenario["account"]["before"] = json!([
        { "spawn": { "steps": [
            { "setsid": true },
            { "hold_lock": "helper.lock" },
            { "touch": "helper.started" },
            { "sleep_ms": 60000 }
        ] } },
        { "wait_for_file": "helper.started" }
    ]);
    let claude = json!({ "version": "2.1.330 (Claude Code)", "account": claude_account() });
    let mut core = harness.launch(&[(hooks::GATE_DELAY, "account:60000:claude")], None);
    let started = Instant::now();
    core.send(&json!({
        "type": "list_providers",
        "include_usage": false,
        "deadline_seconds": 3,
        "executables": {
            "codex": fake_override(&harness.root.path, "codex", &scenario),
            "claude": fake_override(&harness.root.path, "claude", &claude),
        },
    }));
    let (frame, _) = finished(&core, PATIENCE);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(harness.path("helper.started").exists());
    assert!(
        harness.released("helper.lock"),
        "the probe helper outlived finished"
    );
    // The detached helper shares the probe's output pipes, so the codex
    // probe itself fails; only the helper's fate matters here.
    assert_eq!(frame["providers"][0]["provider"], "codex", "{frame}");
    assert_eq!(frame["providers"][1]["error"]["code"], "timeout", "{frame}");
    assert_exits_cleanly(&mut core);
}

#[test]
fn a_descendant_holding_stdout_after_the_leader_exits_is_gone_at_finished() {
    let harness = Harness::new("leader-first");
    let mut steps = vec![
        json!({ "read_stdin": {} }),
        json!({ "write_pid": "leader.pid" }),
    ];
    steps.extend(start_grandchild());
    // The test opens its process handles before the leader exits.
    steps.push(json!({ "wait_for_file": "watching" }));
    steps.extend(answer());
    steps.push(json!({ "exit": 0 }));
    let mut core = harness.launch(&[], None);
    core.send(&harness.run_frame(&codex(Value::Array(steps)), "Hi", 30.0));
    assert!(eventually(PATIENCE, || harness
        .path("grandchild.started")
        .exists()));
    let watch = harness.watch_tree();
    std::fs::File::create(harness.path("watching")).unwrap();
    let (frame, _) = finished(&core, PATIENCE);
    assert!(watch.terminated(), "a provider process outlived finished");
    assert!(harness.released("grandchild.lock"));
    assert_eq!(frame["result"]["status"], "succeeded", "{frame}");
    assert_exits_cleanly(&mut core);
}

/// A non-dumpable CLI, like a launcher that drops dumpability, is hidden
/// under `hidepid=2` even as a zombie. Its exit, proven by `waitid`, still
/// completes cleanup. CI hosts mount `/proc` without `hidepid`, so the
/// hidden case itself is covered by the unit test on a fake process table.
#[cfg(target_os = "linux")]
#[test]
fn a_non_dumpable_leader_completes_cleanup_after_its_exit() {
    let harness = Harness::new("non-dumpable");
    let mut steps = vec![json!({ "read_stdin": {} }), json!({ "non_dumpable": true })];
    steps.extend(answer());
    steps.push(json!({ "exit": 0 }));
    let mut core = harness.launch(&[], None);
    let started = Instant::now();
    core.send(&harness.run_frame(&codex(Value::Array(steps)), "Hi", 30.0));
    let (frame, _) = finished(&core, PATIENCE);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(frame["result"]["status"], "succeeded", "{frame}");
    assert_exits_cleanly(&mut core);
}

/// A non-dumpable helper in the provider group outlives the CLI, is
/// adopted by the core and killed by cleanup. Under `hidepid=1` its status
/// is unreadable even as a zombie, and only `waitid` shows that it exited.
/// CI hosts mount `/proc` without `hidepid`, so this covers the path
/// without the hiding; the unit test on a fake process table covers it.
#[cfg(target_os = "linux")]
#[test]
fn a_non_dumpable_helper_adopted_by_the_core_completes_cleanup() {
    let harness = Harness::new("non-dumpable-helper");
    let mut steps = vec![
        json!({ "read_stdin": {} }),
        json!({ "spawn": { "steps": [
            { "non_dumpable": true },
            { "close_stdio": true },
            { "hold_lock": "helper.lock" },
            { "touch": "helper.started" },
            { "sleep_ms": 60000 }
        ] } }),
        json!({ "wait_for_file": "helper.started" }),
    ];
    steps.extend(answer());
    steps.push(json!({ "exit": 0 }));
    let mut core = harness.launch(&[], None);
    let started = Instant::now();
    core.send(&harness.run_frame(&codex(Value::Array(steps)), "Hi", 30.0));
    let (frame, _) = finished(&core, PATIENCE);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(
        harness.released("helper.lock"),
        "the helper outlived finished"
    );
    assert_eq!(frame["result"]["status"], "succeeded", "{frame}");
    assert_exits_cleanly(&mut core);
}

/// A group member whose main thread exited while another thread runs shows
/// as a zombie in `/proc`; cleanup must still wait for its last thread.
#[cfg(target_os = "linux")]
#[test]
fn cleanup_waits_for_a_zombie_leader_with_a_live_thread() {
    let harness = Harness::new("zombie-thread");
    let mut scenario = long_run(false);
    let steps = scenario["run"]["steps"].as_array_mut().unwrap();
    steps.insert(
        2,
        json!({ "spawn": { "steps": [
            { "ignore_sigterm": true },
            { "hold_lock": "zombie.lock" },
            { "write_pid": "zombie.pid" },
            { "exit_main_thread": true }
        ] } }),
    );
    let mut core = harness.running(&scenario, &[]);
    assert!(eventually(PATIENCE, || harness.path("zombie.pid").exists()));
    let pid = std::fs::read_to_string(harness.path("zombie.pid")).unwrap();
    let stat = || std::fs::read(format!("/proc/{pid}/stat")).unwrap_or_default();
    // The scenario is real: the member is a zombie leader with two threads.
    assert!(eventually(PATIENCE, || {
        let stat = stat();
        let Some(end) = stat.iter().rposition(|&byte| byte == b')') else {
            return false;
        };
        let fields: Vec<&[u8]> = stat[end + 1..]
            .split(u8::is_ascii_whitespace)
            .filter(|field| !field.is_empty())
            .collect();
        fields.first() == Some(&b"Z".as_slice()) && fields.get(17) == Some(&b"2".as_slice())
    }));
    core.send(&json!({ "type": "cancel" }));
    let (frame, _) = finished(&core, PATIENCE);
    assert!(
        harness.released("zombie.lock"),
        "the live thread outlived finished"
    );
    assert!(harness.released("leader.lock"));
    assert_eq!(frame["result"]["status"], "cancelled", "{frame}");
    assert_exits_cleanly(&mut core);
}

#[test]
fn finished_waits_for_a_confirmed_cleanup_past_failed_stops_and_queries() {
    let harness = Harness::new("cleanup-fault");
    // Longer than the 2 second confirmation limit: a core that gives up
    // after it would report while the tree still runs.
    let fault = Duration::from_millis(3500);
    let mut core = harness.running(
        &long_run(true),
        &[(hooks::CLEANUP_FAULT, &format!("run:{}", fault.as_millis()))],
    );
    let watch = harness.watch_tree();
    let cancelled = Instant::now();
    core.send(&json!({ "type": "cancel" }));
    let (frame, _) = finished(&core, PATIENCE);
    let waited = cancelled.elapsed();
    assert!(
        waited >= fault,
        "finished after {waited:?}, before the tree could be confirmed gone"
    );
    assert!(watch.terminated(), "a provider process outlived finished");
    assert!(harness.released("leader.lock") && harness.released("grandchild.lock"));
    assert_eq!(frame["result"]["status"], "cancelled", "{frame}");
    assert_exits_cleanly(&mut core);
}

#[test]
fn cleanup_finds_a_member_whose_parent_exited_after_forking_it() {
    let harness = Harness::new("orphaned-member");
    let scenario = codex(json!([
        { "read_stdin": {} },
        { "spawn": { "steps": [
            { "spawn": { "steps": [
                { "ignore_sigterm": true },
                { "hold_lock": "orphan.lock" },
                { "touch": "orphan.started" },
                { "sleep_ms": 60000 }
            ] } },
            { "wait_for_file": "orphan.started" }
        ] } },
        { "wait_for_file": "orphan.started" },
        { "emit": { "type": "turn.started" } },
        { "sleep_ms": 60000 }
    ]));
    let mut core = harness.running(&scenario, &[]);
    core.send(&json!({ "type": "cancel" }));
    let (frame, _) = finished(&core, PATIENCE);
    assert!(
        harness.released("orphan.lock"),
        "a reparented member outlived finished"
    );
    assert_eq!(frame["result"]["status"], "cancelled");
    assert_exits_cleanly(&mut core);
}

#[test]
fn the_tree_keeps_running_while_its_stop_fails() {
    // Guards the test above: the fault really withholds the stop.
    let harness = Harness::new("cleanup-fault-guard");
    let mut core = harness.running(&long_run(false), &[(hooks::CLEANUP_FAULT, "run:1500")]);
    core.send(&json!({ "type": "cancel" }));
    std::thread::sleep(Duration::from_millis(700));
    assert!(harness.held("leader.lock"));
    let _ = finished(&core, PATIENCE);
    assert!(harness.released("leader.lock"));
    assert_exits_cleanly(&mut core);
}

// ---- Exec ------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn a_file_the_os_will_not_execute_never_runs_through_a_shell() {
    let harness = Harness::new("enoexec");
    let marker = harness.path("shell-ran");
    // No shebang: execve fails with ENOEXEC. libc's execvp would hand the
    // file to /bin/sh, which would create the marker.
    let launcher = harness.path("codex");
    let script = format!("echo ran > '{}'\n", marker.display());
    fake_cli::executable::write(&launcher, script.as_bytes()).unwrap();
    let mut core = harness.launch(&[], None);
    let mut frame = harness.run_frame(&codex(json!([])), "Hi", 10.0);
    frame["executable"] = json!([launcher.to_string_lossy()]);
    core.send(&frame);
    let (finished, events) = finished(&core, PATIENCE);
    assert_exits_cleanly(&mut core);
    // The version probe is cleaned up before `finished`, so a shell that ran
    // the file has written the marker by now.
    assert!(!marker.exists(), "the launcher ran through a shell");
    assert!(events.is_empty());
    assert_eq!(
        finished["result"]["error"]["code"], "provider_error",
        "{finished}"
    );
}

#[cfg(unix)]
#[test]
fn the_provider_does_not_inherit_unrelated_descriptors() {
    use common::{INHERITED_DESCRIPTOR, inherit_descriptor};
    let harness = Harness::new("inherited-descriptor");
    let leaked = || std::fs::File::create(harness.path("leaked")).unwrap();
    let mut steps = vec![
        json!({ "read_stdin": {} }),
        json!({ "record_descriptor": INHERITED_DESCRIPTOR }),
    ];
    steps.extend(answer());
    let scenario = codex(Value::Array(steps));
    let descriptor_reports = |provider: &str| -> Vec<bool> {
        harness
            .observed(provider)
            .iter()
            .filter(|entry| entry.get("descriptor").is_some())
            .map(|entry| entry["open"].as_bool().unwrap())
            .collect()
    };

    // Guard: the fake sees the descriptor when it does inherit it.
    let guard = fake_override(&harness.root.path, "guard", &scenario);
    let mut command = std::process::Command::new(&guard[0]);
    command
        .args(&guard[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null());
    let file = leaked();
    inherit_descriptor(&mut command, &file);
    assert!(command.status().unwrap().success());
    assert_eq!(descriptor_reports("guard"), [true]);

    let env = confined_env(&harness.root.path, None, &[]);
    let core = Core::start(Launch {
        env,
        native_env: Vec::new(),
        gate: None,
        inherit: Some(leaked()),
    });
    core.hello();
    let mut core = core;
    core.send(&harness.run_frame(&scenario, "Hi", 10.0));
    let (frame, _) = finished(&core, PATIENCE);
    assert_eq!(frame["result"]["status"], "succeeded", "{frame}");
    assert_exits_cleanly(&mut core);
    assert_eq!(descriptor_reports("codex"), [false]);
}

#[cfg(unix)]
#[test]
fn a_core_that_dies_before_the_exec_gate_opens_never_runs_the_cli() {
    let harness = Harness::new("exec-gate");
    let scenario = codex(json!([{ "touch": "run.started" }]));
    let mut core = harness.launch(&[(hooks::GATE_DELAY, "run:3000")], None);
    core.send(&harness.run_frame(&scenario, "Hi", 30.0));
    // The run spawn follows the account probe and is now held at the gate.
    assert!(eventually(PATIENCE, || harness
        .observed("codex")
        .iter()
        .any(|entry| entry["kind"] == "account")));
    std::thread::sleep(Duration::from_millis(1000));
    core.child.kill().unwrap();
    let _ = core.child.wait();
    std::thread::sleep(Duration::from_millis(3000));
    assert!(
        !harness.path("run.started").exists(),
        "the CLI ran after the core died"
    );
    assert!(
        harness
            .observed("codex")
            .iter()
            .all(|entry| entry["kind"] != "run"),
        "the CLI started after the core died"
    );
}

#[cfg(unix)]
#[test]
fn cancel_interrupts_a_start_up_held_at_the_exec_gate() {
    let harness = Harness::new("gate-cancel");
    let scenario = codex(json!([{ "touch": "run.started" }]));
    // Longer than PATIENCE: only an interrupted start-up finishes in time.
    let mut core = harness.launch(&[(hooks::GATE_DELAY, "run:60000")], None);
    core.send(&harness.run_frame(&scenario, "Hi", 30.0));
    await_held_spawn(&harness);
    let cancelled = Instant::now();
    core.send(&json!({ "type": "cancel" }));
    let (frame, _) = finished(&core, PATIENCE);
    assert!(cancelled.elapsed() < Duration::from_secs(5));
    assert_eq!(frame["result"]["status"], "cancelled", "{frame}");
    assert_exits_cleanly(&mut core);
    assert!(
        !harness.path("run.started").exists(),
        "the CLI ran after start-up was cancelled"
    );
}

// ---- Windows containment ----------------------------------------------------

#[cfg(windows)]
#[test]
fn an_unretained_member_is_terminated_at_once_but_withholds_finished() {
    let harness = Harness::new("track-fault");
    let window = Duration::from_millis(3000);
    let mut core = harness.running(
        &long_run(true),
        &[(hooks::TRACK_FAULT, &format!("run:{}", window.as_millis()))],
    );
    let watch = harness.watch_tree();
    let cancelled = Instant::now();
    core.send(&json!({ "type": "cancel" }));
    // Termination is requested at once, although the grandchild cannot be
    // retained; its handle, opened by the test, signals well inside the
    // window.
    assert!(
        eventually(Duration::from_millis(1500), || watch.terminated()),
        "the job was not terminated while a member was unresolved"
    );
    let (frame, _) = finished(&core, PATIENCE);
    let waited = cancelled.elapsed();
    assert!(
        waited >= window,
        "finished after {waited:?}, while a member was unresolved"
    );
    assert!(harness.released("leader.lock") && harness.released("grandchild.lock"));
    assert_eq!(frame["result"]["status"], "cancelled", "{frame}");
    assert_exits_cleanly(&mut core);
}

#[cfg(windows)]
#[test]
fn a_failed_job_list_is_terminated_at_once_but_withholds_finished() {
    let harness = Harness::new("list-fault");
    let window = Duration::from_millis(3000);
    let mut core = harness.running(
        &long_run(true),
        &[(hooks::LIST_FAULT, &format!("run:{}", window.as_millis()))],
    );
    let watch = harness.watch_tree();
    let cancelled = Instant::now();
    core.send(&json!({ "type": "cancel" }));
    assert!(
        eventually(Duration::from_millis(1500), || watch.terminated()),
        "the job was not terminated while its list could not be read"
    );
    let (frame, _) = finished(&core, PATIENCE);
    let waited = cancelled.elapsed();
    assert!(
        waited >= window,
        "finished after {waited:?}, while the job list was unreadable"
    );
    assert!(harness.released("leader.lock") && harness.released("grandchild.lock"));
    assert_eq!(frame["result"]["status"], "cancelled", "{frame}");
    assert_exits_cleanly(&mut core);
}

/// After one failed list read the job hides its live member: later reads
/// list nothing, the accounting reports no active process and termination
/// does nothing. Only the system-wide sweep finds the member, so `finished`
/// must wait until termination works again and the member has ended.
#[cfg(windows)]
#[test]
fn a_member_the_job_hides_after_a_failed_list_is_found_by_the_sweep() {
    let harness = Harness::new("hidden-member");
    let window = Duration::from_millis(3000);
    let mut steps = vec![
        json!({ "read_stdin": {} }),
        json!({ "write_pid": "leader.pid" }),
        json!({ "spawn": { "steps": [
            { "write_pid": "grandchild.pid" },
            { "touch": "grandchild.started" },
            { "sleep_ms": 60000 }
        ] } }),
        json!({ "wait_for_file": "grandchild.started" }),
        json!({ "wait_for_file": "watching" }),
    ];
    steps.extend(answer());
    steps.push(json!({ "exit": 0 }));
    let hook = format!("run:{}", window.as_millis());
    let mut core = harness.launch(&[(hooks::HIDE_MEMBERS, &hook)], None);
    core.send(&harness.run_frame(&codex(Value::Array(steps)), "Hi", 30.0));
    assert!(eventually(PATIENCE, || harness
        .path("grandchild.started")
        .exists()));
    let watch = harness.watch_tree();
    let started = Instant::now();
    std::fs::File::create(harness.path("watching")).unwrap();
    let (frame, _) = finished(&core, PATIENCE);
    assert_eq!(frame["result"]["status"], "succeeded", "{frame}");
    assert_eq!(frame["result"]["text"], "Ready.", "{frame}");
    assert!(watch.terminated(), "the hidden member outlived finished");
    let waited = started.elapsed();
    assert!(
        waited >= window,
        "finished after {waited:?}, inside the window"
    );
    // Retried termination closes the contained writer before the run deadline.
    assert_exits_cleanly(&mut core);
}

#[cfg(windows)]
#[test]
fn stdin_eof_terminates_the_job_even_when_a_member_is_never_retained() {
    let harness = Harness::new("track-fault-eof");
    let mut core = harness.running(&long_run(true), &[(hooks::TRACK_FAULT, "run:600000")]);
    let watch = harness.watch_tree();
    core.close_stdin();
    assert!(
        eventually(Duration::from_secs(2), || watch.terminated()),
        "the job kept running after stdin EOF"
    );
    // The core keeps retrying the confirmation; the job dies with it.
    core.child.kill().unwrap();
    let _ = core.child.wait();
}

#[cfg(windows)]
#[test]
fn a_rejected_job_assignment_fails_closed_before_any_launch() {
    let harness = Harness::new("assign-failure");
    let mut core = harness.launch(&[(hooks::FAIL_ASSIGN, "1")], None);
    core.send(&harness.run_frame(&codex(json!([])), "Hi", 10.0));
    let (frame, events) = finished(&core, PATIENCE);
    assert!(events.is_empty());
    assert_eq!(
        frame["result"]["error"]["code"], "provider_error",
        "{frame}"
    );
    assert_eq!(
        frame["result"]["error"]["message"],
        "Windows could not contain the provider process."
    );
    assert_exits_cleanly(&mut core);
    assert_no_launch(&harness);
}

#[cfg(windows)]
#[test]
fn discovery_does_not_skip_a_candidate_whose_job_assignment_fails() {
    let harness = Harness::new("assign-discovery");
    let directory = harness.path("bin");
    std::fs::create_dir_all(&directory).unwrap();
    let binary = directory.join("codex.exe");
    fake_cli::executable::copy(common::fake_cli(), &binary).unwrap();
    common::write_scenario(
        &directory.join("codex.exe.scenario.json"),
        &codex(json!([])),
        "../codex.observations.jsonl",
    );
    let mut env = confined_env(
        &harness.root.path,
        Some(directory.to_string_lossy().into_owned()),
        &[],
    );
    env.push((hooks::FAIL_ASSIGN.to_owned(), "1".to_owned()));
    let core = Core::start(Launch {
        env,
        native_env: Vec::new(),
        gate: None,
        inherit: None,
    });
    core.hello();
    let mut core = core;
    let mut frame = harness.run_frame(&codex(json!([])), "Hi", 10.0);
    frame.as_object_mut().unwrap().remove("executable");
    core.send(&frame);
    let (frame, _) = finished(&core, PATIENCE);
    assert_eq!(
        frame["result"]["error"]["code"], "provider_error",
        "{frame}"
    );
    assert_exits_cleanly(&mut core);
    assert_no_launch(&harness);
}

#[cfg(windows)]
#[test]
fn a_job_creation_failure_fails_closed_before_any_launch() {
    let harness = Harness::new("job-failure");
    let mut core = harness.launch(&[(hooks::FAIL_JOB, "1")], None);
    core.send(&harness.run_frame(&codex(json!([])), "Hi", 10.0));
    let (frame, events) = finished(&core, PATIENCE);
    assert!(events.is_empty());
    assert_eq!(frame["result"]["error"]["code"], "provider_error");
    assert_exits_cleanly(&mut core);
    assert_no_launch(&harness);
}

#[cfg(windows)]
#[test]
fn runs_work_inside_a_parent_job_that_denies_breakaway() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    let harness = Harness::new("nested-job");
    let mut core = harness.launch(&[], None);
    // SAFETY: plain Win32 calls on handles this test owns.
    let job = unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        assert!(!job.is_null());
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        assert_ne!(
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ),
            0
        );
        // The core has started nothing yet: it waits for its operation frame.
        assert_ne!(AssignProcessToJobObject(job, core.child.as_raw_handle()), 0);
        job
    };
    let mut steps = vec![json!({ "read_stdin": {} })];
    steps.extend(answer());
    core.send(&harness.run_frame(&codex(Value::Array(steps)), "Hi", 30.0));
    let (frame, _) = finished(&core, PATIENCE);
    assert_eq!(frame["result"]["status"], "succeeded", "{frame}");
    assert_exits_cleanly(&mut core);
    // SAFETY: the job handle is owned by this test.
    unsafe {
        CloseHandle(job);
    }
}

#[test]
fn the_released_lock_helper_sees_held_locks() {
    // Guards the fault tests above against a lock check that always passes.
    let harness = Harness::new("lock-helper");
    let mut core = harness.running(&long_run(false), &[]);
    assert!(harness.held("leader.lock"));
    core.send(&json!({ "type": "cancel" }));
    let _ = finished(&core, PATIENCE);
    assert!(harness.released("leader.lock"));
    assert_exits_cleanly(&mut core);
}
