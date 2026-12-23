use super::*;

const CANARY: &str = "canary@example.invalid";

fn account(mode: Value, plan: &str) -> Value {
    json!({"send":{"method":"account/updated","params":{"authMode":mode,"planType":plan,"email":CANARY}}})
}

fn chatgpt() -> Value {
    account(json!("chatgpt"), "plus")
}

fn login() -> Value {
    json!({"send":{"method":"account/login/completed","params":{"loginId":CANARY,"success":true}}})
}

/// A notice without params, which `null` also decodes to.
fn empty(method: &str) -> Value {
    json!({"send":{"method":method,"params":null}})
}

fn error(info: &str, retry: bool) -> Value {
    json!({"send":{"method":"error","params":{"threadId":ID,"turnId":"first","willRetry":retry,
        "error":{"message":CANARY,"codexErrorInfo":info}}}})
}

fn renamed(title: &str) -> Value {
    json!({"send":{"method":"thread/name/updated","params":{"threadId":ID,"threadName":title}}})
}

fn settings(work: &Workspace, provider: &str) -> Value {
    let opened = attested(work, false)["result"].clone();
    json!({"send":{"method":"thread/settings/updated","params":{"threadId":ID,"threadSettings":{
        "cwd":work.cwd,"model":MODEL,"modelProvider":provider,"effort":EFFORT,
        "approvalPolicy":opened["approvalPolicy"],"approvalsReviewer":opened["approvalsReviewer"],
        "sandboxPolicy":opened["sandbox"],"activePermissionProfile":null,
        "environments":opened["thread"]["environments"],
    }}}})
}

fn reply(work: &Workspace, plan: bool, provider: Option<&str>) -> Value {
    let mut reply = attested(work, plan);
    if let Some(provider) = provider {
        reply["result"]["modelProvider"] = json!(provider);
        reply["result"]["thread"]["modelProvider"] = json!(provider);
    }
    reply
}

/// End one turn, then report `late` behind a title that the caller can await.
fn turn(id: u64, name: &str, during: Vec<Value>, end: Value, late: Vec<Value>) -> Vec<Value> {
    let mut steps = vec![
        turn_start(id, name),
        json!({"send":{"id":id,"result":{"turn":{"id":name,"status":"inProgress"}}}}),
    ];
    steps.extend(during);
    steps.push(json!({"send":{"method":"turn/completed","params":{"threadId":ID,"turn":end}}}));
    steps.extend(late);
    steps.push(renamed(name));
    steps
}

fn completed(name: &str) -> Value {
    json!({"id":name,"status":"completed"})
}

fn play(core: &mut Core, name: &str) {
    send(core, name, name);
    read_until(core, |frame| frame["kind"] == "title" && frame["data"]["title"] == name);
}

/// Return the terminal session record. No frame may carry account data.
fn record(mut core: Core) -> Value {
    let frame = read_until(&core, |frame| {
        assert!(!frame.to_string().contains(CANARY), "{frame}");
        frame["type"] == "finished"
    });
    assert!(!frame.to_string().contains(CANARY), "{frame}");
    assert!(!frame.to_string().contains("plus"), "{frame}");
    assert!(core.wait_exit(GIVE_UP).unwrap().success());
    frame["session"].clone()
}

fn close(mut core: Core) -> Value {
    core.send(&json!({"type":"close","command_id":"close"}));
    let record = record(core);
    assert_eq!(record["status"], "closed", "{record}");
    record
}

