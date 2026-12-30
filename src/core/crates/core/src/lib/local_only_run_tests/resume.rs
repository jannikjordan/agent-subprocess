//! Resume in "local calls only", through the dispatcher: only a chat that the
//! mode started here, with the same account folder, workspace and permissions.

use super::routes::{claims, dispatch, guard_script, run_frame};
use super::*;
use std::path::PathBuf;

/// A first persistent run in the mode, or without it.
async fn started(local_only: bool, change: impl FnOnce(&mut Vec<Value>)) -> (Fake, Value) {
    let (fake, _) = proven("max", change);
    let frame = run_frame(&fake, &json!({"session":"persistent"}));
    let result = dispatch(&fake, frame, local_only).await;
    (fake, result)
}

fn resume(extra: Value) -> Value {
    let mut frame = json!({"session":"persistent", "resume_session_id":native::SESSION});
    frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    frame
}

fn entries(fake: &Fake) -> Vec<PathBuf> {
    let directory = claims(fake).join(crate::system::claims::CLAIM_DIRECTORY_COMPONENTS[0])
        .join(crate::system::claims::CLAIM_DIRECTORY_COMPONENTS[1]);
    let Ok(listed) = fs::read_dir(directory) else {
        return Vec::new();
    };
    listed
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "entry"))
        .collect()
}

/// The resume is refused and starts nothing.
async fn assert_refused_unstarted(fake: &Fake, extra: Value) {
    let before = fake.observations().len();
    let result = dispatch(fake, run_frame(fake, &resume(extra.clone())), true).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{extra}: {result}");
    assert_eq!(fake.observations().len(), before, "{extra}: nothing may start");
}

#[tokio::test]
async fn route_resume_of_a_chat_the_mode_started() {
    let (fake, first) = started(true, |_| ()).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    assert_eq!(entries(&fake).len(), 1);
    let entry = fs::read_to_string(&entries(&fake)[0]).unwrap();
    assert!(!entry.contains(PROMPT) && !entry.contains("Synthetic"), "{entry}");
    let result = dispatch(&fake, run_frame(&fake, &resume(json!({}))), true).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(prompts(&fake), 2);
    assert_eq!(entries(&fake).len(), 1);

    fs::write(fake.root.path().join(".claude/remote-settings.json"), r#"{"hooks":{}}"#).unwrap();
    assert_refused_unstarted(&fake, json!({})).await;
}

#[tokio::test]
async fn a_chat_from_elsewhere_or_with_other_values_is_not_resumed() {
    let (fake, _) = proven("max", |_| ());
    assert_refused_unstarted(&fake, json!({})).await;

    let (fake, first) = started(true, |_| ()).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let other = fake.root.path().join("other");
    fs::create_dir(&other).unwrap();
    assert_refused_unstarted(&fake, json!({"cwd":other})).await;
    // The core offers workspace reads on macOS only.
    if cfg!(target_os = "macos") {
        assert_refused_unstarted(&fake, json!({"permissions":"workspace_read"})).await;
    }
    let foreign = "00000000-0000-4000-8000-0000000000bb";
    assert_refused_unstarted(&fake, json!({"resume_session_id":foreign})).await;
    fs::write(&entries(&fake)[0], "{}").unwrap();
    assert_refused_unstarted(&fake, json!({})).await;
}

#[tokio::test]
async fn a_second_run_of_the_chat_at_once_is_refused() {
    let (fake, first) = started(true, |_| ()).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let store = crate::system::claims::Store::new(
        Provider::Claude,
        Some(fake.root.path().join(".claude")),
    )
    .with_fixture_namespace(claims(&fake));
    let (_handle, stop) = process::stop_channel();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let held = store.claim(native::SESSION, true, &stop, deadline).await;
    let held = held.unwrap_or_else(|_| panic!("claim"));
    let before = fake.observations().len();
    let result = dispatch(&fake, run_frame(&fake, &resume(json!({}))), true).await;
    assert_eq!(result["error"]["code"], "session_busy", "{result}");
    assert_eq!(fake.observations().len(), before);
    drop(held);
}

#[tokio::test]
async fn a_failed_start_and_a_run_without_the_mode_keep_nothing() {
    let (fake, first) = started(true, |script| {
        script[3]["send"]["response"]["response"]["effective"]["disableAllHooks"] = json!(false);
    })
    .await;
    assert_eq!(first["error"]["code"], "local_only_refused", "{first}");
    assert!(entries(&fake).is_empty());

    // It fails after the prompt, when a later report contradicts the proof.
    let (fake, first) = started(true, |script| script[7]["send"]["tools"] = json!(["Bash"])).await;
    assert_eq!(first["error"]["code"], "local_only_refused", "{first}");
    assert!(entries(&fake).is_empty());
    assert_refused_unstarted(&fake, json!({})).await;

    let (fake, _) = proven("max", |_| ());
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["run"] = json!({"steps":[{"read_stdin":{"expect":PROMPT}},
        {"emit":native::init()}, {"emit":native::result(json!("u"), 1, "Synthetic answer.")}]});
    scenario.as_object_mut().unwrap().remove("session");
    fs::write(path, scenario.to_string()).unwrap();
    let frame = run_frame(&fake, &json!({"session":"persistent"}));
    let result = dispatch(&fake, frame, false).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert!(entries(&fake).is_empty(), "no entry without the mode");
    // Without the mode neither a missing nor a damaged entry is looked at.
    let result = dispatch(&fake, run_frame(&fake, &resume(json!({}))), false).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_refused_unstarted(&fake, json!({})).await;
}

/// The script changes a folder or the record between the check and the
/// release of the prompt, which the run then keeps back.
async fn assert_kept_back(steps: fn() -> [Value; 2], guarded: bool) {
    let (fake, first) = started(true, |_| ()).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let script = scenario["session"]["script"].as_array_mut().unwrap();
    script.splice(3..3, steps());
    let mut extra = resume(json!({}));
    if guarded {
        guard_script(script);
        write_claude_state(&fake, |_| ());
        extra["max_used_percent"] = json!({"weekly":80});
    }
    fs::write(path, scenario.to_string()).unwrap();
    let result = dispatch(&fake, run_frame(&fake, &extra), true).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert_eq!(prompts(&fake), 1, "only the first run's prompt");
}

fn replaced_workspace() -> [Value; 2] {
    [json!({"rename":["workspace","moved"]}), json!({"mkdir":"workspace"})]
}

fn replaced_account_folder() -> [Value; 2] {
    [json!({"rename":[".claude","moved"]}), json!({"mkdir":".claude"})]
}

fn removed_record() -> [Value; 2] {
    [json!({"rename":["claims","moved"]}), json!({"mkdir":"claims"})]
}

#[tokio::test]
async fn a_change_between_the_check_and_the_prompt_keeps_it_back() {
    for steps in [replaced_workspace, replaced_account_folder, removed_record] {
        assert_kept_back(steps, false).await;
        assert_kept_back(steps, true).await;
    }
}
