use super::*;

#[path = "fidelity.rs"]
mod fidelity;

const TEXT: &str = "Inspect notes";
const COMMAND: &str = "item/commandExecution/requestApproval";
const FILE: &str = "item/fileChange/requestApproval";
const PERMISSIONS: &str = "item/permissions/requestApproval";
const QUESTION: &str = "item/tool/requestUserInput";

fn start_turn(work: &Workspace, body: Vec<Value>) -> Core {
    start_turn_with(work, feature_query(6, Some(false)), body)
}

fn start_turn_with(work: &Workspace, features: [Value; 2], body: Vec<Value>) -> Core {
    let mut steps = open_trusted(work, attested(work, false));
    steps.extend(features);
    steps.push(turn_start(7, TEXT));
    steps.extend(body);
    let mut core = work.start(true, &script(steps), json!({}));
    await_mode(&core, "ask");
    send(&mut core, "send", TEXT);
    result(&core, "send", None);
    core
}

fn approval_turn(work: &Workspace, request: Value, result: Value) -> Core {
    let id = request["send"]["id"].clone();
    start_turn(
        work,
        vec![start_response(), request, response(id, result), completed()],
    )
}

fn start_response() -> Value {
    json!({"send":{"$template":"codex.turn_response","id":7}})
}

fn completed() -> Value {
    json!({"send":{"$template":"codex.turn_completed"}})
}

fn note(method: &str, extra: Value) -> Value {
    let mut params = extra.as_object().unwrap().clone();
    params.entry("threadId").or_insert(json!(ID));
    params.entry("turnId").or_insert(json!(TURN_ID));
    json!({"send":{"method":method,"params":params}})
}

fn request(id: Value, method: &str, extra: Value) -> Value {
    let mut step = note(method, extra);
    step["send"]["id"] = id;
    let params = step["send"]["params"].as_object_mut().unwrap();
    if matches!(method, COMMAND | FILE | PERMISSIONS | QUESTION) {
        params.entry("itemId").or_insert(json!("item-1"));
    }
    if matches!(method, COMMAND | FILE | PERMISSIONS) {
        params
            .entry("startedAtMs")
            .or_insert(json!(1765300000000_u64));
    }
    if let Some(root) = std::env::var_os("AS_CODEX_TEST_SCHEMA_DIR") {
        let schema = match method {
            COMMAND => "CommandExecutionRequestApprovalParams",
            FILE => "FileChangeRequestApprovalParams",
            PERMISSIONS => "PermissionsRequestApprovalParams",
            QUESTION => "ToolRequestUserInputParams",
            "mcpServer/elicitation/request" => "McpServerElicitationRequestParams",
            "item/tool/call" => "DynamicToolCallParams",
            _ => return step,
        };
        let bytes = fs::read(PathBuf::from(root).join(format!("{schema}.json"))).unwrap();
        let schema = serde_json::from_slice(&bytes).unwrap();
        jsonschema::validator_for(&schema)
            .unwrap()
            .validate(&step["send"]["params"])
            .unwrap();
    }
    step
}

fn expect(frame: Value) -> Value {
    json!({"expect":frame,"exact":true})
}

fn expect_rename(id: u64, name: &str) -> Value {
    expect(json!({"id":id,"method":"thread/name/set","params":{"threadId":ID,"name":name}}))
}

fn name_update(thread: &str, name: Value) -> Value {
    json!({"send":{"method":"thread/name/updated","params":{"threadId":thread,"threadName":name}}})
}

fn response(id: Value, reply: Value) -> Value {
    expect(json!({"id":id,"result":reply}))
}

fn event(core: &Core, kind: &str) -> Value {
    read_until(core, |frame| frame["kind"] == kind)
}

fn reply(core: &mut Core, approval: &Value, id: &str, decision: &str, answers: Option<Value>) {
    let mut frame = json!({"type":"approval_reply","command_id":id,
        "request_id":approval["data"]["request_id"],"decision":decision});
    if let Some(answers) = answers {
        frame["answers"] = answers;
    }
    command(core, frame);
}

fn close(mut core: Core) {
    command(&mut core, json!({"type":"close","command_id":"close"}));
    result(&core, "close", None);
    finished(core, "closed", None, None);
}

fn verify_reply_and_close(core: Core) {
    result(&core, "decision", None);
    event(&core, "turn_finished");
    close(core);
}

