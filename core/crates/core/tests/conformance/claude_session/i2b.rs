use super::*;

#[path = "i2b/modes.rs"]
mod modes;
#[path = "i2b/review.rs"]
mod review;

const TEXT: usize = 256 * 1024;

fn initialize_rename() -> Vec<Value> {
    initialize_rename_in("default")
}

fn initialize_rename_in(mode: &str) -> Vec<Value> {
    let mut steps = initialize(Some(mode));
    steps.last_mut().unwrap()["send"]["response"]["response"]["commands"] =
        json!([{"name":"rename","builtin":true,"description":"Rename","argumentHint":"title"}]);
    steps
}

fn template(name: &str) -> Value {
    send(json!({"$template":format!("claude.{name}")}))
}

fn call(id: &str, name: &str, input: Value) -> Value {
    json!({"type":"tool_use","id":id,"name":name,"input":input})
}

fn assistant(blocks: Value) -> Value {
    send(json!({"$template":"claude.assistant","message":{"content":blocks}}))
}

fn block(id: &str, content: &str, failed: bool) -> Value {
    json!({"type":"tool_result","tool_use_id":id,"content":content,"is_error":failed})
}

fn tool_result(id: &str, content: &str, failed: bool, structured: Value) -> Value {
    send(
        json!({"$template":"claude.tool_result", "tool_use_result":structured,
        "message":{"content":[block(id, content, failed)]}}),
    )
}

#[test]
fn claude_events_preserve_snapshots_tool_results_and_typed_changes() {
    let work = Workspace::new();
    let prefix = format!("{}a", "é".repeat(TEXT / 2 - 1));
    let large = format!("{prefix}é beyond the cap");
    let mut steps = initialize(Some("default"));
    let patch =
        json!([{"oldStart":1,"oldLines":1,"newStart":1,"newLines":1,"lines":["-old","+new"]}]);
    steps.extend([
        user("hello", "default"),
        init("default"),
        template("stream_event"),
        assistant(json!([{"type":"text","text":large},{"type":"text","text":"late suffix"}])),
        assistant(json!([{"type":"text","text":"Another message."}])),
        assistant(json!([
            call("read", "Read", json!({"file_path":"notes.txt"})),
            call("edit", "Edit", json!({"file_path":"notes.txt"})),
            call("write", "Write", json!({"file_path":"new.txt"})),
            call("bash", "Bash", json!({"command":"synthetic"})),
            call("fail", "Bash", json!({"command":"synthetic failure"})),
            call("agent", "Agent", json!({})),
            call("group-a", "Edit", json!({})),
            call("group-b", "Write", json!({})),
        ])),
        tool_result("read", "1: old", false, json!({"type":"text","file":{"filePath":"notes.txt"}})),
        tool_result("edit", "Changed", false, json!({"filePath":"notes.txt","structuredPatch":patch})),
        tool_result("write", "Created", false, json!({"filePath":"new.txt","type":"create","content":"new","structuredPatch":[]})),
        tool_result("bash", "short preview", false, json!({"stdout":"\u{1}".repeat(TEXT),"stderr":"","interrupted":false})),
        tool_result("fail", "Failed output", true, json!("Failed output")),
        tool_result("agent", "Agent output", false, json!({"agentId":"worker","status":"completed"})),
        send(json!({"$template":"claude.tool_result","tool_use_result":{"filePath":"unattributed.txt","type":"create","structuredPatch":patch},
            "message":{"content":[block("group-a","Edit result",false),block("group-b","Write result",false)]}})),
        template("result"),
    ]);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "hello", "send");
    let (mut deltas, mut answers, mut tools, mut usage) = (0, Vec::new(), Vec::new(), None);
    until(&core, |frame| {
        let data = &frame["data"];
        match frame["kind"].as_str() {
            Some("answer_delta") => deltas += 1,
            Some("answer_snapshot") => answers.push(data.clone()),
            Some("tool_call") if data["status"] != "started" => tools.push(data.clone()),
            Some("usage") => usage = Some(data.clone()),
            _ => {}
        }
        frame["kind"] == "turn_finished"
    });
    work.close_after_output(&mut core, false);
    finish(core, None, "answer_snapshot");
    assert_eq!(deltas, 1);
    assert_eq!(answers.len(), 2);
    assert!(answers[0]["text"] == prefix);
    assert_eq!(answers[0]["truncated"], true);
    assert_eq!(answers[1]["text"], "Another message.");
    let tool = |id| tools.iter().find(|data| data["call_id"] == id).unwrap();
    assert_eq!(tool("read")["output"], "1: old");
    assert_eq!(
        tool("edit")["input"]["changes"],
        json!([
            {"path":"notes.txt","kind":"update","diff":"@@ -1,1 +1,1 @@\n-old\n+new\n"}
        ])
    );
    assert_eq!(
        tool("write")["input"]["changes"],
        json!([{"path":"new.txt","kind":"add","diff":""}])
    );
    assert_eq!(tool("write")["truncated"], true);
    assert!(tool("bash")["output"] == "\u{1}".repeat((1024 * 1024 - 2) / 6));
    assert_eq!(tool("bash")["truncated"], true);
    assert!(tool("bash").get("exit_code").is_none());
    assert_eq!(tool("fail")["status"], "failed");
    assert_eq!(tool("fail")["output"], "Failed output");
    assert_eq!(tool("agent")["category"], "task");
    for id in ["group-a", "group-b"] {
        assert!(tool(id).get("input").is_none());
        assert_eq!(tool(id)["truncated"], true);
    }
    assert_eq!(
        usage.unwrap(),
        json!({"usage":{"input_tokens":1,"output_tokens":1}})
    );
}

