//! Single-use shim authority for MCP requests correlated by the core.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io;

fn invalid() -> io::Error {
    io::Error::other("invalid app MCP turn")
}

#[derive(Default)]
pub(super) enum Turn {
    #[default]
    Startup,
    Open {
        token: String,
        sequence: u64,
        permits: HashMap<String, (String, Value)>,
        issued: HashSet<String>,
    },
    Closed,
}

impl Turn {
    pub(super) fn request(&mut self, frame: Value) -> io::Result<Value> {
        let method = frame["method"].as_str().ok_or_else(invalid)?;
        match self {
            Self::Startup
                if matches!(
                    method,
                    "initialize" | "ping" | "tools/list" | "notifications/initialized"
                ) =>
            {
                Ok(json!({"type":"mcp", "frame":frame}))
            }
            Self::Open {
                token,
                sequence,
                permits,
                ..
            } if method == "tools/call" => {
                let id =
                    crate::tool_inventory::label(&frame["params"]["_meta"]["claudecode/toolUseId"])
                        .ok_or_else(invalid)?;
                let (name, arguments) = permits.remove(id).ok_or_else(invalid)?;
                if frame["params"]["name"] != name || frame["params"]["arguments"] != arguments {
                    return Err(invalid());
                }
                *sequence = sequence.checked_add(1).ok_or_else(invalid)?;
                Ok(json!({"type":"call","turn_token":token,"sequence":sequence,"frame":frame}))
            }
            _ => Err(invalid()),
        }
    }

    pub(super) fn control(&mut self, frame: &Value) -> io::Result<Value> {
        let token = frame["turn_token"]
            .as_str()
            .filter(|value| value.len() == 32 && value.bytes().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(invalid)?;
        match (&mut *self, frame["type"].as_str()) {
            (Self::Startup, Some("open_turn")) => {
                *self = Self::Open {
                    token: token.to_owned(),
                    sequence: 0,
                    permits: HashMap::new(),
                    issued: HashSet::new(),
                };
                Ok(json!({"type":"turn_opened","turn_token":token}))
            }
            // Only a command from the authenticated core channel can grant a
            // provider tool-use ID. Arrival during a turn grants nothing.
            (
                Self::Open {
                    token: expected,
                    permits,
                    issued,
                    ..
                },
                Some("authorize_call"),
            ) if token == expected => {
                let id = crate::tool_inventory::label(&frame["tool_use_id"]).ok_or_else(invalid)?;
                let name = crate::tool_inventory::label(&frame["name"]).ok_or_else(invalid)?;
                let args = frame
                    .get("arguments")
                    .filter(|args| args.is_object())
                    .ok_or_else(invalid)?;
                if permits.len() >= 32 || issued.len() >= 4096 || !issued.insert(id.to_owned()) {
                    return Err(invalid());
                }
                permits.insert(id.to_owned(), (name.to_owned(), args.clone()));
                Ok(json!({"type":"call_authorized","turn_token":token,"tool_use_id":id}))
            }
            (
                Self::Open {
                    token: expected,
                    sequence,
                    permits,
                    ..
                },
                Some("end_turn"),
            ) if token == expected && permits.is_empty() => {
                let ended =
                    json!({"type":"turn_ended","turn_token":token,"last_sequence":sequence});
                *self = Self::Closed;
                Ok(ended)
            }
            _ => Err(invalid()),
        }
    }
}

#[test]
fn single_turn_shim_refuses_unbound_and_late_calls() {
    let call = || json!({"id":2,"method":"tools/call","params":{"name":"ping","arguments":{},"_meta":{"claudecode/toolUseId":"item"}}});
    let token = "0123456789abcdef0123456789abcdef";
    let mut turn = Turn::default();
    assert!(turn.request(call()).is_err());
    let opened = turn
        .control(&json!({"type":"open_turn","turn_token":token}))
        .unwrap();
    assert_eq!(opened["type"], "turn_opened");
    assert!(turn.request(call()).is_err());
    assert_eq!(
        turn.control(
            &json!({"type":"authorize_call","turn_token":token,"tool_use_id":"item",
        "name":"ping","arguments":{}})
        )
        .unwrap()["type"],
        "call_authorized"
    );
    assert_eq!(turn.request(call()).unwrap()["sequence"], 1);
    assert!(turn.request(call()).is_err());
    let ended = turn
        .control(&json!({"type":"end_turn","turn_token":token}))
        .unwrap();
    assert_eq!(ended["last_sequence"], 1);
    assert!(turn.request(call()).is_err());
    assert!(
        turn.control(&json!({"type":"open_turn","turn_token":token}))
            .is_err()
    );
}
