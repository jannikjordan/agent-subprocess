use super::*;

#[test]
fn session_turn_usage_contract_explains_pending_discovery() {
    let contract = include_str!("../../../../../../../docs/reference/usage.md");
    let facts = contract.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(facts.contains("the route has no passing live receipt"));
    assert!(facts.contains("Events on that route can still carry a summary"));
}

fn sample(thread: &str, turn: &str, input: u64, cached: u64, output: u64) -> Value {
    json!({"send":{"method":"thread/tokenUsage/updated","params":{
        "threadId":thread,"turnId":turn,"tokenUsage":{
            "total":{"inputTokens":input,"cachedInputTokens":cached,"outputTokens":output,"reasoningOutputTokens":0},
            "last":{"inputTokens":0,"cachedInputTokens":0,"outputTokens":0,"reasoningOutputTokens":0},
        },
    }}})
}

fn start(id: u64, turn: &str) -> [Value; 2] {
    [
        turn_start(id, turn),
        json!({"send":{"id":id,"result":{"turn":{"id":turn,"status":"inProgress"}}}}),
    ]
}

fn tool(method: &str, id: &str, status: &str) -> Value {
    json!({"send":{"method":method,"params":{"threadId":ID,"turnId":"tools",
        "item":{"id":id,"type":"commandExecution","status":status,"command":"pwd",
            "aggregatedOutput":"","exitCode":0}}}})
}

fn done(turn: &str, status: &str) -> Value {
    json!({"send":{"method":"turn/completed","params":{"threadId":ID,"turn":{"id":turn,"status":status}}}})
}

fn usage(input: Option<u64>, cached: Option<u64>, output: u64, turns: Option<u64>) -> Value {
    json!({"input_tokens":input, "cached_input_tokens":cached, "output_tokens":output,
        "turns":turns, "reasoning_tokens":0, "cache_write_input_tokens":null, "tool_calls":null})
}

fn reading(core: &Core, kind: &str, turn: &str, expected: Value) -> Value {
    let frame = read_until(core, |frame| frame["kind"] == kind && frame["turn_id"] == turn);
    assert_eq!(frame["data"]["usage_summary"], expected, "{frame}");
    frame
}

#[test]
fn session_turn_usage_codex_replays_probe_order_and_late_cutoff() {
    if hooks_ignored() { return; }
    let work = Workspace::new();
    let mut reply = attested(&work, false);
    reply["result"]["thread"]["turns"] = json!([]);
    let mut steps = open_trusted(&work, reply);
    steps.extend(start(7, "text"));
    steps.extend([sample(ID, "text", 20000, 100, 5), done("text", "completed")]);
    steps.extend(start(8, "tools"));
    steps.extend([
        sample(ID, "tools", 41863, 200, 10),
        tool("item/started", "shell1", "inProgress"),
        tool("item/completed", "shell1", "completed"),
        sample(ID, "tools", 63440, 300, 15),
        tool("item/started", "shell2", "inProgress"),
        tool("item/completed", "shell2", "completed"),
        sample(ID, "tools", 85085, 400, 20),
        done("tools", "completed"),
    ]);
    steps.extend(start(9, "interrupt"));
    steps.extend([
        sample(ID, "interrupt", 85085, 400, 20),
        json!({"expect":{"id":10,"method":"turn/interrupt","params":{"threadId":ID,"turnId":"interrupt"}},"exact":true}),
        json!({"send":{"id":10,"result":{}}}),
        done("interrupt", "interrupted"),
    ]);
    steps.extend(start(11, "next"));
    steps.extend([sample(ID, "next", 106895, 500, 25), done("next", "completed")]);
    steps.extend([
        json!({"send":{"method":"turn/started","params":{"threadId":ID,"turn":{"id":"compact","status":"inProgress"}}}}),
        sample(ID, "compact", 106895, 500, 25),
        done("compact", "completed"),
    ]);
    steps.extend(start(12, "after-compact"));
    steps.extend([
        sample(ID, "after-compact", 128705, 600, 30),
        done("after-compact", "completed"),
        // The next send is a receipt that the immutable turn result reached the caller.
        turn_start(13, "after-late"),
        sample(ID, "after-compact", 128715, 600, 31),
        json!({"send":{"id":13,"result":{"turn":{"id":"after-late"}}}}),
        sample(OTHER_ID, "after-late", 999999, 999999, 999999),
        sample(ID, "after-late", 140000, 599, 35),
        sample(ID, "after-compact", 128720, 600, 31),
        done("after-late", "failed"),
    ]);
    steps.extend(start(14, "rebase"));
    steps.extend([sample(ID, "rebase", 140050, 700, 41), done("rebase", "failed")]);
    steps.extend(start(15, "repeat-failure"));
    steps.extend([sample(ID, "repeat-failure", 140050, 700, 41), done("repeat-failure", "failed")]);
    steps.extend(start(16, "repeat-success"));
    steps.extend([sample(ID, "repeat-success", 140050, 700, 41), done("repeat-success", "completed")]);

    steps.extend(start(17, "compacting"));
    steps.extend([
        json!({"send":{"method":"item/completed","params":{"threadId":ID,"turnId":"compacting",
            "item":{"type":"contextCompaction","id":"compaction"}}}}),
        sample(ID, "compacting", 140100, 710, 50),
        done("compacting", "completed"),
    ]);
    steps.extend(start(18, "compacted"));
    steps.extend([sample(ID, "compacted", 140190, 720, 55), done("compacted", "completed")]);

    let mut core = work.start(&script(steps), json!({}));
    await_mode(&core, "ask");
    send(&mut core, "text", "text");
    reading(&core, "turn_finished", "t1", usage(Some(20000), Some(100), 5, Some(1)));
    send(&mut core, "tools", "tools");
    for (delta, cached, output) in [(21863, 100, 5), (43440, 200, 10), (65085, 300, 15)] {
        let frame = reading(&core, "usage", "t2", usage(Some(delta), Some(cached), output, None));
        assert_eq!(frame["data"]["usage"]["input_tokens"], delta + 20000);
    }
    reading(&core, "turn_finished", "t2", usage(Some(65085), Some(300), 15, Some(1)));
    send(&mut core, "interrupt", "interrupt");
    reading(&core, "usage", "t3", Value::Null);
    core.send(&json!({"type":"interrupt","command_id":"stop"}));
    assert_eq!(reading(&core, "turn_finished", "t3", Value::Null)["data"]["outcome"], "interrupted");
    send(&mut core, "next", "next");
    reading(&core, "turn_finished", "t4", usage(Some(21810), Some(100), 5, Some(1)));
    send(&mut core, "after-compact", "after-compact");
    reading(&core, "turn_finished", "t5", usage(Some(21810), Some(100), 5, Some(1)));
    send(&mut core, "after-late", "after-late");
    reading(&core, "usage", "t5", usage(Some(21820), Some(100), 6, Some(1)));
    reading(&core, "usage", "t6", usage(Some(11285), None, 4, None));
    reading(&core, "turn_finished", "t6", usage(None, None, 4, None));
    send(&mut core, "rebase", "rebase");
    reading(&core, "turn_finished", "t7", usage(Some(50), None, 6, None));
    for (id, turn) in [("repeat-failure", "t8"), ("repeat-success", "t9")] {
        send(&mut core, id, id);
        reading(&core, "turn_finished", turn, Value::Null);
    }
    send(&mut core, "compacting", "compacting");
    reading(&core, "turn_finished", "t10", Value::Null);
    send(&mut core, "compacted", "compacted");
    reading(&core, "turn_finished", "t11", usage(Some(90), Some(10), 5, Some(1)));
    core.send(&json!({"type":"close","command_id":"close"}));
    finished(core, "closed", None, None);
}