#[test]
fn claude_reports_plans_from_correlated_todo_and_task_results() {
    let work = Workspace::new();
    let mut steps = initialize(Some("default"));
    steps.extend([
        user("hello", "default"),
        init("default"),
        assistant(json!([
            call("todos", "TodoWrite", json!({})),
            call("create", "TaskCreate", json!({})),
            call("update", "TaskUpdate", json!({}))
        ])),
        tool_result(
            "todos",
            "Updated",
            false,
            json!({"newTodos":[{"content":"Inspect","status":"in_progress"}]}),
        ),
        tool_result(
            "create",
            "Created",
            false,
            json!({"task":{"id":"1","subject":"Check notes"}}),
        ),
        tool_result(
            "update",
            "Updated",
            false,
            json!({"success":true,"taskId":"1","statusChange":{"to":"completed"}}),
        ),
        result(),
    ]);
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "hello", "send");
    let mut plans = Vec::new();
    until(&core, |frame| {
        if frame["kind"] == "plan" {
            plans.push(frame["data"]["entries"].clone());
        }
        frame["kind"] == "turn_finished"
    });
    work.close_after_output(&mut core, false);
    finish(core, None, "plan");
    assert_eq!(
        plans,
        [
            json!([{"text":"Inspect","status":"in_progress"}]),
            json!([{"text":"Check notes","status":"pending"}]),
            json!([{"text":"Check notes","status":"completed"}]),
        ]
    );
}

#[test]
fn claude_title_confirmation_survives_a_saturated_writer() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.test_env(hooks::WRITER_GATE, work.root.path.display().to_string());
    let mut steps = initialize_rename();
    steps.extend([
        user("hello", "default"),
        init("default"),
        json!({"wait_for_file":"writer-paused"}),
    ]);
    let capacity = super::super::common::runner_constants()["session_queue_frames"]
        .as_u64()
        .unwrap();
    steps.extend((0..=capacity).map(|_| template("stream_event")));
    steps.extend([
        result(),
        tool(&json!({"file_path":"notes.txt"})),
        deny(TOOL),
        json!({"touch":"idle"}),
        user("/rename Confirmed title", ID),
        send(json!({"$template":"claude.session_title_changed","title":"Confirmed title"})),
        init("default"),
        send(json!({"$template":"claude.assistant","message":{"model":"<synthetic>"}})),
        send(json!({"$template":"claude.result_renamed","result":"Session renamed to: Confirmed title"})),
        tool(&json!({"file_path":"notes.txt"})),
        deny(TOOL),
        json!({"touch":"rename-output-sent"}),
        json!({"expect_eof":true}),
    ]);
    let mut script = work.script(steps, "manual", false);
    let args = script["session"]["expect_argv"]["equals"]
        .as_array_mut()
        .unwrap();
    let name_at = args.len() - 2;
    args.splice(name_at..name_at, [json!("--name"), json!("Opened title")]);
    let mut core = work.open(&script, json!({"title":"Opened title"}));
    let report = session(&core, "awaiting_attestation", "ask");
    assert_eq!(report["data"]["title"], "Opened title");
    assert_eq!(report["data"]["title_source"], "set");
    core.send(&json!({"type":"set_title","command_id":"early","title":"Too early"}));
    assert_eq!(
        status(&core, "early", false)["error"]["code"],
        "unsupported_operation"
    );
    prompt(&mut core, "hello", "send");
    work.wait("idle");
    core.send(&json!({"type":"set_title","command_id":"rename","title":"Confirmed title"}));
    // EOF proves the driver settled the published receipt with the writer still parked.
    work.wait("rename-output-sent");
    close(&mut core);
    work.wait_for_output(false);
    work.touch("resume");
    let mut receipts = Vec::new();
    let event = until(&core, |frame| {
        assert_ne!(frame["kind"], "answer_snapshot");
        if let Some(id @ ("rename" | "close")) = frame["data"]["command_id"].as_str() {
            assert_eq!(frame["data"]["outcome"], "accepted");
            receipts.push(id.to_owned());
        }
        frame["kind"] == "title"
    });
    receipts.sort_unstable();
    assert_eq!(receipts, ["close", "rename"]);
    assert_eq!(
        event["data"],
        json!({"title":"Confirmed title","title_source":"set"})
    );
    finish(core, None, "title");
    assert!(work.records().iter().any(|r| r["completed"] == true));
}

