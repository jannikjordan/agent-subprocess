use super::*;

pub(super) fn rename(core: &mut Core, command: &str, title: &str) {
    core.send(&json!({"type":"set_title","command_id":command,"title":title}));
}

fn first_turn(steps: &mut Vec<Value>) {
    steps.extend([user("hello", "default"), init("default"), result()]);
}

fn finish_first_turn(core: &mut Core) {
    session(core, "awaiting_attestation", "ask");
    prompt(core, "hello", "first");
    until(core, |frame| frame["kind"] == "turn_finished");
}

#[test]
fn claude_rename_requires_a_connected_builtin() {
    for commands in [
        Value::Null,
        json!([{"name":"rename","description":"Custom"}]),
        json!([{"name":"rename","builtin":true},{"name":"plugin","aliases":["rename"]}]),
    ] {
        let work = Workspace::new();
        let mut steps = initialize(Some("default"));
        if !commands.is_null() {
            steps.last_mut().unwrap()["send"]["response"]["response"]["commands"] = commands;
        }
        first_turn(&mut steps);
        let mut core = work.open(&work.script(steps, "manual", false), json!({}));
        finish_first_turn(&mut core);
        rename(&mut core, "rename", "Synthetic private title");
        assert_eq!(
            status(&core, "rename", false)["error"]["code"],
            "unsupported_operation"
        );
        work.close_after_output(&mut core, false);
        finish(core, None, "title");
        let records = work.records();
        assert!(records.iter().any(|r| r["completed"] == true));
        assert!(
            records
                .iter()
                .all(|r| !r.to_string().contains("Synthetic private title"))
        );
    }
}

#[test]
fn claude_reconciles_revoked_rename_capability_before_attestation() {
    for (before_initialize_reply, initial_builtin) in [(true, true), (false, true), (true, false)] {
        let work = Workspace::new();
        let mut steps = initialize_rename();
        let commands = |commands: Value| {
            send(json!({
                "type":"system","subtype":"commands_changed","session_id":ID,"commands":commands,
            }))
        };
        let refreshes = [
            commands(json!([{"name":"rename","builtin":true}])),
            commands(json!([{"name":"rename","description":"A custom replacement"}])),
        ];
        if !initial_builtin {
            steps[1]["send"]["response"]["response"]["commands"] =
                json!([{"name":"rename","description":"An initialization replacement"}]);
        }
        if before_initialize_reply {
            let count = if initial_builtin { 2 } else { 1 };
            steps.splice(1..1, refreshes.into_iter().take(count));
            first_turn(&mut steps);
        } else {
            steps.push(user("hello", "default"));
            steps.extend(refreshes);
            steps.extend([init("default"), result()]);
        }
        let mut core = work.open(&work.script(steps, "manual", false), json!({}));
        finish_first_turn(&mut core);
        rename(&mut core, "rename", "Revoked capability title");
        assert_eq!(
            status(&core, "rename", false)["error"]["code"],
            "unsupported_operation"
        );
        work.close_after_output(&mut core, false);
        finish(core, None, "title");
        let records = work.records();
        assert!(records.iter().any(|r| r["completed"] == true));
        assert!(
            records
                .iter()
                .all(|r| !r.to_string().contains("Revoked capability title"))
        );
    }
}

fn swap_implicit_store(work: &Workspace) {
    let store = work.root.path.join("home/.claude");
    fs::rename(&store, work.root.path.join("previous-store")).unwrap();
    fs::create_dir(store).unwrap();
}

