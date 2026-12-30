//! Claude's reports about its MCP servers after the prompt: late, missing or changed.

use super::super::guard::{Guard, Step};
use super::super::relay::Relay;
use super::super::server::Catalog;
use super::relay::{config, fence};
use super::*;
use tokio::time::advance;

const LATE: &str = "Claude did not report its MCP servers in time.";

/// A guard whose clock moves only when the test says so.
struct Rig {
    guard: Guard<'static>,
    /// Whether an app server has stopped.
    lost: bool,
    /// The status request that Claude has not answered.
    status: String,
    _stop: process::StopHandle,
    _jobs: mpsc::Receiver<server::Job>,
}

impl Rig {
    /// Play a turn up to an open status request. `finished` adds the result.
    async fn waiting(finished: bool, deadline: Option<Duration>) -> Self {
        let (stop, fence) = fence();
        let (sender, jobs) = mpsc::channel(3 * server::MAX_PENDING);
        let catalog = Catalog {
            greeting: json!({}),
            tools: Vec::new(),
            next_id: 3,
        };
        let selection = crate::wire::protocol::ModelSelection {
            model: None,
            effort: None,
        };
        let now = Instant::now();
        let guard = Guard::new(
            config(),
            Box::leak(Box::new(selection)),
            Path::new("/synthetic"),
            Box::leak(Box::new(Writer::new())),
            Relay::new(config(), fence, vec![(catalog, sender)]),
            now + CONTROL_TIMEOUT,
            deadline.map(|limit| now + limit),
        );
        let mut rig = Self {
            guard,
            lost: false,
            status: String::new(),
            _stop: stop,
            _jobs: jobs,
        };
        rig.status = rig.guard.begin()["request_id"].as_str().unwrap().to_owned();
        for step in starting() {
            if step["send"]["type"] == "control_request" {
                rig.receive(&step["send"]).unwrap();
            }
        }
        rig.reply(json!({})).unwrap();
        rig.poll();
        assert!(matches!(rig.reply(servers()).unwrap(), Step::Ready(_)));
        rig.guard.prompted("prompt".into()).unwrap();
        let init = json!({"type":"system", "subtype":"init", "cwd":"/synthetic",
            "model":"claude-haiku-4-5", "permissionMode":"dontAsk", "apiKeySource":"none",
            "session_id":ID, "tools":["mcp__app__ping", "mcp__app__lookup"],
            "mcp_servers":[{"name":"app", "source":"sdk", "status":"connected"}]});
        assert!(matches!(rig.receive(&init).unwrap(), Step::Opened(_)));
        advance(POLL).await;
        rig.poll();
        if finished {
            rig.receive(&session::session_result()["send"]).unwrap();
            assert!(rig.guard.ended());
        }
        assert!(!rig.guard.quiet());
        rig
    }

    fn receive(&mut self, frame: &Value) -> Result<Step> {
        self.guard.receive(frame, &mut Vec::new(), self.lost)
    }

    fn reply(&mut self, body: Value) -> Result<Step> {
        self.receive(&json!({"type":"control_response", "response":{
            "request_id":self.status, "subtype":"success", "response":body}}))
    }

    fn tick(&mut self) -> Result<Option<Value>> {
        self.guard.tick(self.lost)
    }

    /// Send the status request that is due now.
    fn poll(&mut self) {
        let request = self.tick().unwrap().expect("a status request");
        assert_eq!(request["request"]["subtype"], "mcp_status");
        self.status = request["request_id"].as_str().unwrap().to_owned();
    }
}

fn servers() -> Value {
    json!({"mcpServers":[{"name":"app", "source":"sdk", "status":"connected",
        "tools":[{"name":"ping"}, {"name":"lookup"}]}]})
}

/// The servers of a Claude that gained one of its own.
fn changed() -> Value {
    let mut servers = servers();
    let other = json!({"name":"other", "source":"user", "status":"connected", "tools":[]});
    servers["mcpServers"].as_array_mut().unwrap().push(other);
    servers
}

fn failure<T>(outcome: Result<T>) -> Failure {
    outcome.err().expect("a failure").into_failure()
}

#[tokio::test(start_paused = true)]
async fn app_tools_accepts_a_slow_status_and_checks_it() {
    for finished in [false, true] {
        let mut rig = Rig::waiting(finished, None).await;
        advance(CONTROL_TIMEOUT - Duration::from_millis(1)).await;
        assert!(rig.tick().unwrap().is_none());
        rig.reply(servers()).unwrap();
        // Nothing is owed after the result. An open turn goes on asking.
        assert_eq!(rig.guard.quiet(), finished);
        assert_eq!(rig.guard.wake().is_some(), !finished);

        let mut rig = Rig::waiting(finished, None).await;
        advance(CONTROL_TIMEOUT - Duration::from_millis(1)).await;
        assert_eq!(failure(rig.reply(changed())).code, "permission_denied");
    }
}

