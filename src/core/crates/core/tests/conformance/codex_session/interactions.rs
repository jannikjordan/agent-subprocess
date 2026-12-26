use super::super::policy_assertions::{self, Settlement};
use super::*;
use fake_cli::session::codex_path_uri;
use std::path::Path;

#[path = "fidelity.rs"]
mod fidelity;
#[path = "reviews.rs"]
mod reviews;

const TEXT: &str = "Inspect notes";
const COMMAND: &str = "item/commandExecution/requestApproval";
const FILE: &str = "item/fileChange/requestApproval";
const PERMISSIONS: &str = "item/permissions/requestApproval";
const QUESTION: &str = "item/tool/requestUserInput";

fn start_turn(work: &Workspace, body: Vec<Value>) -> Core {
    start_turn_with(work, Value::Null, body)
}

fn start_turn_with(work: &Workspace, requirements: Value, body: Vec<Value>) -> Core {
    let mut steps = open_trusted(work, attested(work, false));
    steps[4]["send"]["result"]["requirements"] = requirements;
    start_turn_from(work, steps, body)
}

fn start_turn_from(work: &Workspace, mut steps: Vec<Value>, body: Vec<Value>) -> Core {
    steps.push(turn_start(7, TEXT));
    steps.extend(body);
    let mut core = work.start(&script(steps), json!({}));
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

fn command_request(work: &Workspace, id: Value, decisions: Value) -> Value {
    request(
        id,
        COMMAND,
        json!({
            "kind":"command", "command":"printf '%s' 'some notes'", "cwd": work.cwd,
            "reason":"Show the summary", "environmentId":"local",
            "commandActions":[{"type":"unknown", "command":"printf '%s' 'some notes'"}],
            "availableDecisions":decisions,
        }),
    )
}

fn flushed_turn() -> [Value; 2] {
    [completed(), json!({"touch":"turn-flushed"})]
}

fn close_after_flushed_turn(work: &Workspace, core: Core) {
    event(&core, "turn_finished");
    work.wait("turn-flushed");
    close(core);
}

#[test]
fn codex_command_approval_requires_confirmed_experimental_transport() {
    if hooks_ignored() {
        return;
    }
    for case in ["rejected", "rejected-null-decisions", "malformed", "late"] {
        let work = Workspace::new();
        let mut steps = open_trusted(&work, attested(&work, false));
        let mut body = vec![start_response()];
        let proof = steps.pop().unwrap();
        match case {
            "rejected" | "rejected-null-decisions" => steps.push(json!({"send":{"id":6,"error":{
                "code":-32600,"message":"collaborationMode/list requires experimentalApi"
            }}})),
            "malformed" => steps.push(json!({"send":{"id":6,"result":{"data":null}}})),
            // A native turn/start acts as a barrier after the startup probe deadline.
            _ => body.push(proof),
        }
        // Stable Codex strips additionalPermissions and leaves these decisions intact.
        let offered = if case == "rejected-null-decisions" {
            Value::Null
        } else {
            json!(["accept", "acceptForSession", "cancel"])
        };
        let refusals = if offered.is_null() {
            json!(["decline"])
        } else {
            json!(["decline", "cancel"])
        };
        body.extend([
            command_request(&work, json!(1), offered),
            response(json!(1), json!({"decision":"decline"})),
        ]);
        body.extend(flushed_turn());
        let mut core = start_turn_from(&work, steps, body);
        let approval = event(&core, "approval_request");
        assert_eq!(approval["data"]["preview_complete"], false, "{case}");
        assert_eq!(approval["data"]["decisions"], refusals, "{case}");
        for decision in ["accept", "accept_for_session"] {
            reply(&mut core, &approval, decision, decision, None);
            result(&core, decision, Some("invalid_request"));
        }
        reply(&mut core, &approval, "decline", "decline", None);
        result(&core, "decline", None);
        close_after_flushed_turn(&work, core);
    }
}

#[test]
fn codex_network_approvals_show_the_destination_and_filter_amendments() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let mut body = vec![start_response()];
    let context = json!({"host":"example.invalid","protocol":"https"});
    let amendment = json!({"host":"example.invalid","action":"allow"});
    let offered = json!(["accept", "acceptForSession", {
        "applyNetworkPolicyAmendment":{"network_policy_amendment":amendment}
    }, "cancel"]);
    let cases = [
        ("accept", "accept", Some(offered.clone())),
        ("accept_for_session", "acceptForSession", Some(offered)),
        ("accept_for_session", "acceptForSession", None),
        ("accept_for_session", "acceptForSession", Some(Value::Null)),
    ];
    for (id, (_, native, offered)) in cases.iter().enumerate() {
        let mut params = network_approval_params();
        params["proposedNetworkPolicyAmendments"] = json!([amendment]);
        if let Some(offered) = offered {
            params["availableDecisions"] = offered.clone();
        }
        body.extend([
            request(json!(id), COMMAND, params),
            response(json!(id), json!({"decision":native})),
        ]);
    }
    body.extend(flushed_turn());
    let mut core = start_turn(&work, body);
    for (id, (decision, _, _)) in cases.iter().enumerate() {
        let approval = event(&core, "approval_request");
        assert_eq!(approval["data"]["preview_complete"], true);
        assert_eq!(
            approval["data"]["action"],
            json!({
                "network":context, "reason":"Connect to the configured registry"
            })
        );
        assert_eq!(
            approval["data"]["decisions"],
            json!(["accept", "accept_for_session", "cancel"])
        );
        let refuse_amendment = format!("amendment-{id}");
        reply(
            &mut core,
            &approval,
            &refuse_amendment,
            "applyNetworkPolicyAmendment",
            None,
        );
        result(&core, &refuse_amendment, Some("invalid_request"));
        let approve = format!("approve-{id}");
        reply(&mut core, &approval, &approve, decision, None);
        result(&core, &approve, None);
    }
    close_after_flushed_turn(&work, core);
}

