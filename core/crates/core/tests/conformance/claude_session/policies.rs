use super::super::policy_assertions::{self, Settlement};
use super::*;

fn workspace() -> Workspace {
    let mut work = Workspace::new();
    work.test_env(
        "AGENT_SUBPROCESS_CORE_TEST_FIXTURE_CLI",
        super::super::common::fake_cli().to_str().unwrap(),
    );
    work
}

fn start(work: &Workspace, policy: &str, body: Vec<Value>) -> Core {
    let mut steps = initialize(Some("default"));
    steps.extend([user("hello", "default"), init("default")]);
    steps.extend(body);
    let mut core = work.open(
        &work.script(steps, "manual", false),
        json!({"approval_policy":policy}),
    );
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "hello", "send");
    status(&core, "send", true);
    core
}

fn reply(core: &mut Core, card: &Value, command: &str, decision: &str) {
    assert!(
        card["data"]["decisions"]
            .as_array()
            .unwrap()
            .contains(&json!(decision))
    );
    core.send(&json!({"type":"approval_reply","command_id":command,
        "request_id":card["data"]["request_id"],"decision":decision}));
}

fn native(work: &Workspace, input: &Value, granted: bool) {
    let payload = if granted {
        json!({"behavior":"allow","updatedInput":input})
    } else {
        json!({"behavior":"deny","message":"Tool use was denied by the host."})
    };
    policy_assertions::native_reply(
        &work.records(),
        |x| x["type"] == "control_response" && x["response"]["request_id"] == TOOL,
        json!({"type":"control_response","response":{"request_id":TOOL,"subtype":"success","response":payload}}),
    );
    assert_eq!(work.root.path.join("effect").exists(), granted);
}

#[test]
fn policy_native_scope_and_incomplete_refusal_only_have_no_unoffered_grants() {
    if hooks_ignored() {
        return;
    }
    for policy in ["auto_approve", "auto_deny"] {
        // Claude has no native cancel-only offer. Incomplete tool cards offer deny and cancel.
        for scope in ["single", "question", "incomplete"] {
            let work = workspace();
            let input = if scope == "incomplete" {
                Value::Null
            } else {
                json!({"file_path":work.cwd.join("notes.txt"),"content":"Synthetic"})
            };
            let mut request = tool(&input);
            if scope == "question" {
                request = send(json!({"$template":"claude.ask_user_question"}));
            }
            let granted = scope == "single" && policy == "auto_approve";
            let decision = if granted { "allow" } else { "deny" };
            let mut body = vec![
                request,
                if granted {
                    response(TOOL, json!({"behavior":"allow","updatedInput":input}))
                } else {
                    deny(TOOL)
                },
            ];
            if granted {
                body.push(json!({"touch":"effect"}));
            }
            body.extend([json!({"touch":"native-settled"}), result()]);
            let mut core = start(&work, policy, body);
            let card = until(&core, |f| f["kind"] == "approval_request");
            policy_assertions::choice(&card, "allow", granted);
            if scope == "incomplete" {
                assert_eq!(card["data"]["decisions"], json!(["deny", "cancel"]));
                assert_eq!(card["data"]["preview_complete"], false);
            }
            if scope == "question" {
                policy_assertions::choice(&card, "answer", false);
            }
            reply(&mut core, &card, "decision", decision);
            let mut settled = Settlement::default();
            until(&core, |f| {
                settled.observe(f, &card, "decision", Some(decision), false);
                settled.complete()
            });
            work.wait("native-settled");
            work.close_after_output(&mut core, false);
            finish_with(core, None, |f| {
                settled.observe(f, &card, "decision", Some(decision), false)
            });
            settled.assert_once();
            native(&work, &input, granted);
        }
    }
}

#[test]
fn policy_changed_native_input_retires_queued_reply_without_effect() {
    if hooks_ignored() {
        return;
    }
    for policy in ["auto_approve", "auto_deny"] {
        let mut work = workspace();
        work.gate("claude-approval-write");
        let input = json!({"file_path":work.cwd.join("old.txt"),"content":"old"});
        let mut core = start(
            &work,
            policy,
            vec![
                tool(&input),
                json!({"wait_for_file":"change-input"}),
                // Reuse the native ID with different input while the original write is held.
                tool(&Value::Null),
                deny(TOOL),
                json!({"touch":"native-settled"}),
                result(),
            ],
        );
        let card = until(&core, |f| f["kind"] == "approval_request");
        reply(
            &mut core,
            &card,
            "queued",
            if policy == "auto_approve" {
                "allow"
            } else {
                "deny"
            },
        );
        work.wait("exited");
        work.touch("change-input");
        let mut old = Settlement::default();
        let next = until(&core, |f| {
            old.observe(f, &card, "queued", None, true);
            f["kind"] == "approval_request"
        });
        assert_ne!(card["data"]["request_id"], next["data"]["request_id"]);
        assert_eq!(next["data"]["decisions"], json!(["deny", "cancel"]));
        work.touch("resume");
        reply(&mut core, &next, "replacement", "deny");
        let mut replacement = Settlement::default();
        until(&core, |f| {
            old.observe(f, &card, "queued", None, true);
            replacement.observe(f, &next, "replacement", Some("deny"), false);
            old.complete() && replacement.complete()
        });
        work.close_after_output(&mut core, false);
        finish_with(core, None, |f| {
            old.observe(f, &card, "queued", None, true);
            replacement.observe(f, &next, "replacement", Some("deny"), false);
        });
        old.assert_once();
        replacement.assert_once();
        native(&work, &input, false);
    }
}

#[test]
fn native_stalled_interruption_without_chat_timer_settles() {
    if hooks_ignored() {
        return;
    }
    let work = workspace();
    let core = start(
        &work,
        "auto_deny",
        vec![
            json!({"touch":"native-running"}),
            expect(
                json!({"type":"control_request","request_id":"interrupt-1","request":{"subtype":"interrupt"}}),
            ),
            // Observe the request but provide neither acknowledgement nor turn completion.
            json!({"expect_eof":true,"timeout_ms":40000}),
            json!({"touch":"native-eof"}),
        ],
    );
    work.wait("native-running");
    policy_assertions::stalled_interrupt(core);
    work.wait("native-eof");
    assert!(work.records().iter().any(|r| r["completed"] == true));
    assert!(!work.root.path.join("effect").exists());
}
