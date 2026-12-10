use super::*;

fn rename(core: &mut Core, command: &str, title: &str) {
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

fn title_frame(subtype: &str, title: &str, id: &str) -> Value {
    let mut frame = json!({"$template":format!("claude.{subtype}"),"title":title,"uuid":id});
    if subtype == "result_renamed" {
        frame["result"] = json!(format!("Session renamed to: {title}"));
    }
    send(frame)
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
    let (mut first_title, mut first_receipt) = (false, false);
    until(&core, |frame| {
        if frame["kind"] == "title" {
            assert!(!first_title);
            assert_eq!(frame["data"]["title"], "First title");
            first_title = true;
        }
        if frame["data"]["command_id"] == "rename-a" {
            assert!(!first_receipt);
            assert_eq!(frame["data"]["outcome"], "accepted");
            first_receipt = true;
        }
        first_title && first_receipt
    });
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
fn claude_tool_inputs_use_the_wire_budget_and_hunks_require_physical_lines() {
    let work = Workspace::new();
    let input = "x".repeat(300 * 1024);
    let escaped = "\u{1}".repeat(180_000);
    let mut body = vec![assistant(json!([
        call("under", "Write", json!({"content":input})),
        call("over", "Write", json!({"content":escaped}))
    ]))];
    for (id, lines) in [
        ("embedded", json!(["-old\n+forged", "+new"])),
        ("marker", json!(["-old", "\\ forged", "+new"])),
        (
            "valid",
            json!([
                "-old",
                "\\ No newline at end of file",
                "+new",
                "\\ No newline at end of file"
            ]),
        ),
    ] {
        body.extend([
            assistant(json!([call(id, "Edit", json!({}))])),
            tool_result(
                id,
                "edited",
                false,
                json!({"filePath":"notes.txt","structuredPatch":[
                    {"oldStart":1,"oldLines":1,"newStart":1,"newLines":1,"lines":lines}
                ]}),
            ),
        ]);
    }
    let (mut core, frames) = tool_body(&work, body);
    assert!(tool_status(&frames, "under", "started")["input"]["content"] == input);
    let over = tool_status(&frames, "over", "started");
    assert!(over.get("input").is_none());
    assert_eq!(over["truncated"], true);
    for id in ["embedded", "marker"] {
        let data = tool_status(&frames, id, "completed");
        assert_eq!(data["truncated"], true);
        assert_eq!(data["input"]["changes"][0]["diff"], "");
    }
    let valid = tool_status(&frames, "valid", "completed");
    assert_ne!(valid["truncated"], true);
    assert_eq!(
        valid["input"]["changes"][0]["diff"],
        "@@ -1,1 +1,1 @@\n-old\n\\ No newline at end of file\n+new\n\\ No newline at end of file\n"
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
