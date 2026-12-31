//! The app tools guard waits for the same proof before its inventory.

use super::super::guard::{Guard, Step};
use super::super::relay::Relay;
use super::super::server::Catalog;
use super::relay::{config, fence};
use super::*;
use crate::providers::claude_session::app_tools::complete_provenance;
use crate::providers::claude_session::proof::Proof;
use crate::providers::claude_session::proof::tests::{initialize_reply, settings_reply};
#[cfg(unix)]
use crate::system::policy::Asked;
use crate::system::platform::schema_file::profile_directory::TEST_PROFILE_BASE;
#[cfg(unix)]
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

/// Report the request made last as completely written.
fn written(guard: &mut Guard<'_>) {
    let (flushed, written) = tokio::sync::oneshot::channel();
    flushed.send(()).unwrap();
    guard.sent(written);
}

/// Answer a request after it was written.
fn answer(guard: &mut Guard<'_>, request: &Value, body: Value) -> Result<Step> {
    written(guard);
    reply(guard, request, body)
}

fn reply(guard: &mut Guard<'_>, request: &Value, body: Value) -> Result<Step> {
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
async fn an_answer_before_its_request_is_written_ends_the_app_tools_start() {
    for stage in ["initialize", "get_settings", "mcp_status"] {
        let (mut guard, _keep) = guard();
        let mut request = guard.begin();
        let mut bodies = [initialize_reply(), settings_reply(), json!({"mcpServers":[]})]
            .into_iter();
        while request["request"]["subtype"] != stage {
            answer(&mut guard, &request, bodies.next().unwrap()).unwrap();
            request = guard.tick(false).unwrap().unwrap();
        }
        // Queued, but the write is not confirmed.
        let (_flushed, unwritten) = tokio::sync::oneshot::channel();
        guard.sent(unwritten);
        let error = reply(&mut guard, &request, bodies.next().unwrap()).err().expect(stage);
        assert_eq!(error.code(), Some("local_only_refused"), "{stage}");
    }
}

/// An app server nobody asked for contradicts the proof. One that fails does not.
#[tokio::test]
async fn only_what_claude_does_contradicts_the_proof_at_the_app_tools_start() {
    for (name, status, contradicts) in [("other", "connected", true), ("synthetic", "failed", false)] {
        let (mut guard, _keep) = guard();
        let first = guard.begin();
        answer(&mut guard, &first, initialize_reply()).unwrap();
        let settings = guard.tick(false).unwrap().unwrap();
        answer(&mut guard, &settings, settings_reply()).unwrap();
        let asked = guard.tick(false).unwrap().unwrap();
        let mut reported = server(status);
        if contradicts {
            reported["name"] = json!(name);
        }
        let body = json!({"mcpServers":[reported]});
        let Some(crate::base::failure::Error::Fail(failure)) = answer(&mut guard, &asked, body).err()
        else {
            panic!("{name}: refusal");
        };
        assert_eq!(failure.contradicts_the_proof(), contradicts, "{name}: {failure:?}");
    }
}

#[tokio::test]
async fn a_looser_answer_ends_the_app_tools_start() {
    for stage in ["initialize", "settings", "served_settings_state"] {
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
                if stage == "settings" {
                    reply["effective"]["disableAllHooks"] = json!(false);
                } else {
                    // The plan name of the first answer looks personal.
                    reply["served_settings_state"] = json!("applied");
                }
                answer(&mut guard, &settings, reply).err().expect(stage)
            }
        };
        assert_eq!(error.code(), Some("local_only_refused"), "{stage}");
    }
}

#[cfg(unix)]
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
        process::copy_program(binary.as_ref(), &launcher);
    }
    fs::copy(fake.directory.join("scenario.json"), fake.directory.join("claude.scenario.json"))
        .unwrap();
    fake.request["executable"] = json!([launcher]);
    let frame = crate::wire::protocol::parse_frame(fake.request.to_string().as_bytes(), true);
    let writer = Writer::new();
    let wished = Asked { local_only: true, require: false };
    let serve = crate::serve(|_, sender, _, _| {
        sender.try_send(Inbound::LocalOnly(wished)).unwrap();
        sender.try_send(frame).unwrap();
        Ok((writer.clone(), move || drop(sender)))
    });
    let run = process::CHILD_ENVIRONMENT.scope(fake.environment(), Box::pin(serve));
    let checked = std::sync::Arc::<std::sync::atomic::AtomicUsize>::default();
    let run = process::TEST_CHECKED_STARTS.scope(checked.clone(), run);
    let code = crate::rules::evidence::APP_TOOLS_TEST_MINIMUM.scope([2, 1, 353], run).await;
    assert_eq!(code, 0);
    let processes = fake.observed().iter().filter(|row| row["argv"].is_array()).count();
    assert_eq!(checked.load(std::sync::atomic::Ordering::SeqCst), processes);
    let result = writer.take_finished_for_test().unwrap()["result"].clone();
    (result, fake.observed())
}