fn hold_writer(work: &mut Workspace) {
    work.env.push((
        hooks::EXIT_GATE.into(),
        format!("codex-approval-write:{}", work.root.path.display()).into(),
    ));
}

#[test]
fn command_approvals_refuse_even_when_the_reloaded_flags_report_off() {
    if hooks_ignored() {
        return;
    }
    for case in ["reloaded", "enabled", "unknown", "turn_grants", "rpc_error"] {
        let work = Workspace::new();
        let mut steps = open_trusted(&work, attested(&work, false));
        // Managed policy can start a thread with the feature enabled, while a
        // later feature query reports the now-disabled backing configuration.
        if case == "reloaded" {
            steps[6]["send"]["result"]["config"]["features"] =
                json!({"exec_permission_approvals":true});
        }
        let mut features = feature_query(
            6,
            match case {
                "enabled" => Some(true),
                "unknown" => None,
                _ => Some(false),
            },
        );
        if case == "turn_grants" {
            features[1]["send"]["result"]["data"][0]["enabled"] = json!(true);
        } else if case == "rpc_error" {
            features[1] = json!({"send":{"id":6,"error":{"code":-32601,"message":"Unsupported"}}});
        }
        let [query, report] = features;
        steps.extend([
            query,
            json!({"touch":"feature-query"}),
            json!({"wait_for_file":"report-current-config"}),
            report,
            turn_start(7, TEXT),
            start_response(),
            request(json!("rpc-0"), COMMAND, json!({
                "command":"printf notes","cwd":work.cwd,
                "availableDecisions":["accept","acceptForSession",
                    {"acceptWithExecpolicyAmendment":{"execpolicy_amendment":["printf","notes"]}},
                    "cancel"],
            })),
            response(json!("rpc-0"), json!({"decision":"decline"})),
            completed(),
        ]);
        let mut core = work.start(true, &script(steps), json!({}));
        await_mode(&core, "ask");
        work.wait("feature-query");
        work.touch("report-current-config");
        send(&mut core, "send", TEXT);
        result(&core, "send", None);

        let approval = event(&core, "approval_request");
        let preview = &approval["data"];
        assert_eq!(preview["kind"], "command");
        assert_eq!(preview["preview_complete"], false, "{case}");
        assert_eq!(preview["action"], json!({}), "{case}");
        assert_eq!(
            preview["decisions"],
            if case == "reloaded" {
                json!(["decline", "cancel"])
            } else {
                json!(["decline"])
            },
            "{case}"
        );
        for (index, decision) in [
            "accept",
            "accept_for_session",
            "acceptWithExecpolicyAmendment",
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("unsafe-{index}");
            reply(&mut core, &approval, &id, decision, None);
            result(&core, &id, Some("invalid_request"));
        }
        reply(&mut core, &approval, "decision", "decline", None);
        verify_reply_and_close(core);
    }
}

