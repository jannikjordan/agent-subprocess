use super::*;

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

#[test]
fn session_turn_usage_codex_cold_resume_needs_the_final_completed_turn() {
    if hooks_ignored() { return; }
    for (status, replay_thread, replay_turn) in [
        ("completed", ID, Some("history")),
        ("completed", ID, None),
        ("completed", OTHER_ID, Some("history")),
        ("completed", ID, Some("foreign")),
        ("interrupted", ID, Some("history")),
        ("interrupted", ID, Some("older")),
    ] {
        let work = Workspace::new();
        let mut reply = attested(&work, false);
        reply["result"]["thread"]["turns"] = json!([
            {"id":"older","status":"completed"},{"id":"history","status":status},
        ]);
        let mut steps = preflight(&work, work.trusted());
        steps.extend([expect_cold_open(&work, true), json!({"send":reply})]);
        if let Some(replay) = replay_turn {
            steps.push(sample(replay_thread, replay, 500, 50, 5));
        }
        steps.extend(resume_checks(&work));
        steps.extend(start(8, "resumed"));
        steps.extend([sample(ID, "resumed", 580, 70, 9), done("resumed", "completed")]);
        steps.extend(start(9, "again"));
        steps.extend([sample(ID, "again", 610, 74, 15), done("again", "completed")]);
        let mut core = work.start(&script(steps), json!({"resume_session_id":ID}));
        await_mode(&core, "ask");
        send(&mut core, "resumed", "resumed");
        let expected = if status == "completed" && replay_thread == ID && replay_turn == Some("history") {
            usage(Some(80), Some(20), 4, Some(1))
        } else {
            Value::Null
        };
        reading(&core, "turn_finished", "t1", expected);
        send(&mut core, "again", "again");
        reading(&core, "turn_finished", "t2", usage(Some(30), Some(4), 6, Some(1)));
        core.send(&json!({"type":"close","command_id":"close"}));
        finished(core, "closed", None, None);
    }
}
