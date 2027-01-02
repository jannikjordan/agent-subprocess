use super::{review, *};

// Release conformance runs ignore debug timeout overrides.
fn completion_delay() -> Value {
    json!({"sleep_ms": if hooks_ignored() { 0 } else { 600 }})
}

const FOREIGN_ID: &str = "00000000-0000-4000-8000-000000000c1b";

fn elevated_workspace() -> Workspace {
    let mut work = Workspace::new();
    work.test_env(RESERVED, "1");
    work
}

fn request(mode: &str, resume: bool) -> Value {
    let mut extra = json!({"approval_mode":mode,"env_passthrough":[KEY]});
    if mode == "full_access" {
        extra["acknowledge_unrestricted"] = json!(true);
    }
    if resume {
        extra["resume_session_id"] = json!(ID);
        extra["model"] = json!("claude-haiku-5-5");
    }
    extra
}

fn launches(work: &Workspace) -> Vec<Value> {
    work.records()
        .into_iter()
        .filter(|entry| entry["kind"] == "session" && entry.get("argv").is_some())
        .collect()
}

fn user_frames(work: &Workspace) -> Vec<Value> {
    work.records()
        .into_iter()
        .map(|mut entry| entry["received"].take())
        .filter(|frame| frame["type"] == "user")
        .collect()
}

#[test]
fn claude_elevated_modes_select_native_argv_on_open_and_resume() {
    if hooks_ignored() {
        return;
    }
    for (mode, native) in [
        ("auto_review", "auto"),
        ("full_access", "bypassPermissions"),
    ] {
        for resume in [false, true] {
            let work = elevated_workspace();
            let mut steps = initialize(Some(native));
            steps.extend([
                user("hello", if resume { ID } else { "default" }),
                init(native),
                result(),
            ]);
            let script = work.script(steps, native, resume);
            let mut core = work.open(&script, request(mode, resume));
            session(&core, "awaiting_attestation", mode);
            prompt(&mut core, "hello", "turn");
            assert_eq!(
                session(&core, "attested", mode)["data"]["native_session_id"],
                ID
            );
            let turn = until(&core, |frame| frame["kind"] == "turn_finished");
            assert_eq!(turn["data"]["outcome"], "completed");
            work.close_after_output(&mut core, resume);
            finish(core, None, "approval_request");
            let actual = launches(&work);
            assert_eq!(actual.len(), 1);
            assert_eq!(
                actual[0]["argv"],
                script["session"]["expect_argv"]["equals"]
            );
            assert_eq!(actual[0]["env"][KEY], SECRET);
            assert!(actual[0]["env"][RESERVED].is_null());
        }
    }
}

#[test]
fn claude_cold_resume_needs_initialize_mode_even_with_a_later_bypass_report() {
    let work = Workspace::new();
    let mut steps = initialize(None);
    steps.extend([
        json!({"wait_for_file":"release-late-init"}),
        init("bypassPermissions"),
    ]);
    let script = work.script(steps, "manual", true);
    let mut core = work.open(&script, request("ask", true));
    prompt(&mut core, "must stay in core", "queued");
    finish_with(core, Some("unsupported_setting"), |frame| {
        if frame["kind"] == "session" {
            // Expose the regression on the provider wire before releasing its late report.
            assert!(super::super::super::common::eventually(GIVE_UP, || {
                !user_frames(&work).is_empty()
            }));
            work.touch("release-late-init");
            panic!("provider received a user frame before attestation");
        }
    });
    assert_eq!(launches(&work).len(), 1);
    assert!(
        work.records()
            .iter()
            .any(|entry| entry["received"]["request"]["subtype"] == "initialize")
    );
    assert!(user_frames(&work).is_empty());
}

#[test]
fn claude_elevated_modes_refuse_ambiguous_initialize_reports_before_user_input() {
    for (mode, native, actual) in [
        ("auto_review", "auto", None),
        ("auto_review", "auto", Some("default")),
        ("full_access", "bypassPermissions", None),
        ("full_access", "bypassPermissions", Some("unknown")),
        ("full_access", "bypassPermissions", Some("auto")),
    ] {
        let work = elevated_workspace();
        let mut steps = initialize(actual);
        steps.insert(1, init(native));
        let mut core = work.open(&work.script(steps, native, false), request(mode, false));
        prompt(&mut core, "must stay in core", "queued");
        finish(core, Some("unsupported_setting"), "session");
        assert_eq!(launches(&work).len(), 1);
        assert!(user_frames(&work).is_empty());
    }
}

