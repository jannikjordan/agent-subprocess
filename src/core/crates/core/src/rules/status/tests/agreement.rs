//! Status against `check`: what `check` refuses, status never calls available.
//! Status may refuse more, from what the inventory found about a candidate,
//! which `check` does not know and the start of a run asks again.

use super::{Asked, facts_cases, inventories, rules, workspace};
use crate::rules::run_rules::table;
use crate::system::platform::{self, Platform};
use crate::wire::protocol::{Inbound, parse_frame};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The members of a check selection that ask for one feature; None for a
/// feature no setting of a run asks for.
fn setting(name: &str) -> Option<Value> {
    Some(match name {
        "text" | "timeout" => json!({}),
        "workspace_read" => json!({"permissions": name}),
        "user_cli" => json!({"permissions": name, "workspace_trusted": true}),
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
        "image_generation" => json!({"native_tools": {"$tuple": [name]}, "artifact_dir": workspace()}),
        _ if is_tool(name) => json!({"native_tools": {"$tuple": [name]}}),
        _ => return None,
    })
}

fn is_tool(name: &str) -> bool {
    table::NATIVE_TOOLS.iter().any(|(tool, _)| *tool == name)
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

/// How many selections of each kind are compared.
const COMPARED: [(&str, usize); 6] = [
    ("app_tools", 612),
    ("feature", 8364),
    ("feature pair", 52020),
    ("feature and tool", 66912),
    ("tool", 4896),
    ("tool pair", 17136),
];

fn group(names: &[String]) -> &'static str {
    let tools = names.iter().filter(|name| is_tool(name)).count();
    match (names.first().map(String::as_str), names.len(), tools) {
        (Some("app_tools"), ..) => "app_tools",
        (_, 1, 0) => "feature",
        (_, 1, _) => "tool",
        (_, _, 0) => "feature pair",
        (_, _, 1) => "feature and tool",
        _ => "tool pair",
    }
}

/// (names, status selectors, check settings) of every single setting, every
/// pair of them and every app_tools question.
fn questions(cases: &Value) -> Vec<(Vec<String>, Value, Value)> {
    let grid = &cases["queries"]["operation"];
    let names: Vec<&str> = cases["queries"]["features"]
        .as_array()
        .unwrap()
        .iter()
        .chain(cases["queries"]["tools"].as_array().unwrap())
        .map(|name| name.as_str().unwrap())
        .collect();
    let mut questions = Vec::new();
    for permissions in ["prompt_only", "workspace_read", "user_cli"] {
        for base in bases(permissions) {
            // A configured run has one profile; no run carries both.
            let settings: Vec<_> = names
                .iter()
                .filter(|name| permissions != "user_cli" || **name != "workspace_read")
                .filter_map(|&name| Some((name, setting(name)?)))
                .collect();
            for (index, (first, one)) in settings.iter().enumerate() {
                questions.push(question(&base, &[first], one.clone()));
                for (second, other) in &settings[index + 1..] {
                    if let Some(both) = merged(one, other) {
                        questions.push(question(&base, &[first, second], both));
                    }
                }
            }
        }
    }
    questions.extend(app_questions());
    assert_eq!(grid["permissions"].as_array().unwrap().len(), 4);
    questions
}

/// The status query of one permission with each retention.
fn bases(permissions: &str) -> impl Iterator<Item = Value> {
    [(Value::Null, false), (json!("persistent"), false), (json!("persistent"), true)]
        .into_iter()
        .map(move |(session, resume)| {
            json!({"operation": "run", "permissions": permissions, "session": session, "resume": resume})
        })
}

pub(super) fn question(base: &Value, names: &[&str], settings: Value) -> (Vec<String>, Value, Value) {
    let mut query = base.clone();
    let (tools, selected): (Vec<&str>, Vec<&str>) =
        names.iter().partition(|name| is_tool(name));
    query["selected"] = json!(selected);
    query["native_tools"] = json!(tools);
    (names.iter().map(|&name| name.to_owned()).collect(), query, settings)
}

/// Both settings in one run; None where one member would need two values.
pub(super) fn merged(one: &Value, other: &Value) -> Option<Value> {
    let mut both = one.as_object().unwrap().clone();
    for (name, value) in other.as_object().unwrap() {
        match both.get_mut(name) {
            None => {
                both.insert(name.clone(), value.clone());
            }
            Some(found) if found == value => {}
            Some(found) if name == "native_tools" => {
                let tools = value["$tuple"].as_array().unwrap().clone();
                found["$tuple"].as_array_mut().unwrap().extend(tools);
            }
            Some(_) => return None,
        }
    }
    Some(Value::Object(both))
}

