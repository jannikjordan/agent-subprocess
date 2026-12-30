//! Claude acknowledges but ignores a stop that comes before the `init` of a
//! later turn. The scripts of the fake CLI do the same.

use super::*;

/// The second turn of a chat up to its `init`: the stop arrives before it, is
/// answered and ignored, and is expected once more after it.
fn lost_stop(delay_ms: u64) -> Vec<Value> {
    let mut steps = initialize(Some("default"));
    steps.extend([
        user("one", "default"),
        init("default"),
        result(),
        user("two", ID),
        json!({"touch":"two-read"}),
    ]);
    steps.extend(interrupt(2));
    steps.extend([json!({"sleep_ms":delay_ms}), init("default")]);
    steps.push(expect(json!({"type":"control_request","request_id":"interrupt-2-again-1",
        "request":{"subtype":"interrupt"}})));
    steps
}

/// Run the first turn and stop the second one as soon as the CLI has it.
fn stop_second_turn(work: &Workspace, steps: Vec<Value>) -> Core {
    let mut core = work.open(&work.script(steps, "manual", false), json!({}));
    session(&core, "awaiting_attestation", "ask");
    prompt(&mut core, "one", "one");
    until(&core, |frame| frame["kind"] == "turn_finished");
    prompt(&mut core, "two", "two");
    work.wait("two-read");
    core.send(&json!({"type":"interrupt","command_id":"stop"}));
    core
}

fn turn_ends(core: &Core, expected: &str) {
    let frame = until(core, |frame| frame["kind"] == "turn_finished");
    assert_eq!(frame["data"]["outcome"], expected, "{frame}");
}

#[test]
fn claude_repeats_a_stop_it_ignored_before_init() {
    let work = Workspace::new();
    let mut steps = lost_stop(0);
    steps.extend([
        send(json!({"$template":"claude.control_success",
            "response":{"request_id":"interrupt-2-again-1"}})),
        send(json!({"$template":"claude.result_interrupted"})),
        user("three", ID),
        init("default"),
        result(),
    ]);
    let mut core = stop_second_turn(&work, steps);
    turn_ends(&core, "interrupted");
    prompt(&mut core, "three", "three");
    turn_ends(&core, "completed");
    work.close_after_output(&mut core, false);
    finish(core, None, "approval_request");
}

/// The 30 s of the first stop run on: a late `init` buys no more time.
#[test]
fn claude_unanswered_repeat_ends_the_session_at_the_first_stops_deadline() {
    let work = Workspace::new();
    let mut steps = lost_stop(10_000);
    steps.push(json!({"expect_eof":true, "timeout_ms":60_000}));
    let core = stop_second_turn(&work, steps);
    let stopped = std::time::Instant::now();
    // One wait of `GIVE_UP` is as long as the limit itself.
    let ended = loop {
        match core.next_line(2 * GIVE_UP) {
            Some(Line::Frame(frame)) if frame["type"] == "finished" => break frame,
            Some(Line::Frame(_)) => {}
            other => panic!("no end of the session: {other:?}"),
        }
    };
    assert_eq!(ended["session"]["error"]["code"], "provider_error", "{ended}");
    // Below 29 s the session ended for another reason than the limit.
    assert!((29..38).contains(&stopped.elapsed().as_secs()), "{:?}", stopped.elapsed());
}
