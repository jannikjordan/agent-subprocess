//! The app tools guard waits for the same proof before its inventory.

use super::super::guard::{Guard, Step};
use super::super::relay::Relay;
use super::super::server::Catalog;
use super::relay::{config, fence};
use super::*;
use crate::providers::claude_session::app_tools::complete_provenance;
use crate::providers::claude_session::proof::Proof;
use crate::providers::claude_session::proof::tests::{initialize_reply, settings_reply};
use crate::account::local_only::TEST_ASKED_STARTS;
use crate::system::policy::Asked;
use std::fs;
use std::ffi::OsString;

fn guard() -> (Guard<'static>, impl Sized) {
    let (stop, fence) = fence();
    let (sender, jobs) = mpsc::channel(3 * server::MAX_PENDING);
    let catalog = Catalog { greeting: json!({}), tools: Vec::new(), next_id: 3 };
    let selection = crate::wire::protocol::ModelSelection { model: None, effort: None };
    let argv: Vec<OsString> = ["claude", "--settings",
        r#"{"disableAllHooks":true,"disableClaudeAiConnectors":true,"fastMode":false}"#]
        .map(OsString::from).into();
    let guard = Guard::new(
        config(),
        Box::leak(Box::new(selection)),
        Path::new("/synthetic"),
        Box::leak(Box::new(Writer::new())),
        Relay::new(config(), fence, vec![(catalog, sender)]),
        Instant::now() + CONTROL_TIMEOUT,
        None,
    )
    .proving(Some(Proof::local_only(&argv)));
    (guard, (stop, jobs))
}

fn answer(guard: &mut Guard<'_>, request: &Value, body: Value) -> Result<Step> {
    guard.receive(
        &json!({"type":"control_response", "response":{
            "request_id":request["request_id"], "subtype":"success", "response":body}}),
        &mut Vec::new(),
        false,
    )
}

#[tokio::test]
async fn the_inventory_is_asked_only_after_the_settings_are_proven() {
    let (mut guard, _keep) = guard();
    let first = guard.begin();
    answer(&mut guard, &first, initialize_reply()).unwrap();
    let settings = guard.tick(false).unwrap().unwrap();
    assert_eq!(settings["request"]["subtype"], "get_settings");
    answer(&mut guard, &settings, settings_reply()).unwrap();
    let status = guard.tick(false).unwrap().unwrap();
    assert_eq!(status["request"]["subtype"], "mcp_status");
    assert!(!guard.prompt_sent());
}

#[tokio::test]
async fn a_looser_answer_ends_the_app_tools_start() {
    for stage in ["initialize", "settings"] {
        let (mut guard, _keep) = guard();
        let first = guard.begin();
        let mut ready = initialize_reply();
        if stage == "initialize" {
            ready["remote_control_available"] = json!(true);
        }
        let result = answer(&mut guard, &first, ready);
        let error = match result {
            Err(error) => error,
            Ok(_) => {
                let settings = guard.tick(false).unwrap().unwrap();
                let mut reply = settings_reply();
                reply["effective"]["disableAllHooks"] = json!(false);
                answer(&mut guard, &settings, reply).err().expect(stage)
            }
        };
        assert_eq!(error.code(), Some("local_only_refused"), "{stage}");
    }
}

/// A whole app tools run in the mode, through the dispatcher. `cached` puts
/// organization settings into the account folder.
async fn run_in_mode(change: impl FnOnce(&mut Value), cached: bool) -> (Value, Vec<Value>) {
    let mut settings = settings_reply();
    let mut flags = settings["effective"].clone();
    flags["autoMemoryEnabled"] = json!(false);
    settings["effective"] = flags.clone();
    settings["sources"][0]["settings"] = flags;
    change(&mut settings);
    let mut script = released();
    let answered = script.iter().position(|step| *step == response(json!({}))).unwrap();
    script.splice(
        answered..=answered,
        [response(initialize_reply()), expect("get_settings"), response(settings)],
    );
    let mut fake = Fake::new(script);
    process::start_test_spawner();
    update(&fake, |scenario| {
        let script = &mut scenario["session"]["script"];
        *script = with_notices(script.as_array().unwrap()).into();
    });
    play(&fake, [init(&fake, &[]), result()]);
    if cached {
        fs::write(fake.store.join("remote-settings.json"), r#"{"hooks":{}}"#).unwrap();
    }
    // The table takes one executable word, so the scenario lies beside it.
    let launcher = fake.directory.join("claude");
    let binary = fake.request["executable"][0].as_str().unwrap().to_owned();
    if fs::hard_link(&binary, &launcher).is_err() {
        fs::copy(&binary, &launcher).unwrap();
    }
    fs::copy(fake.directory.join("scenario.json"), fake.directory.join("claude.scenario.json"))
        .unwrap();
    fake.request["executable"] = json!([launcher]);
    // Usage and tool reports are not offered in the mode.
    for report in ["tool_inventory", "run_usage"] {
        fake.request.as_object_mut().unwrap().remove(report);
    }
    let frame = crate::wire::protocol::parse_frame(fake.request.to_string().as_bytes(), true);
    let writer = Writer::new();
    let wished = Asked { local_only: true, require: false };
    let serve = crate::serve(|_, sender, _, _| {
        sender.try_send(Inbound::LocalOnly(wished)).unwrap();
        sender.try_send(frame).unwrap();
        Ok((writer.clone(), move || drop(sender)))
    });
    let run = process::CHILD_ENVIRONMENT.scope(fake.environment(), Box::pin(serve));
    let asked: std::sync::Arc<std::sync::Mutex<Vec<&str>>> = Default::default();
    let run = TEST_ASKED_STARTS.scope(asked.clone(), run);
    let code = crate::rules::evidence::APP_TOOLS_TEST_MINIMUM.scope([2, 1, 353], run).await;
    assert_eq!(code, 0);
    let processes = fake.observed().iter().filter(|row| row["argv"].is_array()).count();
    assert_eq!(asked.lock().unwrap().len(), processes, "{asked:?}");
    let result = writer.take_finished_for_test().unwrap()["result"].clone();
    (result, fake.observed())
}

fn prompted(rows: &[Value]) -> bool {
    rows.iter().any(|row| row["received"]["type"] == "user")
}

#[tokio::test]
async fn route_app_tools() {
    let (result, rows) = run_in_mode(|_| (), false).await;
    assert!(prompted(&rows), "{result}");
    assert_eq!(result["status"], "succeeded", "{result}");
    for (field, value) in [
        ("served_settings_state", json!("pending")),
        ("sources", json!([])),
        ("remote_control_policy_lock_reason", Value::Null),
    ] {
        let (result, rows) = run_in_mode(|reply| reply[field] = value, false).await;
        assert_eq!(result["error"]["code"], "local_only_refused", "{field}: {result}");
        assert!(!prompted(&rows), "{field}");
    }
    let (result, rows) = run_in_mode(|_| (), true).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert!(!rows.iter().any(|row| row["argv"].is_array()), "no process may start: {rows:?}");
}

#[test]
fn an_app_server_without_its_whole_origin_is_refused() {
    for field in ["transport", "scope", "source"] {
        let mut incomplete = server("connected");
        incomplete.as_object_mut().unwrap().remove(field);
        assert!(!complete_provenance(&incomplete), "{field}");
    }
    assert!(complete_provenance(&server("connected")));
}
