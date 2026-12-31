//! Whole Claude runs with an API key against the fake CLI. The frames and
//! records have the shapes Claude Code 2.1.358 sends for a key.

use super::*;
use crate::account::auth::api_key::RunAuth;
use crate::providers::claude_session::images::native;
use crate::run::image_input::TEST_ACCEPTANCE_LIMIT;
use crate::system::policy::{LocalOnly, Source};

/// Made up. It must show up nowhere but in the environment of two processes.
const KEY: &str = "made-up-api-key-that-must-not-show";
const VARIABLES: [&str; 3] = ["ANTHROPIC_API_KEY", "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST"];

fn key_status() -> Value {
    json!({"loggedIn":true, "authMethod":"api_key", "apiProvider":"firstParty",
        "apiKeySource":"ANTHROPIC_API_KEY"})
}

fn init_with_key() -> Value {
    let mut init = native::init();
    init["apiKeySource"] = json!("ANTHROPIC_API_KEY");
    init
}

/// The answering script: what the CLI reads and sends in one process.
fn script() -> Vec<Value> {
    let account = json!({"tokenSource":"none", "apiKeySource":"ANTHROPIC_API_KEY", "apiProvider":"firstParty"});
    let report = |state| json!({"send":native::lifecycle(json!({"$var":"prompt"}), state)});
    vec![
        json!({"expect":{"type":"control_request","request_id":"initialize","request":{"subtype":"initialize"}}}),
        json!({"send":{"type":"system","subtype":"ui_invalidate","event":"ui.render"}}),
        json!({"send":{"type":"control_response","response":{"subtype":"success","request_id":"initialize",
            "response":{"remote_control_available":false,"commands":[],"account":account}}}}),
        json!({"expect":{"type":"user","message":{"role":"user","content":[{"type":"text","text":PROMPT}]}},
            "capture":{"prompt":"/uuid"}}),
        report("queued"),
        report("started"),
        json!({"send":init_with_key()}),
        json!({"send":native::result(json!({"$var":"prompt"}), 1, "Synthetic answer.")}),
        report("completed"),
    ]
}

struct Scripted {
    status: Value,
    script: Vec<Value>,
}

fn keyed(change: impl FnOnce(&mut Scripted)) -> (Fake, RunFrame) {
    let fake = Fake::new(Provider::Claude, true, Vec::new(), Vec::new());
    let root = fake.root.path();
    let store = root.join(".claude");
    fs::create_dir(&store).unwrap();
    let mut scripted = Scripted { status: key_status(), script: script() };
    scripted.status["configDirectory"] = json!(store);
    change(&mut scripted);
    let path = root.join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["account"]["result"] = scripted.status;
    scenario["session"] = json!({"script":scripted.script});
    scenario["record_env"] = json!(VARIABLES);
    fs::write(path, scenario.to_string()).unwrap();
    let mut request = fake.request(None, Permission::PromptOnly);
    request.auth = RunAuth::read(Some(&json!({"type":"api_key", "key":KEY})));
    (fake, request)
}

