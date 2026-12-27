//! The answers an inventory delivers: each equals the answer to the same fresh
//! question, for every key and every entry of the recording.

use super::super::delivery::attach;
use super::{Asked, PROVIDERS, SYSTEMS, facts_cases, inventories, rules};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// Every key an entry carries, written out apart from the delivery: each
/// operation with its profiles, retentions and modes, sign-in, and the form
/// without an operation.
fn expected_keys() -> BTreeSet<String> {
    let retentions = [
        (json!(null), false),
        (json!("ephemeral"), false),
        (json!("persistent"), false),
        (json!("persistent"), true),
    ];
    // Only a chat is persistent where the session is not named.
    let resumed_chat = (json!(null), true);
    let profiles = ["prompt_only", "workspace_read", "user_cli", "app_tools"];
    let modes = ["ask", "accept_edits", "plan", "auto_review", "full_access"];
    let mut keys = vec![json!(["auth", null, null, null, null])];
    for (operation, extra) in [("run", None), ("interactive", Some(&resumed_chat))] {
        for permissions in profiles {
            for (session, resume) in retentions.iter().chain(extra) {
                keys.extend(modes.map(|mode| json!([operation, permissions, session, resume, mode])));
            }
        }
    }
    for permissions in &profiles[..3] {
        for (session, resume) in &retentions {
            keys.push(json!([null, permissions, session, resume, null]));
        }
    }
    // Run 80, chat 100, sign-in 1, without an operation 12.
    assert_eq!(keys.len(), 193);
    keys.iter().map(Value::to_string).collect()
}

/// The keyword arguments of the fresh question one key stands for.
fn arguments(key: &Value) -> Value {
    let [operation, permissions, session, resume, mode] = key.as_array().unwrap().as_slice() else {
        panic!("not a key: {key}");
    };
    if operation == "auth" {
        return json!({"operation": "auth"});
    }
    let mut arguments = json!({"permissions": permissions, "session": session, "resume": resume});
    if !operation.is_null() {
        arguments["operation"] = operation.clone();
        arguments["approval_mode"] = mode.clone();
    }
    arguments
}

/// Every entry the recorded cases ask about.
fn entries() -> Vec<(String, Asked)> {
    let cases = rules("cases.json");
    let mut found: Vec<(String, Asked)> = inventories::probe(&cases).to_vec();
    for operation in ["run", "interactive", "auth", "models"] {
        found.extend(facts_cases::readable(&cases, operation));
    }
    found.extend(PROVIDERS.map(|provider| (format!("{provider}/hand_built"), Asked::hand_built(provider))));
    found
}

/// The entry with its delivered answers.
fn delivered(asked: &Asked, platform: crate::system::platform::Platform) -> Value {
    let mut entries = [asked.entry.clone()];
    attach(&mut entries, &asked.features, asked.requested.as_deref(), platform);
    entries[0].take()
}

/// The delivered rows of one query, in the recording's form.
fn delivered_rows(rows: &[Value], numbers: &Value) -> Value {
    let row = |number: &Value| &rows[usize::try_from(number.as_u64().unwrap()).unwrap()];
    let fields = |found: &Value| super::FIELDS.iter().map(|&field| found[field].clone()).collect::<Value>();
    numbers.as_array().unwrap().iter().map(|number| fields(row(number))).collect()
}

/// Every key of one entry, on every system.
fn compare(name: &str, asked: &Asked, expected: &BTreeSet<String>) {
    let systems = SYSTEMS.map(|(system, platform)| (system, platform, delivered(asked, platform)));
    let queries = |entry: &Value| entry["status_answers"]["queries"].as_array().unwrap().clone();
    for (system, _, entry) in &systems {
        let rows = entry["status_answers"]["answers"].as_array().unwrap();
        let distinct: BTreeSet<String> = rows.iter().map(Value::to_string).collect();
        assert_eq!(distinct.len(), rows.len(), "{system} {name}: a repeated row");
        let keys: Vec<String> = queries(entry).iter().map(|query| query[0].to_string()).collect();
        assert_eq!(keys.len(), expected.len(), "{system} {name}: a repeated or missing key");
        assert_eq!(&keys.into_iter().collect::<BTreeSet<_>>(), expected, "{system} {name}");
    }
    for (index, query) in queries(&systems[0].2).iter().enumerate() {
        let key = &query[0];
        let mut frame = asked.frame(&arguments(key)).unwrap_or_else(|| panic!("{name} {key}"));
        for (system, platform, entry) in &systems {
            let answers = &entry["status_answers"];
            let query = &answers["queries"][index];
            assert_eq!(&query[0], key);
            frame.platform = *platform;
            let found = delivered_rows(answers["answers"].as_array().unwrap(), &query[1]);
            assert_eq!(super::recorded_form(&frame.answer()), found, "{system} {name} {key}");
        }
    }
}

#[test]
fn a_delivered_answer_equals_the_fresh_answer_to_its_key() {
    let mut seen = BTreeSet::new();
    let entries: Vec<(String, Asked)> = entries()
        .into_iter()
        .filter(|(_, asked)| {
            let facts = json!([asked.entry, asked.features, asked.requested]);
            seen.insert(facts.to_string())
        })
        .collect();
    let threads = 4;
    let expected = expected_keys();
    std::thread::scope(|scope| {
        for start in 0..threads {
            let (entries, expected) = (&entries, &expected);
            scope.spawn(move || {
                for (name, asked) in entries.iter().skip(start).step_by(threads) {
                    compare(name, asked, expected);
                }
            });
        }
    });
    assert_eq!(entries.len(), 178, "distinct entries compared");
}

#[test]
fn an_entry_the_core_cannot_read_gets_no_answers() {
    let asked = Asked {
        entry: json!({"provider": "claude", "auth_status": "other"}),
        ..Asked::hand_built("claude")
    };
    let entry = delivered(&asked, SYSTEMS[0].1);
    assert_eq!(entry, asked.entry);
}

#[test]
fn the_schema_states_the_domain_of_every_key_position() {
    let registry = fake_cli::schemas::registry().unwrap();
    let reference = format!("{}status.schema.json#/$defs/status_answers", fake_cli::schemas::SCHEMA_BASE);
    let schema = jsonschema::options()
        .with_registry(&registry)
        .build(&json!({"$ref": reference}))
        .unwrap();
    let delivered = delivered(&Asked::hand_built("claude"), SYSTEMS[0].1)["status_answers"].take();
    assert!(schema.is_valid(&delivered));
    let queries = delivered["queries"].as_array().unwrap();
    for position in 0..5 {
        for other in [json!("other"), json!(1)] {
            let mut changed = delivered.clone();
            changed["queries"][0][0][position] = other.clone();
            assert!(!schema.is_valid(&changed), "position {position}: {other}");
        }
    }
    for extra in [json!([queries[0][0], [], []]), json!([["run", "prompt_only", null, false], []])] {
        let mut changed = delivered.clone();
        changed["queries"][0] = extra.clone();
        assert!(!schema.is_valid(&changed), "{extra}");
    }
}
