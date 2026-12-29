use super::*;

/// The list can lose `compact` while the command waits for its store check: the
/// CLI then gets nothing, and the turn says why.
#[test]
fn claude_withdraws_a_queued_compaction_with_its_command() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.gate("claude-first-prompt-store");
    let mut steps = initialize(Some("default"));
    steps.last_mut().unwrap()["send"]["response"]["response"]["commands"] =
        json!([{"name":"compact","builtin":true}]);
    steps.extend([
        json!({"wait_for_file":"queued", "timeout_ms":30_000}),
        send(json!({"type":"system","subtype":"commands_changed","session_id":ID,"commands":[]})),
        // Its answer proves that the core has read the list before it.
        send(json!({"type":"control_request","request_id":"probe","request":{"subtype":"unknown"}})),
        json!({"expect":{"type":"control_response","response":{"request_id":"probe"}}}),
        json!({"touch":"read"}),
        user("hello", ID),
        init("default"),
        result(),
    ]);
    let mut script = work.script(steps, "manual", true);
    // A chat opened on a session is launched unlike a reopened one.
    script["session"].as_object_mut().unwrap().remove("expect_argv");
    let mut core = work.open(&script, json!({"resume_session_id":ID}));
    session(&core, "awaiting_attestation", "ask");
    core.send(&json!({"type":"compact","command_id":"compact"}));
    status(&core, "compact", true);
    work.wait("exited");
    work.touch("queued");
    work.wait("read");
    work.touch("resume");
    let ended = until(&core, |frame| frame["kind"] == "turn_finished");
    assert_eq!(ended["data"]["outcome"], "failed", "{ended}");
    assert_eq!(ended["data"]["error"]["code"], "unsupported_operation", "{ended}");
    prompt(&mut core, "hello", "next");
    let ended = until(&core, |frame| frame["kind"] == "turn_finished");
    assert_eq!(ended["data"]["outcome"], "completed", "{ended}");
    work.close_after_output(&mut core, true);
    finish(core, None, "compaction");
}

/// A turn Claude starts while the command waits for its store check would take
/// the command: nothing is sent, and the compaction fails.
#[test]
fn claude_withdraws_a_queued_compaction_behind_a_turn_of_its_own() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.gate("claude-first-prompt-store");
    let mut steps = initialize(Some("default"));
    steps.last_mut().unwrap()["send"]["response"]["response"]["commands"] =
        json!([{"name":"compact","builtin":true}]);
    steps.extend([
        json!({"wait_for_file":"queued", "timeout_ms":30_000}),
        init("default"),
        send(json!({"type":"assistant","session_id":ID,"message":{"role":"assistant",
            "model":"claude-haiku-5-5","content":[{"type":"text","text":"Background."}]}})),
        send(json!({"type":"control_request","request_id":"probe","request":{"subtype":"unknown"}})),
        json!({"expect":{"type":"control_response","response":{"request_id":"probe"}}}),
        json!({"touch":"read"}),
        json!({"wait_for_file":"refused", "timeout_ms":30_000}),
        result(),
    ]);
    let mut script = work.script(steps, "manual", true);
    script["session"].as_object_mut().unwrap().remove("expect_argv");
    let mut core = work.open(&script, json!({"resume_session_id":ID}));
    session(&core, "awaiting_attestation", "ask");
    core.send(&json!({"type":"compact","command_id":"compact"}));
    status(&core, "compact", true);
    work.wait("exited");
    work.touch("queued");
    work.wait("read");
    work.touch("resume");
    let ended = until(&core, |frame| frame["kind"] == "turn_finished" && frame["data"]["outcome"] == "failed");
    assert_eq!(ended["data"]["error"]["code"], "turn_active", "{ended}");
    work.touch("refused");
    work.close_after_output(&mut core, true);
    finish(core, None, "compaction_behind_cli_turn");
}