fn network_approval_params() -> Value {
    json!({
        "kind":"command", "environmentId":"local",
        "networkApprovalContext":{"host":"example.invalid","protocol":"https"},
        "reason":"Connect to the configured registry",
    })
}

#[test]
fn codex_command_approvals_validate_every_native_decision() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let cases = [
        (json!({"applyNetworkPolicyAmendment":{}}), false),
        (
            json!({"applyNetworkPolicyAmendment":{"network_policy_amendment":{"action":"allow"}}}),
            false,
        ),
        (
            json!({"applyNetworkPolicyAmendment":{"network_policy_amendment":{"host":"example.invalid","action":"maybe"}}}),
            false,
        ),
        (
            json!({"applyNetworkPolicyAmendment":{"network_policy_amendment":{"host":"example.invalid","action":"deny"}}}),
            true,
        ),
        (json!({"acceptWithExecpolicyAmendment":{}}), false),
        (
            json!({"acceptWithExecpolicyAmendment":{"execpolicy_amendment":["printf",4]}}),
            false,
        ),
        (
            json!({"acceptWithExecpolicyAmendment":{"execpolicy_amendment":["printf"]}}),
            true,
        ),
        (json!("futureDecision"), false),
    ];
    let mut body = vec![start_response()];
    for (id, (extra, valid)) in cases.iter().enumerate() {
        let mut step = if extra.get("acceptWithExecpolicyAmendment").is_some() {
            command_request(&work, json!(id), json!(["accept", "cancel"]))
        } else {
            request(json!(id), COMMAND, network_approval_params())
        };
        // Keep malformed decision payloads outside fixture schema validation.
        step["send"]["params"]["availableDecisions"] = json!(["accept", extra, "cancel"]);
        let decision = if *valid { "accept" } else { "decline" };
        body.extend([step, response(json!(id), json!({"decision":decision}))]);
    }
    body.extend(flushed_turn());
    let mut core = start_turn(&work, body);
    for (id, (extra, valid)) in cases.iter().enumerate() {
        let approval = event(&core, "approval_request");
        assert_eq!(approval["data"]["preview_complete"], *valid, "{extra}");
        let expected = if *valid { "accept" } else { "decline" };
        assert_eq!(
            approval["data"]["decisions"],
            json!([expected, "cancel"]),
            "{extra}"
        );
        if !valid {
            let attempted = format!("unsafe-{id}");
            reply(&mut core, &approval, &attempted, "accept", None);
            result(&core, &attempted, Some("invalid_request"));
        }
        let answer = format!("answer-{id}");
        reply(&mut core, &approval, &answer, expected, None);
        result(&core, &answer, None);
    }
    close_after_flushed_turn(&work, core);
}

#[test]
fn codex_subcommand_callbacks_under_one_item_reach_their_own_rpcs() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let callbacks = [
        (
            "first-rpc",
            "10000000-0000-4000-8000-000000000001",
            "printf first",
        ),
        (
            "second-rpc",
            "10000000-0000-4000-8000-000000000002",
            "printf second",
        ),
    ];
    let mut body = vec![start_response()];
    for (rpc, callback, command) in callbacks {
        body.push(request(
            json!(rpc),
            COMMAND,
            json!({
                "kind":"command", "itemId":"same-item", "approvalId":callback,
                "command":command, "cwd":work.cwd, "availableDecisions":["accept", "decline"],
            }),
        ));
    }
    body.extend([
        response(json!("second-rpc"), json!({"decision":"accept"})),
        response(json!("first-rpc"), json!({"decision":"decline"})),
    ]);
    body.extend(flushed_turn());
    let mut core = start_turn(&work, body);
    let first = event(&core, "approval_request");
    let second = event(&core, "approval_request");
    for (approval, (_, _, command)) in [(&first, callbacks[0]), (&second, callbacks[1])] {
        assert_eq!(approval["data"]["preview_complete"], true);
        assert_eq!(approval["data"]["action"]["command"], command);
    }
    assert_ne!(first["data"]["request_id"], second["data"]["request_id"]);
    reply(&mut core, &second, "approve-second", "accept", None);
    result(&core, "approve-second", None);
    reply(&mut core, &first, "decline-first", "decline", None);
    result(&core, "decline-first", None);
    close_after_flushed_turn(&work, core);
}