#[test]
fn claude_rechecks_store_after_the_probe_and_before_rename() {
    for at_spawn in [true, false] {
        let mut work = Workspace::new();
        work.implicit_config(true);
        let mut steps = initialize_rename();
        if at_spawn {
            let mut script = work.script(steps, "manual", true);
            script["agents"] = json!({"result":[],"before":[
                {"touch":"probe-started"}, {"wait_for_file":"probe-can-finish"}
            ]});
            let core = work.open(
                &script,
                json!({"resume_session_id":ID,"title":"Do not launch"}),
            );
            work.wait("probe-started");
            swap_implicit_store(&work);
            work.touch("probe-can-finish");
            finish(core, Some("core_error"), "session");
            assert!(work.records().iter().all(|r| r["kind"] != "session"));
        } else if !hooks_ignored() {
            work.gate("claude-rename-store");
            first_turn(&mut steps);
            let mut core = work.open(&work.script(steps, "manual", false), json!({}));
            finish_first_turn(&mut core);
            work.wait_for_output(false);
            rename(&mut core, "rename", "Do not send");
            work.wait("exited");
            swap_implicit_store(&work);
            work.touch("resume");
            finish(core, Some("core_error"), "title");
            assert!(
                work.records()
                    .iter()
                    .all(|r| !r.to_string().contains("Do not send"))
            );
        }
    }
}

#[test]
fn claude_rejects_a_store_swap_before_either_child_spawns() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.implicit_config(true);
    work.gate("claude-store-probe");
    let mut script = work.script(initialize_rename(), "manual", true);
    script["agents"] = json!({"result":[{"sessionId":ID,"pid":123,
        "cwd":"elsewhere","kind":"interactive","startedAt":1}]});
    let core = work.open(
        &script,
        json!({"resume_session_id":ID,"title":"Do not launch"}),
    );
    work.wait("exited");
    swap_implicit_store(&work);
    work.touch("resume");
    finish(core, Some("core_error"), "session");
    assert!(
        work.records()
            .iter()
            .all(|r| !matches!(r["kind"].as_str(), Some("agents" | "session")))
    );
}

#[test]
fn claude_advisory_timeout_opens_while_probe_cleanup_is_held() {
    if hooks_ignored() {
        return;
    }
    use crate::common::{eventually, lock_held};
    let mut work = Workspace::new();
    work.gate("claude-agents-cleanup");
    let mut script = work.script(initialize(Some("default")), "manual", true);
    script["agents"] =
        json!({"before":[{"hold_lock":"probe.lock"},{"wait_for_file":"unreleased"}]});
    let lock = work.root.path.join("probe.lock");
    let mut core = work.open(
        &script,
        json!({
            "resume_session_id":ID,"model":"claude-haiku-5-5","startup_timeout_seconds":5,
        }),
    );
    work.wait("exited");
    assert!(lock_held(&lock));
    let mut notices = 0;
    until(&core, |frame| {
        if frame["data"]["reason"] == "claim_check_unavailable" {
            notices += 1;
        }
        frame["kind"] == "session"
    });
    assert_eq!(notices, 1);
    work.close_after_output(&mut core, true);
    status(&core, "close", true);
    assert!(lock_held(&lock));
    work.touch("resume");
    finish_with(core, None, |frame| {
        assert_ne!(frame["kind"], "notice");
        if frame["type"] == "finished" {
            let grace = std::time::Duration::from_secs(if cfg!(windows) { 2 } else { 0 });
            assert!(eventually(grace, || !lock_held(&lock)));
        }
    });
}

#[test]
fn incomplete_plan_text_is_denial_only() {
    let work = Workspace::new();
    let mut steps = initialize(Some("plan"));
    steps.extend([user("plan", "default"), init("plan")]);
    for (index, plan) in [
        json!(""),
        json!(" \t\n"),
        Value::Null,
        json!("x".repeat(TEXT + 1)),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("exit-{index}");
        steps.push(send(json!({"$template":"claude.can_use_tool","request_id":id,"request":{
            "tool_name":"ExitPlanMode","tool_use_id":id,"input":{"plan":plan,"planFilePath":"plan.md"}
        }})));
        steps.push(deny(&id));
    }
    steps.push(result());
    let mut core = work.open(
        &work.script(steps, "plan", false),
        json!({"approval_mode":"plan"}),
    );
    session(&core, "awaiting_attestation", "plan");
    prompt(&mut core, "plan", "start");
    for index in 0..4 {
        let request = approval(&core);
        assert_eq!(request["preview_complete"], false, "case {index}");
        assert_eq!(request["decisions"], json!(["deny"]));
        plan_reply(
            &mut core,
            &request,
            &format!("accept-{index}"),
            "accept_edits",
        );
        assert_eq!(
            status(&core, &format!("accept-{index}"), false)["error"]["reason"],
            "decision_not_offered"
        );
        let command = format!("deny-{index}");
        core.send(&json!({"type":"approval_reply","command_id":command,"decision":"deny","request_id":request["request_id"]}));
        status(&core, &command, true);
    }
    assert_eq!(
        until(&core, |f| f["kind"] == "turn_finished")["data"]["outcome"],
        "completed"
    );
    work.close_after_output(&mut core, false);
    finish(core, None, "session");
    assert_eq!(
        work.records()
            .iter()
            .filter(|r| r["completed"] == true)
            .count(),
        1
    );
}

