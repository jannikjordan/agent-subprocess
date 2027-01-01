//! The proof of an installed Codex version: the thread of a run without its
//! prompt, and what each answer says about the version.

use super::super::routes::{launcher, scoped};
use super::*;
use crate::providers::codex_app_server::closed_check::shows_closed;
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

async fn verdict(fake: &Fake) -> Verdict {
    scoped(fake, async {
        process::start_test_spawner();
        let (_handle, stop) = process::stop_channel();
        let deadline = Instant::now() + Duration::from_secs(30);
        let on = LocalOnly::On(Source::Client);
        match shows_closed(&launcher(fake), fake.root.path(), on, &stop, deadline).await {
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
