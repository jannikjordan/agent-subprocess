//! Drive the fake CLI binary the way the library does.

mod common;

use common::private_directory;
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const FAKE: &str = env!("CARGO_BIN_EXE_fake-cli");

/// Run a binary with only fixture variables, as the library's allowlist would.
fn invoke(binary: &Path, args: &[&str], directory: &Path, stdin: &str) -> Output {
    let mut command = Command::new(binary);
    command
        .args(args)
        .current_dir(directory)
        .env_clear()
        .env("FAKE_FIXTURE_VAR", "fixture")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(root) = std::env::var_os("SYSTEMROOT") {
        // Windows needs SYSTEMROOT to start processes.
        command.env("SYSTEMROOT", root);
    }
    let mut child = command.spawn().unwrap();
    // A fake that rejects its input can exit before reading all of it.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    child.wait_with_output().unwrap()
}

struct Scenario {
    directory: PathBuf,
    path: PathBuf,
}

impl Scenario {
    fn new(scenario: Value) -> Self {
        let directory = private_directory();
        let path = directory.join("scenario.json");
        fs::write(&path, scenario.to_string()).unwrap();
        Self { directory, path }
    }

    fn invoke(&self, args: &[&str], stdin: &str) -> Output {
        let path = self.path.to_string_lossy().into_owned();
        let args: Vec<&str> = std::iter::once(path.as_str())
            .chain(args.iter().copied())
            .collect();
        invoke(Path::new(FAKE), &args, &self.directory, stdin)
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
fn raw_json_step_preserves_one_line_and_its_tokens() {
    let raw = r#"{"n":0.1234567890123456789012345678901234,"\u006e":2}"#;
    let scenario = Scenario::new(json!({"run":{"steps":[{"emit_raw":raw,"chunk_bytes":3}]}}));
    let output = scenario.invoke(&["--print"], "");
    assert!(output.status.success());
    assert_eq!(output.stdout, format!("{raw}\n").as_bytes());
}

#[cfg(unix)]
#[test]
fn raw_stdout_step_writes_the_partial_line_with_the_preceding_frame() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixDatagram;

    let batch = "{\"type\":\"control_response\"}\n{\"type\":";
    let scenario = Scenario::new(json!({"run":{"steps":[{"stdout":batch}]}}));
    // A datagram preserves write boundaries even if the fake has already exited.
    let (reader, writer) = UnixDatagram::pair().unwrap();
    assert!(
        Command::new(FAKE)
            .arg(&scenario.path)
            .arg("--print")
            .current_dir(&scenario.directory)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .status()
            .unwrap()
            .success()
    );
    reader.set_nonblocking(true).unwrap();
    let mut buffer = [0; 128];
    let size = reader.recv(&mut buffer).unwrap();
    assert_eq!(std::str::from_utf8(&buffer[..size]).unwrap(), batch);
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
fn scenarios_cannot_lock_or_replace_the_observation_lock() {
    for path in [".fake-observations/lock", "observation-alias/lock"] {
        for (scenario, code) in [
            // End after hold_lock so a missing guard fails the assertion instead of hanging.
            (json!({"run":{"steps":[{"hold_lock":path}]}}), 99),
            (json!({"observe":path,"run":{"steps":[]}}), 2),
        ] {
            let scenario = Scenario::new(scenario);
            let internal = scenario.directory.join(".fake-observations");
            fs::create_dir(&internal).unwrap();
            fs::write(internal.join("lock"), b"").unwrap();
            if path.starts_with("observation-alias") {
                fake_cli::executable::link_directory(
                    &scenario.directory.join("observation-alias"),
                    &internal,
                );
            }
            let output = scenario.invoke(&["exec"], "");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(code), "{path}: {stderr}");
            assert!(stderr.contains("reserved for observations"), "{stderr}");
        }
    }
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
fn record_file_arg_records_the_named_file_at_launch() {
    let scenario = Scenario::new(json!({ "run": { "record_file_arg": "--output-schema" } }));
    let file = scenario.directory.join("schema.json");
    fs::write(&file, "{\"type\":\"object\"}").unwrap();
    let path = file.to_str().unwrap();
    scenario.invoke(&["exec", "--output-schema", path, "-"], "");
    scenario.invoke(&["exec", "-"], "");
    // A relative argument is recorded as the path the CLI would open.
    scenario.invoke(&["exec", "--output-schema", "schema.json", "-"], "");
    fs::remove_file(&file).unwrap();
    scenario.invoke(&["exec", "--output-schema", path, "-"], "");
    let recorded: Vec<Value> = scenario
        .observations()
        .into_iter()
        .filter_map(|entry| entry.get("file_arg").cloned())
        .collect();
    let option = "--output-schema";
    // The fake's working directory may spell the scenario directory another way.
    let relative = recorded[2]["path"].as_str().unwrap();
    assert!(Path::new(relative).is_absolute() && relative.ends_with("schema.json"));
    assert_eq!(
        recorded,
        [
            json!({ "option": option, "path": path, "content": "{\"type\":\"object\"}" }),
            json!({ "option": option, "path": null, "content": null }),
            json!({ "option": option, "path": relative, "content": "{\"type\":\"object\"}" }),
            json!({ "option": option, "path": path, "content": null }),
        ]
    );
}

#[test]
fn absent_prefix_catches_attached_option_values() {
    let spec = json!({ "run": { "expect_argv": { "absent_prefix": ["--sandbox", "-s"] } } });
    let scenario = Scenario::new(spec);
    for args in [["exec", "--sandbox=read-only"], ["exec", "-sread-only"]] {
        assert_eq!(
            scenario.invoke(&args, "").status.code(),
            Some(99),
            "{args:?}"
        );
    }
    let allowed = scenario.invoke(&["exec", "--skip-git-repo-check"], "");
    assert_eq!(allowed.status.code(), Some(0));
}

#[test]
fn equals_expands_the_working_directory_raw_and_as_json() {
    let spec = json!({ "run": { "expect_argv": { "equals": [
        "exec", "-C", "{cwd}", "--config", "projects={{cwd_json}=1}"
    ] } } });
    let scenario = Scenario::new(spec);
    // Windows paths carry backslashes anyway; elsewhere a name can hold one.
    let directory = if cfg!(windows) {
        scenario.directory.clone()
    } else {
        // Resolved, because the fake reports its directory without links.
        let directory = scenario.directory.join("back\\slash");
        fs::create_dir_all(&directory).unwrap();
        fs::canonicalize(&directory).unwrap()
    };
    let raw = directory.to_string_lossy().into_owned();
    assert!(raw.contains('\\'));
    let quoted = Value::String(raw.clone()).to_string();
    let path = scenario.path.to_string_lossy().into_owned();
    let run = |key: &str| {
        let project = format!("projects={{{key}=1}}");
        let args = [path.as_str(), "exec", "-C", &raw, "--config", &project];
        invoke(Path::new(FAKE), &args, &directory, "").status.code()
    };
    assert_eq!(run(&quoted), Some(0));
    // The raw path inside the key is not what the core writes.
    assert_eq!(run(&format!("\"{raw}\"")), Some(99));
}

#[test]
fn equals_expands_placeholders_once() {
    let spec = json!({ "run": { "expect_argv": { "equals": ["{cwd_json}", "{cwd}"] } } });
    let scenario = Scenario::new(spec);
    // A directory name that is itself a placeholder must stay literal.
    let directory = scenario.directory.join("{cwd}");
    fs::create_dir_all(&directory).unwrap();
    // Resolved where links matter, because the fake reports its directory
    // without them; Windows would add a verbatim prefix the fake never sees.
    let directory = if cfg!(windows) {
        directory
    } else {
        fs::canonicalize(&directory).unwrap()
    };
    let raw = directory.to_string_lossy().into_owned();
    let quoted = Value::String(raw.clone()).to_string();
    let path = scenario.path.to_string_lossy().into_owned();
    let args = [path.as_str(), quoted.as_str(), raw.as_str()];
    let output = invoke(Path::new(FAKE), &args, &directory, "");
    assert_eq!(output.status.code(), Some(0));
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

#[test]
fn only_declared_environment_is_recorded() {
    let scenario = Scenario::new(json!({
        "version": "codex-cli 0.171.0",
        "record_env": ["FAKE_FIXTURE_VAR", "FAKE_UNSET_VAR"],
    }));
    scenario.invoke(&["--version"], "");
    assert_eq!(
        scenario.observations()[0]["env"],
        json!({ "FAKE_FIXTURE_VAR": "fixture", "FAKE_UNSET_VAR": null })
    );
    let unrecorded = Scenario::new(json!({ "version": "codex-cli 0.171.0" }));
    unrecorded.invoke(&["--version"], "");
    assert_eq!(unrecorded.observations()[0]["env"], json!({}));
}

#[test]
fn sidecar_scenario_takes_every_argument_as_provider_argument() {
    let directory = private_directory();
    let binary = directory.join(Path::new(FAKE).file_name().unwrap());
    fake_cli::executable::copy(Path::new(FAKE), &binary).unwrap();
    let mut sidecar = binary.file_name().unwrap().to_os_string();
    sidecar.push(".scenario.json");
    let scenario = json!({ "version": "2.1.330 (Claude Code)" });
    fs::write(binary.with_file_name(sidecar), scenario.to_string()).unwrap();
    let output = invoke(&binary, &["--version"], &directory, "");
    assert_eq!(output.stdout, b"2.1.330 (Claude Code)\n");
    let observed = fs::read_to_string(directory.join("observations.jsonl")).unwrap();
    let observed: Value = serde_json::from_str(observed.trim()).unwrap();
    assert_eq!(observed["argv"], json!(["--version"]));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn oversized_generation_and_input_are_refused() {
    let big = |text: &str, count: u64| json!({ "$repeat": text, "count": count });
    let steps = [
        json!({ "emit": { "text": big("a", 17_000_000) } }),
        json!({ "emit": {
            "a": big("a", 16_000_000), "b": big("b", 16_000_000), "c": big("c", 16_000_000),
            "d": big("d", 16_000_000), "e": big("e", 16_000_000),
        } }),
        json!({ "emit": {}, "repeat": 100_001 }),
        json!({ "stdout": "ab", "repeat": 9_000_000 }),
        json!({ "emit": { "text": big("a", u64::MAX) } }),
    ];
    for step in steps {
        let scenario = Scenario::new(json!({ "run": { "steps": [step] } }));
        let output = scenario.invoke(&["exec"], "");
        assert_eq!(output.status.code(), Some(99), "{step}");
        assert!(output.stdout.is_empty(), "{step}");
    }
    let scenario = Scenario::new(json!({ "run": { "steps": [{ "read_stdin": {} }] } }));
    let output = scenario.invoke(&["exec"], &"x".repeat(2 * 1024 * 1024 + 1));
    assert_eq!(output.status.code(), Some(99));
    let observed = scenario.observations();
    assert!(observed.iter().all(|entry| entry.get("stdin").is_none()));
}

#[test]
fn observations_name_the_parent_process_and_its_executable() {
    let scenario = Scenario::new(json!({ "version": "codex-cli 0.171.0" }));
    scenario.invoke(&["--version"], "");
    let observed = &scenario.observations()[0];
    // The test process started the fake, so it is the parent on every OS.
    assert_eq!(observed["ppid"], json!(std::process::id()));
    let parent = fs::canonicalize(observed["parent_exe"].as_str().unwrap()).unwrap();
    let test = fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
    assert_eq!(parent, test);
}

#[test]
fn scenario_paths_cannot_leave_their_directory() {
    let outside = std::env::temp_dir().join(format!("fake-cli-escape-{}", std::process::id()));
    let steps = [
        json!({ "touch": "../fake-cli-escape" }),
        json!({ "write_pid": "../fake-cli-escape" }),
        json!({ "touch": outside.to_string_lossy() }),
    ];
    for step in steps {
        let scenario = Scenario::new(json!({ "run": { "steps": [step] } }));
        let output = scenario.invoke(&["exec"], "");
        assert_eq!(output.status.code(), Some(99), "{step}");
        assert!(!scenario.directory.join("../fake-cli-escape").exists());
        assert!(!outside.exists());
    }
}