fn mode_status(mode: &str) -> Value {
    send(json!({"$template":"claude.system_status","status":null,"permissionMode":mode}))
}

#[test]
fn claude_early_elevated_init_claims_the_session_before_user_input() {
    if hooks_ignored() {
        return;
    }
    for before_response in [true, false] {
        let work = elevated_workspace();
        let mut holder = work.open(
            &work.script(initialize(Some("default")), "manual", true),
            request("ask", true),
        );
        session(&holder, "awaiting_attestation", "ask");
        work.wait_for_output(true);

        let mut steps = initialize(Some("auto"));
        let response = steps.pop().unwrap()["send"].clone();
        let early = json!({"type":"system","subtype":"init","session_id":ID,
            "permissionMode":"auto","cwd":work.cwd,"model":"claude-haiku-5-5"});
        let (first, second) = if before_response {
            (early, response)
        } else {
            (response, early)
        };
        steps.push(json!({"stdout":format!("{first}\n{second}\n")}));
        let mut contender = work.open(
            &work.script(steps, "auto", false),
            request("auto_review", false),
        );
        prompt(&mut contender, "must stay in core", "queued");
        finish(contender, Some("session_busy"), "approval_request");
        assert_eq!(launches(&work).len(), 2);
        assert!(user_frames(&work).is_empty());

        work.close_after_output(&mut holder, true);
        finish(holder, None, "approval_request");
    }
}

#[test]
fn claude_startup_attestation_failure_flushes_refusals_before_eof() {
    let mut steps = initialize(Some("auto"));
    let response = steps.pop().unwrap();
    let approval = json!({"type":"control_request","request_id":TOOL,"request":{
        "subtype":"can_use_tool","tool_name":"Write","tool_use_id":"startup-tool",
        "input":{"file_path":"notes.txt"},
    }});
    let drift = json!({"type":"system","subtype":"status","status":null,
        "permissionMode":"auto","session_id":ID});
    // Keep the refusal queued when the reader observes either mismatch.
    for rejected_report in [&response["send"], &drift] {
        for close_stdout in [false, true] {
            let work = Workspace::new();
            eprintln!("startup refusal: report={rejected_report}, close_stdout={close_stdout}");
            let mut steps = steps.clone();
            steps.push(json!({"stdout":format!("{approval}\n{rejected_report}\n")}));
            if close_stdout {
                steps.push(json!({"close_stdout":true}));
            }
            // Model a loaded host after the refusal has already reached stdin.
            steps.extend([completion_delay(), deny(TOOL), json!({"expect_eof":true})]);
            let mut core = work.open(&work.script(steps, "manual", false), request("ask", false));
            prompt(&mut core, "must stay in core", "queued");
            finish_with(core, Some("unsupported_setting"), |frame| {
                assert_ne!(frame["kind"], "session", "{frame}");
                assert_ne!(frame["kind"], "turn_started", "{frame}");
            });
            eprintln!(
                "startup refusal observations: {}",
                fs::read_to_string(work.root.path.join("claude.observations.jsonl"))
                    .unwrap_or_default()
            );
            let records = work.records();
            let input: Vec<_> = records
                .iter()
                .filter(|entry| {
                    entry.get("received").is_some()
                        || entry.get("received_invalid").is_some()
                        || entry["stdin_eof"] == true
                })
                .collect();
            // The refusal arrives before the input ends, and nothing else does.
            let end = input.get(2);
            assert!((2..=3).contains(&input.len()), "{records:?}");
            assert!(end.is_some() || !end_records_due(), "{records:?}");
            assert_eq!(input[0]["received"], initialize(None)[0]["expect"]);
            assert_eq!(input[1]["received"], deny(TOOL)["expect"]);
            assert!(end.is_none_or(|end| end["stdin_eof"] == true), "{records:?}");
            if end_records_due() {
                assert!(
                    records.iter().any(|entry| entry["completed"] == true),
                    "{records:?}"
                );
            }
            assert!(user_frames(&work).is_empty());
        }
    }
}

