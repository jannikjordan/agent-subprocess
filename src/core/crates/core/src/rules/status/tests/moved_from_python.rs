//! Checks the Python tests had before the core answered the status: they need a
//! changed admission table or an inventory without receipts.

use super::stricter::entry;
use super::Asked;
use crate::rules::run_rules::{TEST_ADMISSION_ROUTES, table::ADMISSION_ROUTES};
use crate::system::platform::Platform;
use serde_json::{Value, json};

/// The named row of a status answer in the recording's form.
fn row(asked: &Asked, arguments: &Value, name: &str) -> Vec<Value> {
    let answer = asked.ask(arguments, Platform::Darwin).unwrap();
    let rows = answer.as_array().unwrap();
    rows.iter().find(|row| row[0] == name).unwrap().as_array().unwrap().clone()
}

fn asked(entry: Value, features: &[&str]) -> Asked {
    Asked {
        entry,
        features: json!(features),
        requested: Some("run".to_owned()),
    }
}

#[test]
fn a_receipt_of_the_combination_adds_its_floor_and_the_live_claim() {
    let images = |minimum: Option<[u32; 3]>, version: &str| {
        let rows = ADMISSION_ROUTES
            .iter()
            .map(|&(feature, provider, os, permissions, keep, window, found)| {
                let found = if feature == "image_generation_with_images" { minimum } else { found };
                (feature, provider, os, permissions, keep, window, found)
            })
            .collect();
        let mut facts = entry("codex");
        // Only the run facts: the others name the version of the entry.
        facts["feature_checks"] = json!({"run": facts["feature_checks"]["run"]});
        facts.as_object_mut().unwrap().remove("operation_facts_v1");
        facts["version"] = json!(version);
        let run = &mut facts["feature_checks"]["run"];
        run["version"] = json!(version);
        for part in ["image_generation", "image_input"] {
            run["route_checks"][format!("prompt_only/ephemeral/{part}")] = Value::Null;
        }
        let core = asked(facts, &["native_tools", "image_generation", "image_input"]);
        let query = json!({"operation": "run", "native_tools": ["image_generation"]});
        let found = TEST_ADMISSION_ROUTES.sync_scope(rows, || row(&core, &query, "image_input"));
        (found[1].clone(), found[8].clone(), found[4].clone(), found[3].clone())
    };
    let (available, live, _, message) = images(None, "codex-cli 0.180.0");
    assert_eq!((available, live), (json!(true), json!(false)));
    assert!(message.as_str().unwrap().contains("no live test"), "{message}");
    let (available, live, minimum, _) = images(Some([0, 181, 0]), "codex-cli 0.181.0");
    assert_eq!((available, live, minimum), (json!(true), json!(true), json!("0.181.0")));
    let (available, live, minimum, _) = images(Some([0, 181, 0]), "codex-cli 0.180.0");
    assert_eq!((available, live, minimum), (json!(false), json!(false), json!("0.181.0")));
}

#[test]
fn an_inventory_without_usage_receipts_names_the_worker() {
    let mut facts = entry("claude");
    facts["feature_checks"]["run"]["evidence"] = json!([]);
    let core = asked(facts, &["feature_checks", "run_usage"]);
    let query = json!({"operation": "run", "selected": ["run_usage"]});
    let found = row(&core, &query, "run_usage");
    assert_eq!(
        (&found[1], &found[2], &found[3]),
        (
            &json!(false),
            &json!("unsupported_setting"),
            &json!("Use a worker with verified run_usage for Claude prompt_only and ephemeral.")
        )
    );
}
