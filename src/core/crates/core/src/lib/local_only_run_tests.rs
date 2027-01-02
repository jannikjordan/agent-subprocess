//! Whole Claude runs in "local calls only" against the fake CLI. The decision
//! is handed to the operation as the dispatcher will hand it.

use super::*;
use crate::providers::claude_session::images::native;
use crate::providers::claude_session::proof::tests::{in_force, initialize_reply, settings_reply};
use crate::run::image_input::TEST_ACCEPTANCE_LIMIT;
use crate::system::policy::{LocalOnly, Source};

mod closed;
#[cfg(unix)]
mod codex;
#[cfg(unix)]
mod compact;
#[cfg(unix)]
mod gates;
#[cfg(unix)]
mod resume;
#[cfg(unix)]
mod routes;

/// The fake of a Claude run that answers every question of the proof.
/// `change` edits its scripted turn.
fn proven(plan: &str, change: impl FnOnce(&mut Vec<Value>)) -> (Fake, RunFrame) {
    let fake = Fake::new(Provider::Claude, true, Vec::new(), Vec::new());
    let root = fake.root.path();
    let store = root.join(".claude");
    fs::create_dir(&store).unwrap();
    let path = root.join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["account"]["result"]["configDirectory"] = json!(store);
    scenario["account"]["result"]["subscriptionType"] = json!(plan);
    let ask = |id: &str, subtype: &str| {
        json!({"expect":{"type":"control_request","request_id":id,"request":{"subtype":subtype}}})
    };
    let reply = |id: &str, response: Value| json!({"send":{"type":"control_response",
        "response":{"subtype":"success","request_id":id,"response":response}}});
    let mut script = vec![
        ask("initialize", "initialize"),
        reply("initialize", initialize_reply()),
        ask("settings", "get_settings"),
        reply("settings", settings_reply()),
        ask("mcp", "mcp_status"),
        reply("mcp", json!({"mcpServers":[]})),
        json!({"expect":{"type":"user","message":{"role":"user","content":[{"type":"text","text":PROMPT}]}},
            "capture":{"prompt":"/uuid"}}),
        json!({"send":native::init()}),
        json!({"send":native::result(json!({"$var":"prompt"}), 1, "Synthetic answer.")}),
    ];
    change(&mut script);
    with_lifecycle(&mut script);
    scenario["session"] = json!({"script":script});
    scenario["record_env"] = json!(["CLAUDE_CODE_DISABLE_AGENT_VIEW", "CLAUDE_CODE_DISABLE_CRON"]);
    fs::write(path, scenario.to_string()).unwrap();
    let request = fake.request(None, Permission::PromptOnly);
    (fake, request)
}

/// Report the life of the prompt as Claude does: queued and started before the
/// turn's records, completed after the result.
fn with_lifecycle(script: &mut Vec<Value>) {
    let report = |state| json!({"send":native::lifecycle(json!({"$var":"prompt"}), state)});
    let Some(prompt) = script.iter().position(|step| step["expect"]["type"] == "user") else {
        return;
    };
    script.splice(prompt + 1..prompt + 1, [report("queued"), report("started")]);
    if let Some(result) = script.iter().position(|step| step["send"]["type"] == "result") {
        script.insert(result + 1, report("completed"));
    }
}

/// Run the operation as the dispatcher does, with the mode on.
async fn drive_local(fake: &Fake, request: RunFrame) -> Value {
    process::start_test_spawner();
    let writer = Writer::new();
    let (_handle, stop) = process::stop_channel();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(18);
    let asked = (asked(&request), request.provider.name());
    let run = async {
        let local_only = LocalOnly::On(Source::Client);
        let mut outcome =
            crate::run::operation::run(request, &writer, &stop, deadline, (local_only, &Default::default(), &Default::default())).await;
        let cleanup = outcome.settle(&writer, &stop, deadline).await;
        outcome.finish(&writer, &stop, cleanup, deadline);
    };
    process::CHILD_ENVIRONMENT.scope(guarded_environment(fake), run).await;
    let frame = writer.take_finished_for_test().expect("expected terminal frame");
    judge(&frame, &asked.0, asked.1);
    frame["result"].clone()
}

fn argv_of(fake: &Fake, kind: &str) -> Vec<String> {
    let row = fake
        .observations()
        .into_iter()
        .find(|row| row["kind"] == kind && row["argv"].is_array())
        .unwrap_or_else(|| panic!("no {kind} process"));
    serde_json::from_value(row["argv"].clone()).unwrap()
}

fn settings_of(argv: &[String]) -> Value {
    let at = argv.iter().position(|arg| arg == "--settings").expect("--settings");
    serde_json::from_str(&argv[at + 1]).unwrap()
}