/// The timer and the reply can be ready together. Neither order accepts the reply.
#[tokio::test(start_paused = true)]
async fn app_tools_never_accepts_a_status_after_its_limit() {
    for finished in [false, true] {
        for late in [CONTROL_TIMEOUT, CONTROL_TIMEOUT * 100] {
            for reply in [None, Some(servers()), Some(changed())] {
                let mut rig = Rig::waiting(finished, None).await;
                assert_eq!(rig.guard.wake(), Some(Instant::now() + CONTROL_TIMEOUT));
                advance(late).await;
                let missing = match reply {
                    None => failure(rig.tick()),
                    Some(body) => failure(rig.reply(body)),
                };
                assert_eq!(missing.code, "provider_error");
                assert_eq!(missing.reason(), Some("app_mcp_timeout"));
                assert_eq!(missing.message, LATE);
                // The refusal stays, whatever arrives next.
                assert_eq!(failure(rig.reply(servers())).message, LATE);
                assert_eq!(failure(rig.tick()).message, LATE);
                assert!(!rig.guard.quiet());
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn app_tools_lost_server_explains_a_missing_status() {
    for finished in [false, true] {
        for reply in [None, Some(servers())] {
            let mut rig = Rig::waiting(finished, None).await;
            rig.lost = true;
            advance(CONTROL_TIMEOUT).await;
            let failed = match reply {
                None => failure(rig.tick()),
                Some(body) => failure(rig.reply(body)),
            };
            assert_eq!(failed.code, "provider_error");
            assert_eq!(failed.reason(), Some("app_server_lost"));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn app_tools_run_deadline_takes_precedence_over_a_missing_status() {
    let limit = Duration::from_secs(10);
    let mut rig = Rig::waiting(false, Some(limit)).await;
    advance(limit).await;
    assert_eq!(failure(rig.tick()).code, "timeout");
}

#[tokio::test]
async fn app_tools_missing_status_ends_runs_and_sessions_without_a_server_loss() {
    let limit = Duration::from_millis(500);
    for (interactive, finished) in [(false, false), (false, true), (true, false), (true, true)] {
        let fake = Fake::new(released());
        update(&fake, |scenario| {
            let script = scenario["session"]["script"].as_array_mut().unwrap();
            script.push(init(&fake, &[]));
            if finished {
                script.push(session::session_result());
            }
            script.push(json!({"wait_for_file":"never", "timeout_ms":PATIENCE_MS}));
        });
        let ended = if interactive {
            let steps = [("awaiting_attestation", session::send(PROMPT))];
            let chat = session::chat(&fake, &steps);
            TEST_STATUS_LIMIT.scope(limit, chat).await.0["session"].clone()
        } else {
            let (result, _) = TEST_STATUS_LIMIT.scope(limit, fake.run()).await;
            assert!(result["text"].is_null(), "{result}");
            result
        };
        assert_eq!(ended["status"], "failed", "{ended}");
        assert_eq!(ended["error"]["reason"], "app_mcp_timeout", "{ended}");
        assert_eq!(ended["error"]["message"], LATE);
    }
}

/// The loss of either server counts, also while Claude owes its last status.
#[tokio::test]
async fn app_tools_lost_server_is_reported_although_the_status_is_missing() {
    tokio::join!(
        lose_a_server(false, true, "server.json"),
        lose_a_server(false, true, "other.json"),
        lose_a_server(false, false, "server.json"),
        lose_a_server(false, false, "other.json"),
        lose_a_server(true, true, "server.json"),
        lose_a_server(true, true, "other.json"),
        lose_a_server(true, false, "server.json"),
        lose_a_server(true, false, "other.json"),
    );
}

async fn lose_a_server(interactive: bool, finished: bool, server: &str) {
    let fake = session::named_servers(interactive, false);
    let hold = json!({"wait_for_file":"never", "timeout_ms":PATIENCE_MS});
    update(&fake, |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        let end = script.iter().position(|step| step["send"]["type"] == "result");
        script.truncate(end.unwrap() + usize::from(finished));
        // Claude stays silent from here on.
        script.extend([json!({"touch":"lose"}), hold.clone()]);
    });
    rewrite(&fake, server, |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.push(json!({"wait_for_file":"lose", "timeout_ms":PATIENCE_MS}));
        script.push(json!({"exit":0}));
    });
    // Only a finished run needs the limit to notice. The server has that long to exit.
    let limit = Duration::from_secs(if finished && !interactive { 15 } else { 60 });
    let ended = if interactive {
        let steps = [("awaiting_attestation", session::send(PROMPT))];
        let chat = session::chat(&fake, &steps);
        TEST_STATUS_LIMIT.scope(limit, chat).await.0["session"].clone()
    } else {
        TEST_STATUS_LIMIT.scope(limit, fake.run()).await.0
    };
    let case = format!("{interactive} {finished} {server}: {ended}");
    assert_eq!(ended["status"], "failed", "{case}");
    assert_eq!(ended["error"]["reason"], "app_server_lost", "{case}");
    session::assert_named_servers_gone(&fake);
}

/// Only the answer to the newest stop settles. A replaced, repeated or replayed
/// one must not consume the status request that is out; one never written fails.
#[tokio::test(start_paused = true)]
async fn only_the_stop_in_force_settles_and_no_other_reaches_the_inventory() {
    let answer = |id: &str, replayed: bool| {
        json!({"type":"control_response", "isReplay":replayed,
            "response":{"request_id":id, "subtype":"success"}})
    };
    let mut rig = Rig::waiting(false, None).await;
    rig.guard.interrupt("interrupt-1");
    rig.guard.interrupt("interrupt-1-again-1");
    for stale in [answer("interrupt-1", false), answer("interrupt-1-again-1", true)] {
        assert!(matches!(rig.receive(&stale).unwrap(), Step::Settled));
    }
    assert!(matches!(rig.receive(&answer("interrupt-1-again-1", false)).unwrap(), Step::Record));
    for repeated in ["interrupt-1-again-1", "interrupt-1"] {
        assert!(matches!(rig.receive(&answer(repeated, false)).unwrap(), Step::Settled));
    }
    assert!(matches!(rig.reply(servers()).unwrap(), Step::Settled));
    assert!(rig.receive(&answer("interrupt-9", false)).is_err());
}
