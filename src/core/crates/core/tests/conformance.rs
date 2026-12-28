//! Run every conformance case in tests/conformance against the built core.
//!
//! The harness acts as a minimal SDK: it starts the core, checks `hello`,
//! sends the case's operation and turns frames into public events the way
//! docs/protocol/events.md describes, including the SDK's 128-event queue for cases
//! that read only after the result. Discovery cases call the core's
//! discovery function directly with a simulated host.
//!
//! Against a hook-free core the harness runs the cases that give every
//! provider an absolute executable override and skips the ones that need the
//! debug core's hooks to confine discovery. A core is hook-free when
//! `AGENT_SUBPROCESS_RELEASE_CORE` names it, or when cargo built it without
//! debug assertions (`cargo test --release`). The skipped set must equal the
//! rule's set (`needs_debug_core`), whichever way the core was chosen. The
//! run logs that set and can record it or compare it with a recorded one
//! (`AGENT_SUBPROCESS_RELEASE_SKIP_RECORD`, `AGENT_SUBPROCESS_RELEASE_SKIP_EXPECT`).
//!
//! The harness runs every case whose `requires` its build ships
//! (`tests/conformance/core-features.json`, which the core's
//! `hello.features` must equal) and skips the others, and checks that the core sends
//! an opt-in value only for a request that opted in. `frames` cases write
//! raw frames, for the wire rules no SDK can produce through its public API.

#[path = "conformance/app_tools_needs.rs"]
mod app_tools_needs;
#[path = "conformance/claude_session.rs"]
mod claude_session;
#[path = "conformance/codex_session.rs"]
mod codex_session;
mod common;
#[path = "conformance/consistency.rs"]
mod consistency;
#[path = "conformance/fixture_allocation.rs"]
mod fixture_allocation;
#[path = "conformance/policy_assertions.rs"]
mod policy_assertions;
#[path = "conformance/run_producer_barrier.rs"]
mod run_producer_barrier;
#[path = "conformance/small_stack.rs"]
mod small_stack;

use agent_subprocess_core::discovery::{self, Host};
use agent_subprocess_core::platform::{self, Environment, Platform};
use agent_subprocess_core::providers::Provider;
use common::{
    Cap, Core, Gate, Launch, Line, TempDir, confined_env, fake_cli, fake_override, hooks,
    lock_held, observations, release_core, repository, run_id, write_scenario,
};
use fake_cli::executable;
use run_producer_barrier::RunProducerBarrier;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

// Compile the same parser in the harness without exposing core internals.
#[path = "../src/base/exact_json.rs"]
#[allow(dead_code)]
mod exact_json;

/// Left by an unusable PATH entry if a shell ever runs it.
const SHELL_RAN: &str = "shell-ran";

const PROVIDERS: [&str; 2] = ["codex", "claude"];
const INTERACTIVE_FEATURES: &[&str] = &[
    "interactive",
    "interactive_auto_review",
    "interactive_full_access",
];
const SDK_QUEUE: usize = 128;
/// Why a wire case is not run against a release core.
const NEEDS_DEBUG_CORE: &str =
    "needs a debug core: discovery without an override, a test hook or a debug-only feature";
/// The prefix of the core's test hook variables, which a release core ignores.
const TEST_HOOK_PREFIX: &str = "AGENT_SUBPROCESS_CORE_TEST_";
/// A file that receives the release skip set, one case name a line.
const SKIP_RECORD: &str = "AGENT_SUBPROCESS_RELEASE_SKIP_RECORD";
/// A file with a recorded release skip set this run must match.
const SKIP_EXPECT: &str = "AGENT_SUBPROCESS_RELEASE_SKIP_EXPECT";
/// The most frames a raw case keeps, so a core that never stops fails.
const MAX_RAW_FRAMES: usize = 10_000;
/// The most bytes a raw case reads from the core in all, so a flood of
/// large frames below the frame cap still fails with bounded memory.
const MAX_RAW_BYTES: usize = 64 * 1024 * 1024;
/// Time a case may take beyond its own deadline before the harness gives
/// up: a harness-local budget against hangs, not the S7 timing slack.
const GIVE_UP: Duration = Duration::from_secs(30);
/// Opt-in request fields, which the harness sends as given.
const OPT_IN_FIELDS: [&str; 16] = [
    "model_selector",
    "output_schema",
    "session",
    "resume_session_id",
    "reports",
    "answer_deltas",
    "native_tools",
    "artifact_dir",
    "run_usage",
    "max_turns",
    "max_used_percent",
    "on_unavailable",
    "images",
    "tool_inventory",
    "app_tools",
    "system_prompt",
];
/// Values a core sends only for a request that carried the opt-in field
/// named here (docs/protocol/versioning.md): event kinds, result fields,
/// error codes.
const OPT_IN_EVENT_KINDS: [(&str, &str); 4] = [
    ("report", "reports"), ("usage", "run_usage"), ("tool_inventory", "tool_inventory"), ("app_tool", "app_tools"),
];
const OPT_IN_RESULT_FIELDS: [(&str, &str); 8] = [
    ("artifacts", "artifact_dir"),
    ("structured_output", "output_schema"), ("usage_summary", "run_usage"), ("tool_inventory", "tool_inventory"),
    ("limits_hit", "max_turns"), ("partial_text", "max_turns"),
    ("usage_readings", "max_used_percent"), ("image_cleanup_error", "images"),
];
const OPT_IN_ERROR_CODES: [(&str, &str); 16] = [
    ("image_generation_failed", "artifact_dir"),
    ("model_catalog_unavailable", "model_selector"),
    ("unknown_model_family", "model_selector"),
    ("model_family_unverifiable", "model_selector"),
    ("model_effort_unsupported", "model_selector"),
    ("model_selection_mismatch", "model_selector"),
    ("output_invalid", "output_schema"),
    ("session_not_found", "resume_session_id"),
    ("session_busy", "resume_session_id"),
    ("limit_turns", "max_turns"),
    ("usage_headroom", "max_used_percent"),
    ("usage_unavailable", "max_used_percent"),
    ("usage_probe_failed", "max_used_percent"),
    ("unsupported_input", "images"),
    ("image_validation_failed", "images"),
    ("image_cleanup_failed", "images"),
];
/// The pseudo field for an interactive session: its operation frame opts
/// into every interactive value at once.
const INTERACTIVE: &str = "open_session";

type Outcome = Result<(), String>;

macro_rules! ensure {
    ($condition:expr, $($message:tt)+) => {
        if !$condition {
            return Err(format!($($message)+));
        }
    };
}

fn ensure_eq(actual: &Value, expected: &Value, context: &str) -> Outcome {
    ensure!(
        values_equal(actual, expected),
        "{context}: got {actual}, expected {expected}"
    );
    Ok(())
}

/// JSON equality that treats 0 and 0.0 as the same number.
fn values_equal(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| values_equal(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, x)| b.get(key).is_some_and(|y| values_equal(x, y)))
        }
        _ => actual == expected,
    }
}

fn check_exact_json(actual: &str, expected: &str, limit: usize) -> Outcome {
    let parse = |text: &str| exact_json::Payload::read(text.as_bytes(), limit);
    let actual = parse(actual).map_err(|error| format!("invalid actual exact JSON: {error:?}"))?;
    let expected =
        parse(expected).map_err(|error| format!("invalid fixture exact JSON: {error:?}"))?;
    ensure!(actual.value == expected.value, "exact JSON values differ");
    Ok(())
}

fn check_exact_output(finished_bytes: &[u8], expected: &Value) -> Outcome {
    #[derive(Deserialize)]
    struct Finished<'a> {
        #[serde(borrow)]
        result: ResultMembers<'a>,
    }
    #[derive(Deserialize)]
    struct ResultMembers<'a> {
        #[serde(default, borrow, deserialize_with = "present_raw")]
        structured_output: Option<&'a RawValue>,
    }
    // Keep an explicit null visible. Serde also checks repeated known names.
    fn present_raw<'de, D: serde::Deserializer<'de>>(
        input: D,
    ) -> Result<Option<&'de RawValue>, D::Error> {
        Deserialize::deserialize(input).map(Some)
    }

    let frame: Finished<'_> = serde_json::from_slice(finished_bytes)
        .map_err(|error| format!("invalid terminal projection: {error}"))?;
    match (frame.result.structured_output, expected.as_str()) {
        (Some(actual), Some(expected)) => {
            ensure!(
                actual.get().starts_with('{') && expected.trim_start().starts_with('{'),
                "structured_output and structured_output_json must be JSON objects"
            );
            check_exact_json(actual.get(), expected, exact_json::MAX_OUTPUT_BYTES)
        }
        (None, None) if expected.is_null() => Ok(()),
        _ => Err("unexpected presence or absence of structured_output".to_owned()),
    }
}

fn run_with_exact_schema(frame: &Value, request: &Value) -> Result<Option<String>, String> {
    let members = match (
        request.get("output_schema"),
        request.get("output_schema_json"),
        request.get("output_schema_members"),
    ) {
        (None, Some(schema), None) => {
            let text = schema.as_str().ok_or("output_schema_json must be text")?;
            let schema: &RawValue = serde_json::from_str(text)
                .map_err(|error| format!("invalid raw schema fixture: {error}"))?;
            ensure!(
                schema.get().starts_with('{'),
                "output_schema_json must be a JSON object"
            );
            format!(r#"{{"output_schema":{}}}"#, schema.get())
        }
        (None, None, Some(members)) => members
            .as_str()
            .ok_or("output_schema_members must be text")?
            .to_owned(),
        (_, None, None) => return Ok(None),
        _ => return Err("multiple schema fixture forms".to_owned()),
    };
    ensure!(
        !members.contains(['\n', '\r']),
        "raw schema fixture must be on one line"
    );
    let members = members.trim();
    // Validate only the decoded outer names. Preserve their original
    // spellings and values in the line we hand to the core.
    let names: HashMap<String, &RawValue> = serde_json::from_str(members)
        .map_err(|error| format!("invalid raw schema fixture: {error}"))?;
    ensure!(
        names.len() == 1 && names.contains_key("output_schema"),
        "raw schema fixture may only supply output_schema members"
    );
    let mut line = frame.to_string();
    ensure!(line.pop() == Some('}'), "expected a run frame object");
    line.push(',');
    line.push_str(&members[1..members.len() - 1]);
    line.push_str("}\n");
    Ok(Some(line))
}

fn host_allows(tag: &str) -> bool {
    match tag {
        "posix_only" => cfg!(unix),
        "windows_only" => cfg!(windows),
        "macos_only" => cfg!(target_os = "macos"),
        "linux_only" => cfg!(target_os = "linux"),
        "non_macos" => !cfg!(target_os = "macos"),
        other => panic!("unknown tag {other}"),
    }
}

fn run_evidence() -> &'static [Value] {
    static ROWS: std::sync::OnceLock<Vec<Value>> = std::sync::OnceLock::new();
    ROWS.get_or_init(|| {
        let evidence: Value =
            serde_json::from_str(include_str!("../../../../protocol/run-evidence.json")).unwrap();
        evidence["routes"].as_array().unwrap().clone()
    })
}

fn evidence_row_matches(condition: &Value, os: &str, row: &Value) -> bool {
    row["os"] == os
        && ["feature", "provider", "permissions", "retention"]
            .iter()
            .all(|key| row[*key] == condition[*key])
}

fn evidence_allows(case: &Value, os: &str, rows: &[Value]) -> bool {
    case["run_evidence"]
        .as_array()
        .into_iter()
        .flatten()
        .all(|condition| {
            let present = rows
                .iter()
                .any(|row| evidence_row_matches(condition, os, row));
            present
                == condition["present"]
                    .as_bool()
                    .expect("evidence condition boolean")
        })
}

fn expected_inventory_features(provider: &str, run_capable: bool, interactive: &[&str]) -> Value {
    let os = platform::current().unwrap().name();
    let features: Vec<_> = ["output_schema", "reports", "answer_deltas"]
        .into_iter()
        // Only Claude lists reports: Codex inventory cannot establish them without inference.
        .filter(|feature| *feature != "reports" || provider == "claude")
        .filter(|feature| {
            let condition = json!({"feature":feature,"provider":provider,
                "permissions":"prompt_only","retention":"ephemeral"});
            run_capable
                && run_evidence()
                    .iter()
                    .any(|row| evidence_row_matches(&condition, os, row))
        })
        .chain(interactive.iter().copied())
        .collect();
    json!((!features.is_empty()).then_some(features))
}

