//! `compact()` through the dispatcher, with and without "local calls only":
//! the proof before the command, the verdict after it and the chat's entry.

use super::resume::entries;
use crate::run::operation::TEST_KILLED_BEFORE_FINISH;
use super::routes::{claims, dispatch, dispatch_heard, run_frame};
use super::*;
use crate::run_test_hooks::BEFORE_SPAWN;

const NOT_COMPACTED: &str = "Claude did not compact the chat.";
const AS_TEXT: &str = "Claude did not compact the chat: it took the command as a prompt, \
    which cost a model request and now stands in the chat.";
const NOTHING: &str = "Not enough messages to compact.";
/// The launch option that blocks the CLI's own commands.
const NO_COMMANDS: &str = "--disable-slash-commands";
/// Where each step of the script lies, before the lifecycle reports are added.
const COMMANDS: usize = 1;
const SETTINGS: usize = 3;
const SERVERS: usize = 5;
const SENT: usize = 6;
const SUCCEEDED: usize = 8;
const INIT: usize = 9;
const BOUNDARY: usize = 10;

fn flags() -> Value {
    json!({"disableAllHooks":true,"disableClaudeAiConnectors":true,"fastMode":false})
}

fn commands() -> Value {
    json!([{"name":"compact","builtin":true},
        {"name":"clear","aliases":["reset"],"builtin":true}])
}

fn record(id: &str, subtype: &str, extra: Value) -> Value {
    let mut record = json!({"type":"system","subtype":subtype,"uuid":id,"session_id":native::SESSION});
    record.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    json!({"send":record})
}

fn command_only(mut step: Value) -> Value {
    step["as_command"] = json!(true);
    step
}

/// What a resumed Claude reads and sends while it compacts.
fn script(local_only: bool) -> Vec<Value> {
    let ask = |id: &str, subtype: &str| {
        json!({"expect":{"type":"control_request","request_id":id,"request":{"subtype":subtype}}})
    };
    let reply = |id: &str, response: Value| json!({"send":{"type":"control_response",
        "response":{"subtype":"success","request_id":id,"response":response}}});
    let mut initialized = initialize_reply();
    initialized["commands"] = commands();
    let settings = match local_only {
        true => settings_reply(),
        false => json!({"effective":flags(), "sources":[{"source":"flagSettings","settings":flags()}]}),
    };
    let mut init = native::init();
    init["slash_commands"] = json!(["compact", "reset"]);
    let mut done = native::result(json!({"$var":"prompt"}), 0, "");
    done["num_turns"] = json!({"$var":"turns"});
    vec![
        ask("initialize", "initialize"),
        reply("initialize", initialized),
        ask("settings", "get_settings"),
        reply("settings", settings),
        ask("mcp", "mcp_status"),
        reply("mcp", json!({"mcpServers":[]})),
        json!({"expect":{"type":"user"}, "command":"/compact", "capture":{"prompt":"/uuid"}}),
        command_only(record("start", "status", json!({"status":"compacting"}))),
        command_only(record("done", "status", json!({"compact_result":"success"}))),
        json!({"send":init}),
        command_only(record("bound", "compact_boundary", json!({"compact_metadata":{"trigger":"manual"}}))),
        json!({"send":done}),
    ]
}

/// A fake with a chat that a first run started, ready to be compacted.
async fn chat(local_only: bool, change: impl FnOnce(&mut Vec<Value>)) -> Fake {
    let (fake, _) = proven("max", |_| ());
    if local_only {
        let first = dispatch(&fake, run_frame(&fake, &json!({"session":"persistent"})), true).await;
        assert_eq!(first["status"], "succeeded", "{first}");
        assert_eq!(entries(&fake).len(), 1);
    }
    let mut steps = script(local_only);
    change(&mut steps);
    with_lifecycle(&mut steps);
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    scenario["session"] = json!({"script":steps});
    fs::write(path, scenario.to_string()).unwrap();
    fake
}

fn compact_frame(fake: &Fake) -> Value {
    let mut frame = run_frame(fake, &json!({"compact":true, "session":"persistent",
        "resume_session_id":native::SESSION}));
    frame.as_object_mut().unwrap().remove("prompt");
    frame
}

async fn compact(fake: &Fake, local_only: bool) -> Value {
    dispatch(fake, compact_frame(fake), local_only).await
}

/// How often the command reached the CLI.
fn commands_sent(fake: &Fake) -> usize {
    fake.observations().iter()
        .filter(|row| row["received"]["message"]["content"] == "/compact")
        .count()
}