pub(super) fn title_frame(subtype: &str, title: &str, id: &str) -> Value {
    let mut frame = json!({"$template":format!("claude.{subtype}"),"title":title,"uuid":id});
    if subtype == "result_renamed" {
        frame["result"] = json!(format!("Session renamed to: {title}"));
    }
    send(frame)
}

fn captured_user(text: &str, session: &str, variable: &str) -> Value {
    let mut step = user(text, session);
    step["capture"] = json!({variable:"/uuid"});
    step
}

pub(super) fn confirmed_title(core: &Core, command: &str, title: &str) {
    let (mut first_title, mut first_receipt) = (false, false);
    until(core, |frame| {
        if frame["kind"] == "title" {
            assert!(!first_title);
            assert_eq!(frame["data"]["title"], title);
            first_title = true;
        }
        if frame["data"]["command_id"] == command {
            assert!(!first_receipt);
            assert_eq!(frame["data"]["outcome"], "accepted");
            first_receipt = true;
        }
        first_title && first_receipt
    });
}

#[test]
fn claude_ignores_stale_rename_results_and_fences_its_prompt_stream() {
    let work = Workspace::new();
    let mut steps = initialize_rename();
    first_turn(&mut steps);
    let stale = title_frame("result_renamed", "First title", "rename-receipt-a");
    steps.extend([
        user("/rename First title", ID),
        title_frame("session_title_changed", "First title", "rename-notice-a"),
        stale.clone(),
        user("/rename Second title", ID),
        title_frame("session_title_changed", "Second title", "rename-notice-b"),
        stale,
        json!({"touch":"rename-awaiting-result"}),
        json!({"wait_for_file":"finish-rename"}),
        title_frame("result_renamed", "Second title", "rename-receipt-b"),
        user("after rename", ID),
        result(),
    ]);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    finish_first_turn(&mut core);
    rename(&mut core, "rename-a", "First title");
    confirmed_title(&core, "rename-a", "First title");
    rename(&mut core, "rename-b", "Second title");
    work.wait("rename-awaiting-result");
    prompt(&mut core, "after rename", "next");
    rename(&mut core, "busy-rename", "Third title");
    until(&core, |f| {
        assert!(
            !matches!(f["data"]["command_id"].as_str(), Some("rename-b" | "next")),
            "{f}"
        );
        if f["data"]["command_id"] == "busy-rename" {
            assert_eq!(f["data"]["outcome"], "rejected");
            return true;
        }
        false
    });
    work.touch("finish-rename");
    let (mut receipts, mut title_events) = (Vec::new(), Vec::new());
    until(&core, |f| {
        if f["kind"] == "command_result"
            && let Some(id @ ("rename-a" | "rename-b" | "next")) = f["data"]["command_id"].as_str()
        {
            assert_eq!(f["data"]["outcome"], "accepted");
            receipts.push(id.to_owned());
        }
        if f["kind"] == "title" {
            title_events.push(f["data"]["title"].clone());
        }
        f["kind"] == "turn_finished"
    });
    assert_eq!(receipts, ["rename-b", "next"]);
    assert_eq!(title_events, [json!("Second title")]);
    work.close_after_output(&mut core, false);
    finish_with(core, None, |frame| {
        assert_ne!(frame["kind"], "title");
        assert!(!matches!(
            frame["data"]["command_id"].as_str(),
            Some("rename-a" | "rename-b" | "next")
        ));
    });
    assert!(work.records().iter().any(|r| r["completed"] == true));
}

