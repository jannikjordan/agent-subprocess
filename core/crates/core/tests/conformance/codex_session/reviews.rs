use super::*;

fn review(work: &Workspace, id: usize, completed: bool) -> Value {
    let phase = if completed { "completed" } else { "started" };
    let mut notification = note(
        &format!("item/autoApprovalReview/{phase}"),
        json!({
            "reviewId": format!("native-{id}"), "targetItemId": "item-1",
            "startedAtMs": 1765300000000_i64,
            "review": {"status": if completed { "denied" } else { "inProgress" }},
            "action":{"type":"command","source":"shell","command":"printf notes","cwd":work.cwd}
        }),
    );
    notification["send"]["emittedAtMs"] = json!(1765300000010_i64);
    if completed {
        notification["send"]["params"]["completedAtMs"] = json!(1765300000009_i64);
        notification["send"]["params"]["decisionSource"] = json!("agent");
    }
    notification
}

fn review_workspace() -> Workspace {
    let mut work = Workspace::new();
    work.env.push((
        hooks::PERMISSION_MODE_CANDIDATE.into(),
        "codex:auto_review".into(),
    ));
    work
}

fn start_review_turn(work: &Workspace, body: Vec<Value>) -> Core {
    let mut opened = attested(work, false);
    opened["result"]["approvalsReviewer"] = json!("auto_review");
    let mut steps = open_trusted(work, opened);
    steps
        .iter_mut()
        .find(|step| step["expect"]["method"] == "thread/start")
        .unwrap()["expect"]["params"]["approvalsReviewer"] = json!("auto_review");
    steps.extend([turn_start(7, TEXT), start_response()]);
    steps.extend(body);
    let mut scenario = script(steps);
    scenario["version"] = json!("codex-cli 0.177.0");
    let mut core = work.start(&scenario, json!({"approval_mode":"auto_review"}));
    await_mode(&core, "auto_review");
    send(&mut core, "send", TEXT);
    core
}

#[test]
fn codex_saturated_reviews_account_for_exact_discards_and_drain_a_native_refusal() {
    if hooks_ignored() {
        return;
    }
    let mut work = review_workspace();
    work.env.push((
        hooks::WRITER_GATE.into(),
        work.root.path.clone().into_os_string(),
    ));
    let capacity = super::super::super::common::runner_seconds("session_queue_frames") as usize;
    let mut steps = vec![
        json!({"wait_for_file":"writer-paused"}),
        command_request(&work, json!(0), json!(["accept", "decline"])),
    ];
    // The approval consumes one normal event slot. Progress can be dropped;
    // a counted verdict overflow must interrupt and settle the refusal.
    steps.extend((0..capacity - 1).map(|id| review(&work, id, true)));
    let interrupt =
        json!({"id":8,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN_ID}});
    let mut refusal = response(json!(0), json!({"decision":"decline"}));
    refusal["defer"] = json!([interrupt]);
    steps.extend([
        review(&work, capacity, false),
        review(&work, capacity, true),
        refusal,
        expect(interrupt),
        json!({"send":{"id":8,"result":{}}}),
        review(&work, capacity + 1, true),
        review(&work, capacity + 1, true),
        review(&work, capacity + 2, true),
        note(
            "turn/completed",
            json!({"turn":{"id":TURN_ID,"items":[],"status":"interrupted"}}),
        ),
        json!({"touch":"review-writes-settled"}),
    ]);
    let mut core = start_review_turn(&work, steps);
    work.wait("review-writes-settled");
    command(&mut core, json!({"type":"close","command_id":"close"}));
    work.touch("resume");

    let (mut verdicts, mut discards, mut drops, mut closes, mut done) = (0, 0, 0, 0, 0);
    let terminal = read_until(&core, |frame| {
        match frame["kind"].as_str() {
            Some("approval_review_completed") => {
                assert_eq!(frame["data"]["status"], "denied");
                verdicts += 1;
            }
            Some("notice") if frame["data"]["reason"] == "events_discarded" => {
                discards += frame["data"]["count"].as_u64().unwrap();
            }
            Some("notice") if frame["data"]["reason"] == "updates_dropped" => {
                drops += frame["data"]["count"].as_u64().unwrap();
            }
            Some("turn_finished") => {
                assert_eq!(frame["data"]["error"]["reason"], "event_backlog_full");
                done += 1;
            }
            Some("command_result") if frame["data"]["command_id"] == "close" => {
                assert_eq!(frame["data"]["outcome"], "accepted");
                closes += 1;
            }
            _ => {}
        }
        frame["type"] == "finished"
    });
    assert_eq!(terminal["session"]["status"], "closed");
    assert_eq!(
        (verdicts, discards, drops, closes, done),
        (capacity - 1, 3, 1, 1, 1)
    );
    assert!(matches!(core.next_line(GIVE_UP), Some(Line::Eof)));
    assert!(core.wait_exit(GIVE_UP).unwrap().success());
    work.records();
}

