//! Where the core refuses more than a recorded answer says, only for facts no
//! core sends, and what an answer may repeat of the facts it was given.

use super::{Asked, PROVIDERS, facts_cases, inventories, rules, valid};
use crate::system::platform::Platform;
use crate::wire::protocol::{Inbound, MAX_CORE_FRAME, parse_frame};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

const PERMISSIONS: [&str; 4] = ["prompt_only", "workspace_read", "user_cli", "app_tools"];

fn features() -> Vec<String> {
    let cases = rules("cases.json");
    serde_json::from_value(cases["queries"]["features"].clone()).unwrap()
}

/// The complete run and auth entry of one provider.
pub(super) fn entry(provider: &str) -> Value {
    rules("cases.json")["facts"]["entries"][provider].clone()
}

/// The entry an inventory for `auth` carries.
fn auth_entry(provider: &str) -> Value {
    let facts = &rules("cases.json")["facts"];
    let mut entry = facts["entries"][provider].clone();
    for (name, value) in facts["auth_entries"][provider].as_object().unwrap() {
        entry[name] = value.clone();
    }
    entry["feature_checks"] = json!({"auth": entry["feature_checks"]["auth"]});
    entry
}

/// An auth entry whose detection succeeded.
fn usable_auth_entry(provider: &str) -> Value {
    let found = entry(provider);
    let mut entry = auth_entry(provider);
    for name in ["executable", "version", "compatible", "error"] {
        entry[name] = found[name].clone();
    }
    entry["operation_facts_v1"]["auth"]["reason"] = Value::Null;
    if provider == "claude" {
        entry["operation_facts_v1"]["gui_sign_in"]["reason"] = Value::Null;
    }
    entry
}

fn asked(entry: Value, operation: &str) -> Asked {
    let mut features = rules("cases.json")["facts"]["hello"].clone();
    features.as_array_mut().unwrap().push(json!("operation_facts_v1"));
    Asked {
        entry,
        features,
        requested: Some(operation.to_owned()),
    }
}

fn readable(entry: &Value) -> bool {
    asked(entry.clone(), "run").readable()
}

/// Every run question of the grid that matters for what an answer says.
fn run_queries() -> Vec<Value> {
    let mut queries = Vec::new();
    for permissions in PERMISSIONS {
        for (session, resume) in [(Value::Null, false), (json!("persistent"), false), (json!("persistent"), true)] {
            let base = json!({"operation": "run", "permissions": permissions, "session": session, "resume": resume});
            let mut ask = |name: &str, value: Value| {
                let mut query = base.clone();
                query[name] = value;
                queries.push(query);
            };
            ask("selected", json!([]));
            for name in features() {
                ask("selected", json!([name]));
            }
            ask("selected", json!(features()));
            for tool in ["web_search", "image_generation"] {
                ask("native_tools", json!([tool]));
            }
        }
    }
    queries
}

/// Every object member and list item that holds a text, by JSON pointer.
fn texts(value: &Value, at: String, found: &mut Vec<String>) {
    match value {
        Value::String(_) => found.push(at),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                texts(item, format!("{at}/{index}"), found);
            }
        }
        Value::Object(object) => {
            for (name, item) in object {
                texts(item, format!("{at}/{}", name.replace('~', "~0").replace('/', "~1")), found);
            }
        }
        _ => {}
    }
}

const MARK: &str = "zz_marked_value";

/// The status fields that repeat the marked value.
fn repeated(answer: &Value, fields: &mut BTreeSet<&'static str>) {
    for row in answer.as_array().unwrap() {
        for (field, value) in super::FIELDS.iter().zip(row.as_array().into_iter().flatten()) {
            if value.to_string().contains(MARK) {
                fields.insert(field);
            }
        }
    }
}

#[test]
fn an_answer_repeats_a_fact_only_as_message_or_deferred_check() {
    let mut fields = BTreeSet::new();
    let mut readable_facts = Vec::new();
    for provider in PROVIDERS {
        let entries = [("run", entry(provider)), ("auth", auth_entry(provider)), ("auth", usable_auth_entry(provider))];
        for (operation, entry) in entries {
            let mut pointers = Vec::new();
            texts(&entry, String::new(), &mut pointers);
            for pointer in pointers {
                let mut marked = entry.clone();
                *marked.pointer_mut(&pointer).unwrap() = json!(MARK);
                let asked = asked(marked, operation);
                if !asked.readable() {
                    continue;
                }
                let queries = if operation == "run" { run_queries() } else { vec![json!({"operation": "auth"})] };
                for query in queries {
                    let answer = asked.ask(&query, Platform::Darwin).unwrap();
                    repeated(&answer, &mut fields);
                }
                readable_facts.push(pointer);
            }
        }
    }
    assert_eq!(readable_facts.len(), 109, "{readable_facts:?}");
    assert_eq!(fields, BTreeSet::from(["deferred_checks", "message"]));
}

