//! Chat status against `check` of an `open_session`: what `check` refuses,
//! status never calls available, for single settings, pairs, the app profile
//! and the approval policies.

use super::agreement::{merged, question};
use super::{Asked, facts_cases, inventories, rules, workspace};
use crate::rules::run_rules::table;
use crate::system::platform;
use crate::wire::protocol::{Inbound, parse_frame};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const PERMISSIONS: [&str; 3] = ["prompt_only", "workspace_read", "user_cli"];
const NATIVE_ID: &str = "00000000-0000-4000-8000-000000000001";

/// The settings of a chat that ask for one feature; None for a feature no chat
/// setting asks for.
fn setting(name: &str) -> Option<Value> {
    Some(match name {
        "text" | "timeout" | "interactive" | "ask" | "interrupt" | "set_mode" | "usage"
        | "turn_usage" | "approval_forwarding" => json!({}),
        "accept_edits" | "plan" | "auto_review" | "full_access" => {
            json!({"approval_mode": name, "acknowledge_unrestricted": true})
        }
        "set_title" => json!({"title": "Synthetic", "session": "persistent"}),
        "persistent" => json!({"session": "persistent"}),
        "resume" => json!({"session": "persistent", "resume_session_id": NATIVE_ID}),
        "user_cli" | "workspace_read" => json!({"permissions": name}),
        "auto_approve" | "auto_deny" => json!({"approval_policy": name}),
        _ if table::NATIVE_TOOLS.iter().any(|(tool, _)| *tool == name) => {
            json!({"native_tools": {"$tuple": [name]}})
        }
        _ => return None,
    })
}

/// The status query of each retention and approval mode, with the selection of
/// the chat it describes.
fn bases(permissions: &str) -> Vec<(Value, Value)> {
    let chat_permissions = if permissions == "prompt_only" { "user_cli" } else { permissions };
    let mut bases = Vec::new();
    for (session, resume) in [
        (Value::Null, false),
        (json!("ephemeral"), false),
        (json!("persistent"), false),
        (json!("persistent"), true),
    ] {
        for &mode in table::APPROVAL_MODES {
            let query = json!({
                "operation": "interactive", "permissions": permissions, "session": session,
                "resume": resume, "approval_mode": mode,
            });
            let mut chat = json!({
                "cwd": workspace(), "permissions": chat_permissions,
                "session": if session.is_null() { json!("persistent") } else { session.clone() },
                "workspace_trusted": true,
            });
            if resume {
                chat["resume_session_id"] = json!(NATIVE_ID);
            }
            if mode != "ask" {
                chat["approval_mode"] = json!(mode);
                chat["acknowledge_unrestricted"] = json!(true);
            }
            bases.push((query, chat));
        }
    }
    bases
}

/// (names, status query, selection) of every single setting on every base, and
/// of every pair on the configured profile started in `ask`. The other profiles
/// and modes change what a single setting already asks.
fn questions(cases: &Value) -> Vec<(Vec<String>, Value, Value)> {
    let names: Vec<&str> = cases["queries"]["features"]
        .as_array()
        .unwrap()
        .iter()
        .chain(cases["queries"]["tools"].as_array().unwrap())
        .map(|name| name.as_str().unwrap())
        .filter(|name| setting(name).is_some())
        .collect();
    let mut questions = Vec::new();
    for permissions in PERMISSIONS {
        for (query, chat) in bases(permissions) {
            let pairs = permissions == "user_cli" && query["approval_mode"] == "ask";
            for (index, first) in names.iter().enumerate() {
                let one = setting(first).unwrap();
                questions.extend(asked(&query, &chat, &[first], &one));
                for second in names.iter().skip(index + 1).filter(|_| pairs) {
                    if let Some(both) = merged(&one, &setting(second).unwrap()) {
                        questions.extend(asked(&query, &chat, &[first, second], &both));
                    }
                }
            }
        }
    }
    questions.extend(app_questions());
    questions
}

/// One question; None where a setting starts the chat in another mode than the
/// base does. A mode a setting names is the mode the status question asks for.
fn asked(query: &Value, chat: &Value, names: &[&str], settings: &Value) -> Option<(Vec<String>, Value, Value)> {
    let (names, mut query, _) = question(query, names, Value::Null);
    let mut selection = chat.clone();
    if let Some(mode) = settings.get("approval_mode") {
        if query["approval_mode"] != "ask" && query["approval_mode"] != *mode {
            return None;
        }
        query["approval_mode"] = mode.clone();
    }
    for (name, value) in settings.as_object().unwrap() {
        selection[name] = value.clone();
    }
    Some((names, query, selection))
}