fn cache_writes(mut reading: Value, count: u64) -> Value {
    reading["send"]["params"]["tokenUsage"]["total"]["cacheWriteInputTokens"] = json!(count);
    reading
}

#[test]
fn session_turn_usage_codex_resume_replays_without_history() {
    if hooks_ignored() { return; }
    for (replay, unowned_growth, expected) in [
        (Some(("completed", 85085, 400, 20, 7)), false, Some((21810, 100, 5, 6))),
        (Some(("stream-interrupt", 85085, 400, 20, 7)), false, Some((21810, 100, 5, 6))),
        (Some(("shell-interrupt", 90085, 450, 22, 10)), false, Some((16810, 50, 3, 3))),
        (Some(("completed", 85085, 400, 20, 7)), true, None),
        (None, false, None),
    ] {
        let work = Workspace::new();
        let reply = attested(&work, false);
        let mut steps = preflight(&work, work.trusted());
        steps.push(expect_thread(&work, true, false));
        // Ignore usage before the resume reply, and usage from another thread.
        steps.extend([sample(ID, "early", 70000, 300, 10), json!({"send":reply}),
            sample(OTHER_ID, "foreign", 900000, 900000, 900000)]);
        if let Some((id, input, cached, output, writes)) = replay {
            steps.push(cache_writes(sample(ID, id, input, cached, output), writes));
        }
        if unowned_growth {
            steps.push(sample(ID, "idle-goal", 85100, 400, 20));
        }
        steps.extend(resume_checks(&work));
        steps.extend(start(8, "resumed"));
        steps.extend([
            cache_writes(sample(ID, "resumed", 106895, 500, 25), 13),
            done("resumed", "completed"),
        ]);
        steps.extend(start(9, "again"));
        steps.extend([
            cache_writes(sample(ID, "again", 106925, 504, 31), 15),
            done("again", "completed"),
        ]);
        let mut core = work.start(&script(steps), json!({"resume_session_id":ID}));
        await_mode(&core, "ask");
        send(&mut core, "resumed", "resumed");
        let expected = expected.map_or(Value::Null, |(input, cached, output, writes)| {
            let mut summary = usage(Some(input), Some(cached), output, Some(1));
            summary["cache_write_input_tokens"] = json!(writes);
            summary
        });
        reading(&core, "turn_finished", "t1", expected);
        send(&mut core, "again", "again");
        let mut expected = usage(Some(30), Some(4), 6, Some(1));
        expected["cache_write_input_tokens"] = json!(2);
        reading(&core, "turn_finished", "t2", expected);
        core.send(&json!({"type":"close","command_id":"close"}));
        finished(core, "closed", None, None);
    }
}

