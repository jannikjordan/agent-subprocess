//! Resume in "local calls only", through the dispatcher: only a chat that the
//! mode started here, with the same account folder, workspace and permissions.

use super::routes::{claims, dispatch, run_frame, scoped};
use super::*;
use crate::base::failure::Failure;
use crate::run_test_hooks::BEFORE_SPAWN;
use crate::system::process::StopReason;
use std::path::PathBuf;

const FOREIGN: &str = "00000000-0000-4000-8000-0000000000bb";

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

pub(super) fn entries(fake: &Fake) -> Vec<PathBuf> {
    let directory = claims(fake).join(crate::system::claims::CLAIM_DIRECTORY_COMPONENTS[0])
        .join(crate::system::claims::CLAIM_DIRECTORY_COMPONENTS[1]);
    let listed = match fs::read_dir(directory) {
        Ok(listed) => listed,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => panic!("the claim folder cannot be read: {error}"),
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
    let launches: Vec<Vec<String>> = fake.observations().iter()
        .filter(|row| row["kind"] == "session" && row["argv"].is_array())
        .map(|row| serde_json::from_value(row["argv"].clone()).unwrap())
        .collect();
    assert_eq!(launches.len(), 2);
    assert!(!launches[0].contains(&"--resume".to_owned()), "{launches:?}");
    let resumed = ["--resume".to_owned(), native::SESSION.to_owned()];
    assert!(launches[1].windows(2).any(|words| words == resumed), "{launches:?}");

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
    assert_refused_unstarted(&fake, json!({"resume_session_id":FOREIGN})).await;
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
async fn assert_kept_back(steps: fn() -> [Value; 2]) {
    let (fake, first) = started(true, |_| ()).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let script = scenario["session"]["script"].as_array_mut().unwrap();
    script.splice(3..3, steps());
    fs::write(path, scenario.to_string()).unwrap();
    let result = dispatch(&fake, run_frame(&fake, &resume(json!({}))), true).await;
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
        assert_kept_back(steps).await;
    }
}

/// A first persistent run in the mode whose start is proven and names its
/// session. Its result is then judged: `extra` shapes the frame and `change`
/// the turn. No run that fails after that leaves a chat to resume.
async fn assert_nothing_kept(extra: Value, change: fn(&mut Vec<Value>), code: &str) {
    let (fake, _) = proven("max", change);
    let mut frame = json!({"session":"persistent"});
    frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let result = dispatch(&fake, run_frame(&fake, &frame), true).await;
    assert_eq!(result["error"]["code"], code, "{result}");
    assert_eq!(prompts(&fake), 1, "it failed after the proof: {result}");
    assert!(entries(&fake).is_empty(), "{result}");
    assert_refused_unstarted(&fake, json!({})).await;
}

fn last(script: &mut [Value]) -> &mut Value {
    &mut script.last_mut().unwrap()["send"]
}

#[tokio::test]
async fn a_failed_result_keeps_nothing() {
    let change = |script: &mut Vec<Value>| {
        last(script)["subtype"] = json!("error_during_execution");
        last(script)["is_error"] = json!(true);
    };
    assert_nothing_kept(json!({}), change, "provider_error").await;
}

#[tokio::test]
async fn a_contradiction_after_the_result_keeps_nothing() {
    let change = |script: &mut Vec<Value>| {
        script.push(json!({"send":{"type":"system", "subtype":"task_started"}}));
    };
    assert_nothing_kept(json!({}), change, "local_only_refused").await;
}

#[tokio::test]
async fn an_invalid_structured_output_keeps_nothing() {
    let schema: Value = serde_json::from_str(SCHEMA).unwrap();
    let change = |script: &mut Vec<Value>| {
        let at = script.len() - 2;
        script[at]["send"]["tools"] = json!(["StructuredOutput"]);
        script[at + 1]["send"]["structured_output"] = json!({"n":"text"});
    };
    assert_nothing_kept(json!({"output_schema":schema}), change, "output_invalid").await;
}

#[tokio::test]
async fn another_or_an_unreadable_session_id_fails_the_run_and_keeps_nothing() {
    let result = |script: &mut Vec<Value>| last(script)["session_id"] = json!(FOREIGN);
    assert_nothing_kept(json!({}), result, "protocol_error").await;
    let unnamed = |script: &mut Vec<Value>| {
        last(script).as_object_mut().unwrap().remove("session_id");
    };
    assert_nothing_kept(json!({}), unnamed, "protocol_error").await;
    let between = |script: &mut Vec<Value>| {
        let record = json!({"send":{"type":"assistant", "session_id":FOREIGN,
            "message":{"role":"assistant", "content":[]}}});
        script.insert(script.len() - 1, record);
    };
    assert_nothing_kept(json!({}), between, "protocol_error").await;
    let start = |script: &mut Vec<Value>| {
        let at = script.len() - 2;
        script[at]["send"]["session_id"] = json!("not-a-session");
    };
    assert_nothing_kept(json!({}), start, "protocol_error").await;
}

#[tokio::test]
async fn a_resume_that_reports_another_chat_fails_and_without_the_mode_nothing_changes() {
    let other = |script: &mut Vec<Value>| {
        let at = script.len() - 2;
        script[at]["send"]["session_id"] = json!(FOREIGN);
        script[at + 1]["send"]["session_id"] = json!(FOREIGN);
    };
    let (fake, first) = started(true, |_| ()).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    other(scenario["session"]["script"].as_array_mut().unwrap());
    fs::write(path, scenario.to_string()).unwrap();
    let result = dispatch(&fake, run_frame(&fake, &resume(json!({}))), true).await;
    assert_eq!(result["error"]["code"], "protocol_error", "{result}");

    // Without the mode the result still names the chat.
    let (fake, _) = proven("max", |_| ());
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut answer = native::result(json!("u"), 1, "Synthetic answer.");
    answer["session_id"] = json!(FOREIGN);
    scenario["run"] = json!({"steps":[{"read_stdin":{"expect":PROMPT}},
        {"emit":native::init()}, {"emit":answer}]});
    scenario.as_object_mut().unwrap().remove("session");
    fs::write(path, scenario.to_string()).unwrap();
    let frame = run_frame(&fake, &json!({"session":"persistent"}));
    let result = dispatch(&fake, frame, false).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(result["native_session_id"], FOREIGN, "{result}");
}

/// What goes wrong after the run itself succeeded.
enum Late {
    Nothing,
    Stop(StopReason),
    Cleanup,
    Deadline,
}

/// A first persistent run in the mode, settled and finished with `late`.
async fn finished(late: Late) -> (Fake, Value) {
    let (fake, mut request) = proven("max", |_| ());
    request.persistent = true;
    process::start_test_spawner();
    let writer = Writer::new();
    let run = async {
        let (handle, stop) = process::stop_channel();
        let mut deadline = tokio::time::Instant::now() + Duration::from_secs(18);
        let local_only = LocalOnly::On(Source::Client);
        let mut outcome =
            crate::run::operation::run(request, &writer, &stop, deadline, (local_only, &Default::default(), &Default::default())).await;
        let mut cleanup = outcome.settle(&writer, &stop, deadline).await;
        match late {
            Late::Nothing => {}
            Late::Stop(reason) => handle.request(reason),
            Late::Cleanup => cleanup = Some(Failure::new("core_error", "Synthetic clean-up.")),
            Late::Deadline => deadline = tokio::time::Instant::now(),
        }
        outcome.finish(&writer, &stop, cleanup, deadline);
    };
    scoped(&fake, run).await;
    let frame = writer.take_finished_for_test().expect("expected terminal frame");
    (fake, frame["result"].clone())
}

#[tokio::test]
async fn a_stop_a_deadline_or_a_failed_clean_up_after_the_result_keeps_nothing() {
    let (fake, result) = finished(Late::Nothing).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(entries(&fake).len(), 1);

    let cases = [
        Late::Stop(StopReason::Cancel),
        Late::Stop(StopReason::Invalid),
        Late::Cleanup,
        Late::Deadline,
    ];
    for late in cases {
        let (fake, result) = finished(late).await;
        assert!(entries(&fake).is_empty(), "{result}");
        assert_refused_unstarted(&fake, json!({})).await;
    }
}

#[tokio::test]
async fn a_missing_account_folder_refuses_the_run_and_is_not_created() {
    for extra in [json!({"session":"persistent"}), resume(json!({}))] {
        let (fake, _) = proven("max", |_| ());
        let folder = fake.root.path().join(".claude");
        fs::remove_dir(&folder).unwrap();
        let result = dispatch(&fake, run_frame(&fake, &extra), true).await;
        assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
        let message = result["error"]["message"].as_str().unwrap();
        assert!(message.contains("the account folder does not exist"), "{message}");
        assert!(fake.observations().is_empty(), "no process may start");
        assert!(!folder.exists(), "nothing is created");
    }
}

#[tokio::test]
async fn an_unusable_claim_folder_is_a_refusal_of_the_mode() {
    use std::os::unix::fs::PermissionsExt;
    let (fake, first) = started(true, |_| ()).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let [outer, inner] = crate::system::claims::CLAIM_DIRECTORY_COMPONENTS;
    let folder = claims(&fake).join(outer).join(inner);
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    assert_refused_unstarted(&fake, json!({})).await;
}

/// Replace `name` after admission, right before the session process starts.
async fn assert_not_started(name: &'static str, resumed: bool) {
    let (fake, first) = started(true, |_| ()).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let root = fake.root.path().to_path_buf();
    let extra = if resumed { resume(json!({})) } else { json!({"session":"persistent"}) };
    let before = session_processes(&fake);
    let hook: Box<dyn Fn(&Spec) -> std::io::Result<()>> = Box::new(move |spec| {
        if spec.label == "run" && root.join(name).exists() && !root.join("moved").exists() {
            fs::rename(root.join(name), root.join("moved"))?;
            crate::system::platform::create_private_directory(&root.join(name))?;
        }
        Ok(())
    });
    let run = dispatch(&fake, run_frame(&fake, &extra), true);
    let result = BEFORE_SPAWN.scope(hook, run).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{name}: {result}");
    assert_eq!(session_processes(&fake), before, "{name}: {result}");
}

fn session_processes(fake: &Fake) -> usize {
    fake.observations().iter()
        .filter(|row| row["kind"] == "session" && row["argv"].is_array())
        .count()
}

#[tokio::test]
async fn a_folder_that_changed_before_the_process_starts_starts_none() {
    for name in ["workspace", ".claude"] {
        assert_not_started(name, false).await;
        assert_not_started(name, true).await;
    }
    assert_not_started("claims", true).await;
}

/// Make the fake answer a plain run, as one without the mode sends it.
fn plain_scenario(fake: &Fake) {
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["run"] = json!({"steps":[{"read_stdin":{"expect":PROMPT}},
        {"emit":native::init()}, {"emit":native::result(json!("u"), 1, "Synthetic answer.")}]});
    scenario.as_object_mut().unwrap().remove("session");
    fs::write(path, scenario.to_string()).unwrap();
}

#[tokio::test]
async fn a_chat_continued_without_the_mode_is_not_resumed_in_it() {
    let (fake, first) = started(true, |_| ()).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    assert_eq!(entries(&fake).len(), 1);
    plain_scenario(&fake);
    let result = dispatch(&fake, run_frame(&fake, &resume(json!({}))), false).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert!(entries(&fake).is_empty());
    assert_refused_unstarted(&fake, json!({})).await;
}

#[tokio::test]
async fn an_entry_that_cannot_be_removed_ends_the_run_before_its_prompt() {
    let (fake, first) = started(true, |_| ()).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    // A folder in its place cannot be removed as a file and is not missing.
    let entry = entries(&fake).remove(0);
    fs::remove_file(&entry).unwrap();
    fs::create_dir(&entry).unwrap();
    plain_scenario(&fake);
    let result = dispatch(&fake, run_frame(&fake, &resume(json!({}))), false).await;
    assert_eq!(result["error"]["code"], "core_error", "{result}");
    assert_eq!(prompts(&fake), 1, "only the first run's prompt");
}

#[tokio::test]
async fn a_chat_that_could_not_be_kept_answers_and_is_not_resumed() {
    let (fake, first) = started(true, |_| ()).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    // A folder with content in its place keeps the entry from being published.
    let entry = entries(&fake).remove(0);
    fs::remove_file(&entry).unwrap();
    fs::create_dir(&entry).unwrap();
    fs::write(entry.join("content"), "").unwrap();
    let frame = run_frame(&fake, &json!({"session":"persistent"}));
    let result = dispatch(&fake, frame, true).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(result["native_session_id"], native::SESSION, "{result}");
    assert_refused_unstarted(&fake, json!({})).await;
}

/// Change what the fake answers from the next run on.
fn edit_turn(fake: &Fake, change: impl FnOnce(&mut Vec<Value>)) {
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let script = scenario["session"]["script"].as_array_mut().unwrap();
    // The change counts steps as `proven` builds them.
    script.retain(|step| step["send"]["type"] != "command_lifecycle");
    change(script);
    super::with_lifecycle(script);
    fs::write(path, scenario.to_string()).unwrap();
}

/// Resume a chat that the mode started while the CLI does what `change` says.
async fn resumed(extra: Value, change: impl FnOnce(&mut Vec<Value>)) -> (Fake, Value) {
    let (fake, first) = started(true, |_| ()).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    edit_turn(&fake, change);
    let result = dispatch(&fake, run_frame(&fake, &resume(extra)), true).await;
    (fake, result)
}

#[tokio::test]
async fn a_contradicted_resume_takes_the_entry_away() {
    let before_the_result: fn(&mut Vec<Value>) =
        |script| script[7]["send"]["tools"] = json!(["Bash"]);
    let after_it: fn(&mut Vec<Value>) =
        |script| script.push(json!({"send":{"type":"system", "subtype":"task_started"}}));
    let in_the_preflight: fn(&mut Vec<Value>) = |script| {
        script[3]["send"]["response"]["response"]["effective"]["disableAllHooks"] = json!(false);
    };
    let unasked_tool: fn(&mut Vec<Value>) = |script| {
        let message = json!({"content":[{"type":"tool_use", "id":"t1", "name":"Bash", "input":{}}]});
        script.insert(8, json!({"send":{"type":"assistant", "message":message,
            "session_id":native::SESSION}}));
    };
    let unknown_kind: fn(&mut Vec<Value>) =
        |script| script.insert(8, json!({"send":{"type":"mystery"}}));
    for change in [before_the_result, after_it, in_the_preflight, unasked_tool, unknown_kind] {
        let (fake, result) = resumed(json!({}), change).await;
        assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
        assert!(entries(&fake).is_empty(), "{result}");
        assert_refused_unstarted(&fake, json!({})).await;
    }
}

#[tokio::test]
async fn a_resume_that_reports_another_session_takes_the_entry_away() {
    let other: fn(&mut Vec<Value>) =
        |script| script[7]["send"]["session_id"] = json!("00000000-0000-4000-8000-0000000000bb");
    let (fake, result) = resumed(json!({}), other).await;
    assert_ne!(result["status"], "succeeded", "{result}");
    assert!(entries(&fake).is_empty(), "{result}");
}

#[tokio::test]
async fn a_stopped_or_failed_resume_keeps_the_entry() {
    let stopped: fn(&mut Vec<Value>) = |script| script[8] = json!({"sleep_ms":60000});
    let failed: fn(&mut Vec<Value>) = |script| script.truncate(8);
    for (extra, change) in [(json!({"deadline_seconds":3.0}), stopped), (json!({}), failed)] {
        let (fake, result) = resumed(extra, change).await;
        assert_ne!(result["status"], "succeeded", "{result}");
        assert_eq!(entries(&fake).len(), 1, "{result}");
        edit_turn(&fake, |script| {
            script.truncate(8);
            script.push(json!({"send":native::result(json!({"$var":"prompt"}), 1, "Synthetic answer.")}));
        });
        let result = dispatch(&fake, run_frame(&fake, &resume(json!({}))), true).await;
        assert_eq!(result["status"], "succeeded", "{result}");
    }
}