#[test]
fn claude_settles_a_local_rename_refusal_after_a_stale_receipt() {
    let work = Workspace::new();
    let mut steps = initialize_rename();
    steps.extend([
        captured_user("hello", "default", "first_prompt"),
        init("default"),
        result(),
    ]);
    let stale = title_frame("result_renamed", "First title", "rename-receipt-a");
    steps.extend([
        user("/rename First title", ID),
        title_frame("session_title_changed", "First title", "rename-notice-a"),
        stale.clone(),
        captured_user("/rename Taken title", ID, "rename_prompt"),
        stale,
        send(
            json!({"type":"result","subtype":"error_during_execution","is_error":true,
            "uuid":"other-prompt-terminal","session_id":ID,"duration_api_ms":3,"num_turns":1,
            "user_message_uuid":{"$var":"first_prompt"}}),
        ),
        send(
            json!({"type":"result","subtype":"error_during_execution","is_error":true,
            "uuid":"uncorrelated-terminal","session_id":ID,"duration_api_ms":0,"num_turns":0}),
        ),
        tool(&json!({"file_path":"notes.txt"})),
        deny(TOOL),
        json!({"touch":"stale-observed"}),
        json!({"wait_for_file":"refuse-current"}),
        send(
            json!({"type":"result","subtype":"error_during_execution","is_error":true,
            "uuid":"current-rename-refusal","session_id":ID,"duration_api_ms":0,"num_turns":0,
            "errors":["The name is already in use"],
            "user_message_uuids":[{"$var":"rename_prompt"}]}),
        ),
        user("after refusal", ID),
        result(),
    ]);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    finish_first_turn(&mut core);
    rename(&mut core, "rename-a", "First title");
    confirmed_title(&core, "rename-a", "First title");
    rename(&mut core, "rename-b", "Taken title");
    work.wait("stale-observed");
    prompt(&mut core, "after refusal", "next");
    rename(&mut core, "busy-rename", "Third title");
    until(&core, |frame| {
        assert!(!matches!(
            frame["data"]["command_id"].as_str(),
            Some("rename-b" | "next")
        ));
        if frame["data"]["command_id"] == "busy-rename" {
            assert_eq!(frame["data"]["outcome"], "rejected");
            return true;
        }
        false
    });
    work.touch("refuse-current");
    let mut receipts = Vec::new();
    let mut observe = |frame: &Value| {
        assert_ne!(frame["kind"], "title");
        if frame["kind"] == "command_result" {
            match frame["data"]["command_id"].as_str() {
                Some("rename-b") => {
                    assert_eq!(frame["data"]["outcome"], "rejected");
                    assert_eq!(frame["data"]["error"]["code"], "provider_error");
                    receipts.push("rename-b");
                }
                Some("next") => {
                    assert_eq!(frame["data"]["outcome"], "accepted");
                    receipts.push("next");
                }
                _ => {}
            }
        }
    };
    let end = until(&core, |frame| {
        observe(frame);
        frame["kind"] == "turn_finished"
    });
    assert_eq!(end["data"]["outcome"], "completed");
    work.close_after_output(&mut core, false);
    finish_with(core, None, observe);
    assert_eq!(receipts, ["rename-b", "next"]);
    assert!(work.records().iter().any(|r| r["completed"] == true));
}

#[test]
fn claude_ignores_an_idle_title_notice_replayed_during_rename() {
    let work = Workspace::new();
    let mut steps = initialize_rename();
    first_turn(&mut steps);
    let stale = title_frame("session_title_changed", "Idle title", "idle-title-notice");
    steps.extend([
        stale.clone(),
        tool(&json!({"file_path":"notes.txt"})),
        deny(TOOL),
        json!({"touch":"idle-observed"}),
        user("/rename Current title", ID),
        title_frame(
            "session_title_changed",
            "Current title",
            "current-title-notice",
        ),
        stale,
        title_frame("result_renamed", "Current title", "current-title-receipt"),
    ]);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    finish_first_turn(&mut core);
    work.wait("idle-observed");
    rename(&mut core, "rename", "Current title");
    confirmed_title(&core, "rename", "Current title");
    work.close_after_output(&mut core, false);
    finish_with(core, None, |frame| {
        assert_ne!(frame["kind"], "title");
        assert_ne!(frame["data"]["command_id"], "rename");
    });
}

