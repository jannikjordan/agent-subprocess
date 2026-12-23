//! The version check of an app tools request covers what the request uses.
//!
//! Unit tests replace the minimum of every registry, so only the real core
//! shows that a request's own parts reach the check.

use super::{
    Core, GIVE_UP, Launch, Line, TempDir, Value, confined_env, fake_override, fs, json,
    observations, run_id,
};

/// Enough for a single server on every host, but not for the newer parts.
const SINGLE_SERVER_VERSION: &str = "2.1.354 (Claude Code)";
/// Never started. The core refuses a command that is not absolute on its host.
const APP_SERVER: &str =
    if cfg!(windows) { r"C:\synthetic\app-server.exe" } else { "/synthetic/app-server" };
const TOO_OLD: &str = "Claude app_tools requires Claude CLI 2.1.357 or newer. Detected 2.1.354. Upgrade the CLI or select a compatible installation with Client(executables=...).";

/// Whether this host has passing evidence. The parts have it on the same hosts.
fn has_evidence() -> bool {
    cfg!(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(windows, target_arch = "x86_64"),
    ))
}

fn refused(operation: &str, part: &str, settings: &Value) {
    let root = TempDir::new("app-needs");
    let cwd = root.path.join("workspace");
    fs::create_dir(&cwd).unwrap();
    let mut request = json!({
        "type":operation, "provider":"claude", "cwd":cwd, "permissions":"app_tools",
        "executable":fake_override(&root.path, "claude", &json!({
            "version":SINGLE_SERVER_VERSION, "session":{"script":[]},
        })),
    });
    let own = if operation == "run" {
        json!({"run_id":run_id(), "prompt":"Synthetic.", "deadline_seconds":30.0})
    } else {
        json!({"session_ref":"s1", "session":"ephemeral", "startup_timeout_seconds":30.0})
    };
    for fields in [&own, settings] {
        let fields = fields.as_object().unwrap().clone();
        request.as_object_mut().unwrap().extend(fields);
    }
    let mut core = Core::start(Launch {
        env: confined_env(&root.path, None, &[]),
        ..Launch::default()
    });
    core.hello();
    core.send(&request);
    let finished = loop {
        match core.next_line(GIVE_UP) {
            Some(Line::Frame(frame)) if frame["type"] == "finished" => break frame,
            Some(Line::Frame(_)) => {}
            other => panic!("unexpected {other:?}; stderr {}", core.stderr_text()),
        }
    };
    assert!(core.wait_exit(GIVE_UP).unwrap().success());

    let outcome = &finished[if operation == "run" { "result" } else { "session" }];
    let pending = format!("Claude {part} is pending live qualification on this worker platform.");
    let (message, probes): (&str, &[&str]) = if has_evidence() {
        (TOO_OLD, &["help", "version"])
    } else {
        (&pending, &[])
    };
    assert_eq!(outcome["error"]["code"], "unsupported_setting", "{finished}");
    assert_eq!(outcome["error"]["message"], message, "{finished}");
    let seen = observations(&root.path.join("claude.observations.jsonl")).unwrap();
    let kinds: Vec<_> = seen.iter().filter_map(|entry| entry["kind"].as_str()).collect();
    assert!(kinds.iter().all(|kind| probes.contains(kind)), "{kinds:?}");
}

#[test]
fn app_tools_named_servers_need_their_own_version() {
    let server = json!({"command":APP_SERVER, "allowed_tools":["ping"]});
    let settings = json!({"app_tools":{"servers":[["catalog", server]]}});
    for operation in ["run", "open_session"] {
        refused(operation, "app_tools_multi_server", &settings);
    }
}

#[test]
fn app_tools_system_prompt_needs_its_own_version() {
    let settings = json!({
        "app_tools":{"command":APP_SERVER, "allowed_tools":["ping"]},
        "system_prompt":"Synthetic app prompt.",
    });
    for operation in ["run", "open_session"] {
        refused(operation, "app_tools_system_prompt", &settings);
    }
}
