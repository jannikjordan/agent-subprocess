//! The proof of an installed Codex version: the thread of a run without its
//! prompt, and what each answer says about the version.

use super::super::routes::{launcher, scoped};
use super::*;
use crate::providers::codex_app_server::closed_check::shows_closed;
use crate::system::claims::Store;
use crate::system::process;
use std::time::Duration;
use tokio::time::Instant;

/// What the proof said, as the update reports it.
#[derive(Debug, PartialEq)]
enum Verdict {
    Ok,
    Unfit,
    Unproven,
}

/// The dialogue of the proof: no account, no model and no prompt.
fn dialogue(server: &Server) -> Vec<Value> {
    let asked = |id: u64, method: &str| json!({"expect":{"id":id, "method":method}});
    let mut script = vec![
        asked(1, "initialize"),
        respond(1, json!({"codexHome":server.home})),
        json!({"expect":{"method":"initialized"}}),
        asked(2, "config/read"),
        respond(2, json!({"config":server.config, "layers":server.layers, "origins":{}})),
        asked(3, "configRequirements/read"),
        respond(3, server.requirements.clone()),
        asked(4, "thread/start"),
        respond(4, server.opened.clone()),
        asked(5, "experimentalFeature/list"),
        respond(5, server.features.clone()),
        asked(6, "mcpServerStatus/list"),
    ];
    script.extend(server.held.clone());
    script.push(respond(6, server.servers.clone()));
    script.extend(server.turn.clone());
    script
}

/// Let the scripted App Server answer `script`. The proof is the only process,
/// so no account process comes before it.
fn install(fake: &Fake, script: Vec<Value>) {
    install_script(fake, script);
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["session"].as_object_mut().unwrap().remove("first");
    fs::write(path, scenario.to_string()).unwrap();
}

/// Prove the scripted version. `server.turn` holds what follows the proof.
async fn proven(server: Server) -> (Fake, Verdict) {
    let fake = host();
    let mut server = server;
    install(&fake, dialogue(&server));
    server.turn.clear();
    let verdict = verdict(&fake).await;
    (fake, verdict)
}

/// The account folder as the update claims it.
fn claimed(fake: &Fake) -> Store {
    let store = Store::new(Provider::Codex, Some(account_folder(fake)));
    store.bind(false, false).unwrap();
    store
}

async fn verdict(fake: &Fake) -> Verdict {
    let store = claimed(fake);
    verdict_of(fake, store).await
}

async fn verdict_of(fake: &Fake, store: Store) -> Verdict {
    scoped(fake, async {
        process::start_test_spawner();
        let (_handle, stop) = process::stop_channel();
        let deadline = Instant::now() + Duration::from_secs(30);
        let on = LocalOnly::On(Source::Client);
        match shows_closed(&launcher(fake), fake.root.path(), on, &store, &stop, deadline).await {
            Ok(()) => Verdict::Ok,
            Err(error) => match error.into_failure().contradicts_the_proof() {
                true => Verdict::Unfit,
                false => Verdict::Unproven,
            },
        }
    })
    .await
}

fn quiet() -> Server {
    Server { turn: Vec::new(), ..Server::new() }
}

async fn check(cases: Vec<(&str, fn(&mut Server))>, expected: Verdict) {
    for (name, change) in cases {
        let mut server = quiet();
        change(&mut server);
        assert_eq!(proven(server).await.1, expected, "{name}");
    }
}

#[tokio::test]
async fn a_complete_proof_passes_without_an_account_or_a_prompt() {
    let (fake, verdict) = proven(quiet()).await;
    assert_eq!(verdict, Verdict::Ok);
    for method in ["account/read", "model/list", "turn/start"] {
        assert!(sent(&fake, method).is_empty(), "{method}");
    }
    let opened = &sent(&fake, "thread/start")[0];
    assert_eq!(opened["environments"], json!([]), "{opened}");
    assert!(opened.get("model").is_none(), "{opened}");
    assert!(opened["config"]["model_reasoning_effort"].is_null(), "{opened}");
}

#[tokio::test]
async fn what_the_version_shows_makes_it_unfit() {
    check(vec![
        ("a pinned feature is on", |server| server.feature("shell_tool", true)),
        ("a required switch is not listed", |server| {
            server.features["data"].as_array_mut().unwrap().retain(|row| row["name"] != "shell_tool");
        }),
        ("a required switch is not listed beside a feature of the account", |server| {
            let rows = server.features["data"].as_array_mut().unwrap();
            rows.retain(|row| row["name"] != "shell_tool");
            rows.push(json!({"name":"own_feature", "enabled":true, "defaultEnabled":false}));
        }),
        ("a setting is not effective", |server| server.config["agents"]["enabled"] = json!(true)),
        ("the thread keeps an environment", |server| {
            server.opened["thread"]["environments"] = json!([{"id":"local"}]);
        }),
        ("the sandbox writes", |server| server.opened["sandbox"]["type"] = json!("workspaceWrite")),
        ("a server runs", |server| {
            server.servers = json!({"data":[{"name":"planted", "runtimeStatus":"ready"}], "nextCursor":null});
        }),
        ("remote control is reported", |server| {
            server.held = vec![notify("remoteControl/status/changed", json!({"status":"connected"}))];
        }),
        ("a late notification", |server| {
            server.turn = vec![notify("remoteControl/status/changed", json!({"status":"connected"}))];
        }),
    ], Verdict::Unfit)
    .await;
}