#[test]
fn claude_mode_drift_denies_held_published_and_arriving_approvals() {
    if hooks_ignored() {
        return;
    }
    let mut foreign_init = init("auto");
    foreign_init["send"]["session_id"] = json!(FOREIGN_ID);
    for (published, drift) in [
        (true, mode_status("default")),
        (false, init("bypassPermissions")),
        (false, foreign_init.clone()),
        (true, foreign_init),
    ] {
        let work = elevated_workspace();
        let input = json!({"file_path":"notes.txt"});
        let mut steps = initialize(Some("auto"));
        if !published {
            // Even a matching pre-turn init cannot release first-turn grants.
            steps.insert(1, init("auto"));
        }
        steps.push(user("hello", if published { "default" } else { ID }));
        if published {
            steps.extend([init("auto"), template("system_status"), mode_status("auto")]);
        }
        steps.push(tool(&input));
        if published {
            steps.push(json!({"wait_for_file":"drift"}));
        }
        steps.push(drift);
        let [interrupt_request, interrupt_ack] = interrupt(1);
        let mut arriving = tool(&input);
        arriving["send"]["request_id"] = json!("after-drift");
        steps.extend([
            deny(TOOL),
            interrupt_request,
            arriving,
            deny("after-drift"),
            interrupt_ack,
            result(),
            // Delay recording completion after the adapter has seen the result.
            completion_delay(),
        ]);
        let script = work.script(steps, "auto", false);
        let mut core = work.open(&script, request("auto_review", false));
        let ready = session(&core, "awaiting_attestation", "auto_review");
        if !published {
            assert_eq!(ready["data"]["native_session_id"], ID);
        }
        prompt(&mut core, "hello", "turn");
        if published {
            assert_eq!(approval(&core)["kind"], "tool");
            work.touch("drift");
        }
        let mut settled = false;
        finish_with(core, Some("unsupported_setting"), |frame| {
            assert_ne!(frame["kind"], "approval_request", "{frame}");
            if frame["kind"] == "turn_finished" {
                assert!(!settled);
                assert_eq!(frame["data"]["outcome"], "failed", "{frame}");
                assert_eq!(
                    frame["data"]["error"]["code"], "unsupported_setting",
                    "{frame}"
                );
                settled = true;
            }
        });
        assert!(settled);
        let records = work.records();
        assert!(
            records.iter().any(|entry| entry["completed"] == true),
            "{records:?}"
        );
        assert_eq!(user_frames(&work).len(), 1);
    }
}