#[test]
fn codex_legacy_command_uses_native_defaults_for_omitted_and_null_decisions() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let mut body = vec![
        start_response(),
        request(
            json!(1),
            COMMAND,
            json!({"command":"printf notes","cwd":work.cwd}),
        ),
        response(json!(1), json!({"decision":"accept"})),
        request(
            json!(2),
            COMMAND,
            json!({
                "command":"printf notes", "cwd":work.cwd,
                "availableDecisions":null, "additionalPermissions":null, "approvalId":null,
                "commandActions":null, "reason":null, "networkApprovalContext":null,
                "proposedExecpolicyAmendment":null, "proposedNetworkPolicyAmendments":null,
            }),
        ),
        response(json!(2), json!({"decision":"accept"})),
    ];
    for (id, kind) in [
        (3, Value::Null),
        (4, json!("writeStdin")),
        (5, json!("humanCommand")),
    ] {
        // The kind field defaults on omission, but it is never nullable.
        let mut step = request(
            json!(id),
            COMMAND,
            json!({
                "command":"printf notes", "cwd":work.cwd,
                "approvalId":"10000000-0000-4000-8000-000000000001",
            }),
        );
        step["send"]["params"]["kind"] = kind;
        body.extend([step, response(json!(id), json!({"decision":"decline"}))]);
    }
    body.extend(flushed_turn());
    let mut core = start_turn(&work, body);
    for case in ["omitted", "null"] {
        let approval = event(&core, "approval_request");
        assert_eq!(approval["data"]["preview_complete"], true, "{case}");
        assert_eq!(
            approval["data"]["decisions"],
            json!(["accept", "decline", "cancel"])
        );
        let session = format!("{case}-session");
        reply(&mut core, &approval, &session, "accept_for_session", None);
        result(&core, &session, Some("invalid_request"));
        let once = format!("{case}-once");
        reply(&mut core, &approval, &once, "accept", None);
        result(&core, &once, None);
    }
    read_until(&core, |frame| {
        assert_ne!(frame["kind"], "approval_request", "{frame}");
        frame["kind"] == "turn_finished"
    });
    work.wait("turn-flushed");
    close(core);
}

#[test]
fn codex_command_replies_match_the_preview_and_settle_after_the_write() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    hold_writer(&mut work);
    let id = json!("command-approval");
    let exec_amendment =
        json!({"acceptWithExecpolicyAmendment":{"execpolicy_amendment":["printf"]}});
    let network_amendment = json!({"applyNetworkPolicyAmendment":{
        "network_policy_amendment":{"host":"example.invalid","action":"allow"}
    }});
    let mut core = start_turn(
        &work,
        vec![
            // Codex can send the approval before acknowledging turn/start.
            command_request(
                &work,
                id.clone(),
                json!(["accept", exec_amendment, network_amendment, "cancel"]),
            ),
            start_response(),
            response(id, json!({"decision":"accept"})),
            completed(),
        ],
    );
    let approval = event(&core, "approval_request");
    assert_eq!(approval["data"]["preview_complete"], true);
    assert_eq!(approval["data"]["decisions"], json!(["accept", "cancel"]));
    assert_eq!(
        approval["data"]["action"],
        json!({
            "command":"printf '%s' 'some notes'", "cwd": work.cwd, "reason":"Show the summary",
            "command_actions":[{"type":"unknown", "command":"printf '%s' 'some notes'"}],
        })
    );
    for (index, decision) in [
        "accept_for_session",
        "acceptWithExecpolicyAmendment",
        "applyNetworkPolicyAmendment",
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("unsafe-{index}");
        reply(&mut core, &approval, &id, decision, None);
        result(&core, &id, Some("invalid_request"));
    }

    reply(&mut core, &approval, "decision", "accept", None);
    work.wait("exited");
    command(
        &mut core,
        json!({"type":"set_mode","command_id":"barrier","approval_mode":"plan"}),
    );
    read_until(&core, |frame| {
        assert_ne!(frame["kind"], "approval_resolved", "{frame}");
        assert_ne!(frame["data"]["command_id"], "decision", "{frame}");
        frame["data"]["command_id"] == "barrier"
    });
    work.touch("resume");
    verify_reply_and_close(core);
}

