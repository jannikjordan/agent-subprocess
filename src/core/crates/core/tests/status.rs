//! The `feature_status` frame against the built core: one question per process,
//! then only the end of input, and no CLI is started.

mod common;

use common::{Core, Launch, Line, TempDir, canonical, confined_env, observations, write_scenario};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(20);

/// A core whose only CLI records every start.
fn start(root: &TempDir) -> Core {
    let core = Core::start(Launch {
        env: confined_env(&root.path, None, &[]),
        native_env: Vec::new(),
        gate: None,
        inherit: None,
    });
    let features = core.hello()["features"].clone();
    assert!(features.as_array().unwrap().iter().any(|name| name == "feature_status"));
    core
}

fn question(query: Value) -> Value {
    json!({
        "type": "feature_status", "id": "asked", "query": query,
        "facts": {"provider": "claude"}, "core_features": [],
    })
}

fn run_query(native_tools: Value) -> Value {
    json!({
        "operation": "run", "permissions": "prompt_only", "session": null, "resume": false,
        "selected": [], "approval_mode": "ask", "native_tools": native_tools,
    })
}

fn frame_of(core: &Core) -> Value {
    match core.next_line(LIMIT) {
        Some(Line::Frame(frame)) => frame,
        other => panic!("expected a frame, got {other:?}"),
    }
}

/// The exit code, after which the core wrote nothing further.
fn exit_code(core: &mut Core) -> Option<i32> {
    let code = core.wait_exit(LIMIT).expect("the core exits").code();
    assert!(matches!(core.next_line(LIMIT), Some(Line::Eof)));
    code
}

/// Ask one question, close the input and take the answer.
fn answered(label: &str, query: Value) -> Value {
    let root = TempDir::new(label);
    let mut core = start(&root);
    core.send(&question(query));
    core.close_stdin();
    let answer = frame_of(&core);
    assert_eq!(exit_code(&mut core), Some(0));
    let started = observations(&root.path.join("claude.observations.jsonl")).unwrap();
    assert!(started.is_empty(), "{started:?}");
    answer
}

#[test]
fn a_question_is_answered_and_ends_cleanly_at_the_end_of_input() {
    let answer = answered("status-auth", json!({"operation": "auth"}));
    assert_eq!(answer["type"], "status");
    assert_eq!(answer["id"], "asked");
    assert_eq!(answer["refusal"], Value::Null);
    assert_eq!(answer["features"].as_array().unwrap().len(), 7);
}

#[test]
fn native_tools_no_request_can_name_are_refused_in_the_answer() {
    let answer = answered("status-tools", run_query(json!(["bogus"])));
    assert_eq!(answer["refusal"]["raise_as"], "setting");
    assert_eq!(answer["refusal"]["tool"], "native_tools");
    assert_eq!(answer["features"], json!([]));
}

#[test]
fn anything_after_the_question_ends_the_core_with_a_frame_error() {
    let root = TempDir::new("status-second");
    let mut core = start(&root);
    core.send(&question(json!({"operation": "auth"})));
    assert_eq!(frame_of(&core)["type"], "status");
    core.send(&question(json!({"operation": "auth"})));
    assert_eq!(exit_code(&mut core), Some(2));
}

#[test]
fn a_refused_fact_reaches_no_output() {
    const MARK: &str = "zz_marked_value";
    let root = TempDir::new("status-marked");
    let mut core = start(&root);
    let mut asked = question(json!({"operation": "auth"}));
    asked["facts"]["auth_status"] = json!(MARK);
    core.send(&asked);
    assert_eq!(exit_code(&mut core), Some(2));
    let said = core.stderr_text();
    assert!(!said.contains(MARK), "{said}");
}