#[test]
fn claude_finishes_a_fresh_turn_after_a_forced_legacy_filter_collision() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.test_env(hooks::SATURATE_ID_FILTER, "1");
    let mut steps = initialize_rename();
    steps.extend([user("hello", "default"), init("default")]);
    for index in 0..=256 {
        steps.push(title_frame(
            "session_title_changed",
            "Unsolicited title",
            &format!("old-notice-{index}"),
        ));
    }
    let mut terminal = result();
    terminal["send"]["uuid"] = json!("fresh-turn-terminal");
    steps.push(terminal);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    finish_first_turn(&mut core);
    work.close_after_output(&mut core, false);
    finish(core, None, "title");
}

fn tool_body(work: &Workspace, body: Vec<Value>) -> (Core, Vec<Value>) {
    let mut steps = initialize(Some("default"));
    steps.extend([user("hello", "default"), init("default")]);
    steps.extend(body);
    steps.push(result());
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "hello", "start");
    let mut frames = Vec::new();
    until(&core, |frame| {
        if matches!(
            frame["kind"].as_str(),
            Some("answer_snapshot" | "tool_call" | "plan")
        ) {
            frames.push(frame.clone());
        }
        frame["kind"] == "turn_finished"
    });
    (core, frames)
}

fn tool_status<'a>(frames: &'a [Value], id: &str, status: &str) -> &'a Value {
    &frames
        .iter()
        .find(|f| f["data"]["call_id"] == id && f["data"]["status"] == status)
        .unwrap()["data"]
}

#[test]
fn claude_marks_aborted_snapshots_and_preserves_or_marks_tool_content() {
    let work = Workspace::new();
    let mut aborted = assistant(json!([{"type":"text","text":"partial"}]));
    aborted["send"]["aborted"] = json!(true);
    let read = |id, content: Value| {
        let mut step = tool_result(id, "", false, json!({}));
        step["send"]["message"]["content"][0]["content"] = content;
        step
    };
    let (mut core, frames) = tool_body(
        &work,
        vec![
            aborted,
            assistant(json!([{"type":"text","text":"complete"}])),
            assistant(json!([
                call("bash", "Bash", json!({})),
                call("mixed", "Read", json!({})),
                call("image", "Read", json!({})),
                call("image-meta", "Read", json!({}))
            ])),
            tool_result(
                "bash",
                "preview",
                false,
                json!({"stdout":"command output","stderr":"tool notice"}),
            ),
            read(
                "mixed",
                json!([{"type":"text","text":"text fragment"},{"type":"image","source":{}}]),
            ),
            read("image", json!([{"type":"image","source":{}}])),
            tool_result("image-meta", "", false, json!({"type":"image"})),
        ],
    );
    let answers = frames
        .iter()
        .filter(|f| f["kind"] == "answer_snapshot")
        .map(|f| f["data"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        answers,
        [
            json!({"text":"partial","truncated":true}),
            json!({"text":"complete","truncated":false}),
        ]
    );
    assert_eq!(
        tool_status(&frames, "bash", "completed")["output"],
        "command output\ntool notice"
    );
    let mixed = tool_status(&frames, "mixed", "completed");
    assert_eq!(mixed["output"], "text fragment");
    assert_eq!(mixed["truncated"], true);
    let image = tool_status(&frames, "image", "completed");
    assert!(image.get("output").is_none());
    assert_eq!(image["truncated"], true);
    assert_eq!(
        tool_status(&frames, "image-meta", "completed")["truncated"],
        true
    );
    work.close_after_output(&mut core, false);
    finish(core, None, "tool_call");
}

#[test]
fn claude_limits_active_tool_correlations_without_losing_sequential_results() {
    let work = Workspace::new();
    let mut body = Vec::new();
    for index in 0..129 {
        let id = format!("call-{index}");
        body.extend([
            assistant(json!([call(&id, "Read", json!({}))])),
            tool_result(&id, "read result", false, json!({})),
        ]);
    }
    body.extend([
        assistant(json!([call("call-0", "Write", json!({}))])),
        tool_result(
            "call-0",
            "replay",
            false,
            json!({"filePath":"unrelated.txt","type":"create"}),
        ),
    ]);
    let (mut core, frames) = tool_body(&work, body);
    let results = frames
        .iter()
        .filter(|frame| frame["data"]["status"] == "completed")
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 129);
    for (index, frame) in results.into_iter().enumerate() {
        assert_eq!(frame["data"]["call_id"], format!("call-{index}"));
        assert_eq!(frame["data"]["tool"], "Read");
        assert_eq!(frame["data"]["output"], "read result");
    }
    work.close_after_output(&mut core, false);
    finish(core, None, "tool_call");
}