#[test]
fn codex_command_scope_must_be_visible_even_when_requirements_allow_approvals() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let cases = [
        ("availableDecisions", json!("accept")),
        ("availableDecisions", json!(["accept", null])),
        ("approvalId", json!(7)),
        ("startedAtMs", Value::Null),
        (
            "commandActions",
            json!([{"type":"read","command":"printf notes","name":"notes","path":null}]),
        ),
        ("proposedExecpolicyAmendment", json!(["printf", 7])),
        ("additionalPermissions", json!({"network":{"enabled":true}})),
        (
            "additionalPermissions",
            json!({"fileSystem":{"write":[work.repo]}}),
        ),
        (
            "networkApprovalContext",
            json!({"host":"example.invalid","protocol":"https"}),
        ),
        (
            "proposedNetworkPolicyAmendments",
            json!([{"host":"example.invalid","action":"allow"}]),
        ),
        ("grantRoot", json!(work.repo)),
        ("writableRoots", json!([work.repo])),
        ("environmentId", json!("remote")),
        ("cwd", json!("relative")),
        ("command", Value::Null),
        ("reason", json!("r".repeat(256 * 1024 + 1))),
    ];
    let mut body = vec![start_response()];
    for (index, (field, value)) in cases.iter().enumerate() {
        let id = json!(index);
        let mut step = command_request(
            &work,
            id.clone(),
            json!(["accept", "acceptForSession", "decline", "cancel"]),
        );
        step["send"]["params"][field] = value.clone();
        body.extend([step, response(id, json!({"decision":"decline"}))]);
    }
    body.extend(flushed_turn());
    let mut core = start_turn(&work, body);
    for (index, (field, _)) in cases.iter().enumerate() {
        let approval = event(&core, "approval_request");
        let data = &approval["data"];
        assert_eq!(data["preview_complete"], false, "{field}");
        assert_eq!(data["action"], json!({}), "{field}");
        assert_eq!(
            data["decisions"],
            if *field == "availableDecisions" {
                json!(["decline"])
            } else {
                json!(["decline", "cancel"])
            },
            "{field}"
        );
        assert_eq!(data["truncated"], *field == "reason", "{field}");
        for decision in ["accept", "accept_for_session"] {
            let id = format!("unsafe-{index}-{decision}");
            reply(&mut core, &approval, &id, decision, None);
            result(&core, &id, Some("invalid_request"));
        }
        let id = format!("decline-{index}");
        reply(&mut core, &approval, &id, "decline", None);
        result(&core, &id, None);
    }
    close_after_flushed_turn(&work, core);
}

#[test]
fn codex_command_approvals_require_unambiguous_managed_feature_policy() {
    if hooks_ignored() {
        return;
    }
    for (requirements, accept) in [
        (json!({"featureRequirements":null}), true),
        (
            json!({"featureRequirements":{
                "exec_permission_approvals":false,"request_permissions_tool":false,"fast_mode":true
            }}),
            true,
        ),
        (
            json!({"featureRequirements":{"exec_permission_approvals":true}}),
            false,
        ),
        (
            json!({"featureRequirements":{"request_permissions_tool":true}}),
            false,
        ),
        (
            json!({"featureRequirements":{"exec_permission_approvals":"false"}}),
            false,
        ),
        (json!({"featureRequirements":[]}), false),
        (json!({}), false),
    ] {
        let work = Workspace::new();
        let mut core = start_turn_with(
            &work,
            requirements.clone(),
            vec![
                start_response(),
                command_request(&work, json!(0), json!(["accept", "decline"])),
                response(
                    json!(0),
                    json!({"decision":if accept {"accept"} else {"decline"}}),
                ),
                completed(),
            ],
        );
        let approval = event(&core, "approval_request");
        assert_eq!(
            approval["data"]["preview_complete"], accept,
            "{requirements}"
        );
        assert_eq!(
            approval["data"]["decisions"],
            if accept {
                json!(["accept", "decline"])
            } else {
                json!(["decline"])
            },
            "{requirements}"
        );
        if !accept {
            reply(&mut core, &approval, "unsafe", "accept", None);
            result(&core, "unsafe", Some("invalid_request"));
        }
        reply(
            &mut core,
            &approval,
            "decision",
            if accept { "accept" } else { "decline" },
            None,
        );
        verify_reply_and_close(core);
    }
}