/// The profile alone and with each of its parts, on every retention.
fn app_questions() -> Vec<(Vec<String>, Value, Value)> {
    let server = json!({"$app": {
        "command": workspace(), "args": {"$tuple": []}, "allowed_tools": {"$tuple": ["ping"]},
        "native_tools": {"$tuple": []},
    }});
    let single = json!({"permissions": "app_tools", "app_tools": server});
    let several = json!({"permissions": "app_tools", "app_tools": {"$servers": {
        "servers": {"$pairs": [["one", server], ["two", server]]}, "native_tools": {"$tuple": []},
    }}});
    let prompted = json!({"permissions": "app_tools", "app_tools": server, "system_prompt": "Synthetic."});
    let mut questions = Vec::new();
    for base in bases("app_tools") {
        for (names, settings) in [
            (vec![], &single),
            (vec!["app_tools_multi_server"], &several),
            (vec!["app_tools_system_prompt"], &prompted),
        ] {
            let (_, query, _) = question(&base, &names, Value::Null);
            let names = ["app_tools"].into_iter().chain(names).map(str::to_owned).collect();
            questions.push((names, query, settings.clone()));
        }
    }
    questions
}

/// The probed inventories of runs, then the changed facts of `cases.json`, which
/// contradict one another in every way the core still reads.
fn inventories_to_ask(cases: &Value) -> Vec<(String, String, Asked, bool)> {
    let mut found = Vec::new();
    for (key, asked) in inventories::probe(cases) {
        if let Some((provider, variant)) = key.strip_suffix("/run").and_then(|key| key.split_once('/')) {
            found.push((key.clone(), provider.to_owned(), asked.clone(), variant == "current"));
        }
    }
    for (name, asked) in facts_cases::readable(cases, "run") {
        let provider = asked.entry["provider"].as_str().unwrap().to_owned();
        found.push((name, provider, asked, false));
    }
    found
}

#[test]
fn status_never_calls_available_what_check_refuses() {
    let cases = rules("cases.json");
    let platform = platform::current().unwrap();
    let questions = questions(&cases);
    let mut promised = Vec::new();
    let mut stricter: BTreeMap<String, usize> = BTreeMap::new();
    let (mut agreed, mut narrower) = (0, 0);
    let mut compared: BTreeMap<&str, usize> = BTreeMap::new();
    for (key, provider, asked, current) in inventories_to_ask(&cases) {
        for (names, query, settings) in &questions {
            let answer = asked.answer(query, platform).unwrap();
            let rows = answer["features"].clone();
            let refusal = checked(&provider, query, settings);
            // A selection is offered only where every selected row is open. The
            // rows of `text` and `timeout` do not judge the other names.
            let row = |name: &String| {
                let rows = rows.as_array().unwrap().iter();
                rows.clone()
                    .find(|row| row["name"] == name.as_str())
                    .unwrap_or_else(|| panic!("{key} has no row {name}: {query}"))
            };
            *compared.entry(group(names)).or_default() += 1;
            let closed: Vec<&Value> = names.iter().map(row).filter(|row| row["available"] == false).collect();
            match (closed.first(), &refusal) {
                (None, Some(refusal)) => promised.push(format!("{key} {names:?} {query}: {refusal}")),
                (Some(row), None) if current && names.len() == 1 => {
                    *stricter.entry(format!("{key} {names:?}: {}", row["message"])).or_default() += 1;
                }
                (Some(_), None) => narrower += 1,
                _ => agreed += 1,
            }
        }
    }
    eprintln!("agreed {agreed}, narrower from the candidate's facts {narrower}");
    let shown: Vec<_> = promised.iter().take(8).collect();
    assert!(promised.is_empty(), "check refuses what status offers, {}: {shown:#?}", promised.len());
    // Every question is compared on every inventory, so no kind can fall out.
    assert_eq!(compared, BTreeMap::from(COMPARED));
    // With a current CLI and every report, the two decide alike, apart from
    // what only the start of a run refuses.
    assert_eq!(stricter, left_to_the_start(platform));
}

/// `check` leaves the system of a `workspace_read` run to its start, status
/// closes it off macOS: (single name, rows per provider with a current CLI).
fn left_to_the_start(platform: Platform) -> BTreeMap<String, usize> {
    const ROWS: [(&str, usize); 5] = [
        ("persistent", 3),
        ("resume", 3),
        ("text", 3),
        ("timeout", 3),
        ("workspace_read", 6),
    ];
    let mut left = BTreeMap::new();
    if platform != Platform::Darwin {
        let message = json!(table::STATUS_WORKSPACE_READ_OS);
        for provider in ["claude", "codex"] {
            for (name, rows) in ROWS {
                left.insert(
                    format!("{provider}/current/run {:?}: {message}", [name]),
                    rows,
                );
            }
        }
    }
    left
}