#[test]
fn session_turn_usage_codex_idle_growth_closes_the_previous_turn() {
    if hooks_ignored() { return; }
    let work = Workspace::new();
    let mut reply = attested(&work, false);
    reply["result"]["thread"]["turns"] = json!([]);
    let mut steps = open_trusted(&work, reply);
    steps.extend(start(7, "previous"));
    steps.extend([sample(ID, "previous", 500, 80, 5), done("previous", "completed")]);
    steps.extend([
        sample(ID, "idle-goal", 530, 80, 6),
        sample(ID, "previous", 530, 80, 6),
    ]);
    steps.extend(start(8, "next"));
    steps.extend([sample(ID, "next", 610, 90, 8), done("next", "completed")]);
    steps.extend(start(9, "again"));
    steps.extend([sample(ID, "again", 640, 100, 12), done("again", "completed")]);
    let mut core = work.start(&script(steps), json!({}));
    await_mode(&core, "ask");
    send(&mut core, "previous", "previous");
    reading(&core, "turn_finished", "t1", usage(Some(500), Some(80), 5, Some(1)));
    send(&mut core, "next", "next");
    let terminal = read_until(&core, |frame| {
        assert!(frame["kind"] != "usage" || frame["turn_id"] != "t1", "{frame}");
        frame["kind"] == "turn_finished" && frame["turn_id"] == "t2"
    });
    assert!(terminal["data"]["usage_summary"].is_null(), "{terminal}");
    send(&mut core, "again", "again");
    reading(&core, "turn_finished", "t3", usage(Some(30), Some(10), 4, Some(1)));
    core.send(&json!({"type":"close","command_id":"close"}));
    finished(core, "closed", None, None);
}

#[test]
fn session_turn_usage_codex_mode_reopen_uses_the_same_replay() {
    if hooks_ignored() { return; }
    let work = Workspace::new();
    let mut reply = attested(&work, false);
    reply["result"]["thread"]["turns"] = json!([]);
    let mut steps = open_trusted(&work, reply);
    steps.extend(start(7, "previous"));
    steps.extend([sample(ID, "previous", 1200, 100, 10), done("previous", "completed")]);
    let mut core = work.start(&script(steps), json!({}));
    await_mode(&core, "ask");
    send(&mut core, "previous", "previous");
    reading(&core, "turn_finished", "t1", usage(Some(1200), Some(100), 10, Some(1)));

    let mut steps = preflight(&work, work.trusted());
    steps.extend([expect_thread(&work, true, true), json!({"send":attested(&work, true)})]);
    steps.push(sample(ID, "previous", 1200, 100, 10));
    steps.extend(resume_checks(&work));
    steps.extend(start(8, "plan"));
    steps.extend([sample(ID, "plan", 1300, 105, 18), done("plan", "completed")]);
    work.replace(&script(steps));
    core.send(&json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}));
    await_mode(&core, "plan");
    send(&mut core, "plan", "plan");
    reading(&core, "turn_finished", "t2", usage(Some(100), Some(5), 8, Some(1)));
    core.send(&json!({"type":"close","command_id":"close"}));
    finished(core, "closed", None, None);
}

#[test]
fn session_turn_usage_codex_ahead_of_own_total_requires_rebase() {
    if hooks_ignored() { return; }
    for foreign_turn in ["unowned", "previous"] {
        let work = Workspace::new();
        let mut reply = attested(&work, false);
        reply["result"]["thread"]["turns"] = json!([]);
        let mut steps = open_trusted(&work, reply);
        steps.extend(start(7, "previous"));
        steps.extend([sample(ID, "previous", 100, 0, 5), done("previous", "completed")]);
        steps.extend(start(8, "current"));
        steps.extend([
            sample(ID, "current", 140, 0, 8),
            sample(ID, foreign_turn, 150, 0, 8),
            done("current", "completed"),
        ]);
        steps.extend(start(9, "next"));
        steps.extend([sample(ID, "next", 180, 0, 12), done("next", "completed")]);
        steps.extend(start(10, "rebased"));
        steps.extend([sample(ID, "rebased", 200, 0, 15), done("rebased", "completed")]);

        let mut core = work.start(&script(steps), json!({}));
        await_mode(&core, "ask");
        send(&mut core, "previous", "previous");
        reading(&core, "turn_finished", "t1", usage(Some(100), Some(0), 5, Some(1)));
        send(&mut core, "current", "current");
        read_until(&core, |frame| frame["kind"] == "turn_finished" && frame["turn_id"] == "t2");
        send(&mut core, "next", "next");
        reading(&core, "turn_finished", "t3", usage(None, Some(0), 4, Some(1)));
        send(&mut core, "rebased", "rebased");
        reading(&core, "turn_finished", "t4", usage(Some(20), Some(0), 3, Some(1)));
        core.send(&json!({"type":"close","command_id":"close"}));
        finished(core, "closed", None, None);
    }
}