fn launches(fake: &Fake) -> Vec<Vec<String>> {
    fake.observations().iter()
        .filter(|row| row["kind"] == "session" && row["argv"].is_array())
        .map(|row| serde_json::from_value(row["argv"].clone()).unwrap())
        .collect()
}

#[tokio::test]
async fn a_proven_compaction_succeeds_and_only_its_launch_takes_commands() {
    for local_only in [false, true] {
        let fake = chat(local_only, |_| ()).await;
        let result = compact(&fake, local_only).await;
        assert_eq!(result["status"], "succeeded", "{local_only}: {result}");
        assert_eq!(result["text"], "", "{result}");
        assert!(result.get("compact_message").is_none() && result.get("usage").is_none_or(Value::is_null));
        assert_eq!(commands_sent(&fake), 1);
        assert_eq!(entries(&fake).len(), usize::from(local_only), "{local_only}");
        let launches = launches(&fake);
        let (last, earlier) = launches.split_last().unwrap();
        assert!(!last.contains(&NO_COMMANDS.to_owned()), "{last:?}");
        let resumed = ["--resume".to_owned(), native::SESSION.to_owned()];
        assert!(last.windows(2).any(|words| words == resumed), "{last:?}");
        assert!(earlier.iter().all(|argv| argv.contains(&NO_COMMANDS.to_owned())), "{earlier:?}");
    }
}

/// The text stays an ordinary prompt, and its launch keeps commands blocked.
#[tokio::test]
async fn the_command_as_a_prompt_runs_with_commands_blocked() {
    for local_only in [false, true] {
        let (fake, _) = proven("max", |script| {
            script[SENT]["expect"]["message"]["content"][0]["text"] = json!("/compact");
        });
        let frame = run_frame(&fake, &json!({"prompt":"/compact", "session":"persistent"}));
        dispatch(&fake, frame, local_only).await;
        let blocked = match local_only {
            true => launches(&fake)[0].contains(&NO_COMMANDS.to_owned()),
            false => argv_of(&fake, "run").contains(&NO_COMMANDS.to_owned()),
        };
        assert!(blocked, "{local_only}");
    }
}

/// The command never reaches the CLI. What it showed contradicts the proof, so
/// the mode vouches for the chat no longer.
async fn assert_held_back(name: &str, change: fn(&mut Vec<Value>)) {
    for local_only in [false, true] {
        let fake = chat(local_only, change).await;
        let limit = Duration::from_secs(3);
        let result = TEST_ACCEPTANCE_LIMIT.scope(limit, compact(&fake, local_only)).await;
        let code = if local_only { "local_only_refused" } else { "unsupported_setting" };
        assert_eq!(result["error"]["code"], code, "{name} {local_only}: {result}");
        assert_eq!(commands_sent(&fake), 0, "{name} {local_only}");
        assert!(entries(&fake).is_empty(), "{name} {local_only}");
    }
}

fn listed(script: &mut [Value]) -> &mut Vec<Value> {
    reply_of(script, COMMANDS)["commands"].as_array_mut().unwrap()
}

#[tokio::test]
async fn anything_foreign_keeps_the_command_back() {
    type Change = fn(&mut Vec<Value>);
    let cases: [(&str, Change); 10] = [
        ("foreign command", |script| listed(script).push(json!({"name":"own"}))),
        ("foreign skill", |script| listed(script).push(json!({"name":"own","builtin":false}))),
        ("plugin command", |script| listed(script).push(json!({"name":"plugin:own","builtin":"yes"}))),
        ("replaced compact", |script| listed(script)[0] = json!({"name":"compact"})),
        ("no builtin mark", |script| {
            listed(script)[1].as_object_mut().unwrap().remove("builtin");
        }),
        ("two compact", |script| listed(script).push(json!({"name":"x","aliases":["compact"],"builtin":true}))),
        ("no compact", |script| drop(listed(script).remove(0))),
        ("skills", |script| reply_of(script, COMMANDS)["skills"] = json!(["own"])),
        ("own agent", |script| {
            reply_of(script, COMMANDS)["agents"] = json!([{"name":"own","source":"userSettings"}]);
        }),
        ("MCP server", |script| reply_of(script, SERVERS)["mcpServers"] = json!([{"name":"own"}])),
    ];
    for (name, change) in cases {
        assert_held_back(name, change).await;
    }
}

