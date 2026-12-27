//! The changed facts of `cases.json`, asked as `_rule_facts.py` asks them.

use super::{Asked, PROVIDERS, Recording, Tally};
use crate::system::platform::Platform;
use serde_json::{Value, json};

pub(super) const QUERIES: usize = 26354;
/// Changes the SDK refuses as a whole listing, and shapes only the core refuses.
pub(super) const SKIPPED: [(&str, usize); 2] =
    [("listing refused by an SDK check", 6), ("refused by the core only", 346)];
/// How many changed entries of each operation are read, so none drops out unseen.
const READABLE: [(&str, usize); 4] =
    [("run", 52), ("interactive", 34), ("auth", 31), ("models", 4)];
/// Parts the app profile is asked for.
const APP_PARTS: [&str; 5] = [
    "app_tools_multi_server",
    "app_tools_system_prompt",
    "turn_usage",
    "text",
    "reports",
];

/// The two entries of one change.
fn entries(cases: &Value, paths: &Value, auth: bool, only: Option<&str>) -> Vec<Value> {
    PROVIDERS
        .iter()
        .rev()
        .map(|&provider| {
            let mut entry = cases["facts"]["entries"][provider].clone();
            if auth {
                for (name, value) in cases["facts"]["auth_entries"][provider].as_object().unwrap() {
                    entry[name] = value.clone();
                }
                entry["feature_checks"] = json!({"auth": entry["feature_checks"]["auth"]});
            }
            if only.is_none_or(|only| only == provider) {
                for change in paths.as_array().unwrap() {
                    apply(&mut entry, change[0].as_array().unwrap(), &change[1]);
                }
            }
            entry
        })
        .collect()
}

fn apply(node: &mut Value, path: &[Value], value: &Value) {
    let [key, rest @ ..] = path else {
        return;
    };
    let index = key.as_u64().map(|index| usize::try_from(index).unwrap());
    if rest.is_empty() {
        if value == "$delete" {
            match index {
                Some(index) => drop(node.as_array_mut().unwrap().remove(index)),
                None => drop(node.as_object_mut().unwrap().remove(key.as_str().unwrap())),
            }
            return;
        }
        match index {
            Some(index) => node[index] = value.clone(),
            None => node[key.as_str().unwrap()] = value.clone(),
        }
        return;
    }
    let next = match index {
        Some(index) => &mut node[index],
        None => &mut node[key.as_str().unwrap()],
    };
    apply(next, rest, value);
}

/// (key, keyword arguments) of the queries of one changed inventory.
fn queries(cases: &Value, operation: &str) -> Vec<(String, Value)> {
    if operation == "auth" {
        return vec![("auth".to_owned(), json!({"operation": "auth"}))];
    }
    let operation = if operation == "models" { "run" } else { operation };
    let mut queries = vec![
        ("legacy".to_owned(), json!({})),
        ("legacy user_cli".to_owned(), json!({"permissions": "user_cli"})),
    ];
    for permissions in ["prompt_only", "user_cli", "app_tools"] {
        let mut shapes = vec![(None, false), (Some("persistent"), true)];
        if permissions == "app_tools" {
            shapes.push((Some("ephemeral"), false));
        }
        for (session, resume) in shapes {
            let base = json!({
                "operation": operation, "permissions": permissions, "session": session, "resume": resume,
            });
            let key = format!(
                "{permissions}|{}|{}",
                session.unwrap_or("None"),
                if resume { "True" } else { "False" }
            );
            queries.push((key.clone(), base.clone()));
            let names: Vec<&str> = if permissions == "app_tools" {
                APP_PARTS.to_vec()
            } else {
                cases["queries"]["features"].as_array().unwrap().iter().map(|name| name.as_str().unwrap()).collect()
            };
            let mut with = |suffix: &str, extra: Value| {
                let mut arguments = base.clone();
                for (name, value) in extra.as_object().unwrap() {
                    arguments[name] = value.clone();
                }
                queries.push((format!("{key}|{suffix}"), arguments));
            };
            for name in names {
                with(name, json!({"selected": [name]}));
            }
            for tool in ["web_search", "image_generation"] {
                with(tool, json!({"native_tools": [tool]}));
            }
            with("templates", json!({"selected": ["image_input"], "native_tools": ["image_generation"]}));
        }
    }
    queries
}

/// Whether every row says that no core answered: what an SDK shows for a frame
/// the core refuses.
/// What a status says where no core answers it.
const NO_ANSWER: &str = "The core exited without a result.";
/// What a listing of a core without a required feature fails with.
const OLDER_CORE: &str = "The core is older than this SDK. Update the core or remove AGENT_SUBPROCESS_CORE_PATH.";

/// Every row closed with `message`, under the names `answered` has in its order,
/// and beside them only the selected ones it does not list.
fn closed(rows: &Value, message: &str, answered: &Value, arguments: &Value) -> bool {
    let (Some(rows), Some(answered)) = (rows.as_array(), answered.as_array()) else {
        return false;
    };
    let listed: Vec<&Value> = answered.iter().map(|row| &row[0]).collect();
    let selected = arguments["selected"].as_array().map_or(&[][..], Vec::as_slice);
    let (shared, beside): (Vec<&Value>, Vec<&Value>) =
        rows.iter().map(|row| &row[0]).partition(|name| listed.contains(name));
    rows.iter().all(|row| row[1] == false && row[2] == "core_error" && row[3] == message)
        && shared == listed
        && beside.len() == selected.iter().filter(|name| !listed.contains(name)).count()
        && beside.iter().all(|name| selected.contains(name))
}