#[test]
fn file_approvals_require_the_current_item_patch_and_show_grant_root() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    for case in [
        "grant_root",
        "patch_update",
        "wrong_item",
        "wrong_turn",
        "capped",
        "missing",
    ] {
        let target = work.root.path.join("notes.txt");
        let added = json!([{"path":target,"kind":{"type":"add"},"diff":"Complete content\n"}]);
        let moved = json!([{"path":target,"kind":{"type":"update","move_path":work.cwd.join("moved.txt")},
            "diff":"A revised patch\n"}]);
        let mut steps = Vec::new();
        if case != "missing" {
            let (item, turn) = match case {
                "wrong_item" => ("unrelated", TURN_ID),
                "wrong_turn" => ("item-1", "stale-turn"),
                _ => ("item-1", TURN_ID),
            };
            let mut changes = added.clone();
            if case == "capped" {
                changes[0]["diff"] = json!("é".repeat(256 * 1024));
            }
            steps.push(note(
                "item/started",
                json!({"turnId":turn,"startedAtMs":1765300001000_u64,
                "item":{"id":item,"type":"fileChange","changes":changes,"status":"inProgress"}}),
            ));
        }
        if case == "patch_update" {
            steps.push(note(
                "item/fileChange/patchUpdated",
                json!({"itemId":"item-1","changes":moved}),
            ));
        }
        let grant = json!((case == "grant_root").then_some(&work.root.path));
        let (decision, native, choices) = match case {
            "grant_root" => ("accept", "accept", json!(["accept", "decline", "cancel"])),
            "patch_update" => (
                "accept_for_session",
                "acceptForSession",
                json!(["accept", "accept_for_session", "decline", "cancel"]),
            ),
            _ => ("decline", "decline", json!(["decline", "cancel"])),
        };
        let id = json!(7);
        let file = request(id.clone(), FILE, json!({"grantRoot":grant}));
        if case == "grant_root" {
            steps.extend([
                request(json!(0), FILE, json!({"turnId":"another-turn"})),
                file,
                start_response(),
                response(json!(0), json!({"decision":"decline"})),
            ]);
        } else {
            steps.extend([start_response(), file]);
        }
        steps.extend([response(id, json!({"decision":native})), completed()]);
        let mut core = start_turn(&work, steps);
        let approval = event(&core, "approval_request");
        let preview = &approval["data"];
        assert_eq!(preview["kind"], "file_change", "{case}");
        assert_eq!(preview["decisions"], choices, "{case}");
        assert_eq!(preview["preview_complete"], decision != "decline", "{case}");
        assert_eq!(preview["truncated"], case == "capped", "{case}");
        let forbidden = match case {
            "grant_root" => {
                assert_eq!(preview["action"]["grant_root"], grant);
                assert_eq!(
                    preview["action"]["changes"],
                    json!([{"path":target,"kind":"add","diff":"Complete content\n"}])
                );
                Some("accept_for_session")
            }
            "patch_update" => {
                assert_eq!(
                    preview["action"]["changes"],
                    json!([{
                    "path":target,"kind":"move","move_path":work.cwd.join("moved.txt"),
                    "diff":"A revised patch\n"}])
                );
                None
            }
            _ => Some("accept"),
        };
        if let Some(decision) = forbidden {
            reply(&mut core, &approval, "forbidden", decision, None);
            result(&core, "forbidden", Some("invalid_request"));
        }
        reply(&mut core, &approval, "decision", decision, None);
        verify_reply_and_close(core);
    }
}

#[test]
fn permission_and_question_replies_use_only_the_displayed_data() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let permissions = json!({"network":{"enabled":true},"fileSystem":{"read":[work.home]}});
    let options = json!([{"label":"A","description":"Choice A"}]);
    let question =
        json!({"id":"q1","header":"One option","question":"Which option?","options":options});
    for (method, decision, native) in [
        (
            PERMISSIONS,
            "grant",
            json!({"permissions":permissions,"scope":"turn"}),
        ),
        (
            PERMISSIONS,
            "deny",
            json!({"permissions":{},"scope":"turn"}),
        ),
        (
            QUESTION,
            "answer",
            json!({"answers":{"q1":{"answers":["A"]}}}),
        ),
        (QUESTION, "deny", json!({"answers":{}})),
    ] {
        let (kind, extra, choices) = if method == QUESTION {
            (
                "question",
                json!({"isBlocking":true,"questions":[question]}),
                json!(["answer", "deny"]),
            )
        } else {
            (
                "permissions",
                json!({"cwd":work.cwd,"permissions":permissions}),
                json!(["grant", "deny"]),
            )
        };
        let mut core = approval_turn(&work, request(json!(0), method, extra), native);
        let approval = event(&core, "approval_request");
        let data = &approval["data"];
        assert_eq!(data["kind"], kind);
        assert_eq!(data["decisions"], choices);
        assert_eq!(data["preview_complete"], true);
        if method == QUESTION {
            assert_eq!(
                data["action"]["questions"],
                json!([{
                "id":"q1","header":"One option","question":"Which option?","options":options,"multi_select":false}])
            );
            reply(
                &mut core,
                &approval,
                "wrong",
                "answer",
                Some(json!({"q2":"A"})),
            );
            result(&core, "wrong", Some("invalid_request"));
        } else {
            assert_eq!(data["action"]["permissions"], permissions);
        }
        let answers = (decision == "answer").then(|| json!({"q1":"A"}));
        reply(&mut core, &approval, "decision", decision, answers);
        verify_reply_and_close(core);
    }
}