/// The wire and discovery cases. The `sdk` area next to them belongs to the
/// SDK runners and is never read here.
fn case_files() -> Vec<(String, PathBuf)> {
    let root = repository().join("tests/conformance/cases");
    let mut files = Vec::new();
    for area in fs::read_dir(&root).expect("cases") {
        let area = area.expect("area").path();
        for entry in fs::read_dir(&area).expect("area directory") {
            let path = entry.expect("case").path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let name = format!(
                    "{}/{}",
                    area.file_name().unwrap().to_string_lossy(),
                    path.file_stem().unwrap().to_string_lossy()
                );
                files.push((name, path));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

fn load_cases() -> Vec<(String, Value)> {
    case_files()
        .into_iter()
        .map(|(name, path)| {
            let text = fs::read_to_string(&path).expect("case file");
            (name, serde_json::from_str(&text).expect("case JSON"))
        })
        .collect()
}

/// The tags or evidence conditions that exclude this host.
fn excluded_tags(case: &Value) -> Vec<&str> {
    let mut excluded: Vec<_> = case["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|tag| !host_allows(tag))
        .collect();
    if !evidence_allows(case, platform::current().unwrap().name(), run_evidence()) {
        excluded.push("run_evidence");
    }
    excluded
}

/// Whether the core under test ignores the test hooks: a prebuilt release
/// core, or this release build's own core. The hooks exist only in builds
/// with debug assertions.
fn hooks_ignored() -> bool {
    release_core().is_some() || !cfg!(debug_assertions)
}

/// The release rule of docs/protocol/runners.md: a wire case that leaves a provider
/// to discovery needs the debug core's hooks to keep that search inside the
/// case, and a case that requires a feature only debug builds list (the
/// test seam) cannot run on a release build at all. Every other wire case
/// names an absolute executable for each provider, so a release core never
/// reaches an installed CLI. Discovery cases call the library in process
/// and run on every build.
fn needs_debug_core(case: &Value, windows: bool) -> bool {
    let setup = &case["setup"];
    let sets_hook = setup["host_env"]
        .as_object()
        .is_some_and(|env| env.keys().any(|key| key.starts_with(TEST_HOOK_PREFIX)));
    let debug_only = debug_only_features();
    let needs_seam = case["requires"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|feature| debug_only.iter().any(|listed| listed == feature));
    let needs_fake_profile =
        windows && case["request"]["provider"] == "codex" && setup["resume_store"] == true;
    case["operation"] != "discover"
        && (setup.get("path_executables").is_some()
            || sets_hook
            || needs_seam
            || needs_fake_profile)
}

/// The public view of one event, as the SDK would expose it.
#[derive(Clone, Debug)]
struct Event {
    kind: String,
    text: Value,
    activity: Value,
    report: Value,
    usage_summary: Value,
    tool_inventory: Value,
    app_tool: Value,
}

impl Event {
    fn new(kind: &str, text: Value, activity: Value) -> Self {
        Self {
            kind: kind.to_owned(),
            text,
            activity,
            report: Value::Null,
            usage_summary: Value::Null,
            tool_inventory: Value::Null,
            app_tool: Value::Null,
        }
    }

    fn view(&self, sequence: usize) -> Value {
        json!({
            "sequence": sequence, "kind": self.kind, "text": self.text,
            "activity": self.activity, "report": self.report, "usage_summary": self.usage_summary,
            "tool_inventory": self.tool_inventory, "app_tool": self.app_tool,
        })
    }
}

/// The opt-in fields a case's request carries.
fn opt_ins(request: &Value) -> Vec<&'static str> {
    OPT_IN_FIELDS
        .into_iter()
        .filter(|field| {
            request.get(*field).is_some() && (*field != "answer_deltas" || request[*field] == true)
        })
        .collect()
}

/// Fail when `frame` carries an opt-in value whose request field is not in
/// `opted`. `hello.features` and inventory `features` are always-on.
fn check_solicited(frame: &Value, opted: &[&str]) -> Outcome {
    let find = |table: &[(&str, &'static str)], key: Option<&str>| {
        table
            .iter()
            .find(|(name, _)| Some(*name) == key)
            .map(|(_, feature)| *feature)
    };
    let result = &frame["result"];
    let mut errors: Vec<&Value> = vec![&result["error"]];
    errors.extend(
        frame["providers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| &entry["error"]),
    );
    for error in &errors {
        let code = error["code"].as_str().unwrap_or_default();
        if code == "limit_unsupported" {
            ensure!(opted.contains(&"max_turns") || opted.contains(&"max_used_percent"),
                "unsolicited limit refusal");
            ensure!(
                error["remedy"].as_str().is_some_and(|text| !text.is_empty())
                    && error.get("tool").is_none() && error.get("reason").is_none(),
                "inconsistent turn-limit error details: {error}"
            );
        } else if ["reason", "tool", "remedy"]
            .iter()
            .any(|key| error.get(key).is_some())
        {
            ensure!(
                (opted.contains(&"app_tools") && error["reason"].is_string() && error.get("tool").is_none() && error.get("remedy").is_none()) || ["native_tools", "artifact_dir"]
                    .iter()
                    .any(|key| opted.contains(key))
                    && ["reason", "tool", "remedy"]
                        .iter()
                        .all(|key| error[*key].is_string()),
                "unsolicited or incomplete native tool error: {error}"
            );
        }
        ensure!(
            !session_only_codes().iter().any(|only| only == code),
            "a run or inventory error with the session code {code}"
        );
    }
    let mut used: Vec<(String, &str)> = Vec::new();
    if frame["type"] == "session_event" || frame.get("session").is_some() {
        used.push(("a session frame".to_owned(), INTERACTIVE));
    }
    if frame["type"] == "event" {
        used.extend(
            find(&OPT_IN_EVENT_KINDS, frame["kind"].as_str())
                .map(|f| (format!("event kind {}", frame["kind"]), f)),
        );
        if frame.get("usage_summary").is_some() {
            used.push(("an event usage summary".to_owned(), "run_usage"));
        }
        if frame.get("report").is_some() {
            used.push(("an event report".to_owned(), "reports"));
        }
    }
    for (field, feature) in OPT_IN_RESULT_FIELDS {
        if result.get(field).is_some() {
            used.push((format!("result.{field}"), feature));
        }
    }
    for code in errors.iter().filter_map(|error| error["code"].as_str()) {
        used.extend(
            find(&OPT_IN_ERROR_CODES, Some(code)).map(|f| (format!("error code {code}"), f)),
        );
    }
    for (value, field) in used {
        ensure!(
            opted.contains(&field),
            "the core sent {value} for a request without {field}"
        );
    }
    Ok(())
}

/// The codes only a session error carries, read from the schema so the
/// list is written once.
fn session_only_codes() -> &'static [String] {
    static CODES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    CODES.get_or_init(|| {
        let path = repository().join("src/protocol/schema/common.schema.json");
        let schema: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        schema["$defs"]["session_error_code"]["anyOf"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|branch| branch["enum"].as_array())
            .flatten()
            .filter_map(|code| code.as_str().map(str::to_owned))
            .collect()
    })
}

/// The S7 timing of a run that timed out: the core counts the deadline from
/// the request frame, so the result arrives no earlier than the deadline
/// (less `epsilon_seconds`) and no later than the deadline plus
/// `slack_seconds`. `GIVE_UP` only keeps a hung core from blocking the run.
fn check_deadline_timing(result: &Value, deadline: f64, settled: Duration) -> Outcome {
    if result["status"] != "timed_out" {
        return Ok(());
    }
    check_elapsed(deadline, settled)
}

fn check_elapsed(deadline: f64, settled: Duration) -> Outcome {
    let (slack, epsilon) = (
        common::runner_seconds("slack_seconds"),
        common::runner_seconds("epsilon_seconds"),
    );
    let elapsed = settled.as_secs_f64();
    if elapsed < deadline - epsilon {
        return Err(format!(
            "settled after {elapsed:.3} s, before the {deadline} s deadline"
        ));
    }
    if elapsed > deadline + slack {
        return Err(format!(
            "settled after {elapsed:.3} s, beyond the {deadline} s deadline plus {slack} s slack"
        ));
    }
    Ok(())
}

#[test]
fn a_late_or_early_timeout_fails() {
    let timed_out = json!({ "status": "timed_out" });
    let slack = common::runner_seconds("slack_seconds");
    let at = |seconds: f64| Duration::from_secs_f64(seconds);
    assert!(check_deadline_timing(&timed_out, 3.0, at(3.2)).is_ok());
    assert!(check_deadline_timing(&timed_out, 3.0, at(3.0 + slack + 0.1)).is_err());
    assert!(check_deadline_timing(&timed_out, 3.0, at(2.0)).is_err());
    assert!(check_deadline_timing(&json!({ "status": "succeeded" }), 3.0, at(1.0)).is_ok());
    assert!(check_elapsed(30.0, at(29.0)).is_err());
    assert!(check_elapsed(30.0, at(39.0)).is_err());
}

/// The default deadlines of run and inventory cases (S7).
fn run_deadline() -> f64 {
    common::runner_seconds("run_deadline_seconds")
}

fn inventory_deadline() -> f64 {
    common::runner_seconds("inventory_deadline_seconds")
}

struct Case<'a> {
    case: &'a Value,
    root: TempDir,
}

impl Case<'_> {
    fn setup(&self) -> &Value {
        &self.case["setup"]
    }

    fn expect(&self) -> &Value {
        &self.case["expect"]
    }

    /// The provider left to discovery, if any.
    fn discovered(&self) -> Option<&str> {
        self.setup()["path_executables"]["provider"].as_str()
    }

    /// Overrides for every provider not left to discovery.
    fn executables(&self) -> Map<String, Value> {
        let mut executables = Map::new();
        for provider in PROVIDERS {
            if Some(provider) == self.discovered() {
                continue;
            }
            let contained = (self.case["request"]["provider"] == provider
                || self.case["request"]["frames"][0]["provider"] == provider)
                .then(|| self.case["adapter"].get("contain_fake_process"))
                .flatten();
            let argv = match self.case["fake"].get(provider).or(contained) {
                Some(scenario) => fake_override(&self.root.path, provider, scenario),
                None => vec![
                    self.root
                        .path
                        .join("absent.exe")
                        .to_string_lossy()
                        .into_owned(),
                ],
            };
            assert!(
                Path::new(&argv[0]).is_absolute(),
                "the {provider} override {argv:?} is not absolute"
            );
            executables.insert(provider.to_owned(), json!(argv));
        }
        executables
    }

    /// Lay out the PATH directories of `path_executables` and return PATH.
    fn path_directories(&self) -> Option<String> {
        let spec = self.setup().get("path_executables")?;
        let suffix = if cfg!(windows) { ".exe" } else { "" };
        let name = format!("{}{suffix}", spec["provider"].as_str().unwrap());
        let mut directories = Vec::new();
        for (index, entry) in spec["entries"].as_array().unwrap().iter().enumerate() {
            let directory = self.root.path.join(format!("path-{index}"));
            fs::create_dir(&directory).unwrap();
            let binary = directory.join(&name);
            if entry.get("batch_shim").is_some() {
                // Running it through cmd.exe would leave the marker.
                let marker = self.root.path.join(SHELL_RAN);
                let shim = directory.join(format!("{}.cmd", spec["provider"].as_str().unwrap()));
                fs::write(&shim, format!("@echo ran > \"{}\"\r\n", marker.display())).unwrap();
            } else if entry.get("unusable").is_some() {
                // No shebang, so exec fails with ENOEXEC. A libc that falls
                // back to /bin/sh would run it and leave the marker.
                let marker = self.root.path.join(SHELL_RAN);
                let script = format!("echo ran > '{}'\n", marker.display());
                executable::write(&binary, script.as_bytes()).unwrap();
            } else if let Some(error) = entry.get("launch_error") {
                // The kernel reports the interpreter's error for the launch.
                let interpreter = directory.join("interpreter");
                if error == "permission_denied" {
                    fs::write(&interpreter, "not executable\n").unwrap();
                }
                let shebang = format!("#!{}\n", interpreter.display());
                executable::write(&binary, shebang.as_bytes()).unwrap();
            } else {
                executable::copy(fake_cli(), &binary).unwrap();
                let sidecar = directory.join(format!("{name}.scenario.json"));
                write_scenario(&sidecar, &entry["scenario"], "observations.jsonl");
            }
            directories.push(directory);
        }
        Some(
            std::env::join_paths(directories)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        )
    }

    fn core_env(&self) -> Vec<(String, String)> {
        let mut host_env: Vec<(String, String)> = self.setup()["host_env"]
            .as_object()
            .map(|env| {
                env.iter()
                    .map(|(key, value)| (key.clone(), value.as_str().unwrap().to_owned()))
                    .collect()
            })
            .unwrap_or_default();
        // The case may add variables, never move the search outside its directory.
        for (key, _) in &host_env {
            assert!(
                !confines_discovery(key, cfg!(windows)),
                "host_env sets {key}, which confines discovery"
            );
        }
        // Every discovery root and, without PATH entries, PATH itself point
        // here: an empty directory that belongs to the case.
        let home = self.root.path.join("elsewhere");
        fs::create_dir_all(&home).unwrap();
        if self.case.get("adapter").is_some() || self.case["operation"] == "session" {
            for store in [".claude", ".codex"] {
                fs::create_dir_all(home.join(store)).unwrap();
            }
        }
        if self.case["operation"] == "session" && self.case["request"]["provider"] == "codex" {
            // Release Codex sessions on Windows use the real profile folder
            // unless CODEX_HOME is set. USERPROFILE only confines discovery.
            host_env.push((
                "CODEX_HOME".to_owned(),
                home.join(".codex").into_os_string().into_string().unwrap(),
            ));
        }
        confined_env(&self.root.path, self.path_directories(), &host_env)
    }

    /// The case's launch; with a gate, the core's stdout is not read after
    /// `hello` until the gate opens.
    fn launch(&self, gate: Option<Gate>) -> Launch {
        Launch {
            env: self.core_env(),
            native_env: Vec::new(),
            gate,
            inherit: None,
        }
    }

    fn started(&self, core: Core) -> Core {
        core.hello();
        core
    }

    /// Check the core's exit and that discovery stayed inside the case.
    fn finish_core(&self, core: &mut Core) -> Outcome {
        let status = core
            .wait_exit(Duration::from_secs(10))
            .ok_or("the core did not exit after finished")?;
        ensure!(status.success(), "the core exited with {status}");
        self.check_confined(core)
    }

    /// Check, after the core exited, that discovery stayed inside the case.
    fn check_confined(&self, core: &Core) -> Outcome {
        let stderr = core.stderr_text();
        ensure!(
            !stderr.contains(common::hooks::ESCAPE_MARKER),
            "discovery considered a candidate outside the case"
        );
        ensure!(
            !self.root.path.join(SHELL_RAN).exists(),
            "a file the OS refused to execute ran through a shell"
        );
        Ok(())
    }

    fn released(&self) -> Outcome {
        for lock in self.expect()["released_locks"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let path = self.root.path.join(lock.as_str().unwrap());
            ensure!(path.exists(), "{} was never created", path.display());
            ensure!(
                !lock_held(&path),
                "a provider process still held {} at the terminal result",
                path.display()
            );
        }
        Ok(())
    }

    fn prompt(&self) -> Result<String, String> {
        let spec = &self.case["request"]["prompt"];
        if let Some(text) = spec.get("file").and_then(Value::as_str) {
            // The SDK reads prompt files; the core never opens them.
            let path = self.root.path.join("task.md");
            fs::write(&path, text.as_bytes()).unwrap();
            let data = fs::read(&path).unwrap();
            return String::from_utf8(data).map_err(|_| "prompt file is not UTF-8".to_owned());
        }
        Ok(spec["text"].as_str().unwrap().to_owned())
    }

    fn run(&self) -> Outcome {
        self.run_with(|_, capture| Core::start_capturing_finished(self.launch(None), capture))
            .map(|_| ())
    }

    fn check_terminal(&self, compare: impl FnOnce() -> Outcome) -> Outcome {
        // A release after receipt cannot satisfy the terminal lock check.
        self.released()?;
        compare()
    }

    fn run_with(&self, start: impl FnOnce(&str, bool) -> Core) -> Result<Option<Vec<u8>>, String> {
        self.run_with_barrier(start, None)
    }

    fn run_with_barrier(
        &self,
        start: impl FnOnce(&str, bool) -> Core,
        mut barrier: Option<&mut RunProducerBarrier>,
    ) -> Result<Option<Vec<u8>>, String> {
        let workspace = self.root.path.join("workspace.with spaces");
        if self.setup()["workspace"].as_str().unwrap_or("present") == "present" {
            fs::create_dir(&workspace).unwrap();
        }
        if self.setup()["codex_config_in_parent"] == true {
            fs::create_dir(self.root.path.join(".codex")).unwrap();
        }
        let request = &self.case["request"];
        let provider = request["provider"].as_str().unwrap();
        if request.get("resume_session_id").is_some()
            && (provider != "codex" || self.setup()["resume_store"] == true)
        {
            fs::create_dir_all(
                self.root
                    .path
                    .join("elsewhere")
                    .join(format!(".{provider}")),
            )
            .unwrap();
        }
        let run_id = run_id();
        let mut frame = json!({
            "type": "run",
            "run_id": run_id,
            "provider": provider,
            "cwd": workspace.to_string_lossy(),
            "prompt": self.prompt()?,
            "model": request.get("model"),
            "effort": request.get("effort"),
            "permissions": request.get("permissions").unwrap_or(&json!("prompt_only")),
            "deadline_seconds": request.get("deadline_seconds").unwrap_or(&json!(run_deadline())),
        });
        for field in OPT_IN_FIELDS {
            if let Some(value) = request.get(field) {
                frame[field] = if field == "app_tools" || field == "artifact_dir" {
                    substituted(value, &[("{cwd}", workspace.to_string_lossy().into_owned())])
                } else {
                    value.clone()
                };
            }
        }
        let mut opted = opt_ins(request);
        let mut executables = self.executables();
        if let Some(executable) = executables.remove(provider) {
            frame["executable"] = executable;
        }
        let deadline = frame["deadline_seconds"].as_f64().unwrap_or(0.0).max(0.0);
        let exact_output = self.expect()["result"].get("structured_output_json");
        let raw_request = run_with_exact_schema(&frame, request)?;
        if raw_request.is_some() {
            opted.push("output_schema");
        }
        let mut core = start(&run_id, exact_output.is_some());
        self.check_redacted(&core.hello(), "")?;
        if let Some(raw) = raw_request {
            core.send_within(raw.as_bytes(), GIVE_UP)
                .map_err(|error| format!("write raw schema fixture: {error}"))?;
        } else {
            core.send(&frame);
        }
        let sent = Instant::now();
        let control = &self.case["control"];
        let after_result = control["consume"] == "after_result";
        ensure!(
            barrier.is_none() || !after_result,
            "the run producer barrier requires live events"
        );
        let cancel_after = control["cancel_after_events"]
            .as_u64()
            .or(control["leave_after_events"].as_u64());
        let limit = Duration::from_secs_f64(deadline) + GIVE_UP;
        let mut events: Vec<Event> = Vec::new();
        let mut sdk_overflow = false;
        let mut core_sequence = 0;
        let (result, settled, terminal_bytes) = loop {
            let (frame, finished_bytes) = match core.next_line_with_finished_bytes(limit) {
                Some((Line::Frame(frame), finished_bytes)) => (frame, finished_bytes),
                Some(other) => return Err(format!("core stdout ended early: {other:?}")),
                None => return Err("no finished frame within the case budget".to_owned()),
            };
            let received = Instant::now();
            self.check_redacted(&frame, "")?;
            match frame["type"].as_str() {
                Some("event") => {
                    consistency::check_run_frame(&frame, request, &opted, provider)?;
                    core_sequence += 1;
                    ensure!(
                        frame["sequence"] == core_sequence,
                        "core sequence {} after {}",
                        frame["sequence"],
                        core_sequence - 1
                    );
                    ensure!(frame["run_id"] == run_id.as_str(), "event run id");
                    ensure!(frame["provider"] == provider, "event provider");
                    if after_result && events.len() >= SDK_QUEUE {
                        sdk_overflow = true;
                        continue;
                    }
                    let mut event = Event::new(
                        frame["kind"].as_str().unwrap(),
                        frame["text"].clone(),
                        frame["activity"].clone(),
                    );
                    event.report = frame["report"].clone();
                    event.usage_summary = frame["usage_summary"].clone();
                    event.tool_inventory = frame["tool_inventory"].clone();
                    event.app_tool = frame["app_tool"].clone();
                    events.push(event);
                    if let Some(barrier) = barrier.as_deref_mut() {
                        barrier.observe(&frame, received)?;
                    }
                    if Some(events.len() as u64) == cancel_after {
                        core.send(&json!({ "type": "cancel" }));
                    }
                }
                Some("finished") => {
                    self.check_terminal(|| {
                        if let Some(barrier) = barrier.as_deref() {
                            barrier.check(received, &frame["result"])?;
                        }
                        consistency::check_run_frame(&frame, request, &opted, provider)?;
                        if let Some(expected) = exact_output {
                            check_exact_output(
                                finished_bytes
                                    .as_deref()
                                    .ok_or("missing terminal wire bytes")?,
                                expected,
                            )?;
                        }
                        Ok(())
                    })?;
                    if sdk_overflow || frame["truncated"] == true {
                        let truncated = json!("stream_truncated");
                        events.push(Event::new("activity", Value::Null, truncated));
                    }
                    events.push(Event::new("finished", Value::Null, Value::Null));
                    break (frame, received.duration_since(sent), finished_bytes);
                }
                other => return Err(format!("unexpected frame type {other:?}")),
            }
        };
        let result = &result["result"];
        check_deadline_timing(result, deadline, settled)?;
        ensure!(result["provider"] == provider, "result provider");
        ensure!(result["run_id"] == run_id.as_str(), "result run id");
        if let Some(Line::Frame(extra)) = core.next_line(Duration::from_secs(10)) {
            return Err(format!("frame after finished: {extra}"));
        }
        self.finish_core(&mut core)?;
        self.observed(&workspace)?;
        let views: Vec<Value> = events
            .iter()
            .enumerate()
            .map(|(index, event)| event.view(index + 1))
            .collect();
        self.check_events(&views)?;
        self.check_result(result)?;
        self.check_redacted(&Value::Null, &core.stderr_text())?;
        Ok(terminal_bytes)
    }

    fn check_events(&self, views: &[Value]) -> Outcome {
        let expected = &self.expect()["events"];
        let kinds: Vec<&str> = views
            .iter()
            .map(|view| view["kind"].as_str().unwrap())
            .collect();
        if let Some(expected_kinds) = expected.get("kinds") {
            ensure_eq(&json!(kinds), expected_kinds, "event kinds")?;
        }
        let head = expected["head"].as_array().cloned().unwrap_or_default();
        let tail = expected["tail"].as_array().cloned().unwrap_or_default();
        ensure!(
            views.len() >= head.len() && views.len() >= tail.len(),
            "too few events: {kinds:?}"
        );
        let tail_views = &views[views.len() - tail.len()..];
        for (matches, selected) in [(&head, &views[..head.len()]), (&tail, tail_views)] {
            for (expected, view) in matches.iter().zip(selected) {
                for (key, value) in expected.as_object().unwrap() {
                    ensure_eq(&view[key], value, &format!("event {key} in {kinds:?}"))?;
                }
            }
        }
        if let Some(texts) = expected.get("texts") {
            let actual: Vec<&Value> = views
                .iter()
                .map(|view| &view["text"])
                .filter(|text| !text.is_null())
                .collect();
            ensure_eq(&json!(actual), texts, "event texts")?;
        }
        for kind in expected["contains_kinds"].as_array().into_iter().flatten() {
            ensure!(
                kinds.contains(&kind.as_str().unwrap()),
                "missing {kind} in {kinds:?}"
            );
        }
        let min = expected["min_count"].as_u64().unwrap_or(1) as usize;
        let max = expected["max_count"]
            .as_u64()
            .map_or(usize::MAX, |max| max as usize);
        ensure!(
            (min..=max).contains(&views.len()),
            "{} events, expected {min} to {max}",
            views.len()
        );
        Ok(())
    }

    fn check_result(&self, result: &Value) -> Outcome {
        let expected = &self.expect()["result"];
        ensure_eq(
            &result["status"],
            &expected["status"],
            &format!("status ({})", result["error"]),
        )?;
        if let Some(error) = expected.get("error") {
            check_error(&result["error"], error, "result")?;
        }
        for key in [
            "text",
            "native_session_id",
            "actual_model",
            "usage",
            "usage_summary",
            "auth_source",
            "tool_inventory",
            "structured_output",
        ] {
            if let Some(value) = expected.get(key) {
                ensure_eq(&result[key], value, key)?;
            }
        }
        Ok(())
    }

    fn check_redacted(&self, public: &Value, stderr: &str) -> Outcome {
        let Some(secrets) = self.expect()["redacted"].as_array().filter(|secrets| !secrets.is_empty()) else {
            return Ok(());
        };
        let text = public.to_string();
        for secret in secrets {
            let secret = secret.as_str().unwrap();
            ensure!(!text.contains(secret), "{secret} reached a public value");
            ensure!(!stderr.contains(secret), "{secret} reached core stderr");
        }
        Ok(())
    }

    fn observed(&self, workspace: &Path) -> Outcome {
        let expect = self.expect();
        let mut sources = Vec::new();
        for provider in PROVIDERS {
            sources.push((
                format!("{provider}.observations.jsonl"),
                self.case["fake"]
                    .get(provider)
                    .cloned()
                    .unwrap_or(json!({})),
                expect["observed"].get(provider).cloned(),
            ));
        }
        let entries = self.setup()["path_executables"]["entries"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for (index, entry) in entries.iter().enumerate() {
            sources.push((
                format!("path-{index}/observations.jsonl"),
                entry.get("scenario").cloned().unwrap_or(json!({})),
                expect["observed_path"].get(index).cloned(),
            ));
        }
        for (relative, scenario, spec) in sources {
            let entries = observations(&self.root.path.join(&relative))?;
            if let Some(spec) = spec {
                check_source(&relative, &entries, &scenario, &spec, workspace)?;
            }
        }
        Ok(())
    }

    /// Write the case's raw frames, keep stdin open and judge every frame
    /// the core wrote until stdout ended, and its exit status, all within
    /// one case budget.
    fn frames(&self) -> Outcome {
        let workspace = self.root.path.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let names = [
            ("{run_id}", run_id()),
            ("{session_ref}", run_id()),
            ("{cwd}", workspace.to_string_lossy().into_owned()),
        ];
        let frames = self.case["request"]["frames"].as_array().unwrap();
        // Checked before launch as well as by the schema: an inventory frame
        // would leave discovery unconfined on a release core.
        ensure!(
            frames.iter().all(|frame| frame["type"] != "list_providers"
                && frame
                    .get("release_with_frame")
                    .is_none_or(|step| step["frame"]["type"] == "send")),
            "a raw case can race only a send, and list_providers uses its own operation"
        );
        let operation = substituted(&frames[0], &names);
        let entries = frames[1..].iter().map(|frame| substituted(frame, &names));
        let (written, _) = self.exchange(operation, entries)?;
        check_frames(&written, self.expect())?;
        self.check_adapter()?;
        self.observed(&workspace)
    }

    fn adapter_launch(&self, gate: Option<Gate>) -> Result<Launch, String> {
        let mut launch = self.launch(gate);
        if let Some(adapter) = self.case.get("adapter") {
            ensure!(!hooks_ignored(), "the adapter needs the debug core");
            let path = self.root.path.join("adapter.json");
            let handoff = json!({"adapter": adapter, "case_dir": self.root.path});
            fs::write(&path, handoff.to_string()).map_err(|error| error.to_string())?;
            launch
                .native_env
                .push((hooks::ADAPTER.into(), path.into_os_string()));
        }
        Ok(launch)
    }

    fn exchange(
        &self,
        mut operation: Value,
        entries: impl Iterator<Item = Value>,
    ) -> Result<(Vec<Value>, Map<String, Value>), String> {
        let budget = Instant::now() + Duration::from_secs_f64(run_deadline()) + GIVE_UP;
        let remaining = || budget.saturating_duration_since(Instant::now());
        if let Some(executable) = self
            .executables()
            .remove(operation["provider"].as_str().unwrap_or_default())
        {
            operation["executable"] = executable;
        }
        let opted = match operation["type"].as_str() {
            Some("run") => opt_ins(&operation),
            Some(INTERACTIVE) => vec![INTERACTIVE],
            _ => Vec::new(),
        };
        // Opened on every path, so a failing case never leaves the reader parked.
        let hold = OpenOnDrop(Gate::closed());
        let held = self.case["request"]["hold_reading"] == true
            || self.case["script"][0]["consume"] == "stop";
        let held_result = self.expect()["held_control_result"].as_str();
        let park_writer = self.case["request"]["hold_writer_after_turn_started"] == true;
        ensure!(
            held_result.is_none() || park_writer,
            "held control result requires a complete-frame writer barrier"
        );
        let mut launch = self.adapter_launch(held.then(|| hold.0.clone()))?;
        if park_writer {
            ensure!(
                held && !hooks_ignored(),
                "the writer barrier needs a held reader and debug core"
            );
            launch.native_env.push((
                hooks::WRITER_GATE.into(),
                self.root.path.clone().into_os_string(),
            ));
        }
        // The reader stops at the frame and byte caps itself, so a flood
        // while the runner waits at a barrier cannot grow memory without bound.
        let mut core = self.started(Core::start_capped(
            launch,
            Cap {
                frames: MAX_RAW_FRAMES,
                bytes: MAX_RAW_BYTES,
            },
        ));
        let mut written = Vec::new();
        let mut wire_sizes = Vec::new();
        // The command IDs written so far: a result for any other command is
        // an early reply, which a later barrier must never take as its own.
        let mut sent = HashMap::new();
        let opened = Instant::now();
        let mut read = |core: &Core,
                        written: &mut Vec<Value>,
                        sent: &HashMap<String, SentCommand>|
         -> Result<bool, String> {
            match core.next_line_with_size(remaining()) {
                Some((Line::Frame(frame), size)) => {
                    check_solicited(&frame, &opted)?;
                    check_reply_sent(&frame, sent)?;
                    if frame["type"] == "finished" {
                        if self.expect()["cleanup_before_finished"] == true {
                            ensure!(
                                frame["x_test_cleanup_complete"] == true,
                                "finished was published before adapter cleanup completed"
                            );
                        }
                        self.released()?;
                    }
                    wire_sizes.push(size);
                    written.push(frame);
                    Ok(true)
                }
                Some((Line::Eof, _)) => Ok(false),
                Some((other, _)) => Err(format!("core stdout: {other:?}")),
                None => Err("stdout did not end within the case budget".to_owned()),
            }
        };
        let mut aliases = Map::new();
        let mut consumed = 0;
        for entry in std::iter::once(operation.clone()).chain(entries) {
            // An entry without a type is a runner step, never a frame.
            let race = entry.get("release_with_frame");
            let mut frame = race.map_or(&entry, |step| &step["frame"]).clone();
            if let Some(alias) = frame["request_alias"].as_str() {
                let id = aliases
                    .get(alias)
                    .ok_or_else(|| format!("unknown approval alias {alias}"))?;
                frame.as_object_mut().unwrap().remove("request_alias");
                frame["request_id"] = id.clone();
            }
            if frame.get("type").is_some() {
                let mut line = frame.to_string().into_bytes();
                line.push(b'\n');
                let mut write = || {
                    let at = Instant::now();
                    core.send_within(&line, remaining())
                        .map(|()| at)
                        .map_err(|error| format!("write {}: {error}", frame["type"]))
                };
                let written_at = if let Some(race) = race {
                    self.release_with_frame(race["path"].as_str().unwrap(), remaining(), write)?
                } else {
                    write()?
                };
                if operation["type"] == INTERACTIVE
                    && is_session_command(&frame["type"])
                    && let Some(command) = frame["command_id"].as_str()
                {
                    sent.entry(command.to_owned()).or_insert(SentCommand {
                        send: frame["type"] == "send",
                        written_at,
                    });
                }
            } else if let Some(wait) = entry.get("wait_for_file") {
                self.wait_for_file(wait, remaining())?;
            } else if let Some((pattern, is_event)) = entry
                .get("await_frame")
                .map(|value| (value, false))
                .or_else(|| entry.get("await_event").map(|value| (value, true)))
            {
                // Any frame read so far counts: an earlier await may have
                // read past this one's frame already.
                loop {
                    if let Some((index, frame)) = written
                        .iter()
                        .enumerate()
                        .skip(if is_event { consumed } else { 0 })
                        .find(|(_, frame)| {
                            if is_event {
                                matches_event(frame, pattern, &aliases)
                            } else {
                                matches(frame, pattern)
                            }
                        })
                    {
                        if is_event {
                            consumed = index + 1;
                            bind_turn(frame, pattern, &mut aliases);
                            if let Some(alias) = entry["capture"].as_str() {
                                let id = [
                                    &frame["data"]["request_id"],
                                    &frame["data"]["call_id"],
                                    &frame["turn_id"],
                                ]
                                .into_iter()
                                .find(|id| id.is_string())
                                .ok_or("event has no ID to capture")?;
                                ensure!(
                                    aliases.insert(alias.to_owned(), id.clone()).is_none(),
                                    "alias {alias} was already bound"
                                );
                            }
                        }
                        break;
                    }
                    ensure!(
                        read(&core, &mut written, &sent)?,
                        "stdout ended before {pattern}"
                    );
                }
            } else if let Some(name) = entry["touch"].as_str() {
                fs::write(self.case_path(name)?, b"").unwrap();
            } else if entry.get("release_reading").is_some() {
                hold.0.open();
            } else if entry["close_stdin"] == true {
                core.close_stdin();
            } else {
                return Err(format!("unsupported runner step: {entry}"));
            }
        }
        hold.0.open();
        while read(&core, &mut written, &sent)? {}
        let terminal_bytes = self.expect()["held_terminal_max_bytes"].as_u64();
        if held_result.is_some() || terminal_bytes.is_some() {
            let buffered = hold
                .0
                .buffered()
                .filter(|&bytes| bytes > 0)
                .ok_or("no buffered bytes at the held reader boundary")?;
            check_held_wire(&written, &wire_sizes, buffered, held_result, terminal_bytes)?;
        }
        let settled = Instant::now();
        core.close_stdin();
        let status = core.wait_exit(remaining()).ok_or("the core did not exit")?;
        let expected_status = self.expect()["exit_status"].as_i64().unwrap_or(0);
        ensure!(
            status.code() == Some(expected_status as i32),
            "the core exited with {status}, expected {expected_status}"
        );
        self.check_confined(&core)?;
        let admitted = if self.case.get("adapter").is_some() {
            match fs::read(self.root.path.join("admitted-commands.json")) {
                Ok(data) => serde_json::from_slice(&data).map_err(|err| err.to_string())?,
                // An operation rejected before the adapter starts never admits commands.
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && !written.iter().any(|frame| frame["type"] == "session_event") =>
                {
                    HashSet::new()
                }
                Err(error) => return Err(format!("cannot read admitted commands: {error}")),
            }
        } else {
            HashSet::new()
        };
        check_written(&written, &operation, &sent, &admitted)?;
        if let Some(timing) = self.expect().get("timing") {
            let from = if let Some(id) = timing["from_command"].as_str() {
                sent.get(id)
                    .ok_or_else(|| format!("no command {id} for settlement timing"))?
                    .written_at
            } else {
                opened
            };
            check_elapsed(
                timing["seconds"].as_f64().unwrap(),
                settled.duration_since(from),
            )?;
        }
        self.released()?;
        self.check_redacted(&json!(written), &core.stderr_text())?;
        Ok((written, aliases))
    }

    fn release_with_frame(
        &self,
        path: &str,
        limit: Duration,
        write: impl FnOnce() -> Result<Instant, String> + Send,
    ) -> Result<Instant, String> {
        let barrier = self.case_path(path)?;
        std::thread::scope(|scope| {
            let (waiting, arrived) = std::sync::mpsc::sync_channel(0);
            let file = &barrier;
            let sdk = scope.spawn(move || {
                waiting.send(()).map_err(|error| error.to_string())?;
                ensure!(
                    common::eventually(limit, || file.exists()),
                    "race barrier did not open"
                );
                write()
            });
            arrived
                .recv_timeout(limit)
                .map_err(|error| error.to_string())?;
            fs::write(&barrier, []).map_err(|error| error.to_string())?;
            sdk.join().expect("the racing SDK writer did not panic")
        })
    }

    fn session(&self) -> Outcome {
        let expect = self.expect();
        ensure!(
            expect["core_stdin_closed"] != true,
            "the Rust driver keeps core stdin open through settlement"
        );
        ensure!(
            !expect["commands"]
                .as_object()
                .into_iter()
                .flatten()
                .any(|(_, command)| command["outcome"] == "local_error"),
            "the Rust wire driver cannot check a public SDK command error"
        );
        let workspace = self.root.path.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let mut request = self.case["request"].clone();
        let request_map = request.as_object_mut().unwrap();
        request_map.insert("type".to_owned(), json!(INTERACTIVE));
        request_map.insert("session_ref".to_owned(), json!(run_id()));
        request_map.insert("cwd".to_owned(), json!(workspace));
        request_map.insert("permissions".to_owned(), json!("user_cli"));
        request_map
            .entry("workspace_trusted")
            .or_insert(json!(true));
        let mut entries = Vec::new();
        for (index, step) in self.case["script"].as_array().unwrap().iter().enumerate() {
            let command = [
                "send",
                "interrupt",
                "set_mode",
                "set_title",
                "close",
                "reply",
            ]
            .into_iter()
            .find(|key| step.get(key).is_some());
            if let Some(command) = command {
                let id = step["as"]
                    .as_str()
                    .map_or_else(|| format!("c{index}"), str::to_owned);
                let mut frame = json!({"type": command, "command_id": id});
                match command {
                    "send" => frame["text"] = step[command].clone(),
                    "set_mode" => frame["approval_mode"] = step[command].clone(),
                    "set_title" => frame["title"] = step[command].clone(),
                    "reply" => {
                        let mut reply = step[command].as_object().unwrap().clone();
                        if let Some(alias) = reply.remove("request") {
                            reply.insert("request_alias".to_owned(), alias);
                        }
                        reply.insert("type".to_owned(), json!("approval_reply"));
                        reply.insert("command_id".to_owned(), json!(id));
                        frame = Value::Object(reply);
                    }
                    _ => {}
                }
                entries.push(frame);
                if step["wait"] != false {
                    entries.push(await_command(&id));
                }
            } else if let Some(id) = step["await_command"].as_str() {
                // A command await reopens the wire reader while public consumption stays paused.
                if self.case["script"][0]["consume"] == "stop" {
                    entries.push(json!({"release_reading": true}));
                }
                entries.push(await_command(id));
            } else if step["consume"] == "stop" && index == 0 {
                continue;
            } else if step["consume"] == "resume" {
                entries.push(json!({"release_reading": true}));
            } else if step.get("cancel").is_some() {
                entries.push(json!({"type": "cancel"}));
            } else {
                entries.push(step.clone());
            }
        }
        let (written, mut aliases) = self.exchange(request, entries.into_iter())?;
        for id in expect["commands"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(id, _)| id)
        {
            aliases.insert(id.clone(), json!(id));
        }
        check_frames(
            &written,
            &json!({
                "finished": {"type":"finished", "session":expect["result"]},
                "commands": expect["commands"],
            }),
        )?;
        check_session_events(&written, &expect["events"], &mut aliases)?;
        self.check_adapter()?;
        self.observed(&workspace)
    }

    fn check_adapter(&self) -> Outcome {
        if let Some(expected) = self.expect().get("adapter") {
            let observed: Value = serde_json::from_slice(
                &fs::read(self.root.path.join("adapter-observed.json"))
                    .map_err(|err| err.to_string())?,
            )
            .map_err(|err| err.to_string())?;
            ensure!(
                matches(&observed, expected),
                "adapter observation {observed} did not match {expected}"
            );
        }
        Ok(())
    }

    /// A path a case names, confined to the case directory.
    fn case_path(&self, name: &str) -> Result<PathBuf, String> {
        fake_cli::scenario::resolve(&self.root.path, name)
    }

    /// Wait until a barrier file inside the case directory exists.
    fn wait_for_file(&self, wait: &Value, limit: Duration) -> Outcome {
        let path = self.case_path(wait["path"].as_str().unwrap())?;
        let timeout = wait["timeout_ms"]
            .as_u64()
            .map_or(limit, |ms| Duration::from_millis(ms).min(limit));
        ensure!(
            common::eventually(timeout, || path.exists()),
            "{} did not appear",
            path.display()
        );
        Ok(())
    }

    fn inventory(&self) -> Outcome {
        let request = &self.case["request"];
        let mut frame = json!({
            "type": "list_providers",
            "include_usage": request.get("include_usage").unwrap_or(&json!(false)),
            "deadline_seconds": request.get("deadline_seconds").unwrap_or(&json!(inventory_deadline())),
            "executables": self.executables(),
        });
        if let Some(operation) = request.get("operation") {
            frame["operation"] = operation.clone();
        }
        let mut core = Core::start(self.launch(None));
        let hello = core.hello();
        core.send(&frame);
        let limit = Duration::from_secs_f64(frame["deadline_seconds"].as_f64().unwrap()) + GIVE_UP;
        let finished = match core.next_line(limit) {
            Some(Line::Frame(frame)) if frame["type"] == "finished" => frame,
            other => return Err(format!("expected finished, got {other:?}")),
        };
        check_solicited(&finished, &[])?;
        consistency::check_inventory(&finished, &frame)?;
        self.finish_core(&mut core)?;
        self.observed(&self.root.path)?;
        let fake = fake_cli().to_string_lossy().into_owned();
        let mut views = Vec::new();
        for (entry, expected) in finished["providers"]
            .as_array()
            .unwrap()
            .iter()
            .zip(self.expect()["providers"].as_array().unwrap())
        {
            let mut view = entry.clone();
            if view["executable"] == json!(fake) {
                view["executable"] = json!("fake");
            } else if let Some(entry) = view["executable"]
                .as_str()
                .and_then(|path| Path::new(path).parent())
                .filter(|entry| entry.parent() == Some(&self.root.path))
                .and_then(Path::file_name)
            {
                view["executable"] = json!(entry.to_string_lossy());
            }
            for (key, value) in expected.as_object().unwrap() {
                if key == "error" {
                    check_error(&view["error"], value, view["provider"].as_str().unwrap())?;
                } else {
                    ensure_eq(&view[key], value, &format!("{} {key}", view["provider"]))?;
                }
            }
            views.push(view);
        }
        let providers: Vec<&Value> = views.iter().map(|view| &view["provider"]).collect();
        ensure_eq(&json!(providers), &json!(PROVIDERS), "provider order")?;
        self.check_redacted(&json!([hello, finished]), &core.stderr_text())
    }
}

/// `value` with every string equal to a placeholder replaced by its value.
fn substituted(value: &Value, names: &[(&str, String)]) -> Value {
    match value {
        Value::String(text) => names
            .iter()
            .find(|(name, _)| name == text)
            .map_or_else(|| value.clone(), |(_, replacement)| json!(replacement)),
        Value::Array(items) => items.iter().map(|item| substituted(item, names)).collect(),
        Value::Object(members) => Value::Object(
            members
                .iter()
                .map(|(key, item)| (key.clone(), substituted(item, names)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Whether `actual` holds every member of `expected`, recursively.
fn matches(actual: &Value, expected: &Value) -> bool {
    matches_pattern(actual, expected, None)
}

fn await_command(id: &str) -> Value {
    json!({"await_frame": {"kind": "command_result", "data": {"command_id": id}}})
}

fn bind_turn(frame: &Value, pattern: &Value, aliases: &mut Map<String, Value>) {
    if let Some(turn) = pattern["turn"].as_str() {
        aliases
            .entry(turn)
            .or_insert_with(|| frame["turn_id"].clone());
    }
}

fn matches_event(frame: &Value, pattern: &Value, aliases: &Map<String, Value>) -> bool {
    let kind = if frame["type"] == "finished" {
        &frame["type"]
    } else {
        &frame["kind"]
    };
    if kind != &pattern["kind"] {
        return false;
    }
    if let Some(turn) = pattern["turn"].as_str() {
        let id = &frame["turn_id"];
        if id.is_null()
            || !aliases.get(turn).map_or_else(
                || !aliases.values().any(|alias| alias == id),
                |known| known == id,
            )
        {
            return false;
        }
    }
    pattern
        .get("data")
        .is_none_or(|data| matches_pattern(&frame["data"], data, Some(aliases)))
}

fn matches_pattern(actual: &Value, expected: &Value, aliases: Option<&Map<String, Value>>) -> bool {
    if let Some(aliases) = aliases
        && let Some(name) = expected["$alias"].as_str()
    {
        return aliases.get(name) == Some(actual);
    }
    if let Some(members) = expected.as_object() {
        return members.iter().all(|(key, value)| {
            actual
                .get(key)
                .is_some_and(|actual| matches_pattern(actual, value, aliases))
        });
    }
    values_equal(actual, expected)
}

fn check_session_events(
    written: &[Value],
    expect: &Value,
    aliases: &mut Map<String, Value>,
) -> Outcome {
    let kinds: Vec<&Value> = written
        .iter()
        .map(|frame| frame.get("kind").unwrap_or(&frame["type"]))
        .collect();
    if let Some(expected) = expect["kinds"].as_array() {
        ensure!(
            kinds.iter().copied().eq(expected),
            "session event kinds: {kinds:?}"
        );
    }
    check_counts(kinds.iter().copied(), &expect["counts"])?;
    let mut remaining = written.iter();
    for pattern in expect["in_order"].as_array().into_iter().flatten() {
        let frame = remaining
            .find(|frame| matches_event(frame, pattern, aliases))
            .ok_or_else(|| format!("no event matches {pattern} in order"))?;
        bind_turn(frame, pattern, aliases);
    }
    for pattern in expect["absent"].as_array().into_iter().flatten() {
        ensure!(!kinds.contains(&pattern), "unexpected event {pattern}");
    }
    Ok(())
}

/// Opens its gate when dropped.
struct OpenOnDrop(Gate);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.open();
    }
}

/// Check what a raw case's core wrote, before any expectation: each frame
/// is a valid core-to-SDK frame of the operation's variant (session events
/// and a session result for `open_session`, run events and a run result
/// otherwise) and identity, sequences run from 1 without gaps, each command
/// has at most one result, and exactly one `finished` comes last.
struct SentCommand {
    send: bool,
    written_at: Instant,
}

fn is_session_command(kind: &Value) -> bool {
    static KINDS: std::sync::OnceLock<HashSet<String>> = std::sync::OnceLock::new();
    let kinds = KINDS.get_or_init(|| {
        let path = repository().join("src/protocol/schema/session-command.schema.json");
        let schema: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        schema["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .map(|branch| {
                branch["properties"]["type"]["const"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    });
    kind.as_str().is_some_and(|kind| kinds.contains(kind))
}

fn check_written(
    written: &[Value],
    operation: &Value,
    sent: &HashMap<String, SentCommand>,
    admitted: &HashSet<String>,
) -> Outcome {
    let (event, payload, key) = if operation["type"] == INTERACTIVE {
        ("session_event", "session", "session_ref")
    } else {
        ("event", "result", "run_id")
    };
    let identity = &operation[key];
    let mut sequence = 0;
    let mut answered = HashSet::new();
    let mut accepted_sends = HashSet::new();
    let mut turns = HashSet::new();
    let mut active_turn = None;
    let mut barrier: Option<&Value> = None;
    let credited = operation["event_window"]["frames"]
        .as_u64()
        .is_some_and(|n| (1..=512).contains(&n))
        && operation["event_window"]["bytes"]
            .as_u64()
            .is_some_and(|n| (33554432..=34603008).contains(&n));
    for (index, frame) in written.iter().enumerate() {
        let problems: Vec<String> = common::message_validator()
            .iter_errors(frame)
            .map(|error| error.to_string())
            .collect();
        ensure!(problems.is_empty(), "invalid frame {frame}: {problems:?}");
        let kind = frame["type"].as_str().unwrap_or_default();
        ensure!(
            kind == event || kind == "finished" || (credited && kind == "commands_done"),
            "the core wrote a {kind} frame during {}",
            operation["type"].as_str().unwrap_or_default()
        );
        if frame["kind"] == "command_result" {
            ensure!(barrier.is_none(), "receipt after command barrier");
            let data = &frame["data"];
            let command = data["command_id"].as_str().unwrap();
            let sent = sent
                .get(command)
                .ok_or_else(|| format!("result for unsent command {command}"))?;
            ensure!(answered.insert(command), "two results for {command}");
            if sent.send && data["outcome"] == "accepted" {
                accepted_sends.insert(command);
            }
        }
        let turn = frame["turn_id"].as_str();
        match frame["kind"].as_str() {
            Some("turn_started") => {
                let command = frame["data"]["command_id"].as_str().unwrap();
                ensure!(
                    accepted_sends.remove(command),
                    "turn started without an unused accepted send {command}"
                );
                ensure!(
                    active_turn.is_none() && turns.insert(turn),
                    "overlapping or reused turn {frame}"
                );
                active_turn = turn;
            }
            Some("turn_finished") => {
                ensure!(
                    turn == active_turn && turn.is_some(),
                    "unmatched turn finish {frame}"
                );
                active_turn = None;
            }
            _ if turn.is_some() => ensure!(turn == active_turn, "event outside its turn {frame}"),
            _ => {}
        }
        let own = if kind == "finished" {
            frame
                .get(payload)
                .ok_or_else(|| format!("finished without a {payload}: {frame}"))?
        } else {
            frame
        };
        ensure!(own[key] == *identity, "{kind} {key} {}", own[key]);
        ensure!(
            own["provider"] == operation["provider"],
            "{kind} provider {}",
            own["provider"]
        );
        if kind == "commands_done" {
            ensure!(barrier.is_none(), "duplicate command barrier");
            ensure!(
                frame["last_sequence"] == sequence,
                "barrier sequence mismatch"
            );
            let count = frame["ordinary_count"].as_u64().unwrap() as usize;
            let total = count + usize::from(!frame["close_id"].is_null());
            ensure!(total == answered.len(), "barrier receipt count mismatch");
            if let Some(id) = frame["close_id"].as_str() {
                ensure!(answered.contains(id), "missing close receipt");
            }
            barrier = Some(frame);
        } else if kind == "finished" {
            if credited {
                let done = barrier.ok_or("missing command barrier")?;
                ensure!(
                    done["status"] == own["status"] && done["error_code"] == own["error"]["code"],
                    "terminal barrier mismatch"
                );
            }
            ensure!(
                accepted_sends.is_empty(),
                "accepted sends without turns: {accepted_sends:?}"
            );
            if event == "session_event" {
                for id in admitted {
                    ensure!(answered.contains(id.as_str()), "command {id} has no result");
                }
            }
            ensure!(active_turn.is_none(), "finished while a turn is active");
            ensure!(
                index + 1 == written.len(),
                "frames after finished: {written:?}"
            );
        } else {
            sequence += 1;
            ensure!(
                frame["sequence"] == sequence,
                "sequence {} where {sequence} was due",
                frame["sequence"]
            );
        }
    }
    Ok(())
}

#[test]
fn raw_output_must_match_the_operation_variant() {
    let open = json!({"type": INTERACTIVE, "session_ref": "s1", "provider": "codex"});
    let run = json!({"type": "run", "run_id": "s1", "provider": "codex"});
    // A run event that also carries the session's identity as an extension.
    let event = json!({
        "type": "event", "run_id": "s1", "session_ref": "s1", "provider": "codex",
        "sequence": 1, "kind": "started", "text": null, "activity": null,
    });
    assert!(
        check_written(
            std::slice::from_ref(&event),
            &run,
            &HashMap::new(),
            &HashSet::new()
        )
        .is_ok()
    );
    let problem = check_written(
        std::slice::from_ref(&event),
        &open,
        &HashMap::new(),
        &HashSet::new(),
    )
    .unwrap_err();
    assert!(
        problem.contains("event frame during open_session"),
        "{problem}"
    );
}

/// A `command_result` answers a command the runner has already written.
fn check_reply_sent(frame: &Value, sent: &HashMap<String, SentCommand>) -> Outcome {
    if frame["kind"] != "command_result" {
        return Ok(());
    }
    let command = &frame["data"]["command_id"];
    ensure!(
        command.as_str().is_some_and(|id| sent.contains_key(id)),
        "a result for {command} before the runner sent it"
    );
    Ok(())
}

#[test]
fn a_reply_before_its_command_fails() {
    let reply = |command: &str| json!({ "type": "session_event", "kind": "command_result", "data": { "command_id": command } });
    let sent = ["c1", "c2"]
        .into_iter()
        .map(|id| {
            (
                id.to_owned(),
                SentCommand {
                    send: false,
                    written_at: Instant::now(),
                },
            )
        })
        .collect();
    // close_beats_pending_interrupt: c3 and c4 replies before turn_started.
    for early in ["c3", "c4"] {
        assert!(
            check_reply_sent(&reply(early), &sent).is_err(),
            "{early} passed"
        );
    }
    // Commands already sent may be answered in either order.
    assert!(check_reply_sent(&reply("c2"), &sent).is_ok());
    assert!(check_reply_sent(&reply("c1"), &sent).is_ok());
    let event = json!({ "type": "session_event", "kind": "turn_started", "data": {} });
    assert!(check_reply_sent(&event, &HashMap::new()).is_ok());
}

#[test]
fn session_turns_require_distinct_accepted_sends_and_command_results() {
    let open = json!({"type": INTERACTIVE, "session_ref": "s1", "provider": "codex"});
    let finished = json!({"type":"finished","session":{
        "session_ref":"s1","provider":"codex","status":"closed","error":null,"native_session_id":null
    }});
    let frame = |sequence, kind, turn: Value, data| {
        json!({
            "type":"session_event","session_ref":"s1","provider":"codex",
            "sequence":sequence,"kind":kind,"turn_id":turn,"data":data
        })
    };
    let sent: HashMap<String, SentCommand> = ["c1", "c2"]
        .into_iter()
        .map(|id| {
            (
                id.to_owned(),
                SentCommand {
                    send: true,
                    written_at: Instant::now(),
                },
            )
        })
        .collect();
    let admitted = sent.keys().cloned().collect();
    assert!(
        check_written(
            std::slice::from_ref(&finished),
            &open,
            &sent,
            &HashSet::new()
        )
        .is_ok()
    );
    assert!(
        check_written(&[finished], &open, &sent, &admitted)
            .unwrap_err()
            .contains("has no result")
    );
    let rejected = frame(
        1,
        "command_result",
        Value::Null,
        json!({
            "command_id":"c1","outcome":"rejected",
            "error":{"code":"turn_active","message":"The turn is active."}
        }),
    );
    let start = frame(2, "turn_started", json!("t1"), json!({"command_id":"c1"}));
    assert!(
        check_written(&[rejected, start.clone()], &open, &sent, &admitted)
            .unwrap_err()
            .contains("without an unused accepted send")
    );
    let accepted = |sequence, command| {
        frame(
            sequence,
            "command_result",
            Value::Null,
            json!({"command_id":command,"outcome":"accepted","error":null}),
        )
    };
    let other = frame(4, "turn_started", json!("t2"), json!({"command_id":"c2"}));
    assert!(
        check_written(
            &[accepted(1, "c1"), start, accepted(3, "c2"), other],
            &open,
            &sent,
            &admitted
        )
        .unwrap_err()
        .contains("overlapping or reused turn")
    );
}

#[test]
fn session_expectations_reject_forbidden_events_leaks_and_missing_locks() {
    let frames = [json!({"kind":"turn_started"})];
    assert!(
        check_session_events(
            &frames,
            &json!({"absent":["turn_started"]}),
            &mut Map::new()
        )
        .is_err()
    );
    if hooks_ignored() {
        return;
    }
    for (key, value, error) in [
        (
            "redacted",
            json!(["synthetic-model"]),
            "reached a public value",
        ),
        (
            "released_locks",
            json!(["missing.lock"]),
            "was never created",
        ),
        (
            "core_stdin_closed",
            json!(true),
            "keeps core stdin open through settlement",
        ),
    ] {
        let mut case = json!({
            "operation":"session",
            "request":{"provider":"claude","approval_mode":"ask","model":"synthetic-model"},
            "adapter":{"start":[{"report":{}}]},
            "script":[{"await_event":{"kind":"session"}},{"close":{},"as":"close"}],
            "expect":{"result":{"status":"closed","error":null}}
        });
        case["expect"][key] = value;
        let problem = Case {
            case: &case,
            root: TempDir::new("session-expect"),
        }
        .session()
        .unwrap_err();
        assert!(problem.contains(error), "{problem}");
    }
}

#[cfg(unix)]
#[test]
fn session_handoff_rejects_a_fifo_within_the_startup_budget() {
    if hooks_ignored() {
        return;
    }
    let root = TempDir::new("handoff-fifo");
    let path = root.path.join("handoff");
    let native = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // A FIFO without a writer would block a synchronous open indefinitely.
    assert_eq!(unsafe { libc::mkfifo(native.as_ptr(), 0o600) }, 0);
    let core_env = confined_env(&root.path, None, &[]);
    let mut core = Core::start(Launch {
        env: core_env,
        native_env: vec![(hooks::ADAPTER.into(), path.into_os_string())],
        gate: None,
        inherit: None,
    });
    core.hello();
    let start = Instant::now();
    core.send(&json!({
        "type":INTERACTIVE,"session_ref":"s1","provider":"codex","cwd":root.path,
        "permissions":"user_cli","workspace_trusted":true,"approval_mode":"ask",
        "startup_timeout_seconds":0.1
    }));
    let limit = Duration::from_secs_f64(0.1 + common::runner_seconds("slack_seconds"));
    let Some(Line::Frame(finished)) = core.next_line(limit) else {
        panic!("handoff did not settle within the startup budget");
    };
    assert_eq!(finished["session"]["error"]["code"], "core_error");
    assert!(
        core.wait_exit(limit.saturating_sub(start.elapsed()))
            .is_some_and(|status| status.success())
    );
}

fn check_cleanup_marker_rejection(prepare: impl FnOnce(&Path) -> PathBuf) {
    if hooks_ignored() {
        return;
    }
    let root = TempDir::new("occupied-cleanup-marker");
    let target = prepare(&root.path.join("cleanup-started"));
    let contents = b"existing fixture contents";
    fs::write(&target, contents).unwrap();
    let case = Case {
        case: &json!({
            "operation":"session",
            "request":{"provider":"codex","approval_mode":"ask"},
            "adapter":{"mark_cleanup":true,"start":[{"report":{}}]},
            "script":[{"await_event":{"kind":"session"}},{"close":{},"as":"close"}],
            "expect":{"result":{"status":"failed","error":{"code":"core_error"}}}
        }),
        root,
    };
    let result = case.session();
    assert_eq!(fs::read(target).unwrap(), contents);
    result.unwrap();
}

#[test]
fn cleanup_rejects_an_existing_marker() {
    check_cleanup_marker_rejection(Path::to_path_buf);
}

#[cfg(unix)]
#[test]
fn cleanup_rejects_a_marker_symlink_without_writing_its_target() {
    check_cleanup_marker_rejection(|marker| {
        let target = marker.with_file_name("preserved");
        std::os::unix::fs::symlink(&target, marker).unwrap();
        target
    });
}

#[test]
fn a_paused_reader_burst_preserves_admitted_results_and_turn() {
    if hooks_ignored() {
        return;
    }
    let mut frames = vec![
        json!({"type":INTERACTIVE,"session_ref":"{session_ref}","provider":"claude","cwd":"{cwd}",
               "permissions":"user_cli","workspace_trusted":true,"approval_mode":"ask"}),
        json!({"type":"send","command_id":"work","text":"Synthetic task."}),
        json!({"wait_for_file":{"path":"active"}}),
    ];
    let slots = common::runner_seconds("session_queue_frames") as usize;
    let burst = slots * 2 - 1;
    let final_id = format!("burst-{}", burst - 1);
    frames.extend((0..burst).map(
        |id| json!({"type":"set_title","command_id":format!("burst-{id}"),"title":"Synthetic"}),
    ));
    frames.extend([
        json!({"touch":"burst-written"}),
        json!({"wait_for_file":{"path":"backpressure"}}),
        json!({"release_reading":true}),
        await_command(&final_id),
        json!({"type":"close","command_id":"close"}),
    ]);
    // Fill the stdout pipe before the burst so command slots cannot return
    // to the reader until the gate opens.
    let snapshot = json!({"event":{"kind":"answer_snapshot","data":{"text":"x".repeat(262_144)}}});
    let mut turn = vec![snapshot; 5];
    turn.extend([
        json!({"touch":"active"}),
        json!({"await_core":{"command_result":format!("burst-{}", slots - 1)}}),
        json!({"wait_for_file":{"path":"burst-written"}}),
        json!({"assert_core_pending":{"command_result":final_id}}),
        json!({"touch":"backpressure"}),
        json!({"await_interrupt":{}}),
    ]);
    let case = json!({
        "operation":"frames","request":{"hold_reading":true,"frames":frames},
        "adapter":{"start":[{"report":{}}],"turns":[turn]},
        "expect":{
            "commands":{"work":{"outcome":"accepted"},"close":{"outcome":"accepted"}},
            "counts":{"command_result":burst + 2,"turn_started":1,"turn_finished":1},
            "finished":{"type":"finished","session":{"status":"closed","error":null}}
        }
    });
    Case {
        case: &case,
        root: TempDir::new("protected-burst"),
    }
    .frames()
    .unwrap();
}

#[test]
fn cancel_and_eof_bypass_saturated_session_queues() {
    stop_with_saturated_session_queues(false, false);
}

#[test]
fn malformed_command_precedes_cancel_and_eof() {
    stop_with_saturated_session_queues(true, false);
}

#[test]
fn close_bypasses_occupied_result_slots() {
    stop_with_saturated_session_queues(false, true);
}

fn stop_with_saturated_session_queues(malformed: bool, close: bool) {
    if hooks_ignored() {
        return;
    }
    let slots = common::runner_seconds("session_queue_frames") as usize;
    for eof in [false, true].into_iter().filter(|eof| !close || !eof) {
        let case = json!({"adapter":{
            "start":[{"report":{}}],
            "turns":[[
                {"touch":"turn-running"},
                {"await_interrupt_request":{}},
                {"await_core":{"command_admitted":format!("i{}", slots-1)}},
                {"touch":"slots-occupied"},
                {"sleep_ms":120000}
            ]]
        }});
        let case = Case {
            case: &case,
            root: TempDir::new("occupied-command-slots"),
        };
        let mut core = case.started(Core::start_capped(
            case.adapter_launch(None).unwrap(),
            Cap {
                frames: MAX_RAW_FRAMES,
                bytes: MAX_RAW_BYTES,
            },
        ));
        core.send(&json!({
            "type":INTERACTIVE,"session_ref":"s1","provider":"claude","cwd":case.root.path,
            "permissions":"user_cli","workspace_trusted":true,"approval_mode":"ask"
        }));
        core.send(&json!({"type":"send","command_id":"work","text":"Synthetic task."}));
        case.wait_for_file(&json!({"path":"turn-running"}), GIVE_UP)
            .unwrap();
        send_interrupts(&mut core, "i", slots);
        case.wait_for_file(&json!({"path":"slots-occupied"}), GIVE_UP)
            .unwrap();
        // Fill stdin's command queue and send one additional command before
        // the stop. No slot can return while the adapter withholds its reply.
        let mut tail = interrupt_frames("queued", 0..slots + 1);
        if malformed {
            tail.push_str("{\"type\":\"interrupt\"}\n");
        }
        if close {
            tail.push_str("{\"type\":\"close\",\"command_id\":\"close\"}\n");
        } else if !eof {
            tail.push_str("{\"type\":\"cancel\"}\n");
        }
        core.send_within(tail.as_bytes(), GIVE_UP).unwrap();
        let deadline = Instant::now()
            + Duration::from_secs_f64(
                common::runner_seconds("close_grace_seconds")
                    + common::runner_seconds("slack_seconds"),
            );
        if eof {
            core.close_stdin();
        }
        let (status, error, turn) = if malformed {
            ("failed", "invalid_request", "failed")
        } else if close {
            ("closed", "provider_error", "interrupted")
        } else {
            ("cancelled", "cancelled", "interrupted")
        };
        let mut close_accepted = false;
        let mut rejected = HashSet::new();
        let mut interrupted = 0;
        loop {
            let Some(Line::Frame(frame)) =
                core.next_line(deadline.saturating_duration_since(Instant::now()))
            else {
                panic!("settlement waited for a provider reply with eof={eof}");
            };
            if frame["type"] == "finished" {
                assert_eq!(frame["session"]["status"], status, "{frame}");
                if close {
                    assert!(close_accepted);
                    assert!(frame["session"]["error"].is_null());
                } else {
                    assert_eq!(frame["session"]["error"]["code"], error, "{frame}");
                }
                break;
            }
            if frame["kind"] == "command_result" && frame["data"]["command_id"] == "close" {
                assert_eq!(frame["data"]["outcome"], "accepted");
                close_accepted = true;
            } else if frame["kind"] == "command_result" && frame["data"]["command_id"] != "work" {
                assert_eq!(frame["data"]["outcome"], "rejected");
                assert_eq!(frame["data"]["error"]["code"], error);
                assert!(rejected.insert(frame["data"]["command_id"].as_str().unwrap().to_owned()));
            }
            if frame["kind"] == "turn_finished" {
                assert_eq!(frame["data"]["outcome"], turn);
                interrupted += 1;
            }
        }
        assert_eq!(rejected, (0..slots).map(|id| format!("i{id}")).collect());
        assert_eq!(interrupted, 1);
        case.finish_core(&mut core).unwrap();
    }
}

fn send_interrupts(core: &mut Core, prefix: &str, count: usize) {
    core.send_within(interrupt_frames(prefix, 0..count).as_bytes(), GIVE_UP)
        .unwrap();
}

fn interrupt_frames(prefix: &str, ids: impl Iterator<Item = usize>) -> String {
    let mut commands = String::new();
    use std::fmt::Write as _;
    for id in ids {
        writeln!(
            commands,
            r#"{{"type":"interrupt","command_id":"{prefix}{id}"}}"#
        )
        .unwrap();
    }
    commands
}

#[test]
fn session_command_limit_rejects_the_excess_id_and_settles() {
    if hooks_ignored() {
        return;
    }
    let adapter = json!({"adapter":{"start":[{"report":{}}]}});
    let case = Case {
        case: &adapter,
        root: TempDir::new("command-limit"),
    };
    let limit = 16_384;
    let mut core = case.started(Core::start_capped(
        case.adapter_launch(None).unwrap(),
        Cap {
            frames: limit + 5,
            bytes: MAX_RAW_BYTES,
        },
    ));
    core.send(&json!({
        "type":INTERACTIVE,"session_ref":"s1","provider":"codex","cwd":case.root.path,
        "permissions":"user_cli","workspace_trusted":true,"approval_mode":"ask"
    }));
    let batch = common::runner_seconds("session_queue_frames") as usize;
    let end = Instant::now() + GIVE_UP;
    let read = || end.saturating_duration_since(Instant::now());
    assert!(
        matches!(core.next_line(read()), Some(Line::Frame(frame)) if frame["kind"] == "session")
    );
    for first in (0..=limit).step_by(batch) {
        let after = (first + batch).min(limit + 1);
        core.send_within(interrupt_frames("c", first..after).as_bytes(), read())
            .unwrap();
        for id in first..after {
            let Some(Line::Frame(frame)) = core.next_line(read()) else {
                panic!("no result for c{id}");
            };
            assert_eq!(frame["kind"], "command_result", "{frame}");
            assert_eq!(frame["data"]["command_id"], format!("c{id}"));
            let expected = if id == limit {
                json!("command_limit")
            } else {
                Value::Null
            };
            assert_eq!(frame["data"]["error"]["code"], expected);
        }
    }
    let Some(Line::Frame(finished)) = core.next_line(read()) else {
        panic!("the session did not report its command limit");
    };
    assert_eq!(finished["type"], "finished");
    assert_eq!(finished["session"]["status"], "failed");
    assert_eq!(finished["session"]["error"]["code"], "command_limit");
    assert!(matches!(core.next_line(GIVE_UP), Some(Line::Eof)));
    case.finish_core(&mut core).unwrap();
}

/// The `finished`, `frames` and `commands` expectations of a frames case.
fn check_frames(written: &[Value], expect: &Value) -> Outcome {
    if expect["no_output"] == true {
        ensure!(written.is_empty(), "frames after hello: {written:?}");
        return Ok(());
    }
    let (finished, before) = written
        .split_last()
        .filter(|(last, _)| last["type"] == "finished")
        .ok_or_else(|| format!("no finished frame: {written:?}"))?;
    ensure!(
        matches(finished, &expect["finished"]),
        "finished {finished} does not match {}",
        expect["finished"]
    );
    let mut rest = before.iter();
    for pattern in expect["frames"].as_array().into_iter().flatten() {
        ensure!(
            rest.any(|frame| matches(frame, pattern)),
            "no frame matches {pattern} in order: {written:?}"
        );
    }
    check_counts(
        written.iter().map(|frame| &frame["kind"]),
        &expect["counts"],
    )?;
    for (command, outcome) in expect["commands"].as_object().into_iter().flatten() {
        let results: Vec<&Value> = written
            .iter()
            .filter(|frame| {
                frame["kind"] == "command_result" && frame["data"]["command_id"] == *command
            })
            .collect();
        ensure!(
            results.len() == 1,
            "{command}: {} command results",
            results.len()
        );
        let data = &results[0]["data"];
        let actual = json!({"outcome": data["outcome"], "code": data["error"]["code"], "reason": data["error"]["reason"]});
        let matched = outcome.as_array().map_or_else(
            || matches(&actual, outcome),
            |alternatives| {
                alternatives
                    .iter()
                    .any(|expected| matches(&actual, expected))
            },
        );
        ensure!(matched, "{command}: {actual} did not match {outcome}");
    }
    Ok(())
}

fn check_held_wire(
    written: &[Value],
    sizes: &[usize],
    buffered: usize,
    through_result: Option<&str>,
    terminal_bytes: Option<u64>,
) -> Outcome {
    if through_result.is_some() {
        let through_turn_start = written
            .iter()
            .position(|frame| frame["kind"] == "turn_started")
            .map(|index| sizes[..=index].iter().sum());
        ensure!(
            through_turn_start == Some(buffered),
            "held pipe contains {buffered} bytes, expected the complete prefix through turn_started ({through_turn_start:?})"
        );
    }
    let mut offset = 0;
    let mut prefix = buffered;
    for (frame, size) in written.iter().zip(sizes) {
        let start = offset;
        offset += size;
        if frame["kind"] == "command_result"
            && through_result.is_some_and(|id| frame["data"]["command_id"] == id)
        {
            return Ok(());
        }
        if frame["type"] == "finished" {
            if let Some(max) = terminal_bytes {
                let extra = offset.saturating_sub(prefix) as u64;
                ensure!(
                    extra <= max,
                    "finished took {extra} wire bytes beyond the held prefix, bound {max}"
                );
            }
            break;
        } else if !matches!(
            frame["kind"].as_str(),
            Some("command_result" | "turn_started" | "turn_finished" | "notice"),
        ) {
            // The control case parks between frames. The cutoff case can
            // have one ordinary write in flight when the reader resumes.
            let within_prefix = if through_result.is_some() {
                offset <= buffered
            } else {
                start <= buffered
            };
            ensure!(
                within_prefix,
                "ordinary {} at wire byte {start} overtook control after the held boundary ({buffered} bytes)",
                frame["kind"]
            );
            prefix = prefix.max(offset);
        }
    }
    ensure!(
        through_result.is_none(),
        "no held command result for {through_result:?}"
    );
    Ok(())
}

#[test]
fn racing_command_expectations_accept_only_the_two_valid_results() {
    let expect = json!({
        "commands":{"racing":[{"outcome":"accepted"},{"outcome":"rejected","code":"turn_active"}]},
        "finished":{"type":"finished"}
    });
    for (outcome, error, valid) in [
        ("accepted", Value::Null, true),
        ("rejected", json!({"code":"turn_active"}), true),
        ("rejected", json!({"code":"invalid_request"}), false),
    ] {
        let written = [
            json!({"kind":"command_result","data":{"command_id":"racing","outcome":outcome,"error":error}}),
            json!({"type":"finished"}),
        ];
        assert_eq!(check_frames(&written, &expect).is_ok(), valid);
    }
}

fn check_counts<'a>(kinds: impl Iterator<Item = &'a Value> + Clone, expect: &Value) -> Outcome {
    for (kind, count) in expect.as_object().into_iter().flatten() {
        let found = kinds
            .clone()
            .filter(|frame_kind| frame_kind.as_str() == Some(kind.as_str()))
            .count();
        ensure!(
            Some(found as u64) == count.as_u64(),
            "{found} {kind} frames, expected {count}"
        );
    }
    Ok(())
}

fn check_error(actual: &Value, expected: &Value, context: &str) -> Outcome {
    if expected.is_null() {
        ensure!(
            actual.is_null(),
            "{context}: expected no error, got {actual}"
        );
        return Ok(());
    }
    ensure_eq(
        &actual["code"],
        &expected["code"],
        &format!("{context} error code ({actual})"),
    )?;
    for key in ["message", "reason", "tool", "remedy"] {
        if let Some(value) = expected.get(key) {
            ensure_eq(&actual[key], value, &format!("{context} error {key}"))?;
        }
    }
    if let Some(fragment) = expected["message_contains"].as_str() {
        ensure!(
            actual["message"]
                .as_str()
                .unwrap_or_default()
                .contains(fragment),
            "{context}: message {} lacks {fragment}",
            actual["message"]
        );
    }
    Ok(())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn check_source(
    name: &str,
    entries: &[Value],
    scenario: &Value,
    spec: &Value,
    workspace: &Path,
) -> Outcome {
    let launches: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry.get("argv").is_some())
        .collect();
    if let Some(invocations) = spec.get("invocations") {
        let kinds: Vec<&Value> = launches.iter().map(|entry| &entry["kind"]).collect();
        ensure_eq(&json!(kinds), invocations, &format!("{name} invocations"))?;
    }
    for (key, value) in spec["env"].as_object().into_iter().flatten() {
        let declared = scenario["record_env"]
            .as_array()
            .is_some_and(|names| names.iter().any(|name| name == key));
        ensure!(declared, "declare {key} in record_env");
        for entry in &launches {
            ensure_eq(&entry["env"][key], value, &format!("{name} {key}"))?;
        }
    }
    let runs: Vec<&&Value> = launches
        .iter()
        .filter(|entry| entry["kind"] == "run")
        .collect();
    if spec.get("run_cwd").is_some() {
        ensure!(runs.len() == 1, "{name}: expected one run");
        let cwd = PathBuf::from(runs[0]["cwd"].as_str().unwrap_or_default());
        ensure!(
            same_file(&cwd, workspace),
            "{name}: run cwd {}",
            cwd.display()
        );
    }
    if let Some(stdin) = spec.get("run_stdin") {
        let seen: Vec<&Value> = entries
            .iter()
            .filter(|entry| entry["kind"] == "run" && entry.get("stdin").is_some())
            .map(|entry| &entry["stdin"])
            .collect();
        ensure_eq(&json!(seen), &json!([stdin]), &format!("{name} stdin"))?;
    }
    for flag in ["usage_requested", "control_eof"] {
        if let Some(expected) = spec.get(flag) {
            let seen = entries.iter().any(|entry| entry[flag] == true);
            ensure_eq(&json!(seen), expected, &format!("{name} {flag}"))?;
        }
    }
    if let Some(expected) = spec.get("recorded_file") {
        check_recorded_file(name, entries, expected)?;
    }
    Ok(())
}

/// The run's `file_arg` record against `recorded_file`, checked after the
/// run finished: the content as JSON, and that the path is gone.
fn check_recorded_file(name: &str, entries: &[Value], expected: &Value) -> Outcome {
    let records: Vec<&Value> = entries
        .iter()
        .filter_map(|entry| entry.get("file_arg"))
        .collect();
    ensure!(
        records.len() == 1,
        "{name}: expected one file_arg record, got {}",
        records.len()
    );
    let path = records[0]["path"]
        .as_str()
        .ok_or(format!("{name}: the file option was absent"))?;
    ensure!(
        Path::new(path).is_absolute(),
        "{name}: the recorded path {path} is not absolute"
    );
    if let Some(json) = expected.get("json") {
        let content = records[0]["content"]
            .as_str()
            .ok_or(format!("{name}: the file was unreadable"))?;
        let parsed: Value =
            serde_json::from_str(content).map_err(|error| format!("{name}: {error}"))?;
        ensure_eq(&parsed, json, &format!("{name} recorded file"))?;
    }
    if let Some(json_text) = expected.get("json_text").and_then(Value::as_str) {
        let content = records[0]["content"]
            .as_str()
            .ok_or(format!("{name}: the file was unreadable"))?;
        check_exact_json(content, json_text, exact_json::MAX_SCHEMA_BYTES)?;
    }
    if expected["absent_after"] == true {
        // A dangling link is still an entry, so the metadata of the link
        // itself counts; only a lookup that says "not found" proves absence.
        match Path::new(path).symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err(format!("{name}: {path} still exists after the run")),
            Err(error) => return Err(format!("{name}: cannot check {path}: {error}")),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn symlink(target: &Path, path: &Path) -> Result<(), String> {
    std::os::unix::fs::symlink(target, path).map_err(|error| error.to_string())
}

#[cfg(not(unix))]
fn symlink(target: &Path, path: &Path) -> Result<(), String> {
    Err(format!(
        "symlinks need a POSIX host: {} -> {}",
        path.display(),
        target.display()
    ))
}

/// Split a `/`-separated case path into components below `root`.
fn below(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

fn discover(case: &Value) -> Outcome {
    let root = TempDir::new("discovery");
    let root = &root.path;
    let request = &case["request"];
    let expand = |value: &str| value.replace("{root}", &root.to_string_lossy());
    for directory in request["directories"].as_array().into_iter().flatten() {
        fs::create_dir_all(below(root, directory.as_str().unwrap())).unwrap();
    }
    for name in request["files"].as_array().into_iter().flatten() {
        let path = below(root, name.as_str().unwrap());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        executable::write(&path, b"fixture").unwrap();
    }
    for link in request["symlinks"].as_array().into_iter().flatten() {
        let path = below(root, link["path"].as_str().unwrap());
        let target = below(root, link["target"].as_str().unwrap());
        symlink(&target, &path)?;
    }
    let mut env = Environment::new();
    for (key, value) in request["env"].as_object().into_iter().flatten() {
        let value = match value {
            Value::Array(items) => {
                std::env::join_paths(items.iter().map(|item| expand(item.as_str().unwrap())))
                    .map_err(|error| error.to_string())?
            }
            other => expand(other.as_str().unwrap()).into(),
        };
        env.insert(key.into(), value);
    }
    let host = Host {
        platform: Platform::parse(request["platform"].as_str().unwrap()).unwrap(),
        machine: request["machine"].as_str().unwrap_or("x64").to_owned(),
        system_bin_dirs: request["system_bin_dirs"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|dir| PathBuf::from(expand(dir.as_str().unwrap())))
            .collect(),
        mac_applications: root.join("Applications"),
    };
    let provider = Provider::parse(request["provider"].as_str().unwrap()).unwrap();
    let found = discovery::candidates(provider, &env, &host);
    let expected: Vec<PathBuf> = case["expect"]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| below(root, name.as_str().unwrap()))
        .collect();
    ensure!(
        found == expected,
        "candidates {found:?}, expected {expected:?}"
    );
    Ok(())
}

enum Verdict {
    Pass,
    Skip(String),
    Fail(String),
}

/// Why a case may be skipped here: a host exclusion, the release rule,
/// then features this build does not ship, in that order (the Python
/// runner's order). Any other skip is a defect, never a pass.
fn expected_skip(case: &Value, release: bool) -> Option<String> {
    let excluded = excluded_tags(case);
    if !excluded.is_empty() {
        return Some(format!("not for this host ({})", excluded.join(", ")));
    }
    if release && needs_debug_core(case, cfg!(windows)) {
        return Some(NEEDS_DEBUG_CORE.to_owned());
    }
    let shipped = expected_features(release);
    let missing: Vec<&str> = case["requires"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|feature| !shipped.iter().any(|listed| listed == feature))
        .collect();
    (!missing.is_empty()).then(|| format!("the build does not ship {}", missing.join(", ")))
}

/// The features a build of this kind must list, from the shared list
/// rather than the core under test.
fn expected_features(release: bool) -> Vec<String> {
    expected_features_of(if release { "release" } else { "debug" })
}

fn expected_features_of(key: &str) -> Vec<String> {
    let path = repository().join("tests/conformance/core-features.json");
    let listed: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    serde_json::from_value(listed[key].clone()).unwrap()
}

/// The test seam features only debug builds list (`debug_only`).
fn debug_only_features() -> Vec<String> {
    expected_features_of("debug_only")
}

#[test]
fn hello_leaves_abandoned_profile_directories_alone() {
    if release_core().is_some() {
        return;
    }
    let root = TempDir::new("profile-hello");
    #[cfg(unix)]
    let pool = {
        // SAFETY: getuid takes no arguments and returns the account ID.
        let uid = unsafe { libc::getuid() };
        root.path
            .join(format!("agent-subprocess-claude-profiles-{uid}"))
    };
    #[cfg(windows)]
    let pool = root.path.join("agent-subprocess-claude-profiles");
    platform::create_private_directory(&pool).unwrap();
    let abandoned = pool.join("0");
    platform::create_private_directory(&abandoned).unwrap();
    let sentinel = abandoned.join("sentinel");
    fs::write(&sentinel, b"preserve").unwrap();
    let mut lock = fs::OpenOptions::new();
    lock.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        lock.mode(0o600);
    }
    lock.open(pool.join("0.lock")).unwrap();
    let core = Core::start(Launch {
        env: confined_env(&root.path, None, &[]),
        native_env: vec![("TMPDIR".into(), root.path.as_os_str().into())],
        gate: None,
        inherit: None,
    });
    core.hello();
    assert_eq!(fs::read(sentinel).unwrap(), b"preserve");
}

/// The features the core under test lists in `hello.features`, read once.
fn core_features() -> &'static [String] {
    static FEATURES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    FEATURES.get_or_init(|| {
        let root = TempDir::new("features");
        let core = Core::start(Launch {
            env: confined_env(&root.path, None, &[]),
            native_env: Vec::new(),
            gate: None,
            inherit: None,
        });
        let hello = core.hello();
        hello["features"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|feature| feature.as_str().map(str::to_owned))
            .collect()
    })
}

/// Compare every observed skip and its reason with the expected ones.
fn check_skips(observed: &[(String, String)], expected: &[(String, String)]) -> Result<(), String> {
    let unexpected: Vec<_> = observed
        .iter()
        .filter(|skip| !expected.contains(skip))
        .collect();
    let missing: Vec<_> = expected
        .iter()
        .filter(|skip| !observed.contains(skip))
        .collect();
    if unexpected.is_empty() && missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "skips differ from the host and release exclusions: unexpected {unexpected:?}, missing {missing:?}"
    ))
}

fn run_case(case: &Value, release: bool) -> Verdict {
    if let Some(reason) = expected_skip(case, release) {
        return Verdict::Skip(reason);
    }
    let outcome = match case["operation"].as_str() {
        Some("discover") => discover(case),
        Some(operation) => {
            let case = Case {
                case,
                root: TempDir::new("case"),
            };
            match operation {
                "run" => case.run(),
                "frames" => case.frames(),
                "list_providers" => case.inventory(),
                "session" => case.session(),
                other => Err(format!("no driver for {other} cases yet")),
            }
        }
        None => Err("case without operation".to_owned()),
    };
    match outcome {
        Ok(()) => Verdict::Pass,
        Err(message) => Verdict::Fail(message),
    }
}

#[test]
fn case_evidence_selects_simulated_hosts_and_tracks_removed_rows() {
    let cases: HashMap<_, _> = load_cases().into_iter().collect();
    let verified = &cases["reports/codex_persistent_macos"];
    let unverified = &cases["reports/codex_persistent"];
    for os in ["darwin", "linux", "win32"] {
        assert_ne!(
            evidence_allows(verified, os, run_evidence()),
            evidence_allows(unverified, os, run_evidence())
        );
    }
    assert!(evidence_allows(verified, "linux", run_evidence()));
    let registry = fake_cli::schemas::registry().unwrap();
    let schema = fake_cli::schemas::validator(&registry, "conformance-case.schema.json").unwrap();
    for (name, case) in &cases {
        let Some(conditions) = case["run_evidence"].as_array() else {
            continue;
        };
        assert!(schema.is_valid(case), "{name}");
        assert!(
            !case["tags"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|tag| tag == "macos_only" || tag == "non_macos")
        );
        for condition in conditions
            .iter()
            .filter(|condition| condition["present"] == true)
        {
            let rows: Vec<_> = run_evidence()
                .iter()
                .filter(|row| !evidence_row_matches(condition, "linux", row))
                .cloned()
                .collect();
            assert!(!evidence_allows(case, "linux", &rows), "{name}");
        }
        let mut malformed = case.clone();
        malformed["run_evidence"][0]["present"] = json!("true");
        assert!(!schema.is_valid(&malformed), "{name}");
    }
}

/// A core that stops listing a shipped feature fails here instead of
/// skipping that feature's cases.
#[test]
fn the_core_lists_the_features_of_its_build() {
    assert_eq!(core_features(), expected_features(hooks_ignored()));
    let seam = debug_only_features();
    assert!(!seam.is_empty(), "the debug-only list names the test seam");
    assert!(
        expected_features(true)
            .iter()
            .all(|feature| !seam.contains(feature)),
        "a release build lists a debug-only feature"
    );
}

#[test]
fn an_old_sdk_can_run_with_the_interactive_seam_present() {
    let path = repository().join("tests/conformance/cases/argv/codex_inline_prompt.json");
    let mut case: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let root = TempDir::new("old-sdk");
    // An ordinary run never reads the adapter file, including on a debug core.
    case["setup"]["host_env"][hooks::ADAPTER] = json!(root.path.join("missing.json"));
    assert_eq!(
        core_features()
            .iter()
            .any(|feature| feature == "x_test_interactive"),
        !hooks_ignored()
    );
    Case { case: &case, root }.run().unwrap();
}

#[test]
fn ephemeral_sessions_check_the_complete_version_banner() {
    let fixtures = repository().join("tests/conformance/cases/session");
    let mut failures = Vec::new();
    for (provider, minimum, newer) in [
        ("claude", "2.1.346", "2.1.1000"),
        ("codex", "0.177.4", "0.178.1000000000"),
    ] {
        let fixture = |name| -> Value {
            let path = fixtures.join(format!("{provider}_ephemeral_{name}.json"));
            serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
        };
        let open = fixture("session");
        let refuse = fixture("unverified_version");
        let banner = |version: &str| match provider {
            "claude" => format!("{version} (Claude Code)"),
            _ => format!("codex-cli {version}"),
        };
        // The fake appends LF, so a trailing CR here produces CRLF.
        for (output, accepted) in [
            (banner(minimum), true),
            (format!("{}\r", banner(minimum)), true),
            (banner(&format!("{minimum}+build.1")), false),
            (banner(&format!("0{minimum}")), false),
            (format!(" {} ", banner(minimum)), false),
            (format!("\n{}\n", banner(minimum)), false),
            (banner(newer), true),
            (banner("3.0.4294967296"), false),
        ] {
            let mut case = if accepted {
                open.clone()
            } else {
                refuse.clone()
            };
            case["fake"][provider]["version"] = json!(output);
            let case = Case {
                case: &case,
                root: TempDir::new("ephemeral-banner"),
            };
            if let Err(error) = case.session() {
                failures.push(format!("{output:?}: {error}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A seam case joins the release skip set like a hook case, while a case
/// that only needs a production feature the build lacks stays a feature
/// skip, which a strict release comparison rejects.
#[test]
fn a_seam_case_needs_the_debug_core() {
    let seam = json!({"operation": "session", "requires": ["session", "x_test_interactive"]});
    assert_eq!(
        expected_skip(&seam, true).as_deref(),
        Some(NEEDS_DEBUG_CORE)
    );
    let production = json!({"operation": "session", "requires": ["no_such_production_feature"]});
    assert!(!needs_debug_core(&production, cfg!(windows)));
    assert_eq!(
        expected_skip(&production, true).as_deref(),
        Some("the build does not ship no_such_production_feature")
    );
}

#[test]
fn windows_release_runs_rejected_resumes_without_a_scratch_profile() {
    let path = repository().join("tests/conformance/cases");
    let case =
        |name| -> Value { serde_json::from_slice(&fs::read(path.join(name)).unwrap()).unwrap() };
    assert!(!needs_debug_core(
        &case("errors/resume_id_not_canonical.json"),
        true
    ));
    assert!(!needs_debug_core(
        &case("errors/codex_resume_missing_cd.json"),
        true
    ));
    assert!(needs_debug_core(
        &case("argv/codex_resume_prompt_only.json"),
        true
    ));
}

#[test]
fn conformance_cases() {
    // Build the fake once before the workers start.
    fake_cli();
    let filter = std::env::var("CONFORMANCE_FILTER").unwrap_or_default();
    let cases: Vec<(String, Value)> = load_cases()
        .into_iter()
        .filter(|(name, _)| name.contains(&filter))
        .collect();
    assert!(!cases.is_empty(), "no conformance cases matched");
    let release = hooks_ignored();
    // Every skip this host and build may have, from the case data alone.
    let expected: Vec<(String, String)> = cases
        .iter()
        .filter_map(|(name, case)| Some((name.clone(), expected_skip(case, release)?)))
        .collect();
    let pending = Mutex::new(cases.into_iter());
    let verdicts = Mutex::new(Vec::new());
    let workers = std::thread::available_parallelism().map_or(4, |count| count.get().clamp(2, 8));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let Some((name, case)) = pending.lock().unwrap().next() else {
                        return;
                    };
                    common::record::case(&name);
                    let verdict = run_case(&case, release);
                    verdicts.lock().unwrap().push((name, verdict));
                }
            });
        }
    });
    let mut verdicts = verdicts.into_inner().unwrap();
    verdicts.sort_by(|a, b| a.0.cmp(&b.0));
    let (mut passed, mut skipped, mut failures) = (0, 0, Vec::new());
    for (name, verdict) in &verdicts {
        match verdict {
            Verdict::Pass => passed += 1,
            Verdict::Skip(reason) => {
                skipped += 1;
                println!("skip {name}: {reason}");
            }
            Verdict::Fail(message) => failures.push(format!("{name}: {message}")),
        }
    }
    println!(
        "conformance: {passed} passed, {skipped} skipped, {} failed",
        failures.len()
    );
    assert!(
        failures.is_empty(),
        "failed cases:\n{}",
        failures.join("\n")
    );
    let observed: Vec<(String, String)> = verdicts
        .iter()
        .filter_map(|(name, verdict)| match verdict {
            Verdict::Skip(reason) => Some((name.clone(), reason.clone())),
            _ => None,
        })
        .collect();
    check_skips(&observed, &expected).unwrap_or_else(|problem| panic!("{problem}"));
    if release {
        let left_out: Vec<String> = observed
            .iter()
            .filter(|(_, reason)| reason == NEEDS_DEBUG_CORE)
            .map(|(name, _)| name.clone())
            .collect();
        compare_skip_sets(&left_out);
    }
}

/// Log the release skip set, record it, or check it against a recorded one,
/// so the `cargo test --release` run and the packaged smoke prove one set.
fn compare_skip_sets(skipped: &[String]) {
    println!(
        "release skip set ({}): {}",
        skipped.len(),
        skipped.join(" ")
    );
    let listed: String = skipped.iter().map(|name| format!("{name}\n")).collect();
    if let Some(path) = std::env::var_os(SKIP_RECORD) {
        fs::write(&path, &listed).expect("record the release skip set");
    }
    if let Some(path) = std::env::var_os(SKIP_EXPECT) {
        check_skip_set(&listed, Path::new(&path)).unwrap_or_else(|problem| panic!("{problem}"));
    }
}

/// Compare a listed skip set with the record at `path`; a missing or
/// unreadable record is a failure, never a pass.
fn check_skip_set(listed: &str, path: &Path) -> Result<(), String> {
    let recorded = fs::read_to_string(path).map_err(|error| {
        format!(
            "read the recorded release skip set {}: {error}",
            path.display()
        )
    })?;
    if listed != recorded {
        return Err(format!(
            "this release skip set differs from the recorded one:\n{listed}recorded:\n{recorded}"
        ));
    }
    Ok(())
}

#[test]
fn a_skip_for_any_other_reason_fails() {
    let skip = |name: &str, reason: &str| (name.to_owned(), reason.to_owned());
    let expected = [
        skip("a", NEEDS_DEBUG_CORE),
        skip("b", "not for this host (windows)"),
    ];
    assert!(check_skips(&expected, &expected).is_ok());
    let unexpected = [
        expected[0].clone(),
        expected[1].clone(),
        skip("c", "setup failed"),
    ];
    assert!(
        check_skips(&unexpected, &expected).is_err(),
        "an unexpected skip passed"
    );
    let reason = [skip("a", "setup failed"), expected[1].clone()];
    assert!(
        check_skips(&reason, &expected).is_err(),
        "a skip with another reason passed"
    );
    assert!(
        check_skips(&expected[..1], &expected).is_err(),
        "a missing skip passed"
    );
}

#[test]
fn a_release_skip_set_must_match_an_existing_record() {
    let directory = TempDir::new("skip-record");
    let record = directory.path.join("release-skips.txt");
    let missing = check_skip_set("a\n", &record);
    assert!(missing.is_err(), "a missing record passed");
    fs::write(&record, "a\nb\n").expect("write the record");
    assert!(check_skip_set("a\nb\n", &record).is_ok());
    let smaller = check_skip_set("a\n", &record);
    assert!(smaller.is_err(), "a smaller set passed");
    let larger = check_skip_set("a\nb\nc\n", &record);
    assert!(larger.is_err(), "a larger set passed");
}

/// Whether an environment variable name is one that confines discovery.
/// Windows treats names case-insensitively, so `Path` or `LocalAppData` would
/// replace the confined value there. The fold is the core's own
/// (`platform::environment` upper-cases with Unicode rules), so `ſ` reads as `S`.
fn confines_discovery(key: &str, case_insensitive: bool) -> bool {
    let key = if case_insensitive {
        key.to_uppercase()
    } else {
        key.to_owned()
    };
    std::iter::once("PATH")
        .chain(common::discovery_roots())
        .any(|reserved| key == reserved)
}

#[test]
fn reserved_environment_names_match_case_insensitively_on_windows() {
    for name in [
        "PATH",
        "Path",
        "path",
        "LocalAppData",
        "userprofile",
        "Home",
        "CODEX_INſTALL_DIR",
    ] {
        assert!(
            confines_discovery(name, true),
            "{name} is reserved on Windows"
        );
    }
    // On a case-sensitive host only the exact names are the confined ones.
    assert!(confines_discovery("PATH", false));
    assert!(confines_discovery("LOCALAPPDATA", false));
    assert!(!confines_discovery("Path", false));
    assert!(!confines_discovery("UNRELATED", true));
}

/// The `sdk` area is for the SDK runners: nothing under it may reach `run_case`.
#[test]
fn sdk_cases_are_never_wire_cases() {
    let sdk = repository().join("tests/conformance/sdk");
    assert!(
        fs::read_dir(&sdk).expect("the sdk area").next().is_some(),
        "the sdk area is empty, so this check proves nothing"
    );
    let routed = case_files();
    assert!(!routed.is_empty());
    for (name, path) in routed {
        assert!(!path.starts_with(&sdk), "{name} is read from the sdk area");
        assert!(
            path.starts_with(repository().join("tests/conformance/cases")),
            "{name} is read from outside the cases area"
        );
    }
}

#[test]
fn workspace_roots_reject_codex_ancestors_with_a_confined_home() {
    let root = TempDir::new("config-free");
    let cwd = root.path.join("nested/workspace");
    fs::create_dir_all(&cwd).unwrap();
    assert!(common::workspace::config_free(&cwd));
    fs::write(root.path.join(".codex"), "synthetic").unwrap();
    assert!(!common::workspace::config_free(&cwd));
}

/// The raw driver's hold really stops draining: while it lasts, a core
/// whose provider flooded output cannot write `finished`, so it stays alive;
/// once released it writes a successful `finished`, ends stdout and exits 0.
#[test]
fn a_held_reader_stops_draining_core_output() {
    let flood = json!({ "fake": { "codex": {
        "version": "codex-cli 0.171.0",
        "account": { "result": { "account": { "type": "chatgpt", "planType": "prolite" }, "requiresOpenaiAuth": true } },
        "run": { "steps": [
            { "read_stdin": {} },
            { "emit": { "type": "turn.started" }, "repeat": 20000 },
            { "emit": { "type": "item.completed", "item": { "type": "agent_message", "text": "Ready." } } },
            { "emit": { "type": "turn.completed", "usage": { "output_tokens": 1 } } },
            { "touch": "flood.done" },
        ] },
    } } });
    let case = Case {
        case: &flood,
        root: TempDir::new("hold"),
    };
    let workspace = case.root.path.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let hold = OpenOnDrop(Gate::closed());
    let mut core = case.started(Core::start(case.launch(Some(hold.0.clone()))));
    core.send(&json!({
        "type": "run", "run_id": run_id(), "provider": "codex",
        "cwd": workspace.to_string_lossy(), "prompt": "Follow the synthetic instructions.",
        "permissions": "prompt_only", "deadline_seconds": 30,
        "executable": case.executables()["codex"],
    }));
    let done = case.root.path.join("flood.done");
    assert!(common::eventually(GIVE_UP, || done.exists()));
    assert!(
        core.wait_exit(Duration::from_secs(2)).is_none(),
        "the core finished while the runner held its stdout"
    );
    hold.0.open();
    let finished = loop {
        match core.next_line(GIVE_UP) {
            Some(Line::Frame(frame)) if frame["type"] == "finished" => break frame,
            Some(Line::Frame(_)) => {}
            other => panic!("expected finished after the release, got {other:?}"),
        }
    };
    assert_eq!(finished["result"]["status"], "succeeded", "{finished}");
    assert!(
        matches!(core.next_line(GIVE_UP), Some(Line::Eof)),
        "stdout did not end after finished"
    );
    let status = core
        .wait_exit(GIVE_UP)
        .expect("the core exits once released");
    assert!(status.success(), "the core exited with {status}");
}

/// A raw case's writes and reads stay within its budget: a core that stops
/// reading stdin fails the write in time, and a flood of small or large
/// frames stops at the frame cap or the byte budget.
#[test]
fn raw_io_stays_bounded() {
    struct Stuck;
    impl std::io::Write for Stuck {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            std::thread::sleep(Duration::from_secs(3600));
            Ok(0)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let started = Instant::now();
    let (sink, written) = common::write_within(Stuck, b"{}\n".to_vec(), Duration::from_millis(200));
    assert!(sink.is_none() && written.is_err(), "a blocked write passed");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the write held the runner"
    );

    // Many small frames stop at the frame cap.
    let small = json!({ "emit": { "type": "turn.started" }, "repeat": 2000 });
    let cap = Cap {
        frames: 50,
        bytes: MAX_RAW_BYTES,
    };
    let (frames, excess) = flood_until_cap(small, cap);
    assert_eq!(frames, 50, "frames before the cap");
    assert!(excess.contains("more than 50 frames"), "{excess}");

    // Large frames below the frame cap stop at the byte budget.
    let text = "x".repeat(64 * 1024);
    let large = json!({
        "emit": { "type": "item.completed", "item": { "type": "agent_message", "text": text } },
        "repeat": 200,
    });
    let cap = Cap {
        frames: MAX_RAW_FRAMES,
        bytes: 1024 * 1024,
    };
    let started = Instant::now();
    let (frames, excess) = flood_until_cap(large, cap);
    assert!(
        frames < 20,
        "{frames} large frames read past a 1 MiB budget"
    );
    assert!(excess.contains("more than 1048576 bytes"), "{excess}");
    assert!(
        started.elapsed() < GIVE_UP,
        "the byte cap did not end the read in time"
    );
}

/// Run a codex flood of `step` against a core capped by `cap`: the frames
/// read before the cap and the invalid line that reported it, after which
/// the reader must stop.
fn flood_until_cap(step: Value, cap: Cap) -> (usize, String) {
    let flood = json!({ "fake": { "codex": {
        "version": "codex-cli 0.171.0",
        "account": { "result": { "account": { "type": "chatgpt", "planType": "prolite" }, "requiresOpenaiAuth": true } },
        "run": { "steps": [
            { "read_stdin": {} },
            step,
            { "emit": { "type": "turn.completed", "usage": { "output_tokens": 1 } } },
        ] },
    } } });
    let case = Case {
        case: &flood,
        root: TempDir::new("flood"),
    };
    let workspace = case.root.path.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut core = case.started(Core::start_capped(case.launch(None), cap));
    core.send(&json!({
        "type": "run", "run_id": run_id(), "provider": "codex",
        "cwd": workspace.to_string_lossy(), "prompt": "Follow the synthetic instructions.",
        "permissions": "prompt_only", "deadline_seconds": 30,
        "executable": case.executables()["codex"],
    }));
    let mut frames = 0;
    let excess = loop {
        match core.next_line(GIVE_UP) {
            Some(Line::Frame(_)) => frames += 1,
            Some(Line::Invalid(text)) => break text,
            other => panic!("the flood ended without reaching the cap: {other:?}"),
        }
    };
    assert!(
        matches!(core.next_line(Duration::from_secs(1)), Some(Line::Eof)),
        "the reader kept reading past the cap"
    );
    (frames, excess)
}

#[test]
fn live_run_event_releases_the_fake_producer_before_completion() {
    let tail =
        json!({"type":"result","subtype":"success","is_error":false,"result":"After completion"});
    let checkpoint = json!({"kind":"answer_delta","text":"Before completion"});
    let delta = json!({"type":"stream_event","event":{
        "type":"content_block_delta","delta":{"type":"text_delta","text":"Before completion"}
    }});
    let mut spec = json!({
        "request": {"provider":"claude","prompt":{"text":"Synthetic request"}},
        "fake": {"claude": {
            "account": {"result":{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"pro"}},
            "run": {"steps":[
                {"read_stdin":{}},
                {"emit":{"type":"system","subtype":"init","tools":[],"mcp_servers":[]}},
                {"emit":delta},
                {"wait_for_file":"complete","timeout_ms":15000},
                {"emit":tail},
            ]}
        }},
        "expect": {"result":{"status":"succeeded","text":"After completion"}},
    });
    let run = |spec: &Value, release| {
        let case = Case {
            case: spec,
            root: TempDir::new("run-producer-barrier"),
        };
        let mut barrier = RunProducerBarrier::new(
            checkpoint.clone(),
            case.case_path("complete").unwrap(),
            release,
        );
        let mut launch = case.launch(None);
        launch.native_env.push((
            hooks::WRITER_GATE.into(),
            case.root.path.as_os_str().to_owned(),
        ));
        fs::write(case.root.path.join("resume"), []).unwrap();
        let result = case.run_with_barrier(|_, _| Core::start(launch), Some(&mut barrier));
        if result.is_ok() {
            assert_eq!(
                case.root.path.join("writer-paused").exists(),
                !hooks_ignored()
            );
        }
        result
    };
    run(&spec, true).unwrap();

    let mut held = spec.clone();
    // Let the core end the held run before the fake's own wait expires.
    held["request"]["deadline_seconds"] = json!(6);
    held["expect"]["result"] = json!({"status":"timed_out","text":null,"error":{"code":"timeout"}});
    run(&held, false).unwrap();

    // A terminal frame alone must never satisfy the live checkpoint.
    spec["fake"]["claude"]["run"]["steps"] = json!([{"emit":tail}]);
    assert_eq!(
        run(&spec, true).unwrap_err(),
        "the fake run finished before the live checkpoint"
    );
}

/// A release core ignores every test hook. Runs only against the prebuilt
/// core named by `AGENT_SUBPROCESS_RELEASE_CORE`, because a debug core
/// honors the hooks. The hooks set here would panic the run, fail the
/// Windows job, refuse the persistent session and redirect discovery if the
/// core read them.
#[test]
fn release_core_ignores_test_hooks() {
    if !hooks_ignored() {
        println!("skip: set {} to test a release core", common::RELEASE_CORE);
        return;
    }
    let root = TempDir::new("hooks");
    let workspace = root.path.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut env = confined_env(&root.path, None, &[]);
    for hook in [
        hooks::PANIC_ON_ACTIVITY,
        hooks::FAIL_JOB,
        hooks::FAIL_ASSIGN,
    ] {
        env.push((hook.to_owned(), "1".to_owned()));
    }
    env.push((hooks::EVIDENCE_OFF.to_owned(), "claude:session".to_owned()));
    let mut core = Core::start(Launch {
        env,
        native_env: Vec::new(),
        gate: None,
        inherit: None,
    });
    assert!(
        core.hello()["features"]
            .as_array()
            .unwrap()
            .contains(&json!("output_schema"))
    );
    let help = concat!(
        include_str!("../../../../../tests/conformance/help/claude.txt"),
        "\n",
        include_str!("../../../../../tests/conformance/help/claude-auth-status.txt"),
    );
    let scenario = json!({
        "help": { "raw": help },
        "account": { "result": {
            "loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty", "subscriptionType": "pro"
        } },
        "run": { "expect_argv": {"prefix": ["--print", "--input-format", "text"], "absent": ["--json-schema", "--no-session-persistence"]}, "steps": [
            { "read_stdin": {} },
            { "emit": { "type": "system", "subtype": "init", "tools": [], "mcp_servers": [] } },
            { "emit": { "type": "result", "subtype": "success", "is_error": false, "result": "Ready.", "structured_output": {"n": 1} } }
        ] }
    });
    core.send(&json!({
        "type": "run",
        "run_id": run_id(),
        "provider": "claude",
        "cwd": workspace.to_string_lossy(),
        "prompt": "Follow the synthetic instructions.",
        "permissions": "prompt_only",
        "session": "persistent",
        "deadline_seconds": run_deadline(),
        "executable": fake_override(&root.path, "claude", &scenario),
    }));
    let (mut activity, mut result) = (false, None);
    while let Some(Line::Frame(frame)) = core.next_line(GIVE_UP) {
        activity |= frame["kind"] == "activity";
        if frame["type"] == "finished" {
            result = Some(frame["result"].clone());
            break;
        }
    }
    let result = result.expect("the release core sent finished");
    assert!(activity, "the run produced no activity event");
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(result["text"], "Ready.");
    assert!(result.get("structured_output").is_none());
    let status = core
        .wait_exit(Duration::from_secs(10))
        .expect("the core exits after finished");
    assert!(status.success(), "the core exited with {status}");
}

/// An explicit null `resume_session_id` is not absence: the core refuses
/// the frame before it looks for a provider. A wire-only check, because an
/// SDK request has no way to send null for a field it omits when unset.
#[test]
fn explicit_null_resume_id_is_refused_before_discovery() {
    let root = TempDir::new("null-resume");
    let workspace = root.path.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut core = Core::start(Launch {
        env: confined_env(&root.path, None, &[]),
        native_env: Vec::new(),
        gate: None,
        inherit: None,
    });
    core.hello();
    let scenario = json!({ "version": "codex-cli 0.174.0", "run": { "steps": [] } });
    let id = run_id();
    core.send(&json!({
        "type": "run",
        "run_id": id,
        "provider": "codex",
        "cwd": workspace.to_string_lossy(),
        "prompt": "Follow the synthetic instructions.",
        "permissions": "prompt_only",
        "session": "persistent",
        "resume_session_id": null,
        "deadline_seconds": run_deadline(),
        "executable": fake_override(&root.path, "codex", &scenario),
    }));
    // The refusal is the only frame: no event before it, nothing after it.
    let frame = match core.next_line(GIVE_UP) {
        Some(Line::Frame(frame)) => frame,
        other => panic!("expected finished, got {other:?}"),
    };
    assert_eq!(frame["type"], "finished", "{frame}");
    let result = &frame["result"];
    assert_eq!(result["run_id"], id, "{frame}");
    assert_eq!(result["provider"], "codex", "{frame}");
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(result["error"]["code"], "invalid_request", "{result}");
    assert!(
        matches!(core.next_line(GIVE_UP), Some(Line::Eof)),
        "the core wrote after finished"
    );
    let status = core
        .wait_exit(Duration::from_secs(10))
        .expect("the core exits after finished");
    assert!(status.success(), "the core exited with {status}");
    let observed = observations(&root.path.join("codex.observations.jsonl")).unwrap();
    assert!(observed.is_empty(), "the CLI was probed: {observed:?}");
}

#[test]
fn raw_max_turns_checks_exact_numbers_and_refuses_combinations_before_launch() {
    let root = TempDir::new("max-turns-raw");
    let workspace = root.path.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let scenario = json!({"run":{"steps":[]}});
    let executable = fake_override(&root.path, "codex", &scenario);
    let max_token = format!("1.{}", "0".repeat(62));
    let oversized_token = format!("{max_token}0");
    for (number, timeout, policy, expected) in [
        ("1", 2, None, "limit_unsupported"),
        ("1.0", 2, None, "limit_unsupported"),
        ("1e0", 2, None, "limit_unsupported"),
        ("1", -1, None, "invalid_request"),
        ("1", -1, Some("auto_approve"), "invalid_request"),
        ("1", 2, Some("malformed"), "invalid_request"),
        (&max_token, 2, None, "limit_unsupported"),
        (&oversized_token, 2, None, "invalid_request"),
        ("1.0000000000000000001", 2, None, "invalid_request"),
        ("null", 2, None, "invalid_request"),
        ("2147483648", 2, None, "invalid_request"),
    ] {
        let mut core = Core::start(Launch {
            env: confined_env(&root.path, None, &[]),
            native_env: Vec::new(), gate: None, inherit: None,
        });
        core.hello();
        let mut request = json!({
            "type":"run", "run_id":run_id(), "provider":"codex", "cwd":workspace,
            "prompt":"Synthetic.", "permissions":"prompt_only", "deadline_seconds":run_deadline(),
            "approval_timeout_seconds":timeout, "executable":executable,
        });
        if let Some(policy) = policy {
            request["approval_policy"] = json!(policy);
        }
        let request = request.to_string();
        let request = request.strip_suffix('}').unwrap();
        core.send_raw(format!("{request},\"max_turns\":{number}}}\n").as_bytes()).unwrap();
        let Some(Line::Frame(frame)) = core.next_line(GIVE_UP) else {
            panic!("expected terminal result");
        };
        assert_eq!(frame["type"], "finished", "{frame}");
        assert_eq!(frame["result"]["error"]["code"], expected, "{frame}");
        if expected == "limit_unsupported" {
            assert!(frame["result"]["error"]["remedy"].is_string(), "{frame}");
        }
        assert!(core.wait_exit(Duration::from_secs(10)).unwrap().success());
    }
    let observed = observations(&root.path.join("codex.observations.jsonl")).unwrap();
    assert!(observed.is_empty(), "the CLI was probed: {observed:?}");
}

/// How the fake records an environment value: text, or hex bytes.
#[cfg(unix)]
fn recorded(value: &std::ffi::OsStr) -> Value {
    use std::os::unix::ffi::OsStrExt;
    value.to_str().map_or_else(
        || {
            let hex: String = value
                .as_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            json!({ "hex": hex })
        },
        |text| json!(text),
    )
}

/// Native bytes survive end to end: the core discovers the fake in a PATH
/// entry that is not Unicode, where the file system allows one, and the fake
/// receives that PATH and an allowlisted value that is not Unicode byte for
/// byte.
#[cfg(unix)]
#[test]
fn native_path_entries_and_values_reach_the_provider() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    if hooks_ignored() {
        // Without the confinement hooks, discovery could start a real CLI.
        println!("skip: {NEEDS_DEBUG_CORE}");
        return;
    }
    let root = TempDir::new("native");
    // APFS refuses names that are not UTF-8; there only the value is native.
    let directory = [OsStr::from_bytes(b"bin-\xe9"), OsStr::new("bin")]
        .into_iter()
        .map(|name| root.path.join(name))
        .find(|directory| fs::create_dir(directory).is_ok())
        .unwrap();
    let binary = directory.join("codex");
    executable::copy(fake_cli(), &binary).unwrap();
    let scenario = json!({ "version": "codex-cli 0.174.0", "record_env": ["LC_ALL", "PATH"] });
    let sidecar = directory.join("codex.scenario.json");
    write_scenario(&sidecar, &scenario, "observations.jsonl");
    let mut core = Core::start(Launch {
        env: confined_env(&root.path, None, &[]),
        native_env: vec![
            ("PATH".into(), directory.clone().into_os_string()),
            ("LC_ALL".into(), OsStr::from_bytes(b"caf\xe9").to_owned()),
        ],
        gate: None,
        inherit: None,
    });
    core.hello();
    core.send(&json!({
        "type": "list_providers",
        "include_usage": false,
        "deadline_seconds": inventory_deadline(),
        "executables": {},
    }));
    let finished = match core.next_line(GIVE_UP) {
        Some(Line::Frame(frame)) if frame["type"] == "finished" => frame,
        other => panic!("expected finished, got {other:?}"),
    };
    let codex = &finished["providers"][0];
    assert_eq!(
        codex["executable"],
        json!(binary.to_string_lossy()),
        "{codex}"
    );
    let entries = observations(&directory.join("observations.jsonl")).unwrap();
    assert!(!entries.is_empty(), "the fake was not started");
    for entry in entries {
        assert_eq!(entry["env"]["LC_ALL"], json!({ "hex": "636166e9" }));
        assert_eq!(entry["env"]["PATH"], recorded(directory.as_os_str()));
    }
}

/// Only Codex needs a Unicode probe directory: with a temporary base that is
/// not Unicode first, Claude's probes run there and Codex's fall back.
#[cfg(target_os = "linux")]
#[test]
fn only_codex_probes_fall_back_from_a_native_temp_base() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let root = TempDir::new("native-temp");
    let native = root.path.join(OsStr::from_bytes(b"tmp-\xe9"));
    let text = root.path.join("tmp-text");
    fs::create_dir(&native).unwrap();
    fs::create_dir(&text).unwrap();
    let codex = json!({
        "version": "codex-cli 0.174.0",
        "account": { "result": {
            "account": { "type": "chatgpt", "planType": "prolite" },
            "requiresOpenaiAuth": true
        } },
    });
    let claude = json!({
        "version": "2.1.330 (Claude Code)",
        "account": { "result": {
            "loggedIn": true, "authMethod": "claude.ai",
            "apiProvider": "firstParty", "subscriptionType": "max"
        } },
    });
    let mut core = Core::start(Launch {
        env: confined_env(&root.path, None, &[]),
        native_env: vec![
            ("TMPDIR".into(), native.clone().into_os_string()),
            ("TEMP".into(), text.clone().into_os_string()),
        ],
        gate: None,
        inherit: None,
    });
    core.hello();
    core.send(&json!({
        "type": "list_providers",
        "include_usage": false,
        "deadline_seconds": inventory_deadline(),
        "executables": {
            "codex": fake_override(&root.path, "codex", &codex),
            "claude": fake_override(&root.path, "claude", &claude),
        },
    }));
    match core.next_line(GIVE_UP) {
        Some(Line::Frame(frame)) if frame["type"] == "finished" => {}
        other => panic!("expected finished, got {other:?}"),
    }
    for (provider, base) in [("codex", &text), ("claude", &native)] {
        let path = root.path.join(format!("{provider}.observations.jsonl"));
        let accounts: Vec<Value> = observations(&path)
            .unwrap()
            .into_iter()
            // Invocation entries carry argv and cwd; later entries of the same
            // probe (such as control_eof) do not.
            .filter(|entry| entry["kind"] == "account" && entry.get("argv").is_some())
            .collect();
        assert!(!accounts.is_empty(), "{provider} had no account probe");
        let base = base.to_string_lossy();
        for entry in accounts {
            let cwd = entry["cwd"]
                .as_str()
                .unwrap_or_else(|| panic!("{provider} probe without a cwd: {entry}"));
            assert!(cwd.starts_with(&*base), "{provider} ran in {cwd}");
        }
    }
}

#[test]
fn unsolicited_opt_in_values_fail_and_solicited_ones_pass() {
    let result = |extra: Value| {
        let mut result = json!({ "status": "succeeded", "text": "Ready.", "error": null });
        result
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({ "type": "finished", "result": result })
    };
    let failed = |code: &str| result(json!({ "error": { "code": code, "message": "x" } }));
    let report =
        json!({ "type": "event", "kind": "report", "report": { "name": "n", "fields": {} } });
    let entry = json!({ "error": { "code": "session_not_found", "message": "x" } });
    let inventory = json!({ "type": "finished", "providers": [{ "error": null }, entry] });
    for (frame, field) in [
        (report, "reports"),
        (
            json!({ "type": "event", "kind": "started", "report": {} }),
            "reports",
        ),
        (result(json!({ "structured_output": {} })), "output_schema"),
        (failed("output_invalid"), "output_schema"),
        (failed("session_not_found"), "resume_session_id"),
        (failed("session_busy"), "resume_session_id"),
        (inventory, "resume_session_id"),
    ] {
        assert!(check_solicited(&frame, &[]).is_err(), "accepted {frame}");
        assert!(check_solicited(&frame, &[field]).is_ok(), "refused {frame}");
    }
    let resume_only = failed("session_not_found");
    assert!(
        check_solicited(&resume_only, &["session"]).is_err(),
        "a fresh persistent run got a resume error"
    );
    for error in [
        json!({ "code": "turn_active", "message": "x" }),
        json!({ "code": "cancelled", "message": "x", "reason": "event_backlog_full" }),
    ] {
        let frame = result(json!({ "error": error }));
        assert!(
            check_solicited(&frame, &[INTERACTIVE]).is_err(),
            "a run error carried a session value: {frame}"
        );
    }
    assert!(
        session_only_codes()
            .iter()
            .any(|code| code == "session_closing")
    );
    let closed = json!({
        "type": "finished",
        "session": { "error": { "code": "session_closing", "message": "x" } },
    });
    assert!(
        check_solicited(&closed, &[]).is_err(),
        "an unsolicited session"
    );
    assert!(check_solicited(&closed, &[INTERACTIVE]).is_ok());
    let hello = json!({ "type": "hello", "features": ["output_schema"] });
    assert!(
        check_solicited(&hello, &[]).is_ok(),
        "hello.features is always-on"
    );
    let request = json!({ "provider": "codex", "resume_session_id": "x", "reports": {} });
    assert_eq!(opt_ins(&request), ["resume_session_id", "reports"]);
    assert!(opt_ins(&json!({"answer_deltas": false})).is_empty());
    assert_eq!(opt_ins(&json!({"answer_deltas": true})), ["answer_deltas"]);
}

#[test]
fn exact_wire_fixtures_detect_rounding_and_duplicates() {
    let vectors: Value = serde_json::from_slice(
        &fs::read(repository().join("tests/conformance/exact-json.json")).unwrap(),
    )
    .unwrap();
    let terminal = |payload: &str| format!(r#"{{"result":{{"structured_output":{payload}}}}}"#);
    for vector in vectors["accept"].as_array().unwrap() {
        let input = vector["input"].as_str().unwrap();
        let frame = terminal(input);
        assert!(
            check_exact_output(frame.as_bytes(), &vector["equal"]).is_ok(),
            "{vector}"
        );
        assert!(
            check_exact_output(frame.as_bytes(), &vector["unequal"]).is_err(),
            "{vector}"
        );
        let request = json!({"type": "run", "executable": ["fake"]});
        let first = run_with_exact_schema(&request, &json!({"output_schema_json": input}))
            .unwrap()
            .unwrap();
        assert!(
            first.contains(&format!(r#""output_schema":{input}}}"#)),
            "{vector}"
        );
    }
    for vector in vectors["reject"].as_array().unwrap() {
        let input = vector["input"].as_str().unwrap();
        let error = check_exact_output(terminal(input).as_bytes(), &json!("{}")).unwrap_err();
        assert!(
            error.starts_with("invalid actual exact JSON:"),
            "{vector}: {error}"
        );
    }
    let duplicate = br#"{"result":{"structured_output":{"n":0},"structured_\u006futput":{"n":1}}}"#;
    assert!(check_exact_output(duplicate, &json!(r#"{"n":1}"#)).is_err());
    assert!(
        run_with_exact_schema(
            &json!({"type": "run"}),
            &json!({"output_schema_members": r#"{"output_schema":{},"executable":["outside"]}"#}),
        )
        .is_err()
    );
}

#[test]
fn exact_result_requires_an_object_or_fixture_null() {
    assert!(check_exact_output(br#"{"result":{}}"#, &Value::Null).is_ok());
    let explicit_null = br#"{"result":{"structured_output":null}}"#;
    assert!(check_exact_output(explicit_null, &Value::Null).is_err());
    assert!(check_exact_output(explicit_null, &json!("null")).is_err());
}

#[test]
fn exact_recorded_file_expectation_checks_the_native_bytes() {
    let root = TempDir::new("exact-recorded-file");
    let entries = [json!({"file_arg": {
        "path": root.path.join("schema.json"),
        "content": r#"{"n":0.1234567890123456789012345678901234}"#,
    }})];
    let equal = json!({
        "json_text": r#"{"n":1234567890123456789012345678901234e-34}"#,
        "absent_after": true,
    });
    let unequal = json!({"json_text": r#"{"n":0.1234567890123456789012345678901235}"#});
    assert!(check_recorded_file("run", &entries, &equal).is_ok());
    assert!(check_recorded_file("run", &entries, &unequal).is_err());
    let oversized = format!(r#"{{"n":"{}"}}"#, "x".repeat(exact_json::MAX_SCHEMA_BYTES));
    let entries = [json!({"file_arg": {
        "path": root.path.join("schema.json"),
        "content": oversized,
    }})];
    assert_eq!(
        check_recorded_file("run", &entries, &json!({"json_text": oversized})).unwrap_err(),
        "invalid actual exact JSON: Limit"
    );
}

#[test]
fn output_invalid_is_only_admitted_in_run_expectations() {
    let registry = fake_cli::schemas::registry().unwrap();
    for (schema, file, pointer, valid) in [
        (
            "conformance-case",
            "cases/structured/disabled_evidence",
            "/expect/result/error",
            true,
        ),
        (
            "sdk-case",
            "sdk/handshake/output_schema_not_advertised",
            "/expect/result/error",
            true,
        ),
        (
            "conformance-case",
            "cases/inventory/incompatible_and_missing",
            "/expect/providers/0/error",
            false,
        ),
        (
            "sdk-case",
            "sdk/frames/inventory_valid_distinct_entries",
            "/expect/providers/0/error",
            false,
        ),
        (
            "sdk-case",
            "sdk/handshake/session_needs_interactive",
            "/expect/result/error",
            false,
        ),
    ] {
        let path = repository().join(format!("tests/conformance/{file}.json"));
        let mut case: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        let validator =
            fake_cli::schemas::validator(&registry, &format!("{schema}.schema.json")).unwrap();
        assert!(validator.is_valid(&case), "{file} before mutation");
        *case.pointer_mut(pointer).unwrap() = json!({"code": "output_invalid"});
        assert_eq!(validator.is_valid(&case), valid, "{file}");
    }
}

#[test]
fn exact_run_preserves_both_wire_boundaries() {
    let fraction = r#"{"n":0.1234567890123456789012345678901234}"#;
    let members = format!(r#""output_schema":{fraction},"output_\u0073chema":{{}}"#);
    let mut case = json!({
        "description": "Attribute raw schema members to a runner-owned request.",
        "operation": "run",
        "requires": ["output_schema"],
        "request": {
            "provider": "claude", "prompt": {"text":"Synthetic."},
            "output_schema_members": format!("{{{members}}}"),
        },
        "expect": {"result": {"status":"succeeded","structured_output_json":fraction}},
    });
    let registry = fake_cli::schemas::registry().unwrap();
    let schema = fake_cli::schemas::validator(&registry, "conformance-case.schema.json").unwrap();
    assert!(schema.is_valid(&case));
    let run = |case: &Value| {
        let case = Case {
            case,
            root: TempDir::new("exact-reader"),
        };
        let mut terminal = String::new();
        let mut id = String::new();
        let result = case.run_with(|run_id, capture| {
            id = run_id.to_owned();
            terminal = format!(
                r#"{{"type":"finished","result":{{"run_id":"{id}","provider":"claude","status":"succeeded","text":"","error":null,"structured_output":{fraction}}}}}"#,
            );
            let scenario = case.root.path.join("core.json");
            write_scenario(&scenario, &json!({
                "stdin": "on_demand",
                "steps": [
                    {"emit": {"type":"hello","protocol":1,"core_version":"0.4.0","features":["output_schema"]}},
                    {"read_stdin": {"lines":1}},
                    {"emit_raw": terminal},
                ],
            }), "core.jsonl");
            Core::start_fake(case.launch(None), &scenario, capture)
        });
        if let Ok(bytes) = &result {
            assert_eq!(bytes.as_deref(), Some(format!("{terminal}\n").as_bytes()));
            let received: String = observations(&case.root.path.join("core.jsonl"))
                .unwrap()
                .iter()
                .filter_map(|record| record["hex"].as_str())
                .collect();
            let (pairs, remainder) = received.as_bytes().as_chunks::<2>();
            assert!(remainder.is_empty());
            let received: Vec<u8> = pairs
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect();
            let received = String::from_utf8(received).unwrap();
            assert!(received.ends_with(&format!(",{members}}}\n")), "{received}");
            let frame: Value = serde_json::from_str(&received).unwrap();
            assert_eq!(frame["run_id"], id);
            assert_eq!(frame["type"], "run");
            assert_eq!(frame["provider"], "claude");
            assert_eq!(frame["executable"], case.executables()["claude"]);
        }
        result
    };
    run(&case).unwrap();
    case["expect"]["result"]["structured_output_json"] =
        json!(r#"{"n":0.1234567890123456789012345678901235}"#);
    assert_eq!(run(&case).unwrap_err(), "exact JSON values differ");
}

#[test]
fn terminal_lock_is_checked_before_payload_comparison() {
    let spec = json!({"expect":{"released_locks":["provider.lock"]}});
    let case = Case {
        case: &spec,
        root: TempDir::new("terminal-lock"),
    };
    let lock = fs::File::create(case.root.path.join("provider.lock")).unwrap();
    lock.lock().unwrap();
    // This would make the late lock check pass as soon as comparison started.
    let outcome = case.check_terminal(|| lock.unlock().map_err(|error| error.to_string()));
    assert!(outcome.unwrap_err().contains("at the terminal result"));
    lock.unlock().unwrap();
    case.check_terminal(|| Ok(())).unwrap();
}

#[test]
fn opt_in_expectations_fail_when_wrong() {
    let case = json!({
        "expect": {
            "result": { "status": "succeeded", "structured_output": { "answer": 1 } },
            "events": { "head": [{ "kind": "report", "report": { "name": "a", "fields": {} } }] },
        }
    });
    let case = Case {
        case: &case,
        root: TempDir::new("self-test"),
    };
    let succeeded = |output: Value| json!({ "status": "succeeded", "structured_output": output });
    assert!(
        case.check_result(&succeeded(json!({ "answer": 1 })))
            .is_ok()
    );
    assert!(
        case.check_result(&succeeded(json!({ "answer": 2 })))
            .is_err()
    );
    assert!(case.check_result(&succeeded(Value::Null)).is_err());
    let mut event = Event::new("report", Value::Null, Value::Null);
    event.report = json!({ "name": "a", "fields": {} });
    assert!(case.check_events(&[event.view(1)]).is_ok());
    event.report = json!({ "name": "b", "fields": {} });
    assert!(case.check_events(&[event.view(1)]).is_err());
    let file = case.root.path.join("schema.json");
    fs::write(&file, "{}").unwrap();
    let record = json!({ "file_arg": { "path": file.to_string_lossy(), "content": "{\"a\":1}" } });
    let gone = json!({ "absent_after": true });
    let records = [record];
    assert!(check_recorded_file("run", &records, &json!({ "json": { "a": 1 } })).is_ok());
    assert!(check_recorded_file("run", &records, &json!({ "json": { "a": 2 } })).is_err());
    assert!(
        check_recorded_file("run", &records, &gone).is_err(),
        "a kept file passed"
    );
    fs::remove_file(&file).unwrap();
    assert!(check_recorded_file("run", &records, &gone).is_ok());
    assert!(
        check_recorded_file("run", &[], &gone).is_err(),
        "a missing record passed"
    );
    let relative = json!({ "file_arg": { "path": "missing.json", "content": null } });
    assert!(
        check_recorded_file("run", &[relative], &gone).is_err(),
        "a relative path passed"
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(case.root.path.join("nowhere"), &file).unwrap();
        assert!(
            check_recorded_file("run", &records, &gone).is_err(),
            "a dangling link passed"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = case.root.path.join("locked");
        fs::create_dir(&locked).unwrap();
        let inside = locked.join("schema.json");
        let record = json!({ "file_arg": { "path": inside.to_string_lossy(), "content": null } });
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let denied = inside.symlink_metadata().err().map(|error| error.kind());
        let outcome = check_recorded_file("run", &[record], &gone);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        // Root reads through any mode, so the check needs a real denial.
        if denied == Some(std::io::ErrorKind::PermissionDenied) {
            assert!(outcome.is_err(), "a denied lookup passed as absent");
        }
    }
    let absent = json!({ "file_arg": { "path": null, "content": null } });
    assert!(
        check_recorded_file("run", &[absent], &gone).is_err(),
        "an absent option passed"
    );
}

#[test]
fn exact_refusal_fixture_detects_punctuation_changes() {
    let expected = json!({"code": "unsupported_setting", "message": "Synthetic."});
    assert!(check_error(&expected, &expected, "fixture").is_ok());
    let changed = json!({"code": "unsupported_setting", "message": "Synthetic"});
    assert!(check_error(&changed, &expected, "fixture").is_err());
}