#[test]
fn claude_starts_fresh_calls_after_a_forced_legacy_filter_collision() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.test_env(hooks::SATURATE_ID_FILTER, "1");
    let mut steps = initialize(Some("default"));
    steps.extend([user("hello", "default"), init("default")]);
    for index in 0..=256 {
        let id = format!("previous-{index}");
        steps.extend([
            assistant(json!([call(&id, "Read", json!({}))])),
            tool_result(&id, "first", false, json!({})),
        ]);
    }
    steps.extend([result(), user("next turn", ID)]);
    for id in ["fresh-read", "previous-0", "fresh-read"] {
        let mut start = assistant(json!([call(id, "Read", json!({}))]));
        start["send"]["uuid"] = json!(format!("second-start-{id}"));
        let mut complete = tool_result(id, "second", false, json!({}));
        complete["send"]["uuid"] = json!(format!("second-result-{id}"));
        steps.extend([start, complete]);
    }
    steps.push(result());
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    finish_first_turn(&mut core);
    prompt(&mut core, "next turn", "second");
    let mut calls = Vec::new();
    let end = until(&core, |frame| {
        if frame["kind"] == "tool_call" {
            calls.push((
                frame["data"]["call_id"].clone(),
                frame["data"]["status"].clone(),
            ));
        }
        frame["kind"] == "turn_finished"
    });
    assert_eq!(end["data"]["outcome"], "completed");
    assert_eq!(
        calls,
        [
            (json!("fresh-read"), json!("started")),
            (json!("fresh-read"), json!("completed")),
            (json!("previous-0"), json!("started")),
            (json!("previous-0"), json!("completed")),
        ]
    );
    work.close_after_output(&mut core, false);
    finish(core, None, "tool_call");
}

#[test]
fn claude_attributes_edit_results_to_their_own_prompt_and_frame() {
    let work = Workspace::new();
    let mut steps = initialize(Some("default"));
    let edit = |path, uuid| {
        let mut step = assistant(json!([call(
            "reused-edit",
            "Edit",
            json!({"file_path":path})
        )]));
        step["send"]["uuid"] = json!(uuid);
        step
    };
    let edited = |path, uuid| {
        let mut step = tool_result(
            "reused-edit",
            path,
            false,
            json!({
                "filePath":path, "structuredPatch":[
                    {"oldStart":1,"oldLines":1,"newStart":1,"newLines":1,"lines":["-old","+new"]}
                ]
            }),
        );
        step["send"]["uuid"] = json!(uuid);
        step
    };
    let previous = edited("previous.txt", "previous-edit-result");
    let mut wrong_prompt = edited("previous.txt", "another-frame-from-first-prompt");
    wrong_prompt["send"]["user_message_uuid"] = json!({"$var":"first_prompt"});
    steps.extend([
        captured_user("hello", "default", "first_prompt"),
        init("default"),
        edit("previous.txt", "previous-edit-start"),
        previous.clone(),
        result(),
        user("second edit", ID),
        edit("current.txt", "current-edit-start"),
        previous,
        wrong_prompt,
        edited("current.txt", "current-edit-result"),
        result(),
    ]);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    finish_first_turn(&mut core);
    prompt(&mut core, "second edit", "second");
    let mut finished = Vec::new();
    until(&core, |frame| {
        if frame["kind"] == "tool_call" && frame["data"]["status"] == "completed" {
            finished.push(frame["data"]["input"]["changes"][0]["path"].clone());
        }
        frame["kind"] == "turn_finished"
    });
    assert_eq!(finished, [json!("current.txt")]);
    work.close_after_output(&mut core, false);
    finish(core, None, "tool_call");
}

