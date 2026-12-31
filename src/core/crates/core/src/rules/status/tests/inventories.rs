//! The queries of the status section and the probed inventories they run on.

use super::{Asked, PROVIDERS};
use crate::rules::evidence::schema_fake_cli;
use crate::system::policy::LocalOnly;
use crate::system::process::stop_channel;
use crate::wire::protocol::{FEATURES, Inbound, parse_frame};
use serde_json::{Map, Value, json};
use std::sync::OnceLock;
use tokio::time::Instant;

pub(super) const HAND_BUILT_QUERIES: usize = 4286;
pub(super) const PROBED_QUERIES: usize = 47944;
/// What is no status query of a core: the inventory's own answer, and a list
/// where Python wants a tuple.
pub(super) const HAND_BUILT_SKIPPED: [(&str, usize); 2] = [("bad, argument type of the SDK", 2), ("info (not a status)", 2)];
pub(super) const PROBED_SKIPPED: [(&str, usize); 2] = [("bad, argument type of the SDK", 80), ("info (not a status)", 80)];

/// Whether a bad query only passes a list where Python wants a tuple.
pub(super) fn language_type(cases: &Value, key: &str) -> bool {
    cases["queries"]["bad"][key.parse::<usize>().unwrap()]["selected"].is_array()
}

/// The keyword arguments the Python recorder used for one query, rebuilt from
/// its group and key.
pub(super) fn arguments(cases: &Value, group: &str, key: &str) -> Value {
    let parts: Vec<&str> = group.split('|').collect();
    if group == "auth" {
        return json!({"operation": "auth"});
    }
    if parts[0] == "legacy" {
        // A number stands where Python wrote 1.
        let value = |text: &str| match text {
            "None" => Value::Null,
            "True" => json!(true),
            "False" => json!(false),
            "1" => json!(1),
            other => json!(other),
        };
        let selected: Vec<&str> = key.split(',').filter(|name| !name.is_empty()).collect();
        return json!({
            "permissions": value(parts[1]), "session": value(parts[2]),
            "resume": value(parts[3]), "selected": selected,
        });
    }
    if group == "bad" {
        let mut bad = cases["queries"]["bad"][key.parse::<usize>().unwrap()].clone();
        for value in bad.as_object_mut().unwrap().values_mut() {
            if let Some(tuple) = value.get("$tuple") {
                *value = tuple.clone();
            }
        }
        return bad;
    }
    let mut arguments = json!({"operation": parts[0], "permissions": parts[1]});
    match parts[2..] {
        ["tool_pairs"] if key == "web_search+web_fetch" => {
            arguments["native_tools"] = json!(["web_search", "web_fetch"]);
        }
        ["tool_pairs"] => {
            arguments["selected"] = json!(["image_input"]);
            arguments["native_tools"] = json!(["image_generation"]);
        }
        ["defaults"] => match key.split_once('/') {
            Some((name, tool)) => {
                arguments["selected"] = json!([name]);
                arguments["native_tools"] = json!([tool]);
            }
            None => arguments["selected"] = key.split(',').collect(),
        },
        [session, resume, last] => {
            arguments["session"] = if session == "None" { Value::Null } else { json!(session) };
            arguments["resume"] = json!(resume == "True");
            match last {
                "tools" => arguments["native_tools"] = json!([key]),
                "ask" if !key.is_empty() => arguments["selected"] = json!([key]),
                mode => arguments["approval_mode"] = json!(mode),
            }
        }
        _ => panic!("unknown query group {group}"),
    }
    arguments
}

