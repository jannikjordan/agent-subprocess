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
        published: &[&Value],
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
        if frame["kind"] == "approval_resolved" {
            assert!(
                published
                    .iter()
                    .any(|card| data["request_id"] == card["data"]["request_id"]),
                "resolution for unpublished approval: {frame}"
            );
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

#[test]
#[should_panic(expected = "resolution for unpublished approval")]
fn stray_resolution_fails_even_when_the_expected_resolution_follows() {
    let card = json!({"data":{"request_id":"published"}});
    let mut settled = Settlement::default();
    for id in ["unpublished", "published"] {
        settled.observe(
            &json!({"kind":"approval_resolved","data":{"request_id":id,"decision":"deny"}}),
            &card,
            "decision",
            Some("deny"),
            false,
            &[&card],
        );
    }
}