/// Keeps every byte the core writes to the SDK.
#[derive(Clone, Default)]
struct Wire(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl io::Write for Wire {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The result, and everything written for the run, with the `repr` of its auth.
async fn drive(fake: &Fake, request: RunFrame, local_only: LocalOnly) -> (Value, String) {
    drive_stopping(fake, request, local_only, None).await
}

/// As `drive`, with a cancel after `cancel`.
async fn drive_stopping(
    fake: &Fake,
    request: RunFrame,
    local_only: LocalOnly,
    cancel: Option<Duration>,
) -> (Value, String) {
    process::start_test_spawner();
    let wire = Wire::default();
    let sink = wire.clone();
    let (writer, thread) = Writer::start_sink(Default::default(), move || sink).unwrap();
    let (handle, stop) = process::stop_channel();
    let seconds = Duration::from_secs_f64(request.deadline_seconds);
    let deadline = tokio::time::Instant::now() + seconds;
    let asked = (asked(&request), request.provider.name());
    let printed = format!("{:?}", request.auth);
    let run = async {
        let mut outcome =
            crate::run::operation::run(request, &writer, &stop, deadline, local_only).await;
        let cleanup = outcome.settle(&writer, &stop, deadline).await;
        outcome.finish(&writer, &stop, cleanup, deadline);
    };
    let cancelling = async {
        if let Some(after) = cancel {
            tokio::time::sleep(after).await;
            handle.request(process::StopReason::Cancel);
        }
    };
    tokio::join!(process::CHILD_ENVIRONMENT.scope(guarded_environment(fake), run), cancelling);
    thread.join().unwrap();
    let output = String::from_utf8(wire.0.lock().unwrap().clone()).unwrap();
    let frame = output
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|frame| frame["type"] == "finished")
        .expect("terminal frame");
    judge(&frame, &asked.0, asked.1);
    (frame["result"].clone(), format!("{printed}{output}"))
}

async fn run(fake: &Fake, request: RunFrame) -> (Value, String) {
    let limit = Duration::from_secs(3);
    TEST_ACCEPTANCE_LIMIT.scope(limit, drive(fake, request, LocalOnly::Off)).await
}

/// The key was in the environment of the status check and of the answering
/// process only, and in no argument and no output.
fn assert_isolated(fake: &Fake, output: &str) {
    assert!(!output.contains(KEY) && !output.contains("made-up-api-key"), "{output}");
    for row in fake.observations() {
        assert!(!row["argv"].to_string().contains("made-up-api-key"), "{row}");
        let kind = row["kind"].as_str().unwrap_or_default();
        let holds = row["env"]["ANTHROPIC_API_KEY"] == KEY;
        if row["argv"].is_array() {
            let probe = row["argv"].as_array().unwrap().iter().any(|arg| arg == "--help" || arg == "--version");
            assert_eq!(holds, !probe && matches!(kind, "account" | "session"), "{row}");
        }
    }
}

#[tokio::test]
async fn a_run_with_a_key_proves_it_and_then_sends_the_prompt() {
    let (fake, request) = keyed(|_| ());
    let (result, output) = run(&fake, request).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(result["text"], "Synthetic answer.");
    assert_eq!(result["auth_source"], "api_key", "{result}");
    assert_eq!(prompts(&fake), 1);
    assert_isolated(&fake, &output);
    let session = fake.observations().into_iter().find(|row| row["kind"] == "session" && row["argv"].is_array()).unwrap();
    assert_eq!(session["env"]["CLAUDE_CODE_SUBPROCESS_ENV_SCRUB"], Value::Null);
    assert_eq!(session["env"]["CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST"], "1");
}

/// The run ends without the prompt, with `auth_mismatch` and no auth source.
async fn assert_mismatch(name: &str, change: impl FnOnce(&mut Scripted)) {
    let (fake, request) = keyed(change);
    let (result, output) = run(&fake, request).await;
    assert_eq!(result["error"]["code"], "auth_mismatch", "{name}: {result}");
    assert_eq!(result["auth_source"], Value::Null, "{name}");
    assert_eq!(prompts(&fake), 0, "{name}");
    assert_isolated(&fake, &output);
}

fn account(scripted: &mut Scripted) -> &mut Value {
    &mut scripted.script[2]["send"]["response"]["response"]["account"]
}

#[tokio::test]
async fn any_other_sign_in_keeps_the_prompt_back() {
    type Change = fn(&mut Scripted);
    let cases: [(&str, Change); 10] = [
        ("status: a token", |s| s.status["authMethod"] = json!("oauth_token")),
        ("status: another provider", |s| s.status["apiProvider"] = json!("bedrock")),
        ("status: a helper", |s| s.status["apiKeySource"] = json!("apiKeyHelper")),
        ("status: a managed key", |s| s.status["apiKeySource"] = json!("/login managed key")),
        ("process: the plan", |s| *account(s) = json!({"apiProvider":"firstParty","subscriptionType":"Claude Max"})),
        ("process: a token", |s| account(s)["tokenSource"] = json!("ANTHROPIC_AUTH_TOKEN")),
        ("process: another provider", |s| *account(s) = json!({"apiProvider":"bedrock"})),
        ("process: no account", |s| *account(s) = Value::Null),
        ("process: no answer", |s| s.script.truncate(1)),
        ("process: answers late", |s| {
            s.script.truncate(1);
            s.script.push(json!({"sleep_ms":20_000}));
        }),
    ];
    for (name, change) in cases {
        assert_mismatch(name, change).await;
    }
}

#[tokio::test]
async fn a_report_of_another_sign_in_ends_the_run() {
    type Change = fn(&mut Scripted);
    let cases: [(&str, Change); 4] = [
        ("the default mode", |s| s.script[6]["send"]["permissionMode"] = json!("default")),
        ("no key", |s| s.script[6]["send"]["apiKeySource"] = json!("none")),
        ("a tool", |s| s.script[6]["send"]["tools"] = json!(["Bash"])),
        ("another mode", |s| s.script[6]["send"]["permissionMode"] = json!("acceptEdits")),
    ];
    for (name, change) in cases {
        let (fake, request) = keyed(change);
        let (result, output) = run(&fake, request).await;
        assert_eq!(result["error"]["code"], "auth_mismatch", "{name}: {result}");
        assert!(result["text"].as_str().is_none_or(str::is_empty), "{name}: {result}");
        assert_isolated(&fake, &output);
    }
}

/// The records of a refused request, as measured against a local server.
fn refused_by_provider(script: &mut Vec<Value>, category: &str, status: u64, text: &str) {
    let report = json!({"type":"assistant","error":category,"session_id":native::SESSION,
        "parent_tool_use_id":null,"message":{"role":"assistant","model":"<synthetic>",
        "content":[{"type":"text","text":text}]}});
    let result = &mut script[7]["send"];
    result["is_error"] = json!(true);
    result["result"] = json!(text);
    result["api_error_status"] = json!(status);
    script.insert(7, json!({"send":report}));
}

#[tokio::test]
async fn a_provider_refusal_names_the_key_or_the_credit() {
    let cases = [
        ("authentication_failed", 401, "Invalid API key · Fix external API key", "credentials_refused"),
        ("billing_error", 402, "Credit balance is too low", "credit_exhausted"),
        ("billing_error", 400, "Credit balance is too low", "credit_exhausted"),
        ("unknown", 402, "API Error: 402 status code (no body)", "provider_error"),
        ("rate_limit", 429, "API Error: Request rejected (429) · rate limit", "quota_exceeded"),
    ];
    for (category, status, text, code) in cases {
        for schema in [false, true] {
            let (fake, mut request) = keyed(|s| refused_by_provider(&mut s.script, category, status, text));
            if schema {
                request.output_schema = Some(RawValue::from_string(SCHEMA.to_owned()).unwrap());
            }
            let (result, output) = run(&fake, request).await;
            assert_eq!(result["error"]["code"], code, "{category} {status} {schema}: {result}");
            assert_eq!(result["auth_source"], "api_key", "{category}: {result}");
            assert_isolated(&fake, &output);
        }
    }
}

#[tokio::test]
async fn a_failing_process_tells_nothing_about_the_key() {
    let (fake, request) = keyed(|s| {
        s.script.truncate(4);
        s.script.push(json!({"stderr":format!("Error: bad request with x-api-key {KEY}")}));
        s.script.push(json!({"exit":1}));
    });
    let (result, output) = run(&fake, request).await;
    assert_eq!(result["status"], "failed", "{result}");
    assert_isolated(&fake, &output);
}

// The dispatcher refuses this before a process; the operation still sends
// no prompt.
#[tokio::test]
async fn local_calls_only_and_a_key_send_no_prompt() {
    let (fake, request) = keyed(|_| ());
    let limit = Duration::from_secs(3);
    let mode = LocalOnly::On(Source::Client);
    let (result, output) = TEST_ACCEPTANCE_LIMIT.scope(limit, drive(&fake, request, mode)).await;
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(prompts(&fake), 0);
    assert!(!output.contains(KEY));
}

#[tokio::test]
async fn an_unreadable_auth_member_starts_no_process_and_is_not_repeated() {
    let (fake, mut request) = keyed(|_| ());
    request.auth = RunAuth::read(Some(&json!({"type":"api_key", "key":KEY, "extra":1})));
    let (result, output) = run(&fake, request).await;
    assert_eq!(result["status"], "failed", "{result}");
    assert!(fake.observations().is_empty(), "no process may start");
    assert!(!output.contains(KEY) && !result.to_string().contains("made-up-api-key"));
}

/// A CLI that reads the request for `initialize` and then says nothing.
fn silent(scripted: &mut Scripted) {
    scripted.script.truncate(1);
    scripted.script.push(json!({"sleep_ms":20_000}));
}

#[tokio::test]
async fn a_stop_and_a_timeout_keep_their_names_and_send_no_prompt() {
    for (code, cancel, seconds) in [("cancelled", Some(2), 18.0), ("timeout", None, 4.0)] {
        let (fake, mut request) = keyed(silent);
        request.deadline_seconds = seconds;
        let cancel = cancel.map(Duration::from_secs);
        let (result, output) = drive_stopping(&fake, request, LocalOnly::Off, cancel).await;
        assert_eq!(result["error"]["code"], code, "{result}");
        assert_eq!(prompts(&fake), 0, "{code}");
        assert_isolated(&fake, &output);
    }
}