#[test]
fn no_debug_output_of_a_frame_shows_a_fact() {
    let mut entry = entry("claude");
    entry["feature_checks"]["run"]["route_checks"]["prompt_only/ephemeral"] = json!(MARK);
    let frame = json!({
        "type": "feature_status", "id": "asked", "query": {"operation": "auth"}, "facts": entry,
        "core_features": [], "requested_operation": null,
    });
    let found = parse_frame(frame.to_string().as_bytes(), true);
    assert!(matches!(found, Inbound::Status(_)));
    assert!(!format!("{found:?}").contains(MARK));
}

/// The largest facts the limits let through, their texts escaping to the most.
fn largest(provider: &str) -> Value {
    let text = "\u{1}".repeat(4 * 1024);
    let mut entry = entry(provider);
    let run = &mut entry["feature_checks"]["run"];
    for (_, problem) in run["route_checks"].as_object_mut().unwrap() {
        *problem = json!(text);
    }
    run["route_checks"]["user_cli/ephemeral"] = json!(text);
    run["deferred"] = json!((0..16).map(|number| "a".repeat(64 - number)).collect::<Vec<_>>());
    entry["model_catalog_error"] = json!({"code": "provider_error", "message": text});
    entry
}

#[test]
fn the_largest_answer_stays_far_below_the_frame_limit() {
    let (mut size, mut time) = (0, Duration::ZERO);
    for provider in PROVIDERS {
        for open in [false, true] {
            // Open routes repeat the deferred checks, closed ones the problems.
            let mut facts = largest(provider);
            if open {
                for (_, problem) in facts["feature_checks"]["run"]["route_checks"].as_object_mut().unwrap() {
                    *problem = Value::Null;
                }
            }
            let asked = asked(facts, "run");
            assert!(asked.readable());
            for query in run_queries() {
                let start = Instant::now();
                let answer = asked.ask(&query, Platform::Darwin).unwrap();
                time = time.max(start.elapsed());
                size = size.max(answer.to_string().len());
            }
        }
    }
    eprintln!("largest answer {size} bytes, slowest question {time:?}");
    assert!(size < MAX_CORE_FRAME / 16, "{size}");
}

#[test]
fn a_successful_detection_names_the_cli_it_found() {
    for provider in PROVIDERS {
        let usable = usable_auth_entry(provider);
        assert!(readable(&usable), "{provider}");
        let mut entry = usable.clone();
        entry["executable"] = Value::Null;
        assert!(!readable(&entry), "{provider} without an executable");
    }
}

/// The entry with another version, in the entry and its run facts.
fn versioned(provider: &str, version: &str) -> Value {
    let mut entry = entry(provider);
    entry["version"] = json!(version);
    entry["feature_checks"]["run"]["version"] = json!(version);
    // Chats are not part of this question.
    entry["feature_checks"].as_object_mut().unwrap().remove("interactive");
    entry
}

#[test]
fn run_facts_of_the_other_provider_or_below_the_configured_floor_are_refused() {
    assert!(!readable(&versioned("claude", "codex-cli 2.1.400")));
    assert!(!readable(&versioned("codex", "2.1.400 (Claude Code)")));
    for (provider, old) in [("claude", "2.0.0 (Claude Code)"), ("codex", "codex-cli 0.100.0")] {
        let mut entry = versioned(provider, old);
        assert!(!readable(&entry), "{provider} with an open configured route");
        for (route, problem) in entry["feature_checks"]["run"]["route_checks"].as_object_mut().unwrap() {
            if route.starts_with("user_cli/") {
                *problem = json!("Synthetic.");
            }
        }
        assert!(readable(&entry), "{provider} with a closed configured route");
    }
}