#[test]
fn a_malformed_question_gets_no_answer() {
    let mut unknown_member = question(json!({"operation": "auth"}));
    unknown_member["other"] = json!(1);
    let mut unknown_fact = question(json!({"operation": "auth"}));
    unknown_fact["facts"]["other"] = json!(1);
    let mut unknown_name = run_query(json!([]));
    unknown_name["selected"] = json!(["other"]);
    let chats = json!({"operation": "interactive"});
    for (index, asked) in [unknown_member, unknown_fact, question(unknown_name), question(chats)]
        .into_iter()
        .enumerate()
    {
        let root = TempDir::new(&format!("status-malformed-{index}"));
        let mut core = start(&root);
        core.send(&asked);
        assert_eq!(exit_code(&mut core), Some(2), "{asked}");
    }
}

/// A compatible CLI with a ten-digit component: the inventory leaves its
/// version out.
const UNNAMED: [(&str, &str); 2] = [
    ("claude", "2.1.1000000000 (Claude Code)"),
    ("codex", "codex-cli 0.200.1000000000"),
];

/// A fake CLI that takes no argument of its own, as sign-in requires.
fn sidecar(root: &std::path::Path, provider: &str, version: &str, operation: &str) -> PathBuf {
    let signed_in = if provider == "claude" {
        json!({"loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty",
               "subscriptionType": "max", "configDirectory": root.join(".claude")})
    } else {
        json!({"account": {"type": "chatgpt", "planType": "plus"}, "requiresOpenaiAuth": true})
    };
    let mut scenario = json!({"version": version, "agents": {"result": []}});
    if provider == "codex" && operation == "auth" {
        scenario["session"] = json!({"script": [
            {"expect": {"id": 1, "method": "initialize"}},
            {"send": {"id": 1, "result": {"userAgent": "fake/1", "codexHome": {"$var": "codex_home"},
                                          "platformFamily": "synthetic", "platformOs": "synthetic"}}},
            {"expect": {"method": "initialized"}},
            {"expect": {"id": 2, "method": "account/read"}},
            {"send": {"id": 2, "result": signed_in}},
        ]});
    } else {
        scenario["account"] = json!({"result": signed_in});
    }
    let executable = root.join(format!("{provider}{}", std::env::consts::EXE_SUFFIX));
    // A caller reuses the root: Windows can keep a CLI locked for a moment after it ran.
    if !executable.exists() {
        fake_cli::executable::copy(common::fake_cli(), &executable).unwrap();
    }
    let mut path = executable.clone().into_os_string();
    path.push(".scenario.json");
    write_scenario(
        std::path::Path::new(&path),
        &scenario,
        &format!("{provider}.observations.jsonl"),
    );
    executable
}

/// The `list_providers` entries of one operation, with the core's features.
fn inventory(operation: &str) -> (Value, Vec<Value>, TempDir) {
    let root = TempDir::new(&format!("status-unnamed-{operation}"));
    let (features, entries) = listed(&root, operation, None);
    (features, entries, root)
}

/// As [`inventory`], in `root`, with `status_answers` where given.
fn listed(root: &TempDir, operation: &str, answers: Option<Value>) -> (Value, Vec<Value>) {
    let home = canonical(&root.path);
    for store in [".claude", ".codex"] {
        std::fs::create_dir_all(home.join(store)).unwrap();
    }
    let text = |path: &std::path::Path| path.to_string_lossy().into_owned();
    let host = [
        ("HOME".to_owned(), text(&home)),
        ("USERPROFILE".to_owned(), text(&home)),
        ("CODEX_HOME".to_owned(), text(&home.join(".codex"))),
    ];
    let executables: serde_json::Map<_, _> = UNNAMED
        .into_iter()
        .map(|(provider, version)| {
            let executable = sidecar(&home, provider, version, operation);
            (provider.to_owned(), json!([executable]))
        })
        .collect();
    let mut frame = json!({
        "type": "list_providers", "include_usage": false, "deadline_seconds": 60,
        "operation": operation, "executables": executables,
    });
    if operation == "auth" {
        frame["operation_facts_v1"] = json!(true);
    }
    if let Some(answers) = answers {
        frame["status_answers"] = answers;
    }
    let mut core = Core::start(Launch {
        env: confined_env(&home, None, &host),
        native_env: Vec::new(),
        gate: None,
        inherit: None,
    });
    let features = core.hello()["features"].clone();
    core.send(&frame);
    let finished = frame_of(&core);
    core.close_stdin();
    (features, finished["providers"].as_array().unwrap().clone())
}