#[test]
fn codex_session_command_approval_ends_on_mode_reopen() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let approval_id = json!(0);
    let offered = json!(["acceptForSession", "decline"]);
    let mut core = approval_turn(
        &work,
        command_request(&work, approval_id.clone(), offered.clone()),
        json!({"decision":"acceptForSession"}),
    );
    let old = event(&core, "approval_request");
    assert_eq!(
        old["data"]["decisions"],
        json!(["accept_for_session", "decline"])
    );
    reply(
        &mut core,
        &old,
        "session-accept",
        "accept_for_session",
        None,
    );
    result(&core, "session-accept", None);
    event(&core, "turn_finished");

    let mut steps = preflight(&work, work.trusted());
    steps[4]["send"]["result"]["requirements"] =
        json!({"featureRequirements":{"request_permissions_tool":true}});
    steps.extend([
        expect_thread(&work, true, true),
        json!({"send":attested(&work, true)}),
    ]);
    steps.extend(resume_checks(&work));
    steps.extend([
        turn_start(8, TEXT),
        json!({"send":{"$template":"codex.turn_response","id":8}}),
        command_request(&work, approval_id.clone(), offered),
        response(approval_id, json!({"decision":"decline"})),
        completed(),
    ]);
    work.replace(&script(steps));
    command(
        &mut core,
        json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}),
    );
    await_mode(&core, "plan");
    send(&mut core, "next", TEXT);
    let new = event(&core, "approval_request");
    assert_ne!(old["data"]["request_id"], new["data"]["request_id"]);
    assert_eq!(new["data"]["decisions"], json!(["decline"]));
    let processes: Vec<_> = work
        .records()
        .into_iter()
        .filter(|record| record["received"]["method"] == "configRequirements/read")
        .map(|record| record["pid"].clone())
        .collect();
    assert_eq!(processes.len(), 2);
    assert_ne!(processes[0], processes[1]);
    reply(&mut core, &old, "stale", "accept_for_session", None);
    result(&core, "stale", Some("invalid_request"));
    reply(&mut core, &new, "decision", "decline", None);
    verify_reply_and_close(core);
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
        "request_scope",
        "item_environment",
        "item_scope",
        "entry_scope",
        "kind_scope",
        "update_scope",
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
            if case == "entry_scope" {
                changes[0]["otherScope"] = json!(true);
            } else if case == "kind_scope" {
                changes[0]["kind"]["otherScope"] = json!(true);
            }
            let mut item =
                json!({"id":item,"type":"fileChange","changes":changes,"status":"inProgress"});
            if case == "item_environment" {
                item["environmentId"] = json!("remote");
            } else if case == "item_scope" {
                item["otherScope"] = json!(true);
            }
            steps.push(note(
                "item/started",
                json!({"turnId":turn,"startedAtMs":1765300001000_u64,"item":item}),
            ));
        }
        if case == "update_scope" {
            steps.push(note(
                "item/fileChange/patchUpdated",
                json!({"itemId":"item-1","changes":moved,"otherScope":true}),
            ));
        }
        if matches!(case, "patch_update" | "item_environment") {
            steps.push(note(
                "item/fileChange/patchUpdated",
                json!({"itemId":"item-1","changes":moved}),
            ));
        }
        let grant = json!((case == "grant_root").then_some(&work.root.path));
        let (decision, native, choices) = match case {
            "grant_root" => ("accept", "accept", json!(["accept", "decline", "cancel"])),
            "patch_update" | "item_scope" | "entry_scope" | "update_scope" => (
                "accept_for_session",
                "acceptForSession",
                json!(["accept", "accept_for_session", "decline", "cancel"]),
            ),
            _ => ("decline", "decline", json!(["decline", "cancel"])),
        };
        let id = json!(7);
        let mut params = json!({"grantRoot":grant});
        if case == "request_scope" {
            params["otherScope"] = json!(true);
        }
        let file = request(id.clone(), FILE, params);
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
            "item_scope" | "entry_scope" => {
                assert_eq!(
                    preview["action"]["changes"],
                    json!([{"path":target,"kind":"add","diff":"Complete content\n"}])
                );
                None
            }
            "patch_update" | "update_scope" => {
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
fn file_approvals_accept_both_change_shapes_and_only_the_displayed_local_paths() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let source = work.cwd.join("notes é #1 100%.txt");
    let target = work.cwd.join("moved file.txt");
    let uri = |path: &Path| json!(codex_path_uri("local", path));
    let foreign = |path: &Path| json!(codex_path_uri("build", path));
    let add = json!({"type":"add"});
    let delete = json!({"type":"delete"});
    let update = json!({"type":"update","move_path":null,"movePathUri":null});
    let moved = |uri: Value| json!({"type":"update","move_path":target,"movePathUri":uri});
    // The shape before 0.181 has neither location.
    let old = |kind: Value| json!({"path":source,"kind":kind,"diff":"Synthetic\n"});
    let new = |kind: &Value, uri: Value| json!({"path":source,"pathUri":uri,"kind":kind,"diff":"Synthetic\n"});
    for (case, change, shown) in [
        ("old add", old(add.clone()), Some("add")),
        ("old update", old(json!({"type":"update","move_path":null})), Some("update")),
        ("old move", old(json!({"type":"update","move_path":target})), Some("move")),
        ("old delete", old(delete.clone()), Some("delete")),
        ("add", new(&add, uri(&source)), Some("add")),
        ("update", new(&update, uri(&source)), Some("update")),
        ("move", new(&moved(uri(&target)), uri(&source)), Some("move")),
        ("delete", new(&delete, uri(&source)), Some("delete")),
        ("unknown location", new(&add, Value::Null), Some("add")),
        ("unknown target", new(&moved(Value::Null), Value::Null), Some("move")),
        ("foreign environment", new(&add, foreign(&source)), None),
        ("other path", new(&update, uri(&target)), None),
        ("foreign target", new(&moved(foreign(&target)), uri(&source)), None),
        ("other target", new(&moved(uri(&source)), uri(&source)), None),
    ] {
        let decision = if shown.is_some() { "accept" } else { "decline" };
        let item = json!({"id":"item-1","type":"fileChange","changes":[change],"status":"inProgress",
            "startedAtMs":1765300001000_u64,"completedAtMs":null});
        let mut core = start_turn(
            &work,
            vec![
                start_response(),
                note("item/started", json!({"startedAtMs":1765300001000_u64,"item":item})),
                request(json!(7), FILE, json!({"reason":null,"grantRoot":null})),
                response(json!(7), json!({"decision":decision})),
                completed(),
            ],
        );
        let approval = event(&core, "approval_request");
        let preview = &approval["data"];
        assert_eq!(preview["preview_complete"], shown.is_some(), "{case}");
        if let Some(kind) = shown {
            let mut expected = json!({"path":source,"kind":kind,"diff":"Synthetic\n"});
            if kind == "move" {
                expected["move_path"] = json!(target);
            }
            assert_eq!(preview["action"]["changes"], json!([expected]), "{case}");
        } else {
            assert_eq!(preview["decisions"], json!(["decline", "cancel"]), "{case}");
            reply(&mut core, &approval, "forbidden", "accept", None);
            result(&core, "forbidden", Some("invalid_request"));
        }
        reply(&mut core, &approval, "decision", decision, None);
        verify_reply_and_close(core);
    }
}

