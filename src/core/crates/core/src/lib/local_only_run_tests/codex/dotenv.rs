//! A `.env` in the account folder refuses every Codex start of the mode.

use super::*;

const NAMED: &str = "`.env` in the Codex account folder";

fn marked() -> Fake {
    let fake = host();
    fs::write(account_folder(&fake).join(".env"), "PATH=/planted\n").unwrap();
    fake
}

fn assert_named(name: &str, fake: &Fake, result: &Value) {
    assert_eq!(result["error"]["code"], "local_only_refused", "{name}: {result}");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains(NAMED), "{name}: {message}");
    assert!(!message.contains(account_folder(fake).to_str().unwrap()), "{name}: {message}");
    assert!(!message.contains("planted"), "{name}: {message}");
}

#[tokio::test]
async fn every_kind_of_start_is_refused_before_a_codex_process() {
    let runs = [
        ("run", json!({})),
        ("kept chat", json!({"session":"persistent"})),
        ("guarded run", json!({"max_used_percent":{"weekly":80}})),
    ];
    for (name, extra) in runs {
        let fake = marked();
        let result = run(&fake, &Server::new(), extra).await;
        assert_named(name, &fake, &result);
        assert!(fake.observations().is_empty(), "{name}: {:?}", fake.observations());
    }
    let calls = [
        ("status", json!({"action":"status"})),
        ("sign-in", json!({"action":"sign_in", "method":"device"})),
        ("sign-out", json!({"action":"sign_out"})),
    ];
    for (name, extra) in calls {
        let fake = marked();
        let frame = auth_frame(&fake, extra);
        let result = dispatch(&fake, frame, true).await;
        assert_named(name, &fake, &result);
        assert!(fake.observations().is_empty(), "{name}: {:?}", fake.observations());
    }
}

/// The version check, the account and the model reading of a listing.
#[tokio::test]
async fn a_listing_starts_no_codex() {
    let fake = marked();
    let frame = json!({"type":"list_providers", "include_usage":true, "include_models":true,
        "deadline_seconds":18.0, "executables":{"codex":[launcher(&fake)]}});
    let result = dispatch(&fake, frame, true).await;
    let codex = result["providers"].as_array().unwrap().iter()
        .find(|entry| entry["provider"] == "codex").unwrap();
    assert_named("listing", &fake, codex);
    let started: Vec<_> = fake.observations().into_iter()
        .filter(|row| row["argv"].to_string().contains("app-server"))
        .collect();
    assert!(started.is_empty(), "{started:?}");
}

/// Nothing is kept from an earlier look, and a refused resume keeps its entry.
#[tokio::test]
async fn a_file_that_appears_refuses_the_next_start_and_keeps_the_chat() {
    let fake = host();
    let first = run(&fake, &Server::new().kept(), json!({"session":"persistent"})).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let extra = json!({"session":"persistent", "resume_session_id":THREAD});
    let file = account_folder(&fake).join(".env");
    fs::write(&file, "").unwrap();
    let before = fake.observations().len();
    let refused = run(&fake, &Server::resumed(), extra.clone()).await;
    assert_eq!(refused["error"]["code"], "local_only_refused", "{refused}");
    assert_eq!(fake.observations().len(), before);
    assert_eq!(entries(&fake).len(), 1);
    fs::remove_file(&file).unwrap();
    let resumed = run(&fake, &Server::resumed(), extra).await;
    assert_eq!(resumed["status"], "succeeded", "{resumed}");
}

/// The account check runs, then the file appears before the run's own start.
#[tokio::test]
async fn a_file_written_by_the_account_check_stops_the_run_itself() {
    let fake = host();
    Server::new().install(&fake);
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let first = scenario["session"]["first"][0].as_array_mut().unwrap();
    // The fake resolves the name from its own folder, which holds `.codex`.
    first.insert(first.len() - 1, json!({"touch":".codex/.env"}));
    fs::write(&path, scenario.to_string()).unwrap();
    let result = dispatch(&fake, run_frame(&fake, &json!({"provider":"codex"})), true).await;
    assert_named("later start", &fake, &result);
    assert!(sent(&fake, "turn/start").is_empty());
    assert!(sent(&fake, "thread/start").is_empty());
}

#[tokio::test]
async fn without_the_mode_the_file_changes_nothing() {
    let fake = marked();
    let frame = auth_frame(&fake, json!({"action":"status"}));
    let result = dispatch(&fake, frame, false).await;
    assert!(!result.to_string().contains(NAMED), "{result}");
    assert!(!fake.observations().is_empty(), "{result}");
}