#[test]
fn chat_facts_that_open_ephemeral_routes_below_the_session_floor_are_refused() {
    for (provider, old) in [("claude", "2.0.0 (Claude Code)"), ("codex", "codex-cli 0.100.0")] {
        let mut entry = entry(provider);
        entry["feature_checks"].as_object_mut().unwrap().remove("run");
        let chat = &mut entry["feature_checks"]["interactive"];
        chat["source"] = json!("fallback");
        chat["version"] = json!(old);
        assert!(!readable(&entry), "{provider} with an open ephemeral route and no refusal");
        let mut refused = entry.clone();
        refused["feature_checks"]["interactive"]["ephemeral_error"] =
            json!({"code": "unsupported_setting", "message": "Synthetic."});
        assert!(readable(&refused), "{provider} with the refusal of the version");
        // Without route checks the probe never compared the version.
        entry["feature_checks"]["interactive"]["route_checks"] = json!({});
        assert!(readable(&entry), "{provider} without route checks");
    }
}

#[test]
fn a_name_no_core_registers_is_refused() {
    let change = |pointer: &str, name: &str, value: Value| {
        let mut entry = entry("claude");
        entry.pointer_mut(pointer).unwrap()[name] = value;
        entry
    };
    for (pointer, name, value) in [
        ("/feature_checks/run/route_checks", "prompt_only/ephemeral/other", Value::Null),
        ("/feature_checks/run/route_checks", "other/ephemeral", Value::Null),
        ("/feature_checks/run/capabilities", "other", Value::Null),
        ("/feature_checks/run", "evidence", json!([["other", "prompt_only", "ephemeral"]])),
        ("/feature_checks/run", "evidence", json!([["reports", "prompt_only", "other"]])),
        ("/feature_checks/run", "deferred", json!(["Not a name"])),
        ("/feature_checks/run", "deferred", json!(vec!["account"; 17])),
        ("", "auth_status", json!("other")),
        ("", "usage_status", json!("other")),
        ("", "auth_source", json!("other")),
        ("/feature_checks/run", "problem", json!("x".repeat(4 * 1024 + 1))),
    ] {
        assert!(!readable(&change(pointer, name, value)), "{pointer} {name}");
    }
}

/// No core claims a profile below the version its own run requires.
#[test]
fn an_app_profile_below_the_run_floor_is_unavailable() {
    let claim = |version: &str| {
        let mut entry = entry("claude");
        entry["feature_checks"]["run"]["app_tools"] = json!({"problem": null, "minimum_version": version});
        let query = json!({"operation": "run", "permissions": "app_tools", "session": null, "resume": false});
        let answer = asked(entry, "run").ask(&query, Platform::Darwin).unwrap();
        answer[0].clone()
    };
    assert_eq!(claim("2.1.354")[1], true);
    let low = claim("1.0.0");
    assert_eq!((&low[1], &low[2]), (&json!(false), &json!("unsupported_setting")));
    assert_eq!(low[4], Value::Null);
}

/// The schema states the limits the core enforces: both take a value at its
/// limit and refuse the next.
#[test]
fn the_schema_states_the_limits_of_the_facts() {
    const PROBLEM: usize = 4 * 1024;
    let text = |length| json!("x".repeat(length));
    let checks = |length| json!(vec!["account"; length]);
    let names = |length| json!((0..length).map(|number| format!("f{number}")).collect::<Vec<_>>());
    let row = |length| json!(vec![["reports", "prompt_only", "ephemeral"]; length]);
    for (pointer, name, at, over) in [
        ("/feature_checks/run", "problem", text(PROBLEM), text(PROBLEM + 1)),
        ("/feature_checks/run/route_checks", "prompt_only/ephemeral", text(PROBLEM), text(PROBLEM + 1)),
        ("/feature_checks/run/app_tools", "problem", text(PROBLEM), text(PROBLEM + 1)),
        ("/feature_checks/auth", "sign_out", text(PROBLEM), text(PROBLEM + 1)),
        ("/feature_checks/run", "deferred", checks(16), checks(17)),
        ("/feature_checks/run", "deferred", json!(["a".repeat(64)]), json!(["a".repeat(65)])),
        ("/feature_checks/run", "evidence", row(128), row(129)),
        ("", "plan", text(32 * 1024), text(32 * 1024 + 1)),
        ("", "features", names(512), names(513)),
    ] {
        for (value, allowed) in [(at, true), (over, false)] {
            let mut entry = entry("claude");
            entry.pointer_mut(pointer).unwrap()[name] = value;
            let frame = json!({
                "type": "feature_status", "id": "asked", "query": {"operation": "auth"},
                "facts": entry, "core_features": [],
            });
            assert_eq!(readable(&frame["facts"]), allowed, "{pointer} {name}");
            assert_eq!(valid("feature-status.schema.json", &frame), allowed, "{pointer} {name}");
        }
    }
}

