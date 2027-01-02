//! Every Claude route the table offers, through the dispatcher: it asks the
//! mode, checks the settings sources before each process and proves the
//! process before a prompt. A refused route starts nothing.

use super::*;
use crate::run::operation::TEST_DISCOVERY_CANDIDATES;
use crate::system::claims::TEST_NAMESPACE;
use crate::system::platform::create_private_directory;
use crate::system::platform::schema_file::profile_directory::TEST_PROFILE_BASE;
use crate::system::policy::Asked;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The fake under one executable word, as the table asks for in the mode. It
/// reads the scenario that lies beside it.
pub(super) fn launcher(fake: &Fake) -> PathBuf {
    let launcher = fake.root.path().join("claude");
    if !launcher.exists() {
        process::copy_program(evidence::schema_fake_cli(), &launcher);
    }
    let scenario = fake.root.path().join("scenario.json");
    fs::copy(scenario, fake.root.path().join("claude.scenario.json")).unwrap();
    launcher
}

pub(super) fn claims(fake: &Fake) -> PathBuf {
    let claims = fake.root.path().join("claims");
    if !claims.exists() {
        create_private_directory(&claims).unwrap();
    }
    claims
}

/// Run `operation` in the environment, the claim folder and the test evidence
/// of `fake`. No Anthropic profile root may be left when it ends.
pub(super) async fn scoped<T>(fake: &Fake, operation: impl Future<Output = T>) -> T {
    let launcher = launcher(fake);
    let run = process::CHILD_ENVIRONMENT.scope(guarded_environment(fake), operation);
    // The fake's copy stands for the fake in the test evidence of the routes.
    let run = TEST_DISCOVERY_CANDIDATES.scope(vec![launcher], run);
    let base = fake.root.path().join("profile-base");
    if !base.exists() {
        create_private_directory(&base).unwrap();
    }
    let base = base.canonicalize().unwrap();
    let run = evidence::TEST_RUN_ROUTES.scope(routes(), TEST_NAMESPACE.scope(claims(fake), run));
    // Boxed: one more scope is too much for the stack of a test thread.
    let outcome = TEST_PROFILE_BASE.scope(base.clone(), Box::pin(run)).await;
    let left: Vec<_> = fs::read_dir(&base).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    assert!(left.is_empty(), "profile roots are left: {left:?}");
    outcome
}

/// Send one frame to the dispatcher and give what it finished with.
pub(super) async fn dispatch(fake: &Fake, frame: Value, local_only: bool) -> Value {
    dispatch_heard(fake, frame, local_only).await.0
}

/// The result of a dispatch and the events that went out before it.
pub(super) async fn dispatch_heard(fake: &Fake, frame: Value, local_only: bool) -> (Value, Vec<Value>) {
    dispatch_cancelling(fake, frame, local_only, std::future::pending()).await
}

/// As `dispatch_heard`, and send `cancel` once `when` is over.
pub(super) async fn dispatch_cancelling(
    fake: &Fake,
    frame: Value,
    local_only: bool,
    when: impl Future<Output = ()> + Send + 'static,
) -> (Value, Vec<Value>) {
    process::start_test_spawner();
    let writer = Writer::new();
    let asked = Asked { local_only, require: false };
    let dispatched = async {
        // Read inside the scopes: the frame is judged by the test evidence too.
        let first = crate::wire::protocol::parse_frame(frame.to_string().as_bytes(), true);
        let serve = crate::serve(|_, sender: mpsc::Sender<Inbound>, _, _| {
            if local_only {
                sender.try_send(Inbound::LocalOnly(asked)).expect("send wishes");
            }
            sender.try_send(first).expect("send request");
            let cancel = sender.clone();
            let cancelling = tokio::spawn(async move {
                when.await;
                let _ = cancel.send(Inbound::Cancel).await;
            });
            Ok((writer.clone(), move || {
                cancelling.abort();
                drop(sender);
            }))
        });
        with_guard_route(serve).await
    };
    let checked = Arc::<AtomicUsize>::default();
    let before = kinds(fake).len();
    let run = process::TEST_CHECKED_STARTS.scope(Arc::clone(&checked), scoped(fake, dispatched));
    let code = tokio::time::timeout(Duration::from_secs(30), run).await.expect("no end");
    assert_eq!(code, 0);
    if local_only {
        // Every process the mode starts went through a check at the spawner.
        let checked = checked.load(Ordering::SeqCst);
        assert_eq!(checked, kinds(fake).len() - before, "{:?}", kinds(fake));
    }
    let frame = writer.take_finished_for_test().expect("expected terminal frame");
    let events = std::iter::from_fn(|| writer.take_event_for_one_turn_test()).collect();
    let result = ["result", "auth"].iter().find_map(|name| frame.get(name).cloned()).unwrap_or(frame);
    (result, events)
}