#[test]
fn unsupported_server_requests_get_only_refusals() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let methods = [
        (
            "mcpServer/elicitation/request",
            json!({"serverName":"fixture","mode":"form",
            "message":"Provide notes","requestedSchema":{"type":"object","properties":{}}}),
            json!({"action":"decline"}),
        ),
        (
            "item/tool/call",
            json!({"callId":"call-1","tool":"test_tool","arguments":{}}),
            json!({"contentItems":[],"success":false}),
        ),
        (
            COMMAND,
            json!({"kind":"humanCommand","command":"printf notes","cwd":work.cwd}),
            json!({"decision":"decline"}),
        ),
        ("future/approval", json!({}), Value::Null),
    ];
    let mut steps = vec![start_response()];
    for (method, params, denial) in &methods {
        steps.push(request(json!(0), method, params.clone()));
        if denial.is_null() {
            steps.push(expect(
                json!({"id":0,"error":{"code":-32601,"message":"Method not found"}}),
            ));
        } else {
            steps.push(response(json!(0), denial.clone()));
        }
    }
    steps.push(completed());
    let core = start_turn(&work, steps);
    for (method, _, _) in methods {
        let frame = read_until(&core, |frame| {
            assert_ne!(frame["kind"], "approval_request");
            frame["kind"] == "notice"
        });
        assert_eq!(frame["turn_id"], "t1");
        assert_eq!(
            frame["data"],
            json!({"reason":"unsupported_request","method":method})
        );
    }
    event(&core, "turn_finished");
    close(core);
}

#[test]
fn withdrawal_invalidates_one_rpc_id_and_preserves_a_later_dispatch() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    hold_writer(&mut work);
    let mut core = start_turn(
        &work,
        vec![
            start_response(),
            json!({"send":{"$template":"codex.file_change_started"}}),
            request(json!(1), FILE, json!({})),
            json!({"wait_for_file":"withdraw"}),
            note(
                "serverRequest/resolved",
                json!({"threadId":OTHER_ID,"requestId":1}),
            ),
            note("serverRequest/resolved", json!({"requestId":"1"})),
            note(
                "thread/name/updated",
                json!({"threadName":"Wrong identities ignored"}),
            ),
            json!({"wait_for_file":"withdraw-real"}),
            note("serverRequest/resolved", json!({"requestId":1})),
            request(json!(1), FILE, json!({})),
            response(json!(1), json!({"decision":"decline"})),
            note("serverRequest/resolved", json!({"requestId":1})),
            completed(),
        ],
    );
    let first = event(&core, "approval_request");
    reply(&mut core, &first, "queued", "accept", None);
    work.wait("exited");
    work.touch("withdraw");
    read_until(&core, |frame| {
        assert_ne!(frame["kind"], "approval_resolved");
        frame["kind"] == "title"
    });
    work.touch("withdraw-real");
    withdrawn_while_queued(&core, &first);
    work.touch("resume");
    let second = event(&core, "approval_request");
    assert_ne!(first["data"]["request_id"], second["data"]["request_id"]);
    reply(&mut core, &first, "stale", "accept", None);
    result(&core, "stale", Some("invalid_request"));
    reply(&mut core, &second, "live", "decline", None);
    let mut receipts = Vec::new();
    read_until(&core, |frame| {
        if matches!(
            frame["kind"].as_str(),
            Some("command_result" | "approval_resolved")
        ) {
            receipts.push(frame.clone());
        }
        frame["kind"] == "turn_finished"
    });
    assert_eq!(receipts.len(), 2, "{receipts:?}");
    assert!(receipts.iter().any(|frame| frame["data"]
        == json!({
        "request_id":second["data"]["request_id"],"reason":"answered","decision":"decline"})));
    assert!(
        receipts
            .iter()
            .any(|frame| frame["data"]["command_id"] == "live" && frame["data"]["error"].is_null())
    );
    close(core);
}

#[test]
fn patch_updated_after_preview_withdraws_and_declines_the_old_action() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    hold_writer(&mut work);
    let mut core = start_turn(
        &work,
        vec![
            start_response(),
            json!({"send":{"$template":"codex.file_change_started"}}),
            json!({"send":{"$template":"codex.file_change_approval"}}),
            json!({"wait_for_file":"change-patch"}),
            note(
                "item/fileChange/patchUpdated",
                json!({"itemId":"item-1","changes":[{
            "path":work.cwd.join("different.txt"),"kind":{"type":"add"},"diff":"New contents"}]}),
            ),
            response(json!(0), json!({"decision":"decline"})),
            json!({"wait_for_file":"stale-checked"}),
            completed(),
        ],
    );
    let old = event(&core, "approval_request");
    assert_eq!(old["data"]["preview_complete"], true);
    reply(&mut core, &old, "queued", "accept", None);
    work.wait("exited");
    work.touch("change-patch");
    withdrawn_while_queued(&core, &old);
    work.touch("resume");
    work.touch("stale-checked");
    event(&core, "turn_finished");
    close(core);
}