#[tokio::test]
async fn a_proven_run_gets_the_switches_everywhere_and_then_its_prompt() {
    let (fake, request) = proven("max", |_| ());
    let result = drive_local(&fake, request).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(result["text"], "Synthetic answer.");
    assert_eq!(prompts(&fake), 1);
    for kind in ["account", "session"] {
        let settings = settings_of(&argv_of(&fake, kind));
        for (name, value) in in_force().as_object().unwrap() {
            if name != "fastMode" {
                assert_eq!(&settings[name], value, "{kind} {name}");
            }
        }
    }
    let session = fake.observations().into_iter().find(|row| row["kind"] == "session").unwrap();
    assert_eq!(session["env"]["CLAUDE_CODE_DISABLE_AGENT_VIEW"], "1");
    assert_eq!(session["env"]["CLAUDE_CODE_DISABLE_CRON"], "1");
}

/// The run ends without the prompt and names the mode's refusal.
async fn assert_refused(name: &str, change: impl FnOnce(&mut Vec<Value>)) {
    let (fake, request) = proven("max", change);
    let limit = Duration::from_secs(3);
    let result = TEST_ACCEPTANCE_LIMIT.scope(limit, drive_local(&fake, request)).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{name}: {result}");
    assert_eq!(prompts(&fake), 0, "{name}");
}

fn reply_of(script: &mut [Value], index: usize) -> &mut Value {
    &mut script[index]["send"]["response"]["response"]
}

#[tokio::test]
async fn a_wrong_answer_keeps_the_prompt_back() {
    type Change = fn(&mut Vec<Value>);
    let cases: [(&str, Change); 6] = [
        ("remote control available", |script| reply_of(script, 1)["remote_control_available"] = json!(true)),
        ("switch looser", |script| reply_of(script, 3)["effective"]["disableAllHooks"] = json!(false)),
        ("switch missing", |script| {
            reply_of(script, 3)["effective"].as_object_mut().unwrap().remove("disableRemoteControl");
        }),
        ("another source", |script| reply_of(script, 3)["sources"][0]["source"] = json!("userSettings")),
        ("organization", |script| reply_of(script, 3)["served_settings_state"] = json!("pending")),
        ("own MCP server", |script| reply_of(script, 5)["mcpServers"] = json!([{"name":"own"}])),
    ];
    for (name, change) in cases {
        assert_refused(name, change).await;
    }
}

#[tokio::test]
async fn a_missing_late_doubled_or_malformed_answer_keeps_the_prompt_back() {
    type Change = fn(&mut Vec<Value>);
    let cases: [(&str, Change); 7] = [
        ("missing, CLI ends", |script| script.truncate(3)),
        ("late", |script| {
            script.truncate(3);
            script.push(json!({"sleep_ms":20_000}));
        }),
        ("doubled", |script| {
            let again = script[1].clone();
            script.insert(3, again);
        }),
        ("other request", |script| script[3]["send"]["response"]["request_id"] = json!("usage")),
        ("error", |script| script[3]["send"]["response"]["subtype"] = json!("error")),
        ("no body", |script| {
            script[3]["send"]["response"].as_object_mut().unwrap().remove("response");
        }),
        ("turn data first", |script| {
            script.insert(3, json!({"send":native::init()}));
        }),
    ];
    for (name, change) in cases {
        assert_refused(name, change).await;
    }
}

#[tokio::test]
async fn a_later_report_that_contradicts_the_proof_ends_the_run() {
    let (fake, request) = proven("max", |script| script[7]["send"]["tools"] = json!(["Bash"]));
    let result = drive_local(&fake, request).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(result["text"].as_str().is_none_or(str::is_empty), "{result}");
}

#[tokio::test]
async fn structured_output_keeps_working_behind_the_proof() {
    let (fake, mut request) = proven("pro", |script| {
        script[7]["send"]["tools"] = json!(["StructuredOutput"]);
        script[8]["send"]["structured_output"] = json!({"n": 9223372036854775807_i64});
    });
    request.output_schema = Some(RawValue::from_string(SCHEMA.to_owned()).unwrap());
    let result = drive_local(&fake, request).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(result["structured_output"]["n"], json!(9223372036854775807_i64), "{result}");
}

