//! Status against `check`: what `check` refuses, status never calls available.
//! Status may refuse more, from what the inventory found about a candidate,
//! which `check` does not know and the start of a run asks again.

use super::{inventories, rules, workspace};
use crate::system::platform;
use crate::wire::protocol::{Inbound, parse_frame};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The members of a check selection that ask for one feature; None for a
/// feature no setting of a run asks for.
fn setting(name: &str) -> Option<Value> {
    Some(match name {
        "text" | "timeout" => json!({}),
        "workspace_read" | "user_cli" => json!({"permissions": name, "workspace_trusted": true}),
        "output_schema" | "reports" => json!({name: {"$present": true}}),
        "answer_deltas" => json!({"answer_deltas": true}),
        "persistent" => json!({"session": "persistent", "workspace_trusted": true}),
        "resume" => json!({
            "session": "persistent", "workspace_trusted": true,
            "resume_session_id": "00000000-0000-4000-8000-000000000001",
        }),
        "auto_approve" | "auto_deny" => json!({"approval_policy": name}),
        "max_turns" => json!({"max_turns": 1}),
        "usage_headroom" => json!({"max_used_percent": {"$pairs": [["session", 50]]}}),
        "image_input" => json!({"prompt": {"$present": true, "images": true}}),
        _ => return None,
    })
}

/// The refusal of `check` for the run one status question describes.
fn checked(provider: &str, query: &Value, asked: &Value) -> Option<String> {
    let mut selection = json!({
        "provider": provider, "cwd": workspace(), "prompt": {"$present": true},
        "permissions": query["permissions"],
        "workspace_trusted": query["permissions"] == "user_cli" || query["session"] == "persistent",
    });
    for (name, value) in [("session", &query["session"]), ("resume_session_id", &query["resume"])] {
        if name == "session" && !value.is_null() {
            selection[name] = value.clone();
        }
        if name == "resume_session_id" && *value == true {
            selection[name] = json!("00000000-0000-4000-8000-000000000001");
        }
    }
    for (name, value) in asked.as_object().unwrap() {
        selection[name] = value.clone();
    }
    let frame = json!({"type": "check", "id": "asked", "operation": "run", "selection": selection});
    let Inbound::Check(check) = parse_frame(frame.to_string().as_bytes(), true) else {
        panic!("not a check frame: {frame}");
    };
    let refusal = &check.answer()["refusal"];
    refusal["message"].as_str().map(str::to_owned)
}

/// (name, query selectors, check settings) of every single setting.
fn questions(cases: &Value) -> Vec<(String, Value, Value)> {
    let grid = &cases["queries"]["operation"];
    let mut questions = Vec::new();
    for permissions in ["prompt_only", "workspace_read", "user_cli"] {
        for (session, resume) in [(Value::Null, false), (json!("persistent"), false), (json!("persistent"), true)] {
            let query = json!({"operation": "run", "permissions": permissions, "session": session, "resume": resume});
            for name in cases["queries"]["features"].as_array().unwrap() {
                let name = name.as_str().unwrap();
                if let Some(settings) = setting(name) {
                    // A configured run has one profile; no run carries both.
                    if permissions == "user_cli" && name == "workspace_read" {
                        continue;
                    }
                    let mut query = query.clone();
                    query["selected"] = json!([name]);
                    questions.push((name.to_owned(), query, settings));
                }
            }
            for tool in cases["queries"]["tools"].as_array().unwrap() {
                let mut query = query.clone();
                query["native_tools"] = json!([tool]);
                let mut settings = json!({"native_tools": {"$tuple": [tool]}});
                if tool == "image_generation" {
                    settings["artifact_dir"] = json!(workspace());
                }
                questions.push((tool.as_str().unwrap().to_owned(), query, settings));
            }
        }
    }
    assert_eq!(grid["permissions"].as_array().unwrap().len(), 4, "app_tools has one entry of its own");
    questions
}

#[test]
fn status_never_calls_available_what_check_refuses() {
    let cases = rules("cases.json");
    let platform = platform::current().unwrap();
    let mut promised = Vec::new();
    let mut stricter: BTreeMap<String, usize> = BTreeMap::new();
    let (mut agreed, mut narrower) = (0, 0);
    for (key, asked) in inventories::probe(&cases) {
        let Some((provider, variant)) = key.strip_suffix("/run").and_then(|key| key.split_once('/')) else {
            continue;
        };
        for (name, query, settings) in questions(&cases) {
            let rows = asked.ask(&query, platform).unwrap();
            let row = rows.as_array().unwrap().iter().find(|row| row[0] == name.as_str()).unwrap();
            match (row[1].as_bool().unwrap(), checked(provider, &query, &settings)) {
                (true, Some(refusal)) => promised.push(format!("{key} {name} {query}: {refusal}")),
                (false, None) if variant == "current" => {
                    *stricter.entry(format!("{key} {name}: {}", row[3])).or_default() += 1;
                }
                (false, None) => narrower += 1,
                _ => agreed += 1,
            }
        }
    }
    eprintln!("agreed {agreed}, narrower from the candidate's facts {narrower}");
    assert_eq!(promised, [""; 0], "check refuses what status offers");
    // With a current CLI and every report, the two decide alike.
    assert_eq!(stricter, BTreeMap::new());
}