#[test]
fn claude_withdrawn_plan_acceptance_never_reopens() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.gate("claude-approval-write");
    let mut steps = initialize(Some("plan"));
    steps.extend([
        user("plan notes", "default"),
        init("plan"),
        exit_plan(),
        json!({"wait_for_file":"withdraw"}),
        send(json!({"$template":"claude.control_cancel_request","request_id":"exit-plan"})),
        result(),
    ]);
    let mut core = work.open(
        &work.script(steps, "plan", false),
        json!({"approval_mode":"plan"}),
    );
    session(&core, "awaiting_attestation", "plan");
    prompt(&mut core, "plan notes", "plan");
    let request = approval(&core);
    plan_reply(&mut core, &request, "accept", "accept_edits");
    work.wait("exited");
    work.touch("withdraw");
    assert_eq!(
        status(&core, "accept", false)["error"]["reason"],
        "request_not_pending"
    );
    work.touch("resume");
    let ended = until(&core, |frame| frame["kind"] == "turn_finished");
    assert_eq!(ended["data"]["outcome"], "completed");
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

#[test]
fn claude_handoff_matches_across_workspaces_and_bounds_the_advisory_listing() {
    let peer = json!({"sessionId":ID,"pid":123,"cwd":"unrelated-workspace","kind":"interactive","startedAt":1,"name":SECRET});
    for (agents, busy, unavailable) in [
        (json!({"result":[peer]}), true, false),
        (json!({"result":[]}), false, false),
        (json!({"result":[{}]}), false, true),
        (json!({"result":[{"sessionId":ID,"pid":123}]}), true, false),
        (
            json!({"result":[{"kind":"background","cwd":"elsewhere","startedAt":1,"state":"blocked"}]}),
            false,
            false,
        ),
        (json!({"raw":format!("invalid {SECRET}")}), false, true),
        (json!({"raw":" ".repeat(TEXT + 1)}), false, true),
        (
            json!({"before":[{"touch":"agents-started"},{"wait_for_file":"never-release"}]}),
            false,
            true,
        ),
    ] {
        let work = Workspace::new();
        let mut script = work.script(initialize(Some("default")), "manual", true);
        script["agents"] = agents;
        script["agents"]["expect_argv"] = json!({"equals":["agents","--json"]});
        let mut core = work.open(
            &script,
            json!({"resume_session_id":ID,"model":"claude-haiku-5-5"}),
        );
        if busy {
            finish(core, Some("session_busy"), "session");
            assert!(work.records().iter().all(|r| r["kind"] != "session"));
        } else {
            let mut notices = 0;
            let report = until(&core, |frame| {
                assert!(!frame.to_string().contains(SECRET));
                if frame["data"]["reason"] == "claim_check_unavailable" {
                    notices += 1;
                }
                frame["kind"] == "session"
            });
            assert_eq!(notices, usize::from(unavailable));
            assert_eq!(report["data"]["title_source"], "unknown");
            assert_eq!(report["data"]["native_session_id"], ID);
            work.close_after_output(&mut core, true);
            finish(core, None, "notice");
        }
        assert!(
            work.records()
                .iter()
                .any(|r| r["kind"] == "agents"
                    && r["env"]["CLAUDE_CONFIG_DIR"] == json!(work.config))
        );
    }
}

fn exit_plan() -> Value {
    send(
        json!({"$template":"claude.can_use_tool","request_id":"exit-plan","request":{
            "tool_use_id":"plan-tool","tool_name":"ExitPlanMode","auto_mode_offered":true,
            "input":{"plan":"Edit the notes","planFilePath":"plan.md"}
        }}),
    )
}