#[tokio::test]
async fn another_settings_source_keeps_the_command_back() {
    assert_held_back("source", |script| {
        reply_of(script, SETTINGS)["sources"][0]["source"] = json!("userSettings");
    })
    .await;
    assert_held_back("effective", |script| {
        reply_of(script, SETTINGS)["effective"]["disableAllHooks"] = json!(false);
    })
    .await;
}

/// An answer that does not come contradicts nothing.
#[tokio::test]
async fn a_proof_that_stays_incomplete_keeps_the_chat() {
    for at in [COMMANDS, SETTINGS, SERVERS] {
        let fake = chat(true, |script| {
            script.truncate(at);
            script.push(json!({"sleep_ms":60_000}));
        })
        .await;
        let result = TEST_ACCEPTANCE_LIMIT.scope(Duration::from_secs(3), compact(&fake, true)).await;
        assert_eq!(result["error"]["code"], "local_only_refused", "{at}: {result}");
        assert_eq!(commands_sent(&fake), 0, "{at}");
        assert_eq!(entries(&fake).len(), 1, "{at}");
    }
}

/// A contradiction counts where the CLI's record shows it, before and after the
/// command, not where the run's last failure is read: whatever decides the
/// result then, the chat stays away.
#[tokio::test]
async fn a_contradiction_counts_without_the_final_check() {
    type Change = fn(&mut Vec<Value>);
    let before: Change = |script| reply_of(script, SERVERS)["mcpServers"] = json!([{"name":"own"}]);
    let after: Change = |script| script[INIT]["send"]["tools"] = json!(["Bash"]);
    for change in [before, after] {
        let fake = chat(true, change).await;
        let result = TEST_KILLED_BEFORE_FINISH.scope((), compact(&fake, true)).await;
        assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
        assert!(entries(&fake).is_empty(), "{result}");
    }
}

/// The command ran and the result fails. `kept` says whether the chat of the
/// mode keeps its entry.
async fn assert_failed(name: &str, code: (&str, &str), kept: bool, change: fn(&mut Vec<Value>)) -> Value {
    let mut last = Value::Null;
    for local_only in [false, true] {
        let fake = chat(local_only, change).await;
        let result = compact(&fake, local_only).await;
        let code = if local_only { code.1 } else { code.0 };
        assert_eq!(result["error"]["code"], code, "{name} {local_only}: {result}");
        assert_eq!(commands_sent(&fake), 1, "{name} {local_only}");
        assert_eq!(entries(&fake).len(), usize::from(local_only && kept), "{name} {local_only}");
        last = result;
    }
    last
}

#[tokio::test]
async fn a_report_of_anything_that_was_not_listed_ends_the_run() {
    let refused = ("unsupported_setting", "local_only_refused");
    for (name, change) in [
        ("command", (|script| script[INIT]["send"]["slash_commands"] = json!(["own"])) as fn(&mut Vec<Value>)),
        ("skill", |script| script[INIT]["send"]["skills"] = json!(["own"])),
        ("tool", |script| script[INIT]["send"]["tools"] = json!(["Bash"])),
        ("server", |script| script[INIT]["send"]["mcp_servers"] = json!([{"name":"own"}])),
    ] {
        assert_failed(name, refused, false, change).await;
    }
}

#[tokio::test]
async fn success_needs_the_manual_boundary_of_this_chat() {
    let unproven = ("provider_error", "provider_error");
    for (name, change) in [
        ("no boundary", (|script| drop(script.remove(BOUNDARY))) as fn(&mut Vec<Value>)),
        ("automatic", |script| script[BOUNDARY]["send"]["compact_metadata"]["trigger"] = json!("auto")),
    ] {
        let result = assert_failed(name, unproven, true, change).await;
        assert_eq!(result["error"]["message"], NOT_COMPACTED, "{name}");
    }
    let result = assert_failed("nothing to compact", unproven, true, |script| {
        script[SUCCEEDED]["send"]["compact_result"] = json!("failed");
        script[SUCCEEDED]["send"]["compact_error"] = json!(format!("{NOTHING}\n"));
        script.remove(BOUNDARY);
    })
    .await;
    assert_eq!(result["compact_message"], NOTHING, "{result}");
    assert!(result["text"].is_null(), "{result}");
}

/// A record that names another chat ends the run, and in the mode it contradicts the chat.
#[tokio::test]
async fn a_boundary_of_another_chat_is_no_success() {
    let other = |script: &mut Vec<Value>| {
        script[BOUNDARY]["send"]["session_id"] = json!("00000000-0000-4000-8000-0000000000bb");
    };
    assert_failed("another chat", ("protocol_error", "protocol_error"), false, other).await;
}