/// The profile alone and with each of its parts, on every retention and mode.
fn app_questions() -> Vec<(Vec<String>, Value, Value)> {
    let server = json!({"$app": {
        "command": workspace(), "args": {"$tuple": []}, "allowed_tools": {"$tuple": ["ping"]},
        "native_tools": {"$tuple": []},
    }});
    let several = json!({"$servers": {
        "servers": {"$pairs": [["one", server], ["two", server]]}, "native_tools": {"$tuple": []},
    }});
    let mut questions = Vec::new();
    for (query, chat) in bases("app_tools") {
        let mut base = chat;
        base["workspace_trusted"] = json!(false);
        base["acknowledge_unrestricted"] = json!(false);
        base["app_tools"] = server.clone();
        for (part, member, value) in [
            ("turn_usage", "app_tools", &server),
            ("", "app_tools", &server),
            ("app_tools_multi_server", "app_tools", &several),
            ("app_tools_system_prompt", "system_prompt", &json!("Synthetic.")),
        ] {
            let selected: Vec<&str> = Some(part).filter(|part| !part.is_empty()).into_iter().collect();
            let (_, query, _) = question(&query, &selected, Value::Null);
            let mut selection = base.clone();
            selection[member] = value.clone();
            let names = ["app_tools"].into_iter().chain(selected).map(str::to_owned).collect();
            questions.push((names, query, selection));
        }
    }
    questions
}

fn checked(provider: &str, chat: &Value) -> Option<String> {
    let mut selection = chat.clone();
    selection["provider"] = json!(provider);
    let frame = json!({"type": "check", "id": "asked", "operation": "open_session", "selection": selection});
    let Inbound::Check(check) = parse_frame(frame.to_string().as_bytes(), true) else {
        panic!("not a check frame: {frame}");
    };
    check.answer()["refusal"]["message"].as_str().map(str::to_owned)
}

/// The probed inventories of chats, then the changed facts of `cases.json`.
fn inventories_to_ask(cases: &Value) -> Vec<(String, String, Asked, bool)> {
    let mut found = Vec::new();
    for (key, asked) in inventories::probe(cases) {
        if let Some((provider, variant)) =
            key.strip_suffix("/interactive").and_then(|key| key.split_once('/'))
        {
            found.push((key.clone(), provider.to_owned(), asked.clone(), variant == "current"));
        }
    }
    for (name, asked) in facts_cases::readable(cases, "interactive") {
        let provider = asked.entry["provider"].as_str().unwrap().to_owned();
        found.push((name, provider, asked, false));
    }
    found
}

#[test]
fn chat_status_never_calls_available_what_check_refuses() {
    let cases = rules("cases.json");
    let platform = platform::current().unwrap();
    let questions = questions(&cases);
    let mut promised = Vec::new();
    let mut compared: BTreeMap<&str, usize> = BTreeMap::new();
    let (mut agreed, mut narrower) = (0, 0);
    let inventories = inventories_to_ask(&cases);
    // The probed chats of both providers and the changed facts, none left out.
    assert_eq!(inventories.len(), 50);
    let mut stricter = BTreeSet::new();
    for (key, provider, asked, current) in &inventories {
        for (names, query, chat) in &questions {
            let answer = asked.answer(query, platform).unwrap();
            let refusal = checked(provider, chat);
            let row = |name: &String| {
                let rows = answer["features"].as_array().unwrap();
                rows.iter()
                    .find(|row| row["name"] == name.as_str())
                    .unwrap_or_else(|| panic!("{key} has no row {name}: {query}"))
            };
            let policy = names.iter().any(|name| name.starts_with("auto_"));
            let kind = match (names[0].as_str(), names.len()) {
                ("app_tools", _) => "app_tools",
                (_, 1) => "single",
                _ => "pair",
            };
            *compared.entry(kind).or_default() += 1;
            if policy {
                *compared.entry("with a policy").or_default() += 1;
            }
            let open = names.iter().map(row).all(|row| row["available"] == true);
            match (open, &refusal) {
                (true, Some(refusal)) => promised.push(format!("{key} {names:?} {query}: {refusal}")),
                (false, None) => {
                    narrower += 1;
                    if *current && names.len() == 1 {
                        let closed = row(&names[0]);
                        stricter.insert(format!("{provider} {}: {}", names[0], closed["message"]));
                    }
                }
                _ => agreed += 1,
            }
        }
    }
    eprintln!("agreed {agreed}, narrower {narrower}, inventories {}", inventories.len());
    let shown: Vec<_> = promised.iter().take(8).collect();
    assert!(promised.is_empty(), "check refuses what status offers, {}: {shown:#?}", promised.len());
    assert_eq!(
        compared,
        BTreeMap::from([("app_tools", 4000), ("pair", 74000), ("single", 76800), ("with a policy", 22000)])
    );
    // With a current CLI, status closes more than `check` only where `check`
    // leaves the answer to the session: a control of an ephemeral chat, and turn
    // usage, which no setting asks for.
    let control = r#""This control requires session=\"persistent\". Use session=\"persistent\" to change the mode or title.""#;
    let usage = r#""Turn usage has no live evidence for this route.""#;
    let expected: BTreeSet<String> = ["claude", "codex"]
        .into_iter()
        .flat_map(|provider| {
            [("set_mode", control), ("set_title", control), ("turn_usage", usage)]
                .map(|(name, message)| format!("{provider} {name}: {message}"))
        })
        .collect();
    assert_eq!(stricter, expected);
}