/// The frames of a live 0.181.0-alpha.12 patch, with synthetic IDs, times and paths.
#[test]
fn file_approval_accepts_the_frames_recorded_from_codex_0181() {
    if hooks_ignored() {
        return;
    }
    let work = Workspace::new();
    let updated = work.cwd.join("b.txt");
    let added = work.cwd.join("new").join("dir").join("a.txt");
    let diff = "@@ -1,3 +1,3 @@\n one\n-old\n+new\n three\n";
    let changes = json!([
        {"path":updated,"pathUri":codex_path_uri("local", &updated),
            "kind":{"type":"update","move_path":null,"movePathUri":null},"diff":diff},
        {"path":added,"pathUri":codex_path_uri("local", &added),"kind":{"type":"add"},"diff":"alpha\n"},
    ]);
    let mut started = note(
        "item/started",
        json!({"startedAtMs":1000,"item":{"type":"fileChange","id":"item-1","changes":changes,
            "status":"inProgress","startedAtMs":1000,"completedAtMs":null}}),
    );
    started["send"]["emittedAtMs"] = json!(1000);
    let mut finished = note(
        "item/completed",
        json!({"contentTokenCount":null,"completedAtMs":2000,"item":{"type":"fileChange","id":"item-1",
            "changes":changes,"status":"completed","startedAtMs":1000,"completedAtMs":2000}}),
    );
    finished["send"]["emittedAtMs"] = json!(1000);
    let mut core = start_turn(
        &work,
        vec![
            start_response(),
            started,
            request(json!(0), FILE, json!({"startedAtMs":1000,"reason":null,"grantRoot":null})),
            response(json!(0), json!({"decision":"accept"})),
            finished,
            completed(),
        ],
    );
    let shown = json!([
        {"path":updated,"kind":"update","diff":diff},
        {"path":added,"kind":"add","diff":"alpha\n"},
    ]);
    let approval = event(&core, "approval_request");
    assert_eq!(approval["data"]["preview_complete"], true);
    assert_eq!(approval["data"]["action"]["changes"], shown);
    reply(&mut core, &approval, "decision", "accept", None);
    result(&core, "decision", None);
    let done = read_until(&core, |frame| {
        frame["kind"] == "tool_call" && frame["data"]["status"] == "completed"
    });
    assert_eq!(done["data"]["input"]["changes"], shown);
    event(&core, "turn_finished");
    close(core);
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
            command_request(&work, json!(1), json!(["accept", "decline"])),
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
            command_request(&work, json!(1), json!(["accept", "decline"])),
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
            command_request(&work, json!(0), json!(["accept", "decline", "cancel"])),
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
    steps.extend(resume_checks(&work));
    steps.extend([
        turn_start(8, TEXT),
        json!({"send":{"$template":"codex.turn_response","id":8}}),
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
    let records = work.records();
    assert!(
        records.iter().any(|record| record["completed"] == true),
        "last observations: {:?}",
        &records[records.len().saturating_sub(12)..],
    );
}

#[test]
fn codex_close_reaps_a_provider_that_does_not_exit_after_eof() {
    if hooks_ignored() {
        return;
    }
    use super::super::common::{lock_held, runner_seconds};

    let work = Workspace::new();
    let mut steps = open_trusted(&work, attested(&work, false));
    steps.extend([
        turn_start(7, TEXT),
        start_response(),
        json!({"touch":"native-turn-started"}),
        // Keep the turn running so the driver reaches its halfway cutoff.
        expect(json!({"method":"turn/interrupt","id":8,"params":{"threadId":ID,"turnId":TURN_ID}})),
        json!({"expect_eof":true}),
        json!({"touch":"provider-saw-eof"}),
        // A natural exit would take longer than the harness waits for finished.
        json!({"wait_for_file":"unreleased","timeout_ms":20000}),
    ]);
    let mut scenario = script(steps);
    scenario["session"]["before"] = json!([
        {"hold_lock":"provider-live"},
        {"spawn":{"steps":[
            {"ignore_sigterm":true},
            {"hold_lock":"descendant-live"},
            {"touch":"descendant-started"},
            {"wait_for_file":"unreleased","timeout_ms":20000}
        ]}},
        {"wait_for_file":"descendant-started"}
    ]);
    let mut core = work.start(&scenario, json!({}));
    await_mode(&core, "ask");
    send(&mut core, "send", TEXT);
    result(&core, "send", None);
    work.wait("native-turn-started");
    let locks = ["provider-live", "descendant-live"].map(|name| work.root.path.join(name));
    assert!(locks.iter().all(|lock| lock_held(lock)));
    let bound = Duration::from_secs_f64(
        runner_seconds("close_grace_seconds") + runner_seconds("slack_seconds"),
    );
    let started = Instant::now();
    command(&mut core, json!({"type":"close","command_id":"close"}));
    result(&core, "close", None);
    let terminal = read_until(&core, |frame| frame["type"] == "finished");
    let elapsed = started.elapsed();
    assert_eq!(terminal["session"]["status"], "closed", "{terminal}");
    assert!(work.root.path.join("provider-saw-eof").exists());
    assert!(locks.iter().all(|lock| !lock_held(lock)));
    assert!(
        elapsed <= bound,
        "finished after {elapsed:?}, bound {bound:?}"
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
        expect_rename(7, "Initial"),
        json!({"send":{"id":7,"result":{}}}),
        name_update(ID, json!("Initial")),
    ]);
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
    let mut core = work.start(&script(steps), json!({"title":"Initial"}));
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

fn policy_turn(work: &Workspace, policy: &str, body: Vec<Value>) -> Core {
    let mut steps = open_trusted(work, attested(work, false));
    steps.push(turn_start(7, TEXT));
    steps.extend(body);
    let mut core = work.start(&script(steps), json!({"approval_policy":policy}));
    await_mode(&core, "ask");
    send(&mut core, "send", TEXT);
    result(&core, "send", None);
    core
}

fn policy_workspace() -> Workspace {
    let mut work = Workspace::new();
    work.env.push((
        "AGENT_SUBPROCESS_CORE_TEST_FIXTURE_CLI".into(),
        crate::common::fake_cli().as_os_str().into(),
    ));
    work
}

#[test]
fn policy_native_scope_has_no_grants_or_effects() {
    if hooks_ignored() {
        return;
    }
    for policy in ["auto_approve", "auto_deny"] {
        for scope in [
            "single",
            "network",
            "permissions",
            "root",
            "amendment",
            "network_amendment",
            "choice",
            "cancel",
            "patch",
        ] {
            let work = policy_workspace();
            let mut native =
                command_request(&work, json!(0), json!(["accept", "decline", "cancel"]));
            let mut before = vec![start_response()];
            match scope {
                "network" => {
                    native["send"]["params"]["networkApprovalContext"] =
                        json!({"host":"example.invalid","protocol":"https"})
                }
                "permissions" => {
                    native["send"]["params"]["additionalPermissions"] = json!({"network":{}})
                }
                "amendment" => {
                    native["send"]["params"]["proposedExecpolicyAmendment"] = json!(["echo"])
                }
                "network_amendment" => {
                    native["send"]["params"]["proposedNetworkPolicyAmendments"] =
                        json!([{"host":"example.invalid","action":"allow"}])
                }
                "choice" => {
                    native["send"]["params"]["availableDecisions"] = json!(["accept", "decline", {"acceptWithExecpolicyAmendment":{"execpolicy_amendment":["echo"]}}])
                }
                "cancel" => native["send"]["params"]["availableDecisions"] = json!(["cancel"]),
                // A patch that a configured run would grant.
                "patch" => {
                    let change = json!({"path":std::path::Path::new(&work.cwd).join("new.txt"),
                        "kind":{"type":"add"},"diff":"Synthetic"});
                    before.push(json!({"send":{"method":"item/started","params":{
                        "threadId":ID,"turnId":TURN_ID,"startedAtMs":1000,
                        "item":{"type":"fileChange","id":"file-1","changes":[change],
                            "status":"inProgress","startedAtMs":1000,"completedAtMs":null}}}}));
                    native = json!({"send":{"id":0,"method":"item/fileChange/requestApproval","params":{
                        "threadId":ID,"turnId":TURN_ID,"itemId":"file-1","startedAtMs":1000,
                        "reason":null,"grantRoot":null}}});
                }
                "root" => {
                    before.push(json!({"send":{"$template":"codex.file_change_started"}}));
                    native = json!({"send":{"$template":"codex.file_change_approval", "params":{"grantRoot":work.cwd,"environmentId":"local"}}});
                }
                _ => {}
            }
            // Only `auto_approve` declines a command that offers no `decline`.
            let decision = if scope == "cancel" && policy == "auto_deny" {
                "cancel"
            } else {
                "decline"
            };
            before.extend([native, response(json!(0), json!({"decision":decision}))]);
            before.push(json!({"touch":"native-settled"}));
            if decision == "cancel" {
                before.push(expect(json!({"id":8,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN_ID}})));
                before.push(json!({"send":{"id":8,"result":{}}}));
            }
            before.push(completed());
            let mut core = policy_turn(&work, policy, before);
            let card = event(&core, "approval_request");
            policy_assertions::choice(&card, "accept", false);
            reply(&mut core, &card, "decision", decision, None);
            let mut settled = Settlement::default();
            read_until(&core, |frame| {
                settled.observe(frame, &card, "decision", Some(decision), false, &[&card]);
                settled.complete()
            });
            settled.assert_once();
            work.wait("native-settled");
            close(core);
            assert!(!work.root.path.join("effect").exists());
            policy_assertions::native_reply(
                &work.records(),
                |x| x["id"] == 0 && x.get("result").is_some(),
                json!({"id":0,"result":{"decision":decision}}),
            );
        }
    }
}

#[test]
fn policy_changed_patch_retires_queued_reply_without_effect() {
    if hooks_ignored() {
        return;
    }
    for policy in ["auto_approve", "auto_deny"] {
        let mut work = policy_workspace();
        hold_writer(&mut work);
        let mut core = policy_turn(
            &work,
            policy,
            vec![
                start_response(),
                json!({"send":{"$template":"codex.file_change_started"}}),
                request(
                    json!(0),
                    FILE,
                    json!({"grantRoot":null,"environmentId":"local"}),
                ),
                json!({"wait_for_file":"change-patch"}),
                note(
                    "item/fileChange/patchUpdated",
                    json!({"itemId":"item-1","changes":[{"path":work.cwd.join("different.txt"),"kind":{"type":"add"},"diff":"New contents"}]}),
                ),
                response(json!(0), json!({"decision":"decline"})),
                json!({"touch":"native-settled"}),
                json!({"wait_for_file":"stale-checked"}),
                completed(),
            ],
        );
        let card = event(&core, "approval_request");
        assert_eq!(
            card["data"]["decisions"]
                .as_array()
                .unwrap()
                .contains(&json!("accept")),
            false,
            "{card}"
        );
        reply(&mut core, &card, "queued", "decline", None);
        work.wait("exited");
        work.touch("change-patch");
        withdrawn_while_queued(&core, &card);
        work.touch("resume");
        work.touch("stale-checked");
        read_until(&core, |frame| {
            assert_ne!(frame["kind"], "approval_resolved");
            frame["kind"] == "turn_finished"
        });
        work.wait("native-settled");
        close(core);
        assert!(!work.root.path.join("effect").exists());
        assert_eq!(
            work.records()
                .iter()
                .filter(|x| x["received"]["id"] == 0
                    && x["received"]["result"]["decision"] == "decline")
                .count(),
            1
        );
    }
}