/// What an ordinary run without the mode would let pass ends a compaction. It
/// comes after the CLI's report: before it, any turn data is refused anyway.
#[tokio::test]
async fn a_compaction_is_checked_like_the_mode() {
    type Change = fn(&mut Vec<Value>);
    let other: Change = |script| script.insert(BOUNDARY, json!({"send":{"type":"assistant",
        "session_id":"00000000-0000-4000-8000-0000000000bb",
        "message":{"role":"assistant","content":[]}}}));
    let tool: Change = |script| script.insert(BOUNDARY, json!({"send":{"type":"tool_progress",
        "session_id":native::SESSION, "tool_name":"Bash", "tool_use_id":"synthetic"}}));
    for change in [other, tool] {
        for local_only in [false, true] {
            let fake = chat(local_only, change).await;
            let result = compact(&fake, local_only).await;
            assert_eq!(result["status"], "failed", "{local_only}: {result}");
        }
    }
}

/// What the CLI says while it compacts is no answer of a run.
#[tokio::test]
async fn a_compaction_publishes_no_answer_and_no_usage() {
    for local_only in [false, true] {
        let fake = chat(local_only, |script| {
            script[SUCCEEDED]["send"]["compact_result"] = json!("failed");
            script.remove(BOUNDARY);
            script.last_mut().unwrap()["send"]["result"] = json!(NOTHING);
        })
        .await;
        let (result, events) = dispatch_heard(&fake, compact_frame(&fake), local_only).await;
        assert_eq!(result["error"]["code"], "provider_error", "{result}");
        let told = events.iter().filter(|event| {
            ["answer_snapshot", "answer_delta", "usage"].iter().any(|kind| event["kind"] == *kind)
        });
        assert_eq!(told.count(), 0, "{local_only}: {events:?}");
    }
}

/// A result that came before the run ran out of time carries no usage either.
#[tokio::test]
async fn a_stopped_compaction_carries_no_usage() {
    let fake = chat(false, |script| {
        script.last_mut().unwrap()["send"]["usage"] = json!({"input_tokens":1,"output_tokens":1});
        script.push(json!({"sleep_ms":60_000}));
    })
    .await;
    let mut frame = compact_frame(&fake);
    frame["deadline_seconds"] = json!(12.0);
    let result = dispatch(&fake, frame, false).await;
    assert_eq!(result["status"], "timed_out", "{result}");
    assert!(result["usage"].is_null(), "{result}");
}

/// A CLI that answers the command with its model: a turn was spent.
#[tokio::test]
async fn a_command_taken_as_a_prompt_is_said_so() {
    let ran_as_text = |script: &mut Vec<Value>| {
        script.retain(|step| step["as_command"] != true);
        script.last_mut().unwrap()["send"]["num_turns"] = json!(1);
    };
    let result = assert_failed("as text", ("provider_error", "provider_error"), true, ran_as_text).await;
    assert_eq!(result["error"]["message"], AS_TEXT, "{result}");
}

/// Turn data before the CLI's report is a proof that is missing.
#[tokio::test]
async fn an_answer_before_the_report_leaves_no_entry() {
    let early = |script: &mut Vec<Value>| {
        script[INIT] = json!({"send":native::replay(json!("early"), json!("Synthetic."))});
    };
    assert_failed("early", ("unsupported_setting", "local_only_refused"), false, early).await;
}

/// The CLI ends before it says how the compaction went.
#[tokio::test]
async fn a_process_that_dies_keeps_the_chat() {
    for local_only in [false, true] {
        let fake = chat(local_only, |script| script.truncate(SUCCEEDED)).await;
        let result = compact(&fake, local_only).await;
        assert_eq!(result["status"], "failed", "{result}");
        assert_eq!(entries(&fake).len(), usize::from(local_only), "{local_only}");
    }
}

/// Stopped while it compacts, the chat can be resumed in the mode.
#[tokio::test]
async fn a_compaction_that_runs_out_of_time_keeps_the_chat() {
    let fake = chat(true, |script| {
        script.truncate(SUCCEEDED);
        script.push(json!({"sleep_ms":60_000}));
    })
    .await;
    let mut frame = compact_frame(&fake);
    frame["deadline_seconds"] = json!(12.0);
    let result = dispatch(&fake, frame, true).await;
    assert_eq!(result["status"], "timed_out", "{result}");
    assert_eq!(entries(&fake).len(), 1);
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let (again, _) = proven("max", |_| ());
    let ordinary = fs::read(again.root.path().join("scenario.json")).unwrap();
    scenario["session"] = serde_json::from_slice::<Value>(&ordinary).unwrap()["session"].take();
    fs::write(path, scenario.to_string()).unwrap();
    let frame = run_frame(&fake, &json!({"session":"persistent", "resume_session_id":native::SESSION}));
    let resumed = dispatch(&fake, frame, true).await;
    assert_eq!(resumed["status"], "succeeded", "{resumed}");
}