#[test]
fn claude_correlates_the_next_call_after_the_retired_history_fills() {
    const RETIRED: usize = 4096;
    const BATCH: usize = 64;
    let work = Workspace::new();
    let mut steps = initialize(Some("default"));
    steps.extend([user("hello", "default"), init("default")]);
    for index in 0..RETIRED {
        let id = format!("retired-{index}");
        steps.extend([
            assistant(json!([call(&id, "Read", json!({}))])),
            tool_result(&id, "retired output", false, json!({})),
        ]);
        if (index + 1) % BATCH == 0 {
            steps.push(json!({"wait_for_file":format!("batch-{}", index + 1)}));
        }
    }
    steps.extend([
        assistant(json!([call("fresh", "Read", json!({}))])),
        assistant(json!([call("retired-0", "Read", json!({}))])),
        tool_result("retired-0", "retired output", false, json!({})),
        tool_result("fresh", "fresh output", false, json!({})),
        result(),
    ]);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "hello", "send");
    let mut count = 0;
    let mut fresh_started = false;
    let end = until(&core, |frame| {
        if count >= RETIRED && frame["kind"] == "tool_call" {
            assert_eq!(frame["data"]["call_id"], "fresh");
            if frame["data"]["status"] == "started" {
                assert!(!fresh_started);
                assert_ne!(frame["data"]["truncated"], true);
                fresh_started = true;
            }
        }
        if frame["kind"] == "tool_call" && frame["data"]["status"] == "completed" {
            if count < RETIRED {
                assert_eq!(frame["data"]["call_id"], format!("retired-{count}"));
                count += 1;
                if count % BATCH == 0 {
                    work.touch(&format!("batch-{count}"));
                }
            } else {
                assert_eq!(frame["data"]["call_id"], "fresh");
                assert_eq!(frame["data"]["output"], "fresh output");
                count += 1;
            }
        }
        frame["kind"] == "turn_finished"
    });
    assert_eq!(end["data"]["outcome"], "completed");
    assert!(fresh_started);
    assert_eq!(count, RETIRED + 1);
    work.close_after_output(&mut core, false);
    finish(core, None, "tool_call");
}