fn routes() -> Vec<RunRoute> {
    let each = |provider, permission| {
        [Retention::Ephemeral, Retention::Persistent, Retention::Resume]
            .map(|retention| route(provider, permission, retention))
    };
    [
        each(Provider::Claude, Permission::PromptOnly),
        each(Provider::Claude, Permission::WorkspaceRead),
        each(Provider::Codex, Permission::PromptOnly),
    ]
    .concat()
}

/// A run frame of `fake`; `extra` adds and replaces members.
pub(super) fn run_frame(fake: &Fake, extra: &Value) -> Value {
    let mut frame = json!({"type":"run", "run_id":"route", "provider":"claude",
        "cwd":fake.workspace, "prompt":PROMPT, "permissions":"prompt_only",
        "deadline_seconds":18.0, "executable":[launcher(fake)]});
    frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    frame
}

/// The frame of the Python SDK: it asks for every report on every run.
#[tokio::test]
async fn route_run_as_the_sdk_sends_it() {
    let (fake, _) = proven("max", |_| ());
    let asked: serde_json::Map<String, Value> = ["run_usage", "tool_inventory"]
        .into_iter()
        .map(|name| (name.to_owned(), json!(true)))
        .collect();
    let result = dispatch(&fake, run_frame(&fake, &Value::Object(asked)), true).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert!(result["tool_inventory"].is_object(), "{result}");
}

/// The closed list of record kinds stays closed, and only the run's own prompt
/// may be reported.
#[tokio::test]
async fn route_run_refuses_what_it_did_not_send() {
    let foreign = "00000000-0000-4000-8000-0000000000bb";
    let cases = [
        (native::lifecycle(json!(foreign), "queued"), "local_only_refused"),
        (json!({"type":"command_lifecycle", "state":"queued"}), "local_only_refused"),
        (json!({"type":"mystery"}), "local_only_refused"),
    ];
    for (record, code) in cases {
        // Before the result and after it.
        for at in [7, 9] {
            let sent = record.clone();
            let (fake, _) = proven("max", move |script| script.insert(at, json!({"send":sent})));
            let result = dispatch(&fake, run_frame(&fake, &json!({})), true).await;
            // After the result only what shows that Claude goes on counts.
            if at == 9 && record["type"] == "mystery" {
                assert_eq!(result["status"], "succeeded", "{result}");
                continue;
            }
            assert_eq!(result["error"]["code"], code, "{at} {record}: {result}");
        }
    }
}

/// Organization settings that Claude cached in the account folder.
fn cache_organization_settings(fake: &Fake) {
    fs::write(fake.root.path().join(".claude/remote-settings.json"), r#"{"hooks":{}}"#).unwrap();
}

fn kinds(fake: &Fake) -> Vec<String> {
    fake.observations()
        .iter()
        .filter(|row| row["argv"].is_array())
        .filter_map(|row| row["kind"].as_str().map(str::to_owned))
        .collect()
}

fn assert_switched(argv: &[String]) {
    let settings = settings_of(argv);
    for name in ["disableRemoteControl", "disableAgentView", "disableAllHooks"] {
        assert_eq!(settings[name], true, "{name}: {argv:?}");
    }
}

type Change = fn(&mut Vec<Value>);

/// One offered run route: it succeeds behind the proof, a looser answer keeps
/// its prompt back, and a cached organization setting starts nothing.
async fn assert_run_route(extra: Value, change: Change) {
    let (fake, _) = proven("max", change);
    let result = dispatch(&fake, run_frame(&fake, &extra), true).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(prompts(&fake), 1);
    assert_switched(&argv_of(&fake, "session"));

    let (fake, _) = proven("max", |script| {
        change(script);
        let settings = script.iter_mut()
            .find(|step| step["send"]["response"]["request_id"] == "settings")
            .unwrap();
        settings["send"]["response"]["response"]["effective"]["disableAllHooks"] = json!(false);
    });
    let result = dispatch(&fake, run_frame(&fake, &extra), true).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert_eq!(prompts(&fake), 0);

    let (fake, _) = proven("max", change);
    cache_organization_settings(&fake);
    let result = dispatch(&fake, run_frame(&fake, &extra), true).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(fake.observations().is_empty(), "no process may start");
}

fn unchanged(_: &mut Vec<Value>) {}

#[tokio::test]
async fn route_prompt_only() {
    assert_run_route(json!({}), unchanged).await;
}

// The core offers workspace reads on macOS only.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn route_workspace_read() {
    assert_run_route(json!({"permissions":"workspace_read"}), unchanged).await;
}