fn withdrawn_while_queued(core: &Core, approval: &Value) {
    let (mut rejected, mut withdrawn) = (false, false);
    read_until(core, |frame| {
        let data = &frame["data"];
        if frame["kind"] == "command_result" && data["command_id"] == "queued" {
            assert_eq!(data["error"]["reason"], "request_not_pending");
            rejected = true;
        }
        if frame["kind"] == "approval_resolved" {
            assert_eq!(
                *data,
                json!({"request_id":approval["data"]["request_id"],
                "reason":"provider_withdrawn","decision":null})
            );
            withdrawn = true;
        }
        rejected && withdrawn
    });
}

#[test]
fn native_cancel_refuses_queued_grants_and_reopen_rejects_stale_ids() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    hold_writer(&mut work);
    let mut core = start_turn(
        &work,
        vec![
            start_response(),
            request(json!(0), FILE, json!({})),
            json!({"send":{"$template":"codex.file_change_started","params":{"item":{"id":"item-2"}}}}),
            request(json!(1), FILE, json!({"itemId":"item-2"})),
            response(json!(0), json!({"decision":"cancel"})),
            response(json!(1), json!({"decision":"decline"})),
            expect(
                json!({"id":8,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN_ID}}),
            ),
            json!({"send":{"id":8,"result":{}}}),
            note(
                "turn/completed",
                json!({"turn":{"id":TURN_ID,"items":[],"status":"interrupted"}}),
            ),
        ],
    );
    let cancel = event(&core, "approval_request");
    let old = event(&core, "approval_request");
    reply(&mut core, &cancel, "cancel", "cancel", None);
    work.wait("exited");
    reply(&mut core, &old, "queued", "accept", None);
    command(
        &mut core,
        json!({"type":"set_mode","command_id":"barrier","approval_mode":"plan"}),
    );
    result(&core, "barrier", Some("turn_active"));
    work.touch("resume");
    result(&core, "cancel", None);
    result(&core, "queued", Some("invalid_request"));
    event(&core, "turn_finished");

    let mut steps = preflight(&work, work.trusted());
    steps.extend([
        expect_thread(&work, true, true),
        request(json!(1), FILE, json!({})),
        response(json!(1), json!({"decision":"decline"})),
        json!({"touch":"attesting"}),
        json!({"wait_for_file":"attested"}),
        json!({"send":attested(&work, true)}),
    ]);
    steps.extend(feature_query(5, Some(false)));
    steps.extend([
        turn_start(6, TEXT),
        json!({"send":{"$template":"codex.turn_response","id":6}}),
        json!({"send":{"$template":"codex.file_change_started"}}),
        request(json!(1), FILE, json!({})),
        response(json!(1), json!({"decision":"accept"})),
        completed(),
    ]);
    work.replace(&script(steps));
    command(
        &mut core,
        json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}),
    );
    work.wait("attesting");
    reply(&mut core, &old, "attestation-stale", "accept", None);
    result(&core, "attestation-stale", Some("invalid_request"));
    work.touch("attested");
    await_mode(&core, "plan");
    send(&mut core, "next", TEXT);
    let new = event(&core, "approval_request");
    assert_ne!(old["data"]["request_id"], new["data"]["request_id"]);
    reply(&mut core, &old, "old", "accept", None);
    result(&core, "old", Some("invalid_request"));
    reply(&mut core, &new, "decision", "accept", None);
    verify_reply_and_close(core);
}

