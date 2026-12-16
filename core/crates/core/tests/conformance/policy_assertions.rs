//! Assertions shared by the native adapter policy matrices.
use super::{Value, json};

pub fn choice(card: &Value, positive: &str, granted: bool) {
    assert_eq!(
        card["data"]["decisions"]
            .as_array()
            .unwrap()
            .contains(&json!(positive)),
        granted,
        "{card}"
    );
}

#[derive(Default)]
pub struct Settlement {
    receipts: usize,
    resolutions: usize,
    pub ended: bool,
}

impl Settlement {
    pub fn observe(
        &mut self,
        frame: &Value,
        card: &Value,
        command: &str,
        decision: Option<&str>,
        withdrawn: bool,
    ) {
        let data = &frame["data"];
        if frame["kind"] == "command_result" && data["command_id"] == command {
            self.receipts += 1;
            assert_eq!(
                data["outcome"],
                if withdrawn { "rejected" } else { "accepted" },
                "{frame}"
            );
            if withdrawn {
                assert_eq!(data["error"]["reason"], "request_not_pending", "{frame}");
            } else {
                assert!(data["error"].is_null(), "{frame}");
            }
        }
        if frame["kind"] == "approval_resolved" && data["request_id"] == card["data"]["request_id"]
        {
            self.resolutions += 1;
            assert_eq!(data["decision"], json!(decision), "{frame}");
            if withdrawn {
                assert_eq!(data["reason"], "provider_withdrawn", "{frame}");
            }
        }
        self.ended |= frame["kind"] == "turn_finished";
    }

    pub fn complete(&self) -> bool {
        self.receipts > 0 && self.resolutions > 0 && self.ended
    }

    pub fn assert_once(&self) {
        assert_eq!((self.receipts, self.resolutions), (1, 1));
        assert!(self.ended);
    }
}

pub fn native_reply(records: &[Value], matches_id: impl Fn(&Value) -> bool, expected: Value) {
    let writes: Vec<_> = records
        .iter()
        .filter_map(|x| x.get("received"))
        .filter(|x| matches_id(x))
        .collect();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(*writes[0], expected);
}

/// Await a native interrupt that never acknowledges, without a chat timer or sleeps.
pub fn stalled_interrupt(mut core: super::Core) {
    use super::{Duration, Instant, Line};
    let started = Instant::now();
    core.send(&json!({"type":"interrupt","command_id":"interrupt"}));
    let deadline = started + Duration::from_secs(40);
    let (mut receipts, mut turns) = (0, 0);
    loop {
        let Some(Line::Frame(frame)) =
            core.next_line(deadline.saturating_duration_since(Instant::now()))
        else {
            panic!("native interruption did not settle: {}", core.stderr_text());
        };
        assert_ne!(frame["kind"], "approval_request", "{frame}");
        if frame["kind"] == "command_result" && frame["data"]["command_id"] == "interrupt" {
            receipts += 1;
            assert_eq!(frame["data"]["outcome"], "rejected", "{frame}");
            assert_eq!(frame["data"]["error"]["code"], "provider_error", "{frame}");
        }
        if frame["kind"] == "turn_finished" {
            turns += 1;
            assert_eq!(frame["data"]["outcome"], "failed", "{frame}");
        }
        if frame["type"] == "finished" {
            assert_eq!(frame["session"]["status"], "failed", "{frame}");
            assert_eq!(
                frame["session"]["error"]["code"], "provider_error",
                "{frame}"
            );
            break;
        }
    }
    // Exercise the real production budget. No override is exposed to a child binary.
    assert!(started.elapsed() >= Duration::from_secs(30));
    assert!(started.elapsed() < Duration::from_secs(40));
    assert_eq!((receipts, turns), (1, 1));
    assert!(matches!(core.next_line(super::GIVE_UP), Some(Line::Eof)));
    assert!(core.wait_exit(super::GIVE_UP).unwrap().success());
}