#[tokio::test]
async fn route_persistent_chat() {
    assert_run_route(json!({"session":"persistent"}), unchanged).await;
}

#[tokio::test]
async fn route_answer_deltas() {
    assert_run_route(json!({"answer_deltas":true}), unchanged).await;
}

// Turn limits exist only for workspace reads on macOS.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn route_turn_limit() {
    assert_run_route(json!({"max_turns":2, "permissions":"workspace_read"}), unchanged).await;
}

#[tokio::test]
async fn route_run_usage() {
    assert_run_route(json!({"run_usage":true}), unchanged).await;
}

/// The CLI stops the turn at its limit and exits unsuccessfully.
#[cfg(target_os = "macos")]
fn cut_off(script: &mut Vec<Value>) {
    let result = &mut script.last_mut().unwrap()["send"];
    result["subtype"] = json!("error_max_turns");
    result["is_error"] = json!(true);
    result["num_turns"] = json!(2);
    script.push(json!({"exit":1}));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_turn_cutoff_ends_the_run_as_the_turn_limit() {
    let (fake, _) = proven("max", cut_off);
    let extra = json!({"max_turns":2, "permissions":"workspace_read"});
    let result = dispatch(&fake, run_frame(&fake, &extra), true).await;
    assert_eq!(result["error"]["code"], "limit_turns", "{result}");
}

/// The held run judges a guarded turn without the cutoff rule. No run reaches
/// that: the guard takes prompt_only, a turn limit takes workspace_read.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_turn_limit_never_meets_the_usage_guard() {
    for permissions in ["prompt_only", "workspace_read"] {
        let (fake, _) = proven("max", guard_script);
        write_claude_state(&fake, |_| ());
        let extra = json!({"max_turns":2, "max_used_percent":{"weekly":80},
            "permissions":permissions});
        let result = dispatch(&fake, run_frame(&fake, &extra), true).await;
        assert_eq!(result["error"]["code"], "limit_unsupported", "{permissions}: {result}");
        assert_eq!(prompts(&fake), 0);
    }
}

#[tokio::test]
async fn route_output_schema() {
    let schema: Value = serde_json::from_str(SCHEMA).unwrap();
    assert_run_route(json!({"output_schema":schema}), |script| {
        let at = script.len() - 2;
        script[at]["send"]["tools"] = json!(["StructuredOutput"]);
        script[at + 1]["send"]["structured_output"] = json!({"n": 9223372036854775807_i64});
    })
    .await;
}

#[tokio::test]
async fn route_reports() {
    let reports = json!({"reports":[{"name":"checks_finished","fields":{"passed":"boolean"}}]});
    assert_run_route(json!({"reports":reports}), unchanged).await;
}