#[cfg(unix)]
fn prompted(rows: &[Value]) -> bool {
    rows.iter().any(|row| row["received"]["type"] == "user")
}

// Windows refuses the mode before this route.
#[cfg(unix)]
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

#[tokio::test]
async fn activity_after_the_result_ends_a_proven_app_tools_run() {
    let ended = || {
        let (mut guard, keep) = guard();
        // The mark of a turn whose result has arrived.
        guard.close();
        (guard, keep)
    };
    let receive = |frame: Value| ended().0.receive(&frame, &mut Vec::new(), false).map(drop);
    for harmless in [
        json!({"type":"system","subtype":"ui_invalidate"}),
        json!({"type":"keep_alive"}),
        json!({"type":"system","subtype":"status","status":"requesting"}),
        json!({"type":"stream_event","event":{"type":"ping"}}),
    ] {
        assert!(receive(harmless.clone()).is_ok(), "{harmless}");
    }
    for record in [
        json!({"type":"system","subtype":"init"}),
        json!({"type":"system","subtype":"task_started"}),
        json!({"type":"assistant"}),
        json!({"type":"stream_event","event":{"type":"message_start"}}),
        json!({"type":"control_request","request":{"subtype":"can_use_tool"}}),
        json!({"type":"control_request","request":{"subtype":"mcp_message",
            "message":{"method":"tools/call"}}}),
    ] {
        let error = receive(record.clone()).err().expect("refusal");
        assert_eq!(error.code(), Some("local_only_refused"), "{record}");
    }
    // A mode change after the result fails too, and contradicts the proof.
    let changed = json!({"type":"system","subtype":"status","permissionMode":"plan"});
    let Some(crate::base::failure::Error::Fail(failure)) = receive(changed).err() else {
        panic!("refusal");
    };
    assert!(failure.contradicts_the_proof());
}

/// The session start itself, past the admission that refuses chats.
#[tokio::test]
async fn an_app_tools_chat_is_refused_at_its_own_start() {
    process::start_test_spawner();
    let fake = Fake::new(released());
    let mut request = fake.request.clone();
    for key in ["run_id", "prompt", "deadline_seconds", "tool_inventory", "run_usage"] {
        request.as_object_mut().unwrap().remove(key);
    }
    request["type"] = json!("open_session");
    request["session_ref"] = json!("chat");
    request["session"] = json!("ephemeral");
    let Inbound::OpenSession(id, Some(frame)) =
        crate::wire::protocol::parse_frame(request.to_string().as_bytes(), true)
    else {
        panic!("attributable request");
    };
    let writer = Writer::new();
    let (commands, frames) = mpsc::channel(1);
    let (close, closed) = tokio::sync::watch::channel(None);
    let (_handle, stop) = process::stop_channel();
    let mode = crate::session::one_turn::Mode::Chat;
    let session = crate::session::run(
        id, Some(frame), &writer, frames, closed, &stop, Instant::now(),
        (mode, crate::system::policy::LocalOnly::On(crate::system::policy::Source::Client)),
    );
    // The start fails after the profile root is made, and must take it along.
    let base = fake.directory.join("profile-base");
    crate::system::platform::create_private_directory(&base).unwrap();
    let base = base.canonicalize().unwrap();
    let session = process::CHILD_ENVIRONMENT.scope(fake.environment(), session);
    let session = crate::rules::evidence::APP_TOOLS_TEST_MINIMUM.scope([2, 1, 353], session);
    TEST_PROFILE_BASE.scope(base.clone(), session).await;
    assert!(std::fs::read_dir(&base).unwrap().next().is_none(), "a profile root is left");
    drop((commands, close));
    let result = writer.take_finished_for_test().expect("expected terminal frame");
    assert_eq!(result["session"]["error"]["code"], "local_only_refused", "{result}");
}

#[tokio::test]
async fn a_report_about_another_command_ends_a_proven_app_tools_run() {
    let own = "00000000-0000-4000-8000-0000000000aa";
    let proof = Proof::for_app_tools(&[]);
    let reported = |id: Value| json!({"type":"command_lifecycle","command_uuid":id,"state":"queued"});
    assert!(proof.lifecycle(&reported(json!(own)), own).unwrap());
    assert!(!proof.lifecycle(&json!({"type":"keep_alive"}), own).unwrap());
    for foreign in [json!("00000000-0000-4000-8000-0000000000bb"), Value::Null] {
        let failure = proof.lifecycle(&reported(foreign), own).unwrap_err();
        assert!(failure.contradicts_the_proof());
    }
}
