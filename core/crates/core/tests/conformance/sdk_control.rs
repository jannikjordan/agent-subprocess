//! Exercise the wire pressure cases with a byte-counting SDK fixture.

use serde_json::{Value, json};
use std::io::{BufRead, Cursor};

struct UnreadSdk {
    public_free: usize,
    reserve_frames: usize,
    reserve_bytes: usize,
    awaiting: Option<&'static str>,
    close_read: bool,
    stdin_open: bool,
    core_discarded: u64,
    sdk_discarded: u64,
}

impl UnreadSdk {
    fn new(reserve_frames: usize, reserve_bytes: usize) -> Self {
        Self {
            public_free: 1,
            reserve_frames,
            reserve_bytes,
            awaiting: None,
            close_read: false,
            stdin_open: true,
            core_discarded: 0,
            sdk_discarded: 0,
        }
    }

    fn read(&mut self, line: &str) -> Result<(), &'static str> {
        let frame: Value = serde_json::from_str(line).unwrap();
        let kind = frame["kind"].as_str().unwrap_or_default();
        let data = &frame["data"];
        if kind == "notice" && data["reason"] == "events_discarded" {
            self.core_discarded += data["count"].as_u64().unwrap();
            return Ok(());
        }
        let bytes = line.len();
        if self.public_free > 0 {
            self.public_free -= 1;
        } else if self.reserve_frames > 0 && self.reserve_bytes >= bytes {
            self.reserve_frames -= 1;
            self.reserve_bytes -= bytes;
        } else if self.close_read {
            self.sdk_discarded += 1;
        } else {
            self.stdin_open = false;
            return Err("consumer_stalled");
        }
        if kind == "command_result" && data["command_id"].as_str() == self.awaiting {
            assert_eq!(data["outcome"], "accepted");
            self.close_read |= self.awaiting == Some("close");
            self.awaiting = None;
        }
        Ok(())
    }

    fn final_notice(&mut self) -> Option<Value> {
        let core = std::mem::take(&mut self.core_discarded);
        let sdk = std::mem::take(&mut self.sdk_discarded);
        (core + sdk > 0)
            .then(|| json!({"reason":"events_discarded","core_count":core,"sdk_count":sdk}))
    }
}

fn wire(sequence: u64, turn: Option<&str>, kind: &str, data: Value) -> String {
    let frame = json!({
        "type":"session_event","session_ref":"s1","provider":"codex","sequence":sequence,
        "turn_id":turn,"kind":kind,"data":data
    });
    assert!(
        super::common::message_validator().is_valid(&frame),
        "{frame}"
    );
    format!("{frame}\n")
}

fn accepted(sequence: u64, id: &str) -> String {
    wire(
        sequence,
        None,
        "command_result",
        json!({
            "command_id":id,"outcome":"accepted","error":null
        }),
    )
}

#[test]
fn unread_turns_do_not_pile_up() {
    // The fake core admits each send independently, even while the public
    // consumer stays stopped. Its results cannot hide a deficient SDK bound.
    let first = accepted(1, "first");
    let start_one = wire(2, Some("t1"), "turn_started", json!({"command_id":"first"}));
    let end_one = wire(
        3,
        Some("t1"),
        "turn_finished",
        json!({"outcome":"completed","error":null}),
    );
    let second = accepted(4, "second");
    let start_two = wire(
        5,
        Some("t2"),
        "turn_started",
        json!({"command_id":"second"}),
    );
    let end_two = wire(
        6,
        Some("t2"),
        "turn_finished",
        json!({"outcome":"completed","error":null}),
    );
    let reserve = [&start_one, &end_one, &second, &start_two, &end_two];
    let bytes = reserve.iter().map(|line| line.len()).sum::<usize>();
    for (frames, bytes) in [(reserve.len() - 1, usize::MAX), (usize::MAX, bytes - 1)] {
        let mut sdk = UnreadSdk::new(frames, bytes);
        sdk.awaiting = Some("first");
        sdk.read(&first).unwrap();
        assert!(sdk.awaiting.is_none());
        sdk.read(&start_one).unwrap();
        sdk.read(&end_one).unwrap();
        sdk.awaiting = Some("second");
        sdk.read(&second).unwrap();
        assert!(sdk.awaiting.is_none());
        sdk.read(&start_two).unwrap();
        sdk.awaiting = Some("third");
        assert_eq!(sdk.read(&end_two), Err("consumer_stalled"));
        assert!(!sdk.stdin_open);
    }
}

#[test]
fn discard_after_close_result() {
    let output = [
        accepted(1, "work"),
        wire(2, Some("t1"), "turn_started", json!({"command_id":"work"})),
        accepted(3, "close"),
        wire(
            4,
            Some("t1"),
            "answer_snapshot",
            json!({"text":"Synthetic answer."}),
        ),
        wire(
            5,
            Some("t1"),
            "turn_finished",
            json!({"outcome":"interrupted","error":null}),
        ),
        wire(
            6,
            None,
            "notice",
            json!({"reason":"events_discarded","count":7}),
        ),
        format!(
            "{}\n",
            json!({"type":"finished","session":{"session_ref":"s1","provider":"codex",
            "status":"closed","error":null,"native_session_id":null}})
        ),
    ]
    .concat();
    let mut sdk = UnreadSdk::new(2, usize::MAX);
    sdk.awaiting = Some("close");
    let mut core = Cursor::new(output);
    let mut line = String::new();
    while core.read_line(&mut line).unwrap() > 0 {
        sdk.read(&line).unwrap();
        line.clear();
    }
    assert!(sdk.stdin_open);
    assert!(sdk.close_read);
    assert_eq!(
        sdk.final_notice(),
        Some(json!({
            "reason":"events_discarded","core_count":7,"sdk_count":3
        }))
    );
    assert!(sdk.final_notice().is_none());
}