#[test]
fn codex_chat_reports_only_a_consistent_subscription() {
    if hooks_ignored() { return; }
    let unauthorized = json!({"id":"first","status":"failed",
        "error":{"message":CANARY,"codexErrorInfo":"unauthorized"}});
    let overloaded = json!({"id":"first","status":"failed",
        "error":{"message":CANARY,"codexErrorInfo":"serverOverloaded"}});
    for (name, route, before, during, end, late, expected) in [
        ("reported before the thread", Some("openai"), vec![chatgpt()], vec![], None, vec![], true),
        ("reported during the turn", Some("openai"), vec![], vec![chatgpt()], None, vec![], true),
        ("reported again", Some("openai"), vec![chatgpt()], vec![chatgpt()], None, vec![], true),
        ("another turn failure", Some("openai"), vec![chatgpt()], vec![], Some(overloaded), vec![], true),
        ("never reported", Some("openai"), vec![], vec![], None, vec![], false),
        ("another provider", Some("synthetic"), vec![chatgpt()], vec![], None, vec![], false),
        ("no provider", None, vec![chatgpt()], vec![], None, vec![], false),
        ("api key", Some("openai"), vec![account(json!("apikey"), "plus")], vec![], None, vec![], false),
        ("external tokens", Some("openai"), vec![account(json!("chatgptAuthTokens"), "plus")], vec![], None, vec![], false),
        ("unsupported plan", Some("openai"), vec![account(json!("chatgpt"), "free")], vec![], None, vec![], false),
        ("signed out", Some("openai"), vec![chatgpt()], vec![account(Value::Null, "plus")], None, vec![], false),
        ("changed to a key", Some("openai"), vec![chatgpt()], vec![account(json!("apikey"), "plus")], None, vec![], false),
        ("changed plan", Some("openai"), vec![chatgpt()], vec![account(json!("chatgpt"), "pro")], None, vec![], false),
        ("empty update", Some("openai"), vec![chatgpt()], vec![empty("account/updated")], None, vec![], false),
        ("empty login", Some("openai"), vec![chatgpt()], vec![empty("account/login/completed")], None, vec![], false),
        ("changed back", Some("openai"), vec![chatgpt()], vec![login(), chatgpt()], None, vec![], false),
        ("login after the turn", Some("openai"), vec![chatgpt()], vec![], None, vec![login()], false),
        ("rejected sign-in", Some("openai"), vec![chatgpt()], vec![], Some(unauthorized), vec![], false),
    ] {
        let work = Workspace::new();
        let mut steps = open_trusted(&work, reply(&work, false, route));
        // Codex reports the account on its own at any point of the startup.
        let sent = steps.iter().position(|step| step["send"]["id"] == 4).unwrap();
        steps.splice(sent..sent, before);
        steps.extend(turn(7, "first", during, end.unwrap_or_else(|| completed("first")), late));
        let mut core = work.start(&script(steps), json!({}));
        await_mode(&core, "ask");
        play(&mut core, "first");
        let record = close(core);
        assert_eq!(
            record.get("auth_source"),
            expected.then(|| json!("subscription")).as_ref(),
            "{name}: {record}"
        );
        // A chat never asks for the account.
        assert!(!work.methods().iter().any(|method| method.starts_with("account/")), "{name}");
    }
}

#[test]
fn codex_chat_keeps_account_notices_from_the_handshake() {
    if hooks_ignored() { return; }
    for (early, expected) in [(vec![chatgpt()], true), (vec![chatgpt(), login()], false)] {
        let work = Workspace::new();
        let mut steps = open_trusted(&work, reply(&work, false, Some("openai")));
        steps.splice(1..1, early);
        steps.extend(turn(7, "first", vec![], completed("first"), vec![]));
        let mut core = work.start(&script(steps), json!({}));
        await_mode(&core, "ask");
        play(&mut core, "first");
        let record = close(core);
        assert_eq!(
            record.get("auth_source"),
            expected.then(|| json!("subscription")).as_ref(),
            "{record}"
        );
    }
}

#[test]
fn codex_chat_drops_the_subscription_with_its_provider() {
    if hooks_ignored() { return; }
    for (provider, expected) in [("openai", true), ("synthetic", false)] {
        let work = Workspace::new();
        let mut steps = open_trusted(&work, reply(&work, false, Some("openai")));
        steps.push(chatgpt());
        steps.extend(turn(7, "first", vec![settings(&work, provider)], completed("first"), vec![]));
        let mut core = work.start(&script(steps), json!({}));
        await_mode(&core, "ask");
        play(&mut core, "first");
        let record = close(core);
        assert_eq!(
            record.get("auth_source"),
            expected.then(|| json!("subscription")).as_ref(),
            "{provider}: {record}"
        );
    }
}

