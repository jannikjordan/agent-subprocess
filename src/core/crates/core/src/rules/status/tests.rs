//! `feature_status` against the recorded answers: every query, complete tuples
//! in order.
//!
//! The hand-built values and the changed facts of `cases.json` are asked for
//! all three systems on every host. The inventories of the CLI variants are
//! probed, so each host asks those of its own system. Only the answers that are
//! no status, and a selection with the wrong argument type, are counted instead.

mod admission;
mod agreement;
mod agreement_chat;
mod delivery;
mod facts_cases;
mod inventories;
mod moved_from_python;
mod stricter;

use super::facts::Facts;
use crate::system::platform::{self, Platform};

use crate::wire::protocol::{Inbound, StatusFrame, parse_frame};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::LazyLock;

const SYSTEMS: [(&str, Platform); 3] = [
    ("darwin", Platform::Darwin),
    ("linux", Platform::Linux),
    ("win32", Platform::Win32),
];
const PROVIDERS: [&str; 2] = ["claude", "codex"];
/// Members of a row, in the order the recording writes them.
const FIELDS: [&str; 10] = [
    "name", "available", "code", "message", "minimum_version", "deferred_checks", "reason",
    "remedy", "live_verified", "eligible_native_tools",
];

fn rules(name: &str) -> Value {
    let path = format!("{}/../../../../tests/conformance/rules/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// Whether the schema file called `name` allows the frame.
fn valid(name: &str, frame: &Value) -> bool {
    static SCHEMAS: LazyLock<[(&str, jsonschema::Validator); 2]> = LazyLock::new(|| {
        let registry = fake_cli::schemas::registry().unwrap();
        ["feature-status.schema.json", "status.schema.json"]
            .map(|name| (name, fake_cli::schemas::validator(&registry, name).unwrap()))
    });
    let (_, schema) = SCHEMAS.iter().find(|(known, _)| *known == name).unwrap();
    schema.is_valid(frame)
}

/// A folder that is absolute on this system.
fn workspace() -> &'static str {
    if cfg!(windows) { "C:\\workspace" } else { "/workspace" }
}

struct Recording {
    data: Value,
    cases: Value,
}

impl Recording {
    fn load() -> Self {
        Self {
            data: rules("recording.json"),
            cases: rules("cases.json"),
        }
    }

    /// The {query: outcome number} of a block.
    fn block(&self, name: &Value) -> &serde_json::Map<String, Value> {
        self.data["blocks"][name.as_str().unwrap()].as_object().unwrap()
    }

    /// The outcome, with status rows written out.
    fn outcome(&self, number: &Value) -> Value {
        let found = &self.data["outcomes"][usize::try_from(number.as_u64().unwrap()).unwrap()];
        match found.as_array() {
            Some(items) if items.first().is_some_and(Value::is_u64) => items
                .iter()
                .map(|row| self.data["statuses"][usize::try_from(row.as_u64().unwrap()).unwrap()].clone())
                .collect(),
            _ => found.clone(),
        }
    }
}

/// How many queries agreed, and which did not.
#[derive(Default)]
struct Tally {
    equal: usize,
    different: Vec<String>,
    /// Left to a later bundle, by kind.
    later: BTreeMap<&'static str, usize>,
}

impl Tally {
    fn compare(&mut self, label: impl FnOnce() -> String, expected: &Value, found: &Value) {
        if expected == found {
            self.equal += 1;
        } else {
            self.different.push(format!("{}\n  recorded {expected}\n  answered {found}", label()));
        }
    }

    fn assert_equal(&self, what: &str) {
        let shown: Vec<_> = self.different.iter().take(8).cloned().collect();
        eprintln!(
            "{what}: {} equal, {} different, later {:?}",
            self.equal,
            self.different.len(),
            self.later
        );
        assert!(self.different.is_empty(), "{}", shown.join("\n"));
    }
}

/// What one `feature_status` frame needs beside the query.
#[derive(Clone)]
struct Asked {
    entry: Value,
    features: Value,
    requested: Option<String>,
}

impl Asked {
    fn hand_built(provider: &str) -> Self {
        Self {
            entry: json!({"provider": provider}),
            features: json!([]),
            requested: None,
        }
    }

    /// Whether the core reads these facts at all.
    fn readable(&self) -> bool {
        Facts::read(&self.entry, &self.features, Some(&json!(self.requested))).is_some()
    }

    /// The answer to the keyword arguments of one recorded call, in the
    /// recording's form; None for a frame the core refuses.
    fn ask(&self, arguments: &Value, platform: Platform) -> Option<Value> {
        let answer = self.answer(arguments, platform)?;
        assert!(valid("status.schema.json", &answer), "{answer}");
        Some(recorded_form(&answer))
    }

    /// The `status` frame alone, for the grids too large to validate each time.
    fn answer(&self, arguments: &Value, platform: Platform) -> Option<Value> {
        let mut frame = self.frame(arguments)?;
        frame.platform = platform;
        Some(frame.answer())
    }

    /// The frame of one question, as the core reads it.
    fn frame(&self, arguments: &Value) -> Option<Box<StatusFrame>> {
        let mut query = match arguments["operation"].as_str() {
            Some("auth") => arguments.clone(),
            Some(_) => json!({
                "operation": "run", "permissions": "prompt_only", "session": null,
                "resume": false, "selected": [], "approval_mode": "ask", "native_tools": [],
            }),
            // The form without an operation.
            None => json!({
                "operation": null, "permissions": "prompt_only", "session": null,
                "resume": false, "selected": [],
            }),
        };
        for (name, value) in arguments.as_object().unwrap() {
            query[name] = value.clone();
        }
        let frame = json!({
            "type": "feature_status", "id": "asked", "query": query, "facts": self.entry,
            "core_features": self.features, "requested_operation": self.requested,
        });
        match parse_frame(frame.to_string().as_bytes(), true) {
            Inbound::Status(frame) => Some(Box::new(frame)),
            _ => None,
        }
    }
}

/// A `status` frame as the recording writes an answer.
fn recorded_form(frame: &Value) -> Value {
    let refusal = &frame["refusal"];
    if refusal.is_null() {
        let rows = frame["features"].as_array().unwrap().iter();
        return rows
            .map(|status| FIELDS.iter().map(|&field| status[field].clone()).collect::<Value>())
            .collect();
    }
    // The exception an SDK raises for this way of refusing.
    let class = match refusal["raise_as"].as_str() {
        Some("setting") => "RunSettingError",
        _ => "another exception",
    };
    json!([
        "raise", class, refusal["code"], refusal["message"], refusal["reason"],
        refusal["tool"], refusal["remedy"],
    ])
}

/// Ask every query of one inventory's groups, as the recording names them.
fn ask_inventory(
    recording: &Recording,
    tally: &mut Tally,
    system: (&str, Platform),
    inventory: &str,
    asked: &Asked,
) {
    let groups = recording.data["systems"][system.0]["status"][inventory].as_object().unwrap();
    for (group, name) in groups {
        let block = recording.block(name);
        let kind = group.split('|').next().unwrap();
        for (key, number) in block {
            // A list where the SDK wants a tuple is its own language check.
            if kind == "bad" && inventories::language_type(&recording.cases, key) {
                *tally.later.entry("bad, argument type of the SDK").or_default() += 1;
                continue;
            }
            if kind == "info" {
                *tally.later.entry("info (not a status)").or_default() += 1;
                continue;
            }
            let expected = recording.outcome(number);
            let label = || format!("{} {inventory} {group} {key}", system.0);
            let arguments = inventories::arguments(&recording.cases, group, key);
            match asked.ask(&arguments, system.1) {
                Some(found) => tally.compare(label, &expected, &found),
                // A value outside its set: the SDK raises ValueError, the core refuses the frame.
                None => tally.compare(label, &expected[1], &json!("ValueError")),
            }
        }
    }
}

#[test]
fn hand_built_values_answer_as_recorded_on_every_system() {
    let recording = Recording::load();
    for system in SYSTEMS {
        let mut tally = Tally::default();
        for provider in PROVIDERS {
            let inventory = format!("{provider}/hand_built");
            ask_inventory(&recording, &mut tally, system, &inventory, &Asked::hand_built(provider));
        }
        tally.assert_equal(&format!("{} hand_built", system.0));
        assert_eq!(tally.equal, inventories::HAND_BUILT_QUERIES);
        assert_eq!(tally.later, BTreeMap::from(inventories::HAND_BUILT_SKIPPED));
    }
}

#[test]
fn changed_facts_answer_as_recorded_on_every_system() {
    let recording = Recording::load();
    for system in SYSTEMS {
        let mut tally = Tally::default();
        facts_cases::ask(&recording, &mut tally, system);
        tally.assert_equal(&format!("{} facts", system.0));
        assert_eq!(tally.equal, facts_cases::QUERIES);
        assert_eq!(tally.later, BTreeMap::from(facts_cases::SKIPPED));
    }
}

#[test]
fn probed_inventories_of_this_system_answer_as_recorded() {
    let host = platform::current().unwrap();
    let system = SYSTEMS.into_iter().find(|system| system.1 == host).unwrap();
    let recording = Recording::load();
    let mut tally = Tally::default();
    let probed = inventories::probe(&recording.cases);
    for (inventory, asked) in probed {
        ask_inventory(&recording, &mut tally, system, inventory, asked);
    }
    tally.assert_equal(&format!("{} probed", system.0));
    let recorded = recording.data["systems"][system.0]["status"].as_object().unwrap();
    // Every recorded inventory is asked: these, the hand-built pair and the listing refusals.
    assert_eq!(recorded.len(), probed.len() + PROVIDERS.len() + 1);
    assert_eq!(tally.equal, inventories::PROBED_QUERIES);
    assert_eq!(tally.later, BTreeMap::from(inventories::PROBED_SKIPPED));
}