#[test]
fn the_entry_of_a_compatible_cli_without_a_version_is_readable() {
    for operation in ["run", "auth"] {
        let (features, entries, _inventory) = inventory(operation);
        for entry in entries {
            let provider = entry["provider"].clone();
            assert_eq!(entry["version"], Value::Null, "{entry}");
            assert_eq!(entry["compatible"], true, "{entry}");
            let (query, open) = if operation == "run" {
                let mut query = run_query(json!([]));
                query["permissions"] = json!("user_cli");
                (query, "user_cli")
            } else {
                assert_eq!(entry["operation_facts_v1"]["auth"]["reason"], Value::Null, "{entry}");
                (json!({"operation": "auth"}), "auth_status")
            };
            let mut asked = question(query);
            asked["facts"] = entry;
            asked["core_features"] = features.clone();
            asked["requested_operation"] = json!(operation);
            let root = TempDir::new(&format!("status-unnamed-asked-{operation}"));
            let mut core = start(&root);
            core.send(&asked);
            core.close_stdin();
            let answer = frame_of(&core);
            assert_eq!(exit_code(&mut core), Some(0), "{provider} {operation}");
            let rows = answer["features"].as_array().unwrap();
            let row = rows.iter().find(|row| row["name"] == open);
            assert_eq!(row.map(|row| &row["available"]), Some(&json!(true)), "{provider}: {answer}");
        }
    }
}

#[test]
fn status_answers_are_added_only_on_request_and_equal_the_fresh_ones() {
    for operation in ["run", "interactive", "auth"] {
        let root = TempDir::new(&format!("status-delivered-{operation}"));
        let (features, plain) = listed(&root, operation, None);
        let (_, asked_off) = listed(&root, operation, Some(json!(false)));
        let (_, mut delivered) = listed(&root, operation, Some(json!(true)));
        let text = |entries: &[Value]| serde_json::to_string(entries).unwrap();
        assert_eq!(text(&asked_off), text(&plain), "{operation}");
        let answers: Vec<Value> = delivered
            .iter_mut()
            .map(|entry| entry.as_object_mut().unwrap().remove("status_answers").unwrap())
            .collect();
        assert_eq!(text(&delivered), text(&plain), "{operation}");
        for (entry, found) in plain.iter().zip(&answers) {
            let queries = found["queries"].as_array().unwrap();
            assert_eq!(queries.len(), 193);
            // The first key of each operation, the sign-in one and the last.
            for index in [0, 80, 180, 192] {
                let (key, numbers) = (&queries[index][0], &queries[index][1]);
                let mut asked = question(fresh_query(key));
                asked["facts"] = entry.clone();
                asked["core_features"] = features.clone();
                asked["requested_operation"] = json!(operation);
                let asked_in = TempDir::new(&format!("status-delivered-asked-{operation}"));
                let mut core = start(&asked_in);
                core.send(&asked);
                core.close_stdin();
                let fresh = frame_of(&core);
                assert_eq!(exit_code(&mut core), Some(0), "{key}");
                let rows: Vec<&Value> = numbers
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|number| &found["answers"][usize::try_from(number.as_u64().unwrap()).unwrap()])
                    .collect();
                assert_eq!(fresh["features"], json!(rows), "{operation} {key}");
            }
        }
    }
}

/// The query of a fresh question for one delivered key.
fn fresh_query(key: &Value) -> Value {
    let [operation, permissions, session, resume, mode] = key.as_array().unwrap().as_slice() else {
        panic!("not a key: {key}");
    };
    if operation == "auth" {
        return json!({"operation": "auth"});
    }
    let mut query = json!({
        "operation": operation, "permissions": permissions, "session": session,
        "resume": resume, "selected": [],
    });
    if !operation.is_null() {
        query["approval_mode"] = mode.clone();
        query["native_tools"] = json!([]);
    }
    query
}