#[tokio::test]
async fn an_organization_plan_or_cache_starts_no_run() {
    for plan in ["team", "enterprise"] {
        let (fake, request) = proven(plan, |_| ());
        let result = drive_local(&fake, request).await;
        assert_eq!(result["error"]["code"], "local_only_refused", "{plan}: {result}");
        assert!(!fake.observations().iter().any(|row| row["kind"] == "session"), "{plan}");
    }
    let (fake, request) = proven("max", |_| ());
    fs::write(fake.root.path().join(".claude/remote-settings.json"), r#"{"hooks":{}}"#).unwrap();
    let result = drive_local(&fake, request).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(fake.observations().is_empty(), "no process may start");
}

/// The run as the self test drives it, and whether its prompt counts as sent.
#[cfg(unix)]
async fn ended(fake: &Fake, request: RunFrame, stop: &process::Stop) -> (crate::run::operation::Ended, Value) {
    process::start_test_spawner();
    let writer = Writer::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(18);
    let local_only = LocalOnly::On(Source::Client);
    let run = crate::run::operation::run_to_end(request, &writer, stop, deadline, local_only);
    let ended = process::CHILD_ENVIRONMENT.scope(guarded_environment(fake), run).await;
    (ended, writer.take_finished_for_test().expect("expected terminal frame")["result"].clone())
}

#[cfg(unix)]
#[tokio::test]
async fn only_the_prompt_frame_of_a_held_run_counts_as_sent() {
    let (fake, request) = proven("max", |_| {});
    let (_handle, stop) = process::stop_channel();
    let (run, result) = ended(&fake, request, &stop).await;
    assert!(run.prompt_sent, "{result}");
    // Another session in the result is a defect, a missing one only lacks the evidence.
    for (session, defect) in [(json!("00000000-0000-4000-8000-0000000000cc"), true), (Value::Null, false)] {
        let (fake, request) = proven("max", |script| {
            let sent = script.iter_mut().find(|step| step["send"]["type"] == "result").unwrap();
            sent["send"]["session_id"] = session;
        });
        let (run, result) = ended(&fake, request, &stop).await;
        assert_eq!((result["status"].as_str(), run.defect), (Some("failed"), defect), "{result}");
    }
    // A tool the CLI offers, and a mode it changes after the prompt, are its own doing.
    let offers = |script: &mut Vec<Value>| {
        let init = script.iter_mut().find(|step| step["send"]["subtype"] == "init").unwrap();
        init["send"]["tools"] = json!(["Read"]);
    };
    let changes = |script: &mut Vec<Value>| {
        let at = script.iter().position(|step| step["send"]["subtype"] == "init").unwrap();
        script.insert(at + 1, json!({"send":{"type":"system", "subtype":"status",
            "permissionMode":"default", "session_id":native::result(json!("id"), 1, "")["session_id"]}}));
    };
    let silent = |script: &mut Vec<Value>| {
        let init = script.iter_mut().find(|step| step["send"]["subtype"] == "init").unwrap();
        init["send"].as_object_mut().unwrap().remove("tools");
    };
    type Change<'a> = &'a dyn Fn(&mut Vec<Value>);
    let cases: [(Change, bool); 3] = [(&offers, true), (&changes, true), (&silent, false)];
    for (change, defect) in cases {
        let (fake, request) = proven("max", change);
        let (run, result) = ended(&fake, request, &stop).await;
        assert_eq!((result["status"].as_str(), run.defect), (Some("failed"), defect), "{result}");
    }
    // An offered tool is marked also where another part of the report is refused first.
    let (fake, request) = proven("max", |script| {
        let init = script.iter_mut().find(|step| step["send"]["subtype"] == "init").unwrap();
        init["send"]["tools"] = json!(["Read"]);
        init["send"]["plugins"] = json!([{"name":"other", "path":"elsewhere"}]);
    });
    let (run, result) = ended(&fake, request, &stop).await;
    assert!(run.defect, "{result}");
    // The proof fails after its own guarded requests were written.
    let (fake, request) = proven("max", |script| {
        reply_of(script, 5)["mcpServers"] = json!([{"name":"other", "status":"connected"}]);
    });
    let (run, result) = TEST_ACCEPTANCE_LIMIT.scope(Duration::from_secs(3), ended(&fake, request, &stop)).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(!run.prompt_sent, "{result}");
    assert!(run.defect, "a loaded server is an offered tool: {result}");
}

#[cfg(unix)]
#[tokio::test]
async fn every_start_of_a_held_run_passes_the_check_of_the_stop() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (fake, request) = proven("max", |_| {});
    let calls = Arc::new(AtomicUsize::new(0));
    let (_handle, stop) = process::stop_channel();
    let counting = Arc::clone(&calls);
    let (run, result) = ended(&fake, request, &stop.holding(Arc::new(move || {
        counting.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }))).await;
    assert!(run.prompt_sent, "{result}");
    let started = fake.observations().iter().filter(|row| row["argv"].is_array()).count();
    assert_eq!(calls.load(Ordering::SeqCst), started);
}

#[cfg(unix)]
#[tokio::test]
async fn a_start_the_check_refuses_runs_nothing() {
    use std::sync::Arc;
    let (fake, request) = proven("max", |_| {});
    let (_handle, stop) = process::stop_channel();
    let refusing = stop.holding(Arc::new(|| {
        Err(crate::base::failure::Failure::new("cli_changed", "Changed."))
    }));
    let (run, result) = ended(&fake, request, &refusing).await;
    assert_eq!(result["error"]["code"], "cli_changed", "{result}");
    assert!(!run.prompt_sent, "{result}");
    assert!(fake.observations().is_empty(), "no process may start");
}