/// The entry no change touched, as a core that advertises everything reads it.
fn unchanged(cases: &Value, operation: &str, provider: &str) -> Asked {
    let facts = &cases["facts"];
    Asked {
        entry: entries(cases, &json!([]), operation == "auth", None)
            .into_iter()
            .find(|entry| entry["provider"] == provider)
            .unwrap(),
        features: facts["hello"].clone(),
        requested: requested(operation),
    }
}

struct Case<'a> {
    name: String,
    operation: &'a str,
    features: Value,
    entries: Vec<Value>,
}

/// Every change, then a core without each bit of `hello_missing`.
fn cases_of(cases: &Value) -> Vec<Case<'_>> {
    let facts = &cases["facts"];
    let mut found = Vec::new();
    for (operation, changes) in facts["changes"].as_object().unwrap() {
        for change in changes.as_array().unwrap() {
            let auth = operation == "auth";
            let mut features = facts["hello"].as_array().unwrap().clone();
            if auth {
                features.push(json!("operation_facts_v1"));
            }
            found.push(Case {
                name: format!("{operation}/{}", change[0].as_str().unwrap()),
                operation,
                features: json!(features),
                entries: entries(cases, &change[1], auth, change[2].as_str()),
            });
        }
    }
    for bit in facts["hello_missing"].as_array().unwrap() {
        let features: Vec<_> = facts["hello"].as_array().unwrap().iter().filter(|name| *name != bit).collect();
        found.push(Case {
            name: format!("run/core without {}", bit.as_str().unwrap()),
            operation: "run",
            features: json!(features),
            entries: entries(cases, &json!([]), false, None),
        });
    }
    found
}

/// Checks of a whole listing that stay in the SDK: which parts `hello` promised,
/// and the installer's values. The SDK never sends such an entry on.
const SDK_LISTING_CHECKS: [&str; 3] = ["auth/gui_missing", "auth/install_missing", "auth/install_bad_source"];

/// Shapes the SDK passes over and the core refuses as a bad frame.
const CORE_REFUSES: [&str; 1] = ["run/checks_not_object"];

/// An inventory of models was asked without naming an operation.
fn requested(operation: &str) -> Option<String> {
    Some(operation).filter(|name| *name != "models").map(str::to_owned)
}

/// Every changed entry of one operation that the core reads and an SDK sends on,
/// as the question carries it.
pub(super) fn readable(cases: &Value, operation: &str) -> Vec<(String, Asked)> {
    let mut found = Vec::new();
    let sent = |case: &Case| case.operation == operation && !SDK_LISTING_CHECKS.contains(&case.name.as_str());
    for case in cases_of(cases).into_iter().filter(sent) {
        for entry in case.entries {
            let provider = entry["provider"].as_str().unwrap();
            let name = format!("{}/{provider}", case.name);
            let asked = Asked {
                entry,
                features: case.features.clone(),
                requested: requested(operation),
            };
            if asked.readable() {
                found.push((name, asked));
            }
        }
    }
    let expected = READABLE.iter().find(|(name, _)| *name == operation).unwrap().1;
    assert_eq!(found.len(), expected, "readable entries of {operation}");
    found
}

pub(super) fn ask(recording: &Recording, tally: &mut Tally, system: (&str, Platform)) {
    let recorded = recording.data["systems"][system.0]["facts"].as_object().unwrap();
    let mut blocks = 0;
    for case in cases_of(&recording.cases) {
        for entry in &case.entries {
            let provider = entry["provider"].as_str().unwrap();
            let name = format!("{}/{provider}", case.name);
            blocks += 1;
            let block = recording.block(&recorded[&name]);
            let queries = queries(&recording.cases, case.operation);
            if SDK_LISTING_CHECKS.contains(&case.name.as_str()) {
                *tally.later.entry("listing refused by an SDK check").or_default() += queries.len();
                continue;
            }
            let asked = Asked {
                entry: entry.clone(),
                features: case.features.clone(),
                requested: requested(case.operation),
            };
            if CORE_REFUSES.contains(&case.name.as_str()) {
                for (_, arguments) in &queries {
                    assert_eq!(asked.ask(arguments, system.1), None, "{name}");
                }
                *tally.later.entry("refused by the core only").or_default() += queries.len();
                continue;
            }
            let readable = asked.readable();
            let reference = unchanged(&recording.cases, case.operation, provider);
            let older = case.name.starts_with("core without ");
            for (key, arguments) in queries {
                let expected = recording.outcome(&block[&key]);
                let label = || format!("{} facts {name} {key}", system.0);
                let named = |message| {
                    reference
                        .ask(&arguments, system.1)
                        .is_some_and(|answered| closed(&expected, message, &answered, &arguments))
                };
                // The listing of such a core fails, so no question reaches a core.
                if older && named(OLDER_CORE) {
                    *tally.later.entry("listing refused by an SDK check").or_default() += 1;
                    continue;
                }
                match asked.ask(&arguments, system.1) {
                    Some(found) => tally.compare(label, &expected, &found),
                    // Facts that contradict their entry: nothing is available.
                    None if !readable && named(NO_ANSWER) => tally.equal += 1,
                    None => tally.compare(label, &expected, &json!("frame refused")),
                }
            }
        }
    }
    assert_eq!(blocks, recorded.len(), "every recorded case is asked");
}