#[test]
fn status_answers_takes_a_boolean_only() {
    let root = TempDir::new("status-delivered-invalid");
    let (_, entries) = listed(&root, "run", Some(json!("yes")));
    for entry in entries {
        assert!(entry.get("status_answers").is_none(), "{entry}");
        assert_eq!(entry["error"]["code"], "invalid_request", "{entry}");
    }
}

/// What one reply may carry, and the frames the core writes and takes.
const REPLY_BUDGET: usize = 2 * 1024 * 1024;
const MAX_CORE_FRAME: usize = 32 * 1024 * 1024;
const MAX_SDK_FRAME: usize = 8 * 1024 * 1024;
/// The most models a catalog lists. One line of a CLI holds 1 MiB, so Claude's
/// only reply fills one line and Codex fills two pages.
const MODELS: usize = 512;
const LINE: usize = 1024 * 1024;

/// The start every Codex App Server session shares, then `steps`.
fn codex_session(steps: Vec<Value>) -> Value {
    let mut script = vec![
        json!({"expect": {"id": 1, "method": "initialize"}}),
        json!({"send": {"id": 1, "result": {"userAgent": "fake/1", "codexHome": {"$var": "codex_home"},
                                            "platformFamily": "synthetic", "platformOs": "synthetic"}}}),
        json!({"expect": {"method": "initialized"}}),
    ];
    script.extend(steps);
    json!({"script": script})
}

/// The session script that answers the catalog request with the largest reply.
fn catalog_session(provider: &str) -> Value {
    let id = |number: usize| format!("synthetic-{number}");
    if provider == "claude" {
        let name = "x".repeat(LINE / MODELS - 200);
        let models: Vec<Value> = (0..MODELS)
            .map(|number| json!({"value": id(number), "displayName": name, "supportedEffortLevels": ["low", "high"]}))
            .collect();
        return json!({"script": [
            {"expect": {"type": "control_request", "request_id": "catalog"}},
            {"send": {"type": "control_response", "response": {
                "subtype": "success", "request_id": "catalog", "response": {"models": models}}}},
        ]});
    }
    let name = "x".repeat(REPLY_BUDGET / MODELS - 300);
    let page = |request: usize, first: usize, next: Value| {
        let rows: Vec<Value> = (first..first + MODELS / 2)
            .map(|number| json!({"id": id(number), "model": id(number), "displayName": name, "hidden": false,
                                 "supportedReasoningEfforts": [{"reasoningEffort": "low"}]}))
            .collect();
        json!({"send": {"id": request, "result": {"data": rows, "nextCursor": next}}})
    };
    codex_session(vec![
        json!({"expect": {"id": 2, "method": "model/list"}}),
        page(2, 0, json!("second")),
        json!({"expect": {"id": 3, "method": "model/list"}}),
        page(3, MODELS / 2, Value::Null),
    ])
}

/// A CLI that lists the largest catalog. Codex asks for the account and for the
/// catalog with the same arguments, so the first session leaves the second's
/// scenario behind.
fn with_largest_catalog(executable: &std::path::Path, provider: &str) {
    let path = PathBuf::from(format!("{}.scenario.json", executable.to_string_lossy()));
    let mut scenario: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    scenario["session"] = catalog_session(provider);
    if provider == "codex" {
        let next = path.with_file_name("catalog.json");
        std::fs::write(&next, scenario.to_string()).unwrap();
        let signed_in = json!({"account": {"type": "chatgpt", "planType": "plus"}, "requiresOpenaiAuth": true});
        scenario["session"] = codex_session(vec![
            json!({"copy": ["catalog.json", path.file_name().unwrap().to_string_lossy()]}),
            json!({"expect": {"id": 2, "method": "account/read"}}),
            json!({"send": {"id": 2, "result": signed_in}}),
        ]);
    }
    std::fs::write(&path, scenario.to_string()).unwrap();
}