#[test]
fn codex_close_drains_a_pending_permission_with_an_empty_turn_grant() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let oversized = json!({"cwd":work.cwd,"permissions":{"fileSystem":{"read":[work.home.join("p".repeat(1100 * 1024))]}}});
    let core = start_turn(
        &work,
        vec![
            // Together these would exceed the pre-confirmation buffer.
            request(json!(1), PERMISSIONS, oversized.clone()),
            request(json!(2), PERMISSIONS, oversized),
            start_response(),
            request(
                json!(0),
                PERMISSIONS,
                json!({"permissions":{"network":{"enabled":true}},"cwd":work.cwd}),
            ),
            response(json!(1), json!({"permissions":{},"scope":"turn"})),
            response(json!(2), json!({"permissions":{},"scope":"turn"})),
            response(json!(0), json!({"permissions":{},"scope":"turn"})),
            expect(
                json!({"method":"turn/interrupt","id":8,"params":{"threadId":ID,"turnId":TURN_ID}}),
            ),
            json!({"send":{"id":8,"result":{}}}),
            note(
                "turn/completed",
                json!({"turn":{"id":TURN_ID,"items":[],"status":"interrupted"}}),
            ),
        ],
    );
    for _ in 0..2 {
        let next = event(&core, "approval_request");
        assert_eq!(next["data"]["decisions"], json!(["deny"]));
        assert_eq!(next["data"]["truncated"], true);
        assert_eq!(next["data"]["action"], json!({}));
    }
    assert_eq!(
        event(&core, "approval_request")["data"]["decisions"],
        json!(["grant", "deny"])
    );
    close(core);
    assert!(
        work.records()
            .iter()
            .any(|record| record["completed"] == true)
    );
}

#[test]
fn codex_close_retries_the_cutoff_after_the_last_refusal_is_written() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    hold_writer(&mut work);
    let mut core = start_turn(
        &work,
        vec![
            start_response(),
            request(
                json!(0),
                PERMISSIONS,
                json!({"permissions":{"network":{"enabled":true}},"cwd":work.cwd}),
            ),
            // Acknowledge the queued interrupt while the input writer is held.
            json!({"wait_for_file":"interrupt-enqueued"}),
            json!({"send":{"id":8,"result":{}}}),
            note(
                "turn/completed",
                json!({"turn":{"id":TURN_ID,"items":[],"status":"interrupted"}}),
            ),
            json!({"wait_for_file":"cutoff-pending"}),
            response(json!(0), json!({"permissions":{},"scope":"turn"})),
            expect(
                json!({"method":"turn/interrupt","id":8,"params":{"threadId":ID,"turnId":TURN_ID}}),
            ),
            json!({"expect_eof":true,"timeout_ms":2000}),
        ],
    );
    event(&core, "approval_request");
    command(&mut core, json!({"type":"close","command_id":"close"}));
    work.wait("cutoff-pending");
    work.touch("resume");
    result(&core, "close", None);
    finished(core, "closed", None, None);
    assert!(
        work.records()
            .iter()
            .any(|record| record["completed"] == true)
    );
}

#[test]
fn x5_events_keep_item_identity_and_recover_complete_output() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let forged = r#"{"id":99,"method":"item/commandExecution/requestApproval"}"#;
    let cmd = json!({"id":"cmd-1","type":"commandExecution","status":"inProgress",
        "command":"printf notes","cwd":work.cwd,"commandActions":[]});
    let mut failed = cmd.clone();
    failed["status"] = json!("failed");
    failed["exitCode"] = json!(2);
    let capped = "é".repeat(128 * 1024);
    failed["aggregatedOutput"] = json!(format!("{capped}more stderr"));
    let core = start_turn(
        &work,
        vec![
            note(
                "item/agentMessage/delta",
                json!({"itemId":"msg","delta":"Draft"}),
            ),
            start_response(),
            note(
                "item/agentMessage/delta",
                json!({"turnId":"another-turn","itemId":"msg","delta":"Wrong"}),
            ),
            json!({"send":{"$template":"codex.agent_message_completed","params":{"item":{"id":"msg","text":"Final"}}}}),
            note("item/started", json!({"item":cmd,"startedAtMs":1})),
            note(
                "item/commandExecution/outputDelta",
                json!({"itemId":"cmd-1","delta":forged}),
            ),
            note("item/completed", json!({"item":failed,"completedAtMs":2})),
            json!({"send":{"$template":"codex.file_change_started"}}),
            json!({"send":{"$template":"codex.file_change_completed"}}),
            note("turn/diff/updated", json!({"diff":"Whole turn diff"})),
            note(
                "turn/plan/updated",
                json!({"plan":[{"step":"Inspect","status":"inProgress"}]}),
            ),
            note(
                "thread/tokenUsage/updated",
                json!({"tokenUsage":{
                    "last":{"inputTokens":1,"cachedInputTokens":0,"outputTokens":1,"reasoningOutputTokens":0,"totalTokens":2},
                    "total":{"inputTokens":3,"cachedInputTokens":1,"outputTokens":2,"reasoningOutputTokens":1,"totalTokens":5}
                }}),
            ),
            completed(),
        ],
    );
    let mut mapped = Vec::new();
    read_until(&core, |frame| {
        if matches!(
            frame["kind"].as_str(),
            Some(
                "answer_delta"
                    | "answer_snapshot"
                    | "tool_call"
                    | "plan"
                    | "usage"
                    | "approval_request"
            )
        ) {
            assert_eq!(frame["turn_id"], "t1");
            mapped.push(frame.clone());
        }
        frame["kind"] == "turn_finished"
    });
    let expected = json!([
        {"kind":"answer_delta","data":{"text":"Draft"}},
        {"kind":"answer_snapshot","data":{"text":"Final"}},
        {"kind":"tool_call","data":{"call_id":"cmd-1","status":"started"}},
        {"kind":"tool_call","data":{"call_id":"cmd-1","status":"updated","output":forged}},
        {"kind":"tool_call","data":{"call_id":"cmd-1","status":"failed","output":capped,"exit_code":2,"truncated":true}},
        {"kind":"tool_call","data":{"call_id":"item-1","status":"started"}},
        {"kind":"tool_call","data":{"call_id":"item-1","status":"completed","diff":"Synthetic content.\n"}},
        {"kind":"tool_call","data":{"diff":"Whole turn diff"}},
        {"kind":"plan","data":{"entries":[{"text":"Inspect","status":"in_progress"}]}},
        {"kind":"usage","data":{"usage":{"input_tokens":3,"cached_input_tokens":1,
            "output_tokens":2,"reasoning_output_tokens":1,"total_tokens":5}}},
    ]);
    let expected = expected.as_array().unwrap();
    assert_eq!(mapped.len(), expected.len());
    for (index, (frame, pattern)) in mapped.iter().zip(expected).enumerate() {
        assert!(
            super::super::matches(frame, pattern),
            "mapped frame {index} did not match"
        );
    }
    close(core);
}