#[test]
fn codex_chat_failures_keep_a_contradicted_account_absent() {
    if hooks_ignored() { return; }
    for (contradiction, ending, status) in [
        (None, "cancel", "cancelled"),
        (Some(login()), "cancel", "cancelled"),
        (None, "exit", "failed"),
        (Some(account(json!("apikey"), "plus")), "exit", "failed"),
        (None, "drift", "failed"),
        (Some(login()), "drift", "failed"),
        (None, "invalid", "failed"),
    ] {
        let work = Workspace::new();
        let mut steps = open_trusted(&work, reply(&work, false, Some("openai")));
        steps.push(chatgpt());
        steps.extend(turn(7, "first", vec![], completed("first"), contradiction.clone().into_iter().collect()));
        steps.push(json!({"wait_for_file":"ending"}));
        match ending {
            "exit" => steps.push(json!({"exit":3})),
            "drift" => steps.push(json!({"send":{"method":"thread/settings/updated",
                "params":{"threadId":ID,"threadSettings":{"cwd":"","modelProvider":"openai"}}}})),
            _ => {}
        }
        let mut core = work.start(&script(steps), json!({}));
        await_mode(&core, "ask");
        play(&mut core, "first");
        match ending {
            "cancel" => core.send(&json!({"type":"cancel"})),
            "invalid" => core.send(&json!({"type":"synthetic"})),
            _ => {}
        }
        work.touch("ending");
        let record = record(core);
        assert_eq!(record["status"], status, "{ending}: {record}");
        let expected = contradiction.is_none() && ending != "invalid";
        assert_eq!(
            record.get("auth_source"),
            expected.then(|| json!("subscription")).as_ref(),
            "{ending}: {record}"
        );
    }
}

#[test]
fn codex_chat_keeps_a_rejected_sign_in_when_the_turn_never_completes() {
    if hooks_ignored() { return; }
    for (reported, expected) in [
        (error("unauthorized", false), false),
        (error("unauthorized", true), true),
        (error("serverOverloaded", false), true),
    ] {
        for ending in ["exit", "cancel"] {
            let work = Workspace::new();
            let mut steps = open_trusted(&work, reply(&work, false, Some("openai")));
            steps.extend([
                chatgpt(),
                turn_start(7, "first"),
                json!({"send":{"id":7,"result":{"turn":{"id":"first","status":"inProgress"}}}}),
                reported.clone(),
                renamed("first"),
                json!({"wait_for_file":"ending"}),
                json!({"exit":3}),
            ]);
            let mut core = work.start(&script(steps), json!({}));
            await_mode(&core, "ask");
            play(&mut core, "first");
            if ending == "cancel" {
                core.send(&json!({"type":"cancel"}));
            } else {
                work.touch("ending");
            }
            let record = record(core);
            assert_eq!(
                record.get("auth_source"),
                expected.then(|| json!("subscription")).as_ref(),
                "{ending}: {record}"
            );
        }
    }
}

#[test]
fn codex_chat_resume_needs_its_own_account_report() {
    if hooks_ignored() { return; }
    for (reported, expected) in [
        (vec![chatgpt()], true),
        (vec![], false),
        (vec![chatgpt(), login()], false),
    ] {
        let work = Workspace::new();
        let mut steps = preflight(&work, work.trusted());
        steps.extend([
            expect_thread(&work, true, false),
            json!({"send":reply(&work, false, Some("openai"))}),
        ]);
        steps.extend(resume_checks(&work));
        steps.extend(turn(8, "first", reported, completed("first"), vec![]));
        let mut core = work.start(&script(steps), json!({"resume_session_id":ID}));
        await_mode(&core, "ask");
        play(&mut core, "first");
        let record = close(core);
        assert_eq!(
            record.get("auth_source"),
            expected.then(|| json!("subscription")).as_ref(),
            "{record}"
        );
    }
}

#[test]
fn codex_chat_proves_the_account_again_after_a_mode_reopen() {
    if hooks_ignored() { return; }
    for (reported, expected) in [
        (vec![chatgpt()], true),
        (vec![], false),
        (vec![account(json!("chatgpt"), "pro")], false),
        (vec![account(json!("apikey"), "plus")], false),
    ] {
        let work = Workspace::new();
        let mut steps = open_trusted(&work, reply(&work, false, Some("openai")));
        steps.push(chatgpt());
        steps.extend(turn(7, "first", vec![], completed("first"), vec![]));
        let mut core = work.start(&script(steps), json!({}));
        await_mode(&core, "ask");
        play(&mut core, "first");

        let mut steps = preflight(&work, work.trusted());
        steps.extend([
            expect_thread(&work, true, true),
            json!({"send":reply(&work, true, Some("openai"))}),
        ]);
        steps.extend(resume_checks(&work));
        steps.extend(turn(8, "second", reported, completed("second"), vec![]));
        work.replace(&script(steps));
        core.send(&json!({"type":"set_mode","command_id":"mode","approval_mode":"plan"}));
        await_mode(&core, "plan");
        play(&mut core, "second");
        let record = close(core);
        assert_eq!(
            record.get("auth_source"),
            expected.then(|| json!("subscription")).as_ref(),
            "{record}"
        );
    }
}