#[test]
fn the_largest_inventory_with_answers_fits_the_frames() {
    let root = TempDir::new("status-largest");
    let home = canonical(&root.path);
    for store in [".claude", ".codex"] {
        std::fs::create_dir_all(home.join(store)).unwrap();
    }
    let text = |path: &std::path::Path| path.to_string_lossy().into_owned();
    let host = [
        ("HOME".to_owned(), text(&home)),
        ("USERPROFILE".to_owned(), text(&home)),
        ("CODEX_HOME".to_owned(), text(&home.join(".codex"))),
    ];
    let executables: serde_json::Map<_, _> = [("claude", "2.1.400 (Claude Code)"), ("codex", "codex-cli 0.200.0")]
        .into_iter()
        .map(|(provider, version)| {
            let executable = sidecar(&home, provider, version, "run");
            with_largest_catalog(&executable, provider);
            (provider.to_owned(), json!([executable]))
        })
        .collect();
    let mut core = Core::start(Launch {
        env: confined_env(&home, None, &host),
        native_env: Vec::new(),
        gate: None,
        inherit: None,
    });
    let features = core.hello()["features"].clone();
    core.send(&json!({
        "type": "list_providers", "include_usage": false, "include_models": true,
        "status_answers": true, "deadline_seconds": 60, "operation": "run", "executables": executables,
    }));
    let finished = frame_of(&core);
    core.close_stdin();
    let size = finished.to_string().len();
    let entries = finished["providers"].as_array().unwrap();
    for entry in entries {
        assert_eq!(entry["models"].as_array().map(Vec::len), Some(MODELS), "{}", entry["model_catalog_error"]);
        assert_eq!(entry["status_answers"]["queries"].as_array().unwrap().len(), 193);
        // The entry goes back with a fresh question, without its answers.
        let mut facts = entry.clone();
        facts.as_object_mut().unwrap().remove("status_answers");
        let mut asked = question(run_query(json!([])));
        asked["facts"] = facts;
        asked["core_features"] = features.clone();
        asked["requested_operation"] = json!("run");
        assert!(asked.to_string().len() < MAX_SDK_FRAME);
        let asked_in = TempDir::new("status-largest-asked");
        let mut fresh = start(&asked_in);
        fresh.send(&asked);
        fresh.close_stdin();
        assert_eq!(frame_of(&fresh)["refusal"], Value::Null);
        assert_eq!(exit_code(&mut fresh), Some(0));
    }
    eprintln!("largest inventory with answers: {size} bytes");
    // Both catalogs are full, with their answers.
    assert!(size > 3_000_000 && size < MAX_CORE_FRAME, "{size}");
}

/// Only a sign-in can be cancelled on the provider's side.
#[test]
fn a_status_check_reports_no_cancellation() {
    // A version below the minimum fails the check before any account is read.
    for (version, outcome) in [("codex-cli 0.200.0", "succeeded"), ("codex-cli 0.1.0", "failed")] {
        let answer = status_check(version);
        let auth = answer["auth"].as_object().unwrap();
        for (member, expected) in [
            ("auth_id", json!("asked")),
            ("provider", json!("codex")),
            ("action", json!("status")),
            ("outcome", json!(outcome)),
            ("cancellation", Value::Null),
        ] {
            assert_eq!(auth.get(member), Some(&expected), "{member}: {answer}");
        }
    }
}

/// The finished frame of a Codex status check against a fake CLI of `version`.
fn status_check(version: &str) -> Value {
    let root = TempDir::new("auth-status");
    let home = canonical(&root.path);
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    let text = |path: &std::path::Path| path.to_string_lossy().into_owned();
    let host = [
        ("HOME".to_owned(), text(&home)),
        ("USERPROFILE".to_owned(), text(&home)),
        ("CODEX_HOME".to_owned(), text(&home.join(".codex"))),
    ];
    let executable = sidecar(&home, "codex", version, "auth");
    let mut core = Core::start(Launch {
        env: confined_env(&root.path, None, &host),
        native_env: Vec::new(),
        gate: None,
        inherit: None,
    });
    core.hello();
    core.send(&json!({
        "type": "auth", "auth_id": "asked", "provider": "codex", "action": "status",
        "deadline_seconds": 60, "executable": [executable],
    }));
    loop {
        let frame = frame_of(&core);
        if frame["type"] == "finished" {
            return frame;
        }
    }
}