#[test]
fn claude_tool_inputs_use_the_wire_budget_and_hunks_require_physical_lines() {
    let work = Workspace::new();
    let input = "x".repeat(300 * 1024);
    let escaped = "\u{1}".repeat(180_000);
    let path = "p".repeat(230 * 1024);
    let with_path = json!({"file_path":path,"content":"x".repeat(600 * 1024)});
    let mut body = vec![assistant(json!([
        call("under", "Write", json!({"content":input})),
        call("over", "Write", json!({"content":escaped})),
        call("with-path", "Write", with_path.clone()),
    ]))];
    let eof = r"\ No newline at end of file";
    let hunk = |old, new, lines: Value| json!({"oldStart":1,"oldLines":old,"newStart":1,"newLines":new,"lines":lines});
    for (id, hunks) in [
        (
            "embedded",
            json!([hunk(1, 1, json!(["-old\n+forged", "+new"]))]),
        ),
        (
            "marker",
            json!([hunk(1, 1, json!(["-old", "\\ forged", "+new"]))]),
        ),
        (
            "old-after-eof",
            json!([hunk(2, 1, json!(["-old", eof, "-another", "+new"]))]),
        ),
        (
            "new-after-eof",
            json!([hunk(1, 2, json!(["-old", "+new", eof, "+another"]))]),
        ),
        (
            "context-after-eof",
            json!([hunk(2, 2, json!([" unchanged", eof, "-old", "+new"]))]),
        ),
        (
            "hunk-after-eof",
            json!([
                hunk(1, 1, json!(["-old", eof, "+new"])),
                {"oldStart":3,"oldLines":1,"newStart":3,"newLines":1,"lines":["-following","+following replacement"]},
            ]),
        ),
        (
            "valid",
            json!([hunk(1, 2, json!(["-old", eof, "+new", "+more", eof]))]),
        ),
    ] {
        body.extend([
            assistant(json!([call(id, "Edit", json!({}))])),
            tool_result(
                id,
                "edited",
                false,
                json!({"filePath":"notes.txt","structuredPatch":hunks}),
            ),
        ]);
    }
    let (mut core, frames) = tool_body(&work, body);
    assert!(tool_status(&frames, "under", "started")["input"]["content"] == input);
    let over = tool_status(&frames, "over", "started");
    assert!(over.get("input").is_none());
    assert_eq!(over["truncated"], true);
    let with_path_event = tool_status(&frames, "with-path", "started");
    assert!(with_path_event["input"] == with_path);
    assert!(with_path_event["paths"] == json!([path]));
    assert_ne!(with_path_event["truncated"], true);
    for id in [
        "embedded",
        "marker",
        "old-after-eof",
        "new-after-eof",
        "context-after-eof",
        "hunk-after-eof",
    ] {
        let data = tool_status(&frames, id, "completed");
        assert_eq!(data["truncated"], true);
        assert_eq!(data["input"]["changes"][0]["diff"], "");
    }
    let valid = tool_status(&frames, "valid", "completed");
    assert_ne!(valid["truncated"], true);
    assert_eq!(
        valid["input"]["changes"][0]["diff"],
        "@@ -1,1 +1,2 @@\n-old\n\\ No newline at end of file\n+new\n+more\n\\ No newline at end of file\n"
    );
    work.close_after_output(&mut core, false);
    finish(core, None, "tool_call");
}

#[test]
fn claude_task_plans_report_partial_and_unconfirmed_entries() {
    let work = Workspace::new();
    let task = json!({"id":"1","subject":"Known task","status":"pending"});
    let other = json!({"id":"2","subject":"Other task","status":"pending"});
    let mut steps = initialize(Some("default"));
    steps.extend([
        user("hello", ID),
        init("default"),
        assistant(json!([
            call("get", "TaskGet", json!({})),
            call("list", "TaskList", json!({})),
            call("rename", "TaskUpdate", json!({})),
            call("todos", "TodoWrite", json!({}))
        ])),
        tool_result("get", "found", false, json!({"task":task})),
        tool_result("list", "listed", false, json!({"tasks":[task, other]})),
        tool_result(
            "rename",
            "renamed",
            false,
            json!({"success":true,"taskId":"1",
            "updatedFields":["subject","status"],"statusChange":{"to":"completed"}}),
        ),
        tool_result(
            "todos",
            "updated",
            false,
            json!({"newTodos":[{"content":"Inspect","status":"completed"},
            {"content":"unrecognized","status":"unknown"}]}),
        ),
        result(),
    ]);
    let mut script = work.script(steps, "manual", true);
    script["agents"] = json!({"result":[]});
    let mut core = work.open(
        &script,
        json!({"resume_session_id":ID,"model":"claude-haiku-5-5"}),
    );
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "hello", "start");
    let mut plans = Vec::new();
    until(&core, |frame| {
        if frame["kind"] == "plan" {
            plans.push(frame["data"].clone());
        }
        frame["kind"] == "turn_finished"
    });
    let known = json!({"text":"Known task","status":"pending"});
    let other = json!({"text":"Other task","status":"pending"});
    assert_eq!(
        plans,
        [
            json!({"entries":[known],"truncated":true}),
            json!({"entries":[known,other],"truncated":false}),
            json!({"entries":[other],"truncated":true}),
            json!({"entries":[{"text":"Inspect","status":"completed"}],"truncated":true}),
        ]
    );
    work.close_after_output(&mut core, true);
    finish(core, None, "plan");
}