/// The fake CLI of one variant, as the recorder writes it.
fn scenario(provider: &str, cli: &Value) -> Value {
    let signed_in = cli["signed_in"].as_bool().unwrap_or(true);
    let mut scenario = json!({"version": cli[provider]});
    if provider == "claude" {
        scenario["account"] = json!({"result": if signed_in {
            json!({"loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty",
                   "subscriptionType": "max"})
        } else {
            json!({"loggedIn": false})
        }});
        scenario["agents"] = json!({"result": []});
    } else {
        scenario["account"] = json!({"result": if signed_in {
            json!({"account": {"type": "chatgpt", "planType": "prolite"}, "requiresOpenaiAuth": true})
        } else {
            json!({"account": null, "requiresOpenaiAuth": true})
        }});
    }
    if cli["omit_help"] == true {
        scenario["help"] = json!({"raw": "Usage: synthetic\n"});
    }
    scenario
}

/// The `list_providers` frame of one variant and operation.
fn frame(root: &std::path::Path, variant: &str, cli: &Value, operation: &Value) -> Value {
    let mut executables = Map::new();
    for provider in PROVIDERS {
        let command = if cli.is_null() {
            json!([root.join(format!("absent-{provider}"))])
        } else {
            let path = root.join(format!("{variant}.{provider}.json"));
            let mut scenario = scenario(provider, cli);
            scenario["observe"] = json!(format!("{variant}.{provider}.observations.jsonl"));
            std::fs::write(&path, scenario.to_string()).unwrap();
            json!([schema_fake_cli(), path])
        };
        executables.insert(provider.to_owned(), command);
    }
    let mut frame = json!({
        "type": "list_providers", "include_usage": false, "deadline_seconds": 120,
        "executables": executables,
    });
    match operation.as_str() {
        Some("models") => {
            frame["include_models"] = json!(true);
            frame["operation"] = json!("run");
        }
        Some(operation) => frame["operation"] = json!(operation),
        None => {}
    }
    if operation == "auth" {
        frame["operation_facts_v1"] = json!(true);
    }
    frame
}

/// The entries of one inventory, as the core would send them.
async fn inventory(frame: &Value) -> Vec<Value> {
    let Inbound::Inventory(request) = parse_frame(frame.to_string().as_bytes(), true) else {
        panic!("not an inventory: {frame}");
    };
    let (_handle, stop) = stop_channel();
    let negotiated = request.operation_facts_v1;
    let entries = crate::run::operation::inventory(request, &stop, Instant::now(), LocalOnly::Off).await;
    // Installer facts are only checked for their shape, so none are looked up.
    let installers = negotiated.then(|| {
        ["https://developers.openai.com/codex/cli/", "https://code.claude.com/docs/en/setup"]
            .map(|url| json!({"reason": null, "source": null, "setup_url": url, "remedy": null}))
    });
    crate::run::operation::finish_inventory(entries, &stop, None, installers)
}

/// The facts of every probed inventory, keyed as the recording names it. The
/// tests that need them share one probe.
pub(super) fn probe(cases: &Value) -> &'static [(String, Asked)] {
    static PROBED: OnceLock<Vec<(String, Asked)>> = OnceLock::new();
    PROBED.get_or_init(|| probe_all(cases))
}

fn probe_all(cases: &Value) -> Vec<(String, Asked)> {
    crate::system::process::start_test_spawner();
    let root = crate::system::platform::TemporaryDirectory::for_test();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mut probed = Vec::new();
    for (variant, cli) in cases["clis"].as_object().unwrap() {
        for operation in cases["inventories"].as_array().unwrap() {
            let frame = frame(root.path(), variant, cli, operation);
            let entries = runtime.block_on(inventory(&frame));
            // An inventory of models was asked without naming an operation.
            let requested = operation.as_str().filter(|name| *name != "models");
            let name = operation.as_str().unwrap_or("None");
            for entry in entries {
                let provider = entry["provider"].as_str().unwrap();
                let key = format!("{provider}/{variant}/{name}");
                let asked = Asked {
                    features: json!(FEATURES),
                    requested: requested.map(str::to_owned),
                    entry,
                };
                assert!(asked.readable(), "unreadable entry {key}: {}", asked.entry);
                probed.push((key, asked));
            }
        }
    }
    probed
}