/// The entries the inventory makes, and the changed ones the core reads, all
/// have the shapes the schema states.
#[test]
fn the_schema_allows_the_entries_the_core_reads() {
    let cases = rules("cases.json");
    let changed = ["run", "interactive", "auth"].map(|operation| facts_cases::readable(&cases, operation));
    let probed = inventories::probe(&cases).iter();
    let mut asked_entries = 0;
    for (key, asked) in probed.chain(changed.iter().flatten()) {
        let frame = json!({
            "type": "feature_status", "id": "asked", "query": {"operation": "auth"}, "facts": asked.entry,
            "core_features": asked.features, "requested_operation": asked.requested,
        });
        assert!(valid("feature-status.schema.json", &frame), "{key}: {frame}");
        asked_entries += 1;
    }
    assert!(asked_entries > 100, "{asked_entries}");
}

/// The frame schema closes every object of the facts that the reader closes.
#[test]
fn an_unknown_nested_member_is_invalid_for_the_schema_and_the_reader() {
    let cases = super::rules("cases.json");
    let entry = &cases["facts"]["entries"]["claude"];
    let query = json!({"operation": "auth"});
    let frame = |facts: &Value| {
        json!({"type": "feature_status", "id": "asked", "query": query, "facts": facts, "core_features": []})
    };
    assert!(super::valid("feature-status.schema.json", &frame(entry)));
    let error = json!({"code": "cli_missing", "message": "Synthetic."});
    let mut base = entry.clone();
    base["error"] = error.clone();
    base["limits"] = json!([{"kind": "weekly", "used_percent": 1, "resets_at": null, "window_minutes": 1}]);
    base["feature_checks"]["run"]["probe_error"] = error;
    assert!(super::valid("feature-status.schema.json", &frame(&base)));
    for pointer in [
        "/error",
        "/limits/0",
        "/feature_checks",
        "/feature_checks/run",
        "/feature_checks/run/app_tools",
        "/feature_checks/run/probe_error",
    ] {
        let mut changed = base.clone();
        changed.pointer_mut(pointer).unwrap()["other"] = json!(1);
        assert!(!super::valid("feature-status.schema.json", &frame(&changed)), "{pointer}");
        assert!(super::Facts::read(&changed, &json!([]), None).is_none(), "{pointer}");
    }
}

#[test]
fn a_repeated_name_answers_like_a_single_one() {
    let asked = asked(entry("claude"), "run");
    let repeated = |names: &[&str]| json!(names.repeat(20));
    let legacy = json!({"operation": null, "permissions": "prompt_only", "session": null, "resume": false});
    let run = json!({
        "operation": "run", "permissions": "prompt_only", "session": null, "resume": false,
        "approval_mode": "ask", "native_tools": [],
    });
    for (query, names) in [
        (legacy, &["reports", "output_schema"][..]),
        (run, &["auto_deny", "reports", "auto_approve"][..]),
    ] {
        let answer = |selected: Value| {
            let mut query = query.clone();
            query["selected"] = selected;
            let frame = json!({
                "type": "feature_status", "id": "asked", "query": query, "facts": entry("claude"),
                "core_features": [],
            });
            assert!(valid("feature-status.schema.json", &frame), "{query}");
            asked.ask(&query, Platform::Darwin)
        };
        let once = answer(json!(names));
        assert!(once.is_some());
        assert_eq!(answer(repeated(names)), once, "{query}");
    }
}

#[test]
fn the_app_profile_answers_before_the_tool_names_are_checked() {
    for (operation, session) in [("run", Value::Null), ("interactive", json!("ephemeral"))] {
        let mut entry = entry("claude");
        let facts = &mut entry["feature_checks"][operation];
        facts["app_tools"] = json!({"problem": null, "minimum_version": "2.1.354"});
        let asked = asked(entry, operation);
        let answer = |tools: Value| {
            let query = json!({
                "operation": operation, "permissions": "app_tools", "session": session, "resume": false,
                "selected": [], "approval_mode": "ask", "native_tools": tools,
            });
            asked.answer(&query, Platform::Darwin).unwrap()
        };
        for empty in [Value::Null, json!([]), json!(""), json!(false), json!(0), json!({})] {
            let found = answer(empty.clone());
            assert_eq!(found["features"][0]["available"], true, "{operation} {empty}: {found}");
        }
        let named = answer(json!(["web_search"]));
        assert_eq!(named["features"][0]["available"], false, "{operation}: {named}");
        for unknown in [json!(["bogus"]), json!(["web_search", "web_search"]), json!("bogus"), json!(true), json!(1)] {
            assert_eq!(answer(unknown.clone()), named, "{operation} {unknown}");
        }
    }
}