#[test]
fn codex_review_history_reports_two_distinct_discards_and_ignores_a_replay() {
    if hooks_ignored() {
        return;
    }
    let work = review_workspace();
    let (limit, batch) = (1024, 128);
    let mut steps = Vec::new();
    for boundary in (batch..=limit).step_by(batch) {
        steps.extend((boundary - batch..boundary).map(|id| review(&work, id, true)));
        steps.push(json!({"wait_for_file":format!("read-{boundary}")}));
    }
    steps.extend([
        review(&work, limit, true),
        expect(json!({"id":8,"method":"turn/interrupt","params":{"threadId":ID,"turnId":TURN_ID}})),
        json!({"send":{"id":8,"result":{}}}),
        review(&work, limit + 1, true),
        review(&work, limit, true),
        note(
            "turn/completed",
            json!({"turn":{"id":TURN_ID,"items":[],"status":"interrupted"}}),
        ),
        json!({"touch":"history-drained"}),
    ]);
    let mut core = start_review_turn(&work, steps);
    for boundary in (batch..=limit).step_by(batch) {
        for _ in 0..batch {
            assert_eq!(
                event(&core, "approval_review_completed")["data"]["status"],
                "denied"
            );
        }
        work.touch(&format!("read-{boundary}"));
    }
    let mut discards = 0;
    let mut account = |frame: &Value| {
        if frame["kind"] == "notice" && frame["data"]["reason"] == "events_discarded" {
            discards += frame["data"]["count"].as_u64().unwrap();
        }
        assert_ne!(frame["kind"], "approval_review_completed");
    };
    let turn = read_until(&core, |frame| {
        account(frame);
        frame["kind"] == "turn_finished"
    });
    assert_eq!(turn["data"]["error"]["reason"], "event_backlog_full");
    work.wait("history-drained");
    command(&mut core, json!({"type":"close","command_id":"close"}));
    let terminal = read_until(&core, |frame| {
        account(frame);
        frame["type"] == "finished"
    });
    assert_eq!(terminal["session"]["status"], "closed");
    assert_eq!(discards, 2);
    assert!(matches!(core.next_line(GIVE_UP), Some(Line::Eof)));
    assert!(core.wait_exit(GIVE_UP).unwrap().success());
    work.records();
}

#[test]
fn codex_review_over_action_budget_stays_ineligible_after_budget_is_freed() {
    if hooks_ignored() {
        return;
    }
    let work = review_workspace();
    let sized_review = |id, completed, target: &str, count| {
        let mut frame = review(&work, id, completed);
        let params = &mut frame["send"]["params"];
        params["targetItemId"] = json!(target);
        params["action"]["command"] = json!({"$repeat":"x","count":count});
        json!({"emit":frame["send"]})
    };
    let budget_holder =
        |completed| sized_review(1, completed, "budget-holder", 2 * 1024 * 1024 - 1024);
    let blocked = |completed| sized_review(2, completed, "item-1", 2048);
    let mut unrelated = review(&work, 3, true);
    unrelated["send"]["params"]["targetItemId"] = json!("unrelated");
    let core = start_review_turn(
        &work,
        vec![
            budget_holder(false),
            blocked(false),
            review(&work, 2, true),
            budget_holder(true),
            blocked(false),
            blocked(true),
            unrelated,
            completed(),
            json!({"touch":"budget-review-writes-settled"}),
        ],
    );
    let mut observed = Vec::new();
    let turn = read_until(&core, |frame| {
        if matches!(
            frame["kind"].as_str(),
            Some("approval_review_started" | "approval_review_completed")
        ) {
            observed.push((frame["kind"].clone(), frame["data"]["call_id"].clone()));
        }
        frame["kind"] == "turn_finished"
    });
    assert_eq!(turn["data"]["outcome"], "completed");
    assert_eq!(
        observed,
        [
            (json!("approval_review_started"), json!("budget-holder")),
            (json!("approval_review_completed"), json!("budget-holder")),
            (json!("approval_review_completed"), json!("unrelated")),
        ]
    );
    work.wait("budget-review-writes-settled");
    close(core);
    work.records();
}