#[tokio::test]
async fn a_request_the_version_does_not_know_makes_it_unfit() {
    let fake = host();
    let mut script = dialogue(&quiet());
    script.truncate(8);
    script.push(json!({"emit":{"id":4, "error":{"code":-32601, "message":"Method not found"}}}));
    install(&fake, script);
    assert_eq!(verdict(&fake).await, Verdict::Unfit);
}

#[tokio::test]
async fn a_contradiction_wins_over_what_is_missing_in_the_same_report() {
    check(vec![
        ("a wrong pin beside a missing setting", |server| {
            server.config.as_object_mut().unwrap().remove("agents");
            server.config["approval_policy"] = json!("on-request");
        }),
        ("a wrong pin beside an unknown layer", |server| {
            server.layers = json!([{"name":{"type":"mdm"}}]);
            server.config["approval_policy"] = json!("on-request");
        }),
        ("a forbidden feature in a paged list", |server| {
            server.feature("shell_tool", true);
            server.features["nextCursor"] = json!("more");
        }),
        ("a forbidden feature after a malformed row", |server| {
            server.feature("shell_tool", true);
            server.features["data"].as_array_mut().unwrap().insert(0, json!({"name":7}));
        }),
        ("a routing pin", |server| server.config["chatgpt_base_url"] = json!("https://example.invalid/")),
        ("a thread that is kept", |server| {
            server.opened["thread"]["path"] = json!("/elsewhere/rollout.jsonl");
            server.opened["thread"]["id"] = json!("");
        }),
        ("workspace roots", |server| server.opened["runtimeWorkspaceRoots"] = json!(["/elsewhere"])),
        ("token usage", |server| {
            server.held = vec![notify("thread/tokenUsage/updated", json!({"threadId":THREAD}))];
        }),
        ("a model reroute", |server| {
            server.turn = vec![notify("model/rerouted", json!({"threadId":THREAD, "toModel":"gpt-small"}))];
        }),
    ], Verdict::Unfit)
    .await;
}

#[tokio::test]
async fn missing_and_malformed_parts_of_the_thread_are_unproven() {
    check(vec![
        ("a routing restriction", |server| server.config["usage_url"] = json!("https://example.invalid/")),
        ("a pin of another type", |server| server.config["agents"]["enabled"] = json!("false")),
        ("an empty thread id", |server| server.opened["thread"]["id"] = json!("")),
        ("no thread path", |server| {
            server.opened["thread"].as_object_mut().unwrap().remove("path");
        }),
        ("roots of another shape", |server| server.opened["runtimeWorkspaceRoots"] = json!("none")),
        ("a tier of another shape", |server| server.opened["serviceTier"] = json!(7)),
        ("network access of another shape", |server| {
            server.opened["sandbox"]["networkAccess"] = Value::Null;
        }),
        ("settings without values", |server| {
            server.held = vec![notify("thread/settings/updated", json!({"threadSettings":{}}))];
        }),
    ], Verdict::Unproven)
    .await;
}

#[tokio::test]
async fn an_unknown_pin_outside_the_feature_table_makes_it_unfit() {
    let fake = host();
    let mut script = dialogue(&quiet());
    script.truncate(1);
    script.push(json!({"stderr":"Error: unknown configuration field `notify` in -c/--config override"}));
    script.push(json!({"exit":1}));
    install(&fake, script);
    assert_eq!(verdict(&fake).await, Verdict::Unfit);
}

#[tokio::test]
async fn a_replaced_account_folder_is_not_started_on() {
    let fake = host();
    install(&fake, dialogue(&quiet()));
    let store = claimed(&fake);
    let folder = account_folder(&fake);
    fs::rename(&folder, folder.with_extension("claimed")).unwrap();
    fs::create_dir(&folder).unwrap();
    assert_eq!(verdict_of(&fake, store).await, Verdict::Unproven);
    assert!(sent(&fake, "initialize").is_empty());
}

#[tokio::test]
async fn missing_evidence_and_the_computer_say_nothing_about_the_version() {
    check(vec![
        ("a setting is not reported", |server| {
            server.config.as_object_mut().unwrap().remove("agents");
        }),
        ("no feature list", |server| server.features = json!({})),
        ("a paged feature list", |server| server.features["nextCursor"] = json!("more")),
        ("no server list", |server| server.servers = json!({})),
        ("no account folder", |server| server.requirements = json!({})),
        ("no environments", |server| {
            server.opened["thread"].as_object_mut().unwrap().remove("environments");
        }),
        ("no sandbox", |server| {
            server.opened.as_object_mut().unwrap().remove("sandbox");
        }),
        ("a requirement", |server| {
            server.requirements = json!({"requirements":{"allowedSandboxModes":["read-only"]}});
        }),
        ("the account folder is another", |server| server.home = "/elsewhere".into()),
        ("an unknown layer", |server| server.layers = json!([{"name":{"type":"mdm"}}])),
        ("a feature of the account", |server| {
            server.features["data"].as_array_mut().unwrap()
                .push(json!({"name":"planted", "enabled":true, "defaultEnabled":false}));
        }),
        ("another instruction file", |server| {
            server.opened["instructionSources"] = json!(["/elsewhere/AGENTS.md"]);
        }),
        ("an unclean end", |server| server.turn = vec![json!({"exit":1})]),
    ], Verdict::Unproven)
    .await;
}
