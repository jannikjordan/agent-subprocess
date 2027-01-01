use super::*;

/// Turns that end while `compact()` waits for its store check can use up the
/// history: the request is then not sent.
#[test]
fn codex_asks_the_turn_history_again_before_it_sends_a_compaction() {
    if hooks_ignored() {
        return;
    }
    let mut work = Workspace::new();
    work.env.push((
        hooks::EXIT_GATE.into(),
        format!("store-send:{}", work.root.path.display()).into(),
    ));
    let mut steps = open_trusted(&work, attested(&work, false));
    steps.push(json!({"wait_for_file":"exited", "timeout_ms":30_000}));
    // One write: the fake CLI rewrites its whole log for each step.
    let turns: Vec<String> = (0..=4096)
        .map(|number| {
            json!({"method":"turn/completed","params":{"threadId":ID,
                "turn":{"id":format!("turn-{number}"),"status":"completed"}}})
            .to_string()
        })
        .collect();
    steps.push(json!({"send_raw":turns.join("\n")}));
    steps.push(json!({"send":{"method":"thread/name/updated","params":{"threadId":ID,"threadName":"read"}}}));
    let mut core = work.start(&script(steps), json!({}));
    await_mode(&core, "ask");
    core.send(&json!({"type":"compact","command_id":"compact"}));
    read_until(&core, |frame| frame["kind"] == "title" && frame["data"]["title"] == "read");
    work.touch("resume");
    let ended = read_until(&core, |frame| frame["kind"] == "turn_finished");
    assert_eq!(ended["data"]["error"]["code"], "unsupported_operation", "{ended}");
    core.send(&json!({"type":"close","command_id":"close"}));
    finished(core, "closed", None, None);
    assert!(!work.methods().iter().any(|name| name == "thread/compact/start"));
}