#[test]
fn claude_reopens_opt_in_modes_with_the_same_claim_and_fresh_approvals() {
    if hooks_ignored() {
        return;
    }
    let mut work = elevated_workspace();
    work.gate("claude-reopen-config-checked");
    let input = json!({"file_path":"notes.txt","content":"synthetic"});
    let mut first = initialize(Some("auto"));
    first.extend([
        user("one", "default"), init("auto"),
        send(json!({"$template":"claude.ask_user_question","request_id":"question"})),
        response("question", json!({"behavior":"allow","updatedInput":{
            "questions":[{"header":"Color","question":"Which color?","multiSelect":false,
                "options":[{"label":"Red","description":"Warm"},{"label":"Blue","description":"Cool"}]}],
            "answers":{"Which color?":"Blue"},
        }})),
        json!({"wait_for_file":"offer-pending"}), tool(&input),
        json!({"wait_for_file":"end-first-turn"}), result(), deny(TOOL),
    ]);
    let mut core = work.open(
        &work.script(first, "auto", false),
        request("auto_review", false),
    );
    session(&core, "awaiting_attestation", "auto_review");
    prompt(&mut core, "one", "first");
    let question = approval(&core);
    assert_eq!(question["kind"], "question");
    core.send(
        &json!({"type":"approval_reply","command_id":"answer","request_id":question["request_id"],
        "decision":"answer","answers":{"Which color?":"Blue"}}),
    );
    status(&core, "answer", true);
    work.touch("offer-pending");
    let prior = approval(&core);
    assert_eq!(prior["kind"], "tool");
    work.touch("end-first-turn");
    let resolved = until(&core, |frame| {
        frame["kind"] == "approval_resolved" && frame["data"]["request_id"] == prior["request_id"]
    });
    assert_eq!(resolved["data"]["reason"], "turn_ended");
    assert_eq!(resolved["data"]["decision"], "deny");
    until(&core, |frame| frame["kind"] == "turn_finished");
    work.wait_for_output(false);

    let mut reopened = initialize_rename_in("bypassPermissions");
    reopened.extend([
        user("two", ID),
        tool(&input),
        init("bypassPermissions"),
        deny(TOOL),
        assistant(json!([call("unprompted", "Write", input)])),
        tool_result(
            "unprompted",
            "Created",
            false,
            json!({"filePath":"notes.txt","type":"create",
            "content":"synthetic","structuredPatch":[]}),
        ),
        result(),
        user("/rename Bypass title", ID),
        review::title_frame("session_title_changed", "Bypass title", "mode-title-notice"),
        review::title_frame("result_renamed", "Bypass title", "mode-title-receipt"),
    ]);
    let script = work.script(reopened, "bypassPermissions", true);
    let contender = work.open_request(&script, request("full_access", true));
    core.send(
        &json!({"type":"set_mode","command_id":"mode","approval_mode":"full_access",
        "acknowledge_unrestricted":true}),
    );
    work.wait("exited");
    assert!(
        work.records()
            .iter()
            .any(|entry| entry["completed"] == true)
    );
    assert_eq!(launches(&work).len(), 1);
    let mut other = work.core();
    other.hello();
    other.send(&contender);
    finish(other, Some("session_busy"), "session");
    assert_eq!(launches(&work).len(), 1);
    work.touch("resume");
    status(&core, "mode", true);
    prompt(&mut core, "two", "second");
    let mut attested = false;
    let next = until(&core, |frame| {
        if frame["kind"] == "session" && frame["data"]["state"] == "attested" {
            assert_eq!(frame["data"]["native_session_id"], ID);
            assert_eq!(frame["data"]["approval_mode"], "full_access");
            attested = true;
        }
        frame["kind"] == "approval_request"
    });
    assert!(attested);
    assert_ne!(prior["request_id"], next["data"]["request_id"]);
    core.send(&json!({"type":"approval_reply","command_id":"stale","request_id":prior["request_id"],"decision":"allow"}));
    assert_eq!(
        status(&core, "stale", false)["error"]["reason"],
        "request_not_pending"
    );
    core.send(&json!({"type":"approval_reply","command_id":"deny","request_id":next["data"]["request_id"],"decision":"deny"}));
    let mut tool_states = Vec::new();
    let turn = until(&core, |frame| {
        assert_ne!(frame["kind"], "approval_request", "{frame}");
        if frame["kind"] == "tool_call" && frame["data"]["call_id"] == "unprompted" {
            tool_states.push(frame["data"]["status"].clone());
        }
        frame["kind"] == "turn_finished"
    });
    assert_eq!(turn["data"]["outcome"], "completed");
    assert_eq!(tool_states, [json!("started"), json!("completed")]);
    review::rename(&mut core, "rename", "Bypass title");
    review::confirmed_title(&core, "rename", "Bypass title");
    work.close_after_output(&mut core, true);
    finish(core, None, "approval_request");
    let actual = launches(&work);
    assert_eq!(actual.len(), 2);
    assert_eq!(
        actual[1]["argv"],
        script["session"]["expect_argv"]["equals"]
    );
    assert!(actual[1]["env"][RESERVED].is_null());
    assert_eq!(
        work.records()
            .iter()
            .filter(|entry| entry["completed"] == true)
            .count(),
        2
    );
}

#[test]
fn claude_reopen_refuses_missing_initialize_mode_before_next_user_input() {
    if hooks_ignored() {
        return;
    }
    let work = elevated_workspace();
    let mut first = initialize(Some("bypassPermissions"));
    first.extend([user("one", "default"), init("bypassPermissions"), result()]);
    let mut core = work.open(
        &work.script(first, "bypassPermissions", false),
        request("full_access", false),
    );
    session(&core, "awaiting_attestation", "full_access");
    prompt(&mut core, "one", "first");
    until(&core, |frame| frame["kind"] == "turn_finished");
    work.wait_for_output(false);

    let reopened = initialize(None);
    work.open_request(&work.script(reopened, "manual", true), request("ask", true));
    core.send(&json!({"type":"set_mode","command_id":"mode","approval_mode":"ask"}));
    prompt(&mut core, "must stay in core", "queued");
    let mut mode_rejected = false;
    finish_with(core, Some("unsupported_setting"), |frame| {
        assert_ne!(frame["kind"], "session", "{frame}");
        if frame["data"]["command_id"] == "mode" {
            assert_eq!(frame["data"]["error"]["code"], "unsupported_setting");
            mode_rejected = true;
        }
    });
    assert!(mode_rejected);
    assert_eq!(launches(&work).len(), 2);
    assert_eq!(user_frames(&work).len(), 1);
}