#[test]
fn codex_titles_set_at_open_and_mid_turn_and_report_provider_updates() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let mut steps = open_trusted(&work, attested(&work, false));
    steps.extend([
        expect_rename(6, "Initial"),
        json!({"send":{"id":6,"result":{}}}),
        name_update(ID, json!("Initial")),
    ]);
    steps.extend(feature_query(7, Some(false)));
    steps.extend([
        turn_start(8, TEXT),
        json!({"send":{"$template":"codex.turn_response","id":8}}),
        expect_rename(9, "Renamed"),
        json!({"send":{"id":9,"result":{}}}),
        name_update(ID, json!("Renamed")),
        name_update(OTHER_ID, json!("Wrong thread")),
        name_update(ID, json!("From provider")),
        expect_rename(10, "Rejected"),
        json!({"send":{"id":10,"error":{"code":-32602,"message":"invalid"}}}),
        name_update(ID, Value::Null),
        completed(),
    ]);
    let mut core = work.start(true, &script(steps), json!({"title":"Initial"}));
    let session = event(&core, "session");
    assert_eq!(session["data"]["title"], "Initial");
    assert_eq!(session["data"]["title_source"], "set");
    send(&mut core, "send", TEXT);
    result(&core, "send", None);
    command(
        &mut core,
        json!({"type":"set_title","command_id":"rename","title":"Renamed"}),
    );
    let mut titles = Vec::new();
    read_until(&core, |frame| {
        if frame["kind"] == "title" {
            titles.push(frame.clone());
        }
        frame["kind"] == "command_result" && frame["data"]["command_id"] == "rename"
    });
    while titles.len() < 2 {
        titles.push(event(&core, "title"));
    }
    assert_eq!(
        titles[0]["data"],
        json!({"title":"Renamed","title_source":"set"})
    );
    assert_eq!(
        titles[1]["data"],
        json!({"title":"From provider","title_source":"provider"})
    );
    assert!(titles.iter().all(|event| event["turn_id"].is_null()));
    command(
        &mut core,
        json!({"type":"set_title","command_id":"reject","title":"Rejected"}),
    );
    let mut remaining = Vec::new();
    read_until(&core, |frame| {
        if frame["kind"] == "title" {
            remaining.push(frame.clone());
        }
        if frame["kind"] == "command_result" && frame["data"]["command_id"] == "reject" {
            assert_eq!(frame["data"]["error"]["code"], "provider_error");
        }
        frame["kind"] == "turn_finished"
    });
    assert_eq!(remaining.len(), 1);
    assert_eq!(
        remaining[0]["data"],
        json!({"title":null,"title_source":"unknown"})
    );
    close(core);
}