fn plan_reply(core: &mut Core, request: &Value, command: &str, mode: &str) {
    core.send(
        &json!({"type":"approval_reply","command_id":command,"request_id":request["request_id"],
        "decision":"accept","next_mode":mode}),
    );
}

#[test]
fn claude_plan_exit_denies_late_edits_and_reopens_only_in_the_selected_mode() {
    if hooks_ignored() {
        return;
    }
    for (mode, native, attested) in [
        ("accept_edits", "acceptEdits", true),
        ("ask", "manual", false),
    ] {
        let mut work = Workspace::new();
        work.gate("plan-accept-receipt");
        work.test_env(hooks::PERMISSION_MODE_CANDIDATE, modes::CANDIDATES);
        let input = json!({"file_path":"notes.txt","content":"new"});
        let mut first = initialize(Some("plan"));
        first.extend([
            user("plan notes","default"), exit_plan(), init("plan"),
            response("exit-plan", json!({"behavior":"deny","interrupt":true,
                "message":format!("The user approved the plan. This turn ends; work continues in a new turn in {mode}.")})),
            tool(&input), deny(TOOL), json!({"touch":"late-edit-denied"}),
            json!({"wait_for_file":"resume"}), template("result_interrupted"),
        ]);
        let mut core = work.open(
            &work.script(first, "plan", false),
            json!({"approval_mode":"plan"}),
        );
        session(&core, "awaiting_attestation", "plan");
        prompt(&mut core, "plan notes", "plan");
        let request = approval(&core);
        assert_eq!(request["kind"], "plan_exit");
        assert_eq!(request["decisions"], json!(["accept", "deny"]));
        assert_eq!(
            request["action"],
            json!({"plan":"Edit the notes","next_modes":["ask","accept_edits"]})
        );
        for invalid in ["plan", "auto_review", "full_access"] {
            let command = format!("invalid-{invalid}");
            plan_reply(&mut core, &request, &command, invalid);
            assert_eq!(
                status(&core, &command, false)["error"]["reason"],
                "decision_not_offered"
            );
        }

        let mut reopened = initialize(Some(native));
        reopened.insert(1, init(native));
        reopened.extend([
            user("go ahead", ID),
            tool(&input),
            json!({"touch":"before-init"}),
            json!({"wait_for_file":"allow-init"}),
            init("acceptEdits"),
        ]);
        if attested {
            reopened.extend([
                response(TOOL, json!({"behavior":"allow","updatedInput":input})),
                result(),
            ]);
        } else {
            reopened.push(deny(TOOL));
            reopened.extend(interrupt(2));
            reopened.push(template("result_interrupted"));
        }
        write_scenario(
            &work.root.path.join("claude.scenario.json"),
            &work.script(reopened, native, true),
            "claude.observations.jsonl",
        );

        plan_reply(&mut core, &request, "accept", mode);
        work.wait("exited");
        work.wait("late-edit-denied");
        work.touch("resume");
        let mut receipts = 0;
        let ended = until(&core, |frame| {
            assert_ne!(frame["kind"], "approval_request");
            if frame["data"]["command_id"] == "accept" {
                assert_eq!(frame["data"]["outcome"], "accepted");
                receipts += 1;
            }
            frame["kind"] == "turn_finished"
        });
        assert_eq!(receipts, 1);
        assert_eq!(
            ended["data"],
            json!({"outcome":"plan_accepted","error":null,"next_mode":mode})
        );
        prompt(&mut core, "go ahead", "next");
        let report = session(&core, "awaiting_attestation", mode);
        assert_eq!(report["data"]["native_session_id"], ID);
        work.wait("before-init");
        assert!(work.records().iter().any(|r| r["completed"] == true));
        work.touch("allow-init");
        if attested {
            until(&core, |frame| {
                assert_ne!(frame["kind"], "approval_request");
                frame["kind"] == "session" && frame["data"]["state"] == "attested"
            });
            let pending = approval(&core);
            core.send(&json!({"type":"approval_reply","command_id":"allow","request_id":pending["request_id"],"decision":"allow"}));
            status(&core, "allow", true);
            until(&core, |frame| frame["kind"] == "turn_finished");
            work.close_after_output(&mut core, true);
            finish(core, None, "approval_request");
        } else {
            finish(core, Some("unsupported_setting"), "approval_request");
        }
        let records = work.records();
        assert_eq!(records.iter().filter(|r| r["completed"] == true).count(), 2);
    }
}
