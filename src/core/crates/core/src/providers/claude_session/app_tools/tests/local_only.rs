//! The app tools guard waits for the same proof before its inventory.

use super::super::guard::{Guard, Step};
use super::super::relay::Relay;
use super::super::server::Catalog;
use super::relay::{config, fence};
use super::*;
use crate::providers::claude_session::app_tools::complete_provenance;
use crate::providers::claude_session::proof::Proof;
use crate::providers::claude_session::proof::tests::{initialize_reply, settings_reply};
use crate::system::policy::{LocalOnly, Source};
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

/// A whole app tools run in the mode, handed to the operation as the
/// dispatcher will hand it.
async fn run_in_mode(change: impl FnOnce(&mut Value)) -> (Value, bool) {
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
    let fake = Fake::new(script);
    process::start_test_spawner();
    update(&fake, |scenario| {
        let script = &mut scenario["session"]["script"];
        *script = with_notices(script.as_array().unwrap()).into();
    });
    play(&fake, [init(&fake, &[]), result()]);
    let Inbound::Run(request) =
        crate::wire::protocol::parse_frame(fake.request.to_string().as_bytes(), true)
    else {
        panic!("run frame");
    };
    let writer = Writer::new();
    let (_handle, stop) = process::stop_channel();
    let deadline = Instant::now() + Duration::from_secs(20);
    let run = async {
        let local_only = LocalOnly::On(Source::Client);
        let mut outcome =
            crate::run::operation::run(request, &writer, &stop, deadline, local_only).await;
        let cleanup = outcome.settle(&writer, &stop, deadline).await;
        outcome.finish(&writer, &stop, cleanup, deadline);
    };
    crate::rules::evidence::APP_TOOLS_TEST_MINIMUM
        .scope([2, 1, 353], process::CHILD_ENVIRONMENT.scope(fake.environment(), run))
        .await;
    let answered = writer.take_finished_for_test().unwrap()["result"].clone();
    let prompted = fake.observed().iter().any(|row| row["received"]["type"] == "user");
    (answered, prompted)
}

#[tokio::test]
async fn an_app_tools_run_sends_its_prompt_only_after_the_proof() {
    let (result, prompted) = run_in_mode(|_| ()).await;
    assert!(prompted, "{result}");
    assert_eq!(result["status"], "succeeded", "{result}");
    for (field, value) in [
        ("served_settings_state", json!("pending")),
        ("sources", json!([])),
        ("remote_control_policy_lock_reason", Value::Null),
    ] {
        let (result, prompted) = run_in_mode(|reply| reply[field] = value).await;
        assert_eq!(result["error"]["code"], "local_only_refused", "{field}: {result}");
        assert!(!prompted, "{field}");
    }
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