/// The guard reads the account from the first answer and asks for the usage
/// after the proof.
fn guard_script(script: &mut Vec<Value>) {
    let ready = script.iter_mut()
        .find(|step| step["send"]["response"]["request_id"] == "initialize")
        .unwrap();
    let ready = &mut ready["send"]["response"]["response"];
    ready["account"] = json!({"email":"user@example.test", "organization":"Synthetic",
        "subscriptionType":"max", "apiProvider":"firstParty"});
    ready["stored_login_organization_uuid"] = json!("synthetic-organization");
    let at = script.iter().position(|step| step["expect"]["type"] == "user").unwrap();
    let usage = json!({"rate_limits_available":true, "rate_limits":{"five_hour":null,
        "seven_day":{"utilization":40, "resets_at":"2031-01-01T00:00:00Z"}}});
    script.splice(at..at, [
        json!({"expect":{"type":"control_request","request_id":"usage",
            "request":{"subtype":"get_usage"}}}),
        json!({"send":{"type":"control_response",
            "response":{"subtype":"success","request_id":"usage","response":usage}}}),
    ]);
}

#[tokio::test]
async fn route_usage_guard() {
    let extra = json!({"max_used_percent":{"weekly":80}});
    let change: Change = |script| guard_script(script);
    let (fake, _) = proven("max", change);
    write_claude_state(&fake, |_| ());
    let result = dispatch(&fake, run_frame(&fake, &extra), true).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_switched(&argv_of(&fake, "session"));

    let (fake, _) = proven("max", change);
    write_claude_state(&fake, |_| ());
    cache_organization_settings(&fake);
    let result = dispatch(&fake, run_frame(&fake, &extra), true).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(fake.observations().is_empty(), "no process may start");
}

/// The fake of the account operations, with each subcommand's own help.
fn account_host() -> Fake {
    let (fake, _) = proven("max", |_| ());
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["help"] = json!({});
    scenario["run"] = json!({"steps":[]});
    fs::write(path, scenario.to_string()).unwrap();
    fake
}

fn auth_frame(fake: &Fake, extra: Value) -> Value {
    let mut frame = json!({"type":"auth", "auth_id":"route", "provider":"claude",
        "deadline_seconds":18.0, "executable":[launcher(fake)]});
    frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    frame
}

async fn assert_cache_refuses_account_route(extra: Value) {
    let fake = account_host();
    cache_organization_settings(&fake);
    let result = dispatch(&fake, auth_frame(&fake, extra), true).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(fake.observations().is_empty(), "no process may start");
}

#[tokio::test]
async fn route_auth_status() {
    let fake = account_host();
    let result = dispatch(&fake, auth_frame(&fake, json!({"action":"status"})), true).await;
    assert_eq!(result["outcome"], "succeeded", "{result}");
    assert_switched(&argv_of(&fake, "account"));
    assert_cache_refuses_account_route(json!({"action":"status"})).await;
}

/// A status in the mode tells when the sign-in ends, and the address on request.
#[tokio::test]
async fn a_status_in_the_mode_gives_the_address_only_on_request() {
    for asked in [false, true] {
        let fake = account_host();
        let path = fake.root.path().join("scenario.json");
        let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        scenario["account"]["result"]["email"] = json!("user@example.test");
        scenario["account"]["result"]["loginExpiresAt"] = json!("2031-01-01T00:00:00Z");
        fs::write(path, scenario.to_string()).unwrap();
        let extra = json!({"action":"status", "include_identity":asked});
        let result = dispatch(&fake, auth_frame(&fake, extra), true).await;
        assert_eq!(result["outcome"], "succeeded", "{result}");
        assert_eq!(result["sign_in_ends_at"], "2031-01-01T00:00:00+00:00", "{result}");
        let address = asked.then_some("user@example.test");
        assert_eq!(result["account_email"].as_str(), address, "{result}");
    }
}

/// The argument list of the process that was asked to sign in or out.
fn mutation_argv(fake: &Fake, action: &str) -> Vec<String> {
    fake.observations()
        .iter()
        .filter_map(|row| serde_json::from_value::<Vec<String>>(row["argv"].clone()).ok())
        .find(|argv| argv.ends_with(&["auth".to_owned(), action.to_owned()]))
        .unwrap_or_else(|| panic!("no {action} process: {:?}", kinds(fake)))
}

#[tokio::test]
async fn route_sign_out() {
    let fake = account_host();
    dispatch(&fake, auth_frame(&fake, json!({"action":"sign_out"})), true).await;
    assert_switched(&mutation_argv(&fake, "logout"));
    assert_cache_refuses_account_route(json!({"action":"sign_out"})).await;
}