fn store(fake: &Fake) -> crate::system::claims::Store {
    crate::system::claims::Store::new(Provider::Claude, Some(fake.root.path().join(".claude")))
        .with_fixture_namespace(claims(fake))
}

async fn claim(store: &crate::system::claims::Store) -> crate::base::failure::Result<crate::system::claims::Claim> {
    let (_handle, stop) = process::stop_channel();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    store.claim(native::SESSION, true, &stop, deadline).await
}

#[tokio::test]
async fn a_chat_in_use_is_neither_compacted_nor_shared_while_it_is() {
    for local_only in [false, true] {
        let fake = chat(local_only, |_| ()).await;
        let held = claim(&store(&fake)).await.unwrap_or_else(|_| panic!("claim"));
        let result = compact(&fake, local_only).await;
        assert_eq!(result["error"]["code"], "session_busy", "{local_only}: {result}");
        assert_eq!(commands_sent(&fake), 0);
        // A refusal for another writer leaves what that writer owns.
        assert_eq!(entries(&fake).len(), usize::from(local_only));
        drop(held);
    }
    let fake = chat(true, |script| script.insert(SUCCEEDED, json!({"sleep_ms":1_500}))).await;
    let (other, run) = (store(&fake), compact(&fake, true));
    let asking = async {
        let limit = tokio::time::Instant::now() + Duration::from_secs(20);
        while commands_sent(&fake) == 0 {
            assert!(tokio::time::Instant::now() < limit, "the command was never sent");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Gone while the command runs, and the chat is taken.
        assert!(entries(&fake).is_empty());
        assert!(claim(&other).await.is_err());
    };
    let (result, ()) = tokio::join!(run, asking);
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(entries(&fake).len(), 1);
    assert!(claim(&other).await.is_ok(), "released with the result");
}

#[tokio::test]
async fn an_entry_that_cannot_be_removed_starts_no_compaction() {
    let fake = chat(true, |_| ()).await;
    let entry = entries(&fake).remove(0);
    let moved = entry.clone();
    // After the entry was read and before the first process.
    let hook: Box<dyn Fn(&crate::system::process::Spec) -> std::io::Result<()>> = Box::new(move |_| {
        if moved.is_file() {
            fs::remove_file(&moved)?;
            fs::create_dir(&moved)?;
        }
        Ok(())
    });
    let before = launches(&fake).len();
    let result = BEFORE_SPAWN.scope(hook, compact(&fake, true)).await;
    assert_eq!(result["error"]["code"], "core_error", "{result}");
    assert_eq!(launches(&fake).len(), before);
}

/// Codex runs in the mode, its compaction does not.
#[tokio::test]
async fn codex_is_not_compacted_in_the_mode_either() {
    let fake = chat(true, |_| ()).await;
    let before = launches(&fake).len();
    let mut frame = compact_frame(&fake);
    frame["provider"] = json!("codex");
    for local_only in [true, false] {
        let result = dispatch(&fake, frame.clone(), local_only).await;
        assert_eq!(result["error"]["code"], "unsupported_setting", "{result}");
        let message = result["error"]["message"].as_str().unwrap();
        assert!(message.contains("not offered for Codex yet"), "{result}");
    }
    assert_eq!(launches(&fake).len(), before);
}

#[tokio::test]
async fn a_frame_that_asks_for_more_is_refused_unstarted() {
    let fake = chat(false, |_| ()).await;
    let cases = [
        json!({"provider":"codex"}),
        json!({"permissions":"workspace_read"}),
        json!({"max_turns":1}),
        json!({"answer_deltas":true}),
        json!({"run_usage":true}),
    ];
    for extra in cases {
        let mut frame = compact_frame(&fake);
        frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let result = dispatch(&fake, frame, false).await;
        assert_eq!(result["error"]["code"], "unsupported_setting", "{extra}: {result}");
    }
    let mut both = compact_frame(&fake);
    both["prompt"] = json!("/compact");
    let parsed = crate::wire::protocol::parse_frame(both.to_string().as_bytes(), true);
    assert!(matches!(parsed, Inbound::InvalidRun { .. }));
    assert!(fake.observations().is_empty(), "nothing may start");
}
