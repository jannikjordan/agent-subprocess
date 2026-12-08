//! Drive the fake CLI binary the way the library does.

use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Scenario {
    directory: PathBuf,
    path: PathBuf,
}

impl Scenario {
    fn new(scenario: Value) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "fake-cli-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("scenario.json");
        fs::write(&path, scenario.to_string()).unwrap();
        Self { directory, path }
    }

    fn invoke(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_fake-cli"))
            .arg(&self.path)
            .args(args)
            .current_dir(&self.directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn observations(&self) -> Vec<Value> {
        fs::read_to_string(self.directory.join("observations.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl Drop for Scenario {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn lines(output: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn version_probe_prints_the_configured_line() {
    let scenario = Scenario::new(json!({ "version": "codex-cli 0.171.0" }));
    let output = scenario.invoke(&["--version"], "");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"codex-cli 0.171.0\n");
    let observed = scenario.observations();
    assert_eq!(observed[0]["kind"], "version");
    assert_eq!(observed[0]["argv"], json!(["--version"]));
}

#[test]
fn run_steps_emit_records_and_record_stdin() {
    let scenario = Scenario::new(json!({ "run": {
        "expect_argv": { "prefix": ["exec"], "options": { "--model": "m" }, "suffix": ["-"] },
        "steps": [
            { "read_stdin": { "expect": "prompt ✓" } },
            { "emit": { "type": "item", "text": { "$repeat": "ab", "count": 3 } }, "chunk_bytes": 1, "repeat": 2 },
            { "stderr": "diagnostic" },
            { "exit": 4 },
            { "emit": { "type": "never" } }
        ]
    }}));
    let output = scenario.invoke(&["exec", "--model", "m", "-"], "prompt ✓");
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        lines(&output),
        vec![json!({ "type": "item", "text": "ababab" }); 2]
    );
    assert_eq!(output.stderr, b"diagnostic");
    let observed = scenario.observations();
    assert_eq!(observed[0]["kind"], "run");
    assert_eq!(observed[1]["stdin"], "prompt ✓");
}

#[test]
fn failed_argv_assertion_is_recorded() {
    let scenario = Scenario::new(json!({ "run": { "expect_argv": { "contains": ["--json"] } } }));
    let output = scenario.invoke(&["exec"], "");
    assert_eq!(output.status.code(), Some(99));
    let observed = scenario.observations();
    assert!(
        observed[1]["assertion_failed"]
            .as_str()
            .unwrap()
            .contains("--json")
    );
}

#[test]
fn codex_account_probe_answers_the_app_server_handshake() {
    let account =
        json!({ "account": { "type": "chatgpt", "planType": "plus" }, "requiresOpenaiAuth": true });
    let usage = json!({ "rateLimits": { "limitId": "codex" } });
    let scenario = Scenario::new(json!({
        "account": { "result": account },
        "usage": { "result": usage },
    }));
    let input = [
        json!({ "id": 1, "method": "initialize", "params": {} }),
        json!({ "method": "initialized" }),
        json!({ "id": 2, "method": "account/read", "params": { "refreshToken": false } }),
        json!({ "id": 3, "method": "account/rateLimits/read" }),
    ]
    .iter()
    .map(|message| format!("{message}\n"))
    .collect::<String>();
    let output = scenario.invoke(&["app-server", "--listen", "stdio://"], &input);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        lines(&output),
        vec![
            json!({ "id": 1, "result": {} }),
            json!({ "id": 2, "result": account }),
            json!({ "id": 3, "result": usage }),
        ]
    );
    let observed = scenario.observations();
    assert_eq!(observed[0]["kind"], "account");
    assert!(
        observed
            .iter()
            .any(|entry| entry["usage_requested"] == true)
    );
    assert!(observed.iter().any(|entry| entry["control_eof"] == true));
}

#[test]
fn claude_probes_answer_auth_status_and_usage() {
    let status = json!({ "loggedIn": false });
    let scenario = Scenario::new(json!({
        "account": { "result": status },
        "usage": { "error": "unavailable" },
    }));
    let output = scenario.invoke(
        &["--safe-mode", "--restricted", "auth", "status", "--json"],
        "",
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        status
    );

    let input = [
        json!({ "type": "control_request", "request_id": "initialize", "request": { "subtype": "initialize" } }),
        json!({ "type": "control_request", "request_id": "usage",
                "request": { "subtype": "get_usage", "skip_behaviors": true } }),
    ]
    .iter()
    .map(|message| format!("{message}\n"))
    .collect::<String>();
    let output = scenario.invoke(&["--print", "--input-format", "stream-json"], &input);
    assert!(output.status.success());
    let replies = lines(&output);
    assert_eq!(replies[1]["response"]["subtype"], "error");
    assert_eq!(replies[1]["response"]["request_id"], "usage");
    let kinds: Vec<_> = scenario
        .observations()
        .iter()
        .map(|entry| entry["kind"].clone())
        .collect();
    assert!(kinds.contains(&json!("usage")));
}