#[tokio::test]
async fn route_sign_in_by_code() {
    let fake = account_host();
    let frame = auth_frame(&fake, json!({"action":"sign_in", "method":"code"}));
    dispatch(&fake, frame, true).await;
    assert_switched(&mutation_argv(&fake, "login"));
    assert_cache_refuses_account_route(json!({"action":"sign_in", "method":"code"})).await;
}

fn inventory_frame(fake: &Fake) -> Value {
    let launcher = [launcher(fake)];
    json!({"type":"list_providers", "include_usage":true, "include_models":true, "deadline_seconds":18.0,
        "executables":{"claude":launcher, "codex":launcher}})
}

#[tokio::test]
async fn route_status_of_the_inventory() {
    let fake = account_host();
    let result = dispatch(&fake, inventory_frame(&fake), true).await;
    let entry = |name: &str| {
        let entries = result["providers"].as_array().unwrap_or_else(|| panic!("{result}"));
        entries.iter().find(|entry| entry["provider"] == name).unwrap().clone()
    };
    assert_eq!(entry("claude")["error"], Value::Null, "{result}");
    assert_ne!(entry("codex")["error"]["code"], "local_only_refused", "{result}");
    assert_switched(&argv_of(&fake, "account"));

    let fake = account_host();
    cache_organization_settings(&fake);
    dispatch(&fake, inventory_frame(&fake), true).await;
    // Claude's organization settings stop Claude only.
    let claude = ["auth".to_owned(), "status".to_owned()];
    for row in fake.observations().iter().filter(|row| row["argv"].is_array()) {
        let argv: Vec<String> = serde_json::from_value(row["argv"].clone()).unwrap();
        let codex = argv.first().is_some_and(|word| word == "app-server")
            || argv.last().is_some_and(|word| word == "--version" || word == "--help");
        assert!(codex && !argv.windows(2).any(|words| words == claude), "{argv:?}");
    }
}

/// How the CLI misbehaves, as steps of its scenario.
fn misbehaves() -> [Value; 2] {
    [json!({"exit":1}), json!({"sleep_ms":60000})]
}

/// `scoped` requires that each of these leaves no profile root.
#[tokio::test]
async fn an_account_call_that_fails_or_is_stopped_leaves_nothing() {
    let calls = [("account", json!({"action":"status"})), ("account", json!({"action":"sign_out"})),
        ("logout", json!({"action":"sign_out"})),
        ("login", json!({"action":"sign_in", "method":"code"})), ("account", json!({}))];
    for (command, action) in calls {
        for step in misbehaves() {
            let fake = account_host();
            let path = fake.root.path().join("scenario.json");
            let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            scenario[command]["before"] = json!([step]);
            fs::write(path, scenario.to_string()).unwrap();
            let mut frame = if action.get("action").is_some() {
                auth_frame(&fake, action.clone())
            } else {
                inventory_frame(&fake)
            };
            frame["deadline_seconds"] = json!(3.0);
            dispatch(&fake, frame, true).await;
            assert!(!fake.observations().is_empty(), "{command} {step}: nothing started");
        }
    }
}

#[tokio::test]
async fn a_run_that_fails_or_is_stopped_leaves_nothing() {
    for step in misbehaves() {
        let (fake, _) = proven("max", |script| {
            script.truncate(7);
            script.push(step.clone());
        });
        let frame = run_frame(&fake, &json!({"deadline_seconds":3.0}));
        let result = dispatch(&fake, frame, true).await;
        assert_ne!(result["status"], "succeeded", "{result}");
    }
}

/// Fails when the table refuses nothing: these would reach a CLI.
#[tokio::test]
async fn an_unlisted_route_is_refused_before_anything_starts() {
    let cases = [
        json!({"native_tools":["web_search"]}),
        json!({"provider":"codex", "permissions":"workspace_read"}),
    ];
    for extra in cases {
        let (fake, _) = proven("max", |_| ());
        let result = dispatch(&fake, run_frame(&fake, &extra), true).await;
        assert_eq!(result["error"]["code"], "local_only_refused", "{extra}: {result}");
        assert!(fake.observations().is_empty(), "{extra}: no process may start");
    }
}
