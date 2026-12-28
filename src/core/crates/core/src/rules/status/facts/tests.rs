//! The reader of an inventory entry: what makes it unreadable.

use super::Facts;
use serde_json::{Value, json};

/// A complete run and auth entry, from the facts of `cases.json`.
fn entry() -> Value {
    let path = format!("{}/../../../../tests/conformance/rules/cases.json", env!("CARGO_MANIFEST_DIR"));
    let cases: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    cases["facts"]["entries"]["claude"].clone()
}

fn readable(entry: &Value) -> bool {
    Facts::read(entry, &json!(["app_tools"]), None).is_some()
}

fn changed(pointer: &str, value: Value) -> Value {
    let mut entry = entry();
    let (parent, name) = pointer.rsplit_once('/').unwrap();
    entry.pointer_mut(parent).unwrap()[name] = value;
    entry
}

#[test]
fn an_unknown_member_of_any_object_is_unreadable() {
    assert!(readable(&entry()));
    for pointer in [
        "/other",
        "/feature_checks/other",
        "/feature_checks/run/other",
        "/feature_checks/run/app_tools/other",
        "/feature_checks/auth/other",
    ] {
        assert!(!readable(&changed(pointer, json!(null))), "{pointer}");
    }
}

#[test]
fn a_value_outside_its_set_is_unreadable() {
    for (pointer, value) in [
        ("/provider", json!("other")),
        ("/compatible", json!("yes")),
        ("/executable", json!(1)),
        ("/error", json!({"code": "other", "message": "Synthetic."})),
        ("/feature_checks/run/source", json!("other")),
        ("/feature_checks/run/session", json!(1)),
        ("/feature_checks/run/evidence", json!([["text", "prompt_only"]])),
        ("/feature_checks/run/app_tools/minimum_version", json!("1.02.3")),
    ] {
        assert!(!readable(&changed(pointer, value)), "{pointer}");
    }
}

#[test]
fn facts_about_another_candidate_are_unreadable() {
    for (pointer, value) in [
        ("/feature_checks/run/version", json!("2.0.0 (Claude Code)")),
        ("/version", json!(null)),
        ("/compatible", json!(false)),
    ] {
        assert!(!readable(&changed(pointer, value)), "{pointer}");
    }
}

#[test]
fn a_list_or_text_beyond_its_limit_is_unreadable() {
    let text = "x".repeat(super::MAX_TEXT + 1);
    assert!(!readable(&changed("/feature_checks/run/problem", json!(text))));
    let many = vec!["account"; super::MAX_ITEMS + 1];
    assert!(!readable(&changed("/feature_checks/run/deferred", json!(many))));
    let features = json!(vec!["app_tools"; super::MAX_FEATURES + 1]);
    assert!(Facts::read(&entry(), &features, None).is_none());
    assert!(Facts::read(&entry(), &json!([]), Some(&json!("other"))).is_none());
}

#[test]
fn facts_do_not_show_themselves() {
    let facts = Facts::read(&entry(), &json!([]), None).unwrap();
    assert_eq!(format!("{facts:?}"), "Facts");
}

#[test]
fn what_the_core_accepts_from_a_cli_stays_readable() {
    let budget = crate::rules::model_catalog::REPLY_BUDGET;
    let model = |display_name: String, effort_levels: Vec<&str>| {
        json!([{
            "id": "m", "model": "m", "display_name": display_name,
            "effort_levels": effort_levels, "context_window": null, "aliases": [],
        }])
    };
    // A model catalog is bounded by the bytes of the reply it was read from.
    assert!(readable(&changed("/models", model("x".repeat(budget), vec!["low"]))));
    assert!(readable(&changed("/models", model("m".to_owned(), vec!["low"; budget / 8]))));
    assert!(!readable(&changed("/models", model("x".repeat(budget + 1), vec!["low"]))));
    // A listing with names has another shape, and no mix of the two is one.
    let named = json!({
        "id": "m", "display_name": "M", "effort_levels": ["low"], "context_window": null,
        "family": null, "is_latest": false, "is_default": true,
    });
    assert!(readable(&changed("/models", json!([named.clone()]))));
    let mut mixed = named;
    mixed["model"] = json!("m");
    assert!(!readable(&changed("/models", json!([mixed]))));
    // The longest path Windows starts, in characters of three bytes each.
    assert!(readable(&changed("/executable", json!("\u{20ac}".repeat(32_767)))));
    assert!(!readable(&changed("/executable", json!("x".repeat(super::MAX_PATH + 1)))));
}

/// An auth entry of Claude whose CLI is outdated, which the reader accepts.
fn outdated() -> Value {
    let mut entry = entry();
    entry["feature_checks"] = json!({"auth": entry["feature_checks"]["auth"]});
    entry["compatible"] = json!(false);
    entry["version"] = json!("2.1.350 (Claude Code)");
    entry["error"] = json!({"code": "unsupported_setting", "message": "Synthetic."});
    entry["operation_facts_v1"] = json!({
        "auth": {"reason": "cli_too_old", "minimum_version": "2.1.351"},
        "gui_sign_in": {"reason": "cli_too_old"},
    });
    entry
}

#[test]
fn sign_in_facts_that_contradict_their_entry_are_unreadable() {
    assert!(readable(&outdated()));
    let auth = "/operation_facts_v1/auth";
    let gui = "/operation_facts_v1/gui_sign_in";
    let cases: [&[(&str, &str, Value)]; 13] = [
        &[(auth, "reason", json!("other"))],
        &[(auth, "minimum_version", json!("1"))],
        &[("", "error", json!(null))],
        &[("", "compatible", json!(true))],
        &[(auth, "reason", json!("auth_check_failed"))],
        &[(auth, "reason", json!("cli_missing"))],
        &[("", "version", json!("2.1.351 (Claude Code)"))],
        &[("", "executable", json!(null))],
        &[(gui, "reason", json!("other"))],
        &[(gui, "reason", json!("unsupported_provider"))],
        &[(gui, "reason", json!(null))],
        &[(gui, "extra", json!(1))],
        // A missing CLI has no version and no file.
        &[
            (auth, "reason", json!("cli_missing")),
            ("/error", "code", json!("cli_missing")),
        ],
    ];
    for changes in cases {
        let mut entry = outdated();
        for (parent, name, value) in changes {
            entry.pointer_mut(parent).unwrap()[*name] = value.clone();
        }
        assert!(!readable(&entry), "{changes:?}");
    }
}
