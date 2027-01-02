//! Admission rows other than the generated ones: what a question shows where a
//! receipt is missing, newer than the CLI, or present.

use super::{Asked, rules};
use crate::rules::run_rules::{AdmissionRoute, TEST_ADMISSION_ROUTES};
use crate::system::platform::Platform;
use serde_json::{Value, json};

/// The recorded run entry of `provider`, with these route checks set.
fn candidate(provider: &str, routes: &[(&str, Value)]) -> Asked {
    let facts = &rules("cases.json")["facts"];
    let mut entry = facts["entries"][provider].clone();
    for (route, problem) in routes {
        entry["feature_checks"]["run"]["route_checks"][route] = problem.clone();
    }
    Asked {
        entry,
        features: facts["hello"].clone(),
        requested: Some("run".to_owned()),
    }
}

fn row(
    name: &'static str,
    provider: &'static str,
    os: &'static str,
    window: &'static str,
    floor: Option<[u32; 3]>,
) -> AdmissionRoute {
    (
        name,
        provider,
        os,
        "prompt_only",
        "ephemeral",
        window,
        floor,
    )
}

/// One row of the answer about a run, as an object.
fn status(
    asked: &Asked,
    platform: Platform,
    rows: Vec<AdmissionRoute>,
    name: &str,
    arguments: Value,
) -> Value {
    let answer = TEST_ADMISSION_ROUTES
        .sync_scope(rows, || asked.ask(&arguments, platform))
        .unwrap();
    let found = answer
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row[0] == name)
        .unwrap();
    super::FIELDS
        .iter()
        .enumerate()
        .map(|(index, &field)| (field.to_owned(), found[index].clone()))
        .collect()
}

fn run(selected: &[&str]) -> Value {
    json!({"operation": "run", "selected": selected})
}

#[test]
fn a_usage_guard_is_verified_per_window_and_version() {
    let asked = candidate(
        "codex",
        &[("prompt_only/ephemeral/usage_headroom", Value::Null)],
    );
    let usage = |asked: &Asked, session, weekly| {
        let rows = [("session", session), ("weekly", weekly)]
            .map(|(window, floor)| row("usage_headroom", "codex", "linux", window, floor));
        status(
            asked,
            Platform::Linux,
            rows.to_vec(),
            "usage_headroom",
            run(&[]),
        )
    };
    let closed = usage(&asked, None, None);
    assert_eq!(
        (
            &closed["available"],
            &closed["live_verified"],
            &closed["code"]
        ),
        (&json!(false), &json!(false), &json!("limit_unsupported"))
    );
    let newer = usage(&asked, None, Some([999, 0, 0]));
    assert_eq!(
        (&newer["available"], &newer["minimum_version"]),
        (&json!(false), &json!("999.0.0"))
    );
    let weekly = usage(&asked, None, Some([0, 1, 0]));
    assert_eq!(
        (
            &weekly["available"],
            &weekly["live_verified"],
            &weekly["message"]
        ),
        (
            &json!(true),
            &json!(true),
            &json!("Only the weekly window is live-verified.")
        )
    );
    assert!(
        weekly["deferred_checks"]
            .as_array()
            .unwrap()
            .contains(&json!("account"))
    );
    assert_eq!(
        usage(&asked, Some([0, 1, 0]), Some([0, 1, 0]))["message"],
        Value::Null
    );
    // Under the generated rows, with no route of its own for images.
    let mut asked = asked;
    let routes = &mut asked.entry["feature_checks"]["run"]["route_checks"];
    routes
        .as_object_mut()
        .unwrap()
        .remove("prompt_only/ephemeral/image_input");
    let generated = |name: &str, arguments| {
        let answer = asked.ask(&arguments, Platform::Linux).unwrap();
        answer
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row[0] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(generated("image_input", run(&[]))[2], "unsupported_input");
    assert_eq!(generated("usage_headroom", run(&["image_input"]))[1], false);
    let user_cli = json!({"operation": "run", "permissions": "user_cli"});
    assert_eq!(
        generated("usage_headroom", user_cli)[2],
        "limit_unsupported"
    );
}

#[test]
fn codex_images_need_a_row_and_a_new_enough_version() {
    let images = |floor, problem: Value| {
        let asked = candidate("codex", &[("prompt_only/ephemeral/image_input", problem)]);
        let rows = vec![row("image_input", "codex", "linux", "", floor)];
        status(&asked, Platform::Linux, rows, "image_input", run(&[]))
    };
    let verified = images(Some([0, 1, 0]), Value::Null);
    assert_eq!(
        (
            &verified["available"],
            &verified["live_verified"],
            &verified["minimum_version"]
        ),
        (&json!(true), &json!(true), &json!("0.1.0"))
    );
    assert_eq!(
        verified["deferred_checks"],
        json!([
            "account",
            "model",
            "image_validation",
            "held_acceptance",
            "cleanup"
        ])
    );
    let older = images(Some([999, 0, 0]), Value::Null);
    assert_eq!(
        (
            &older["available"],
            &older["code"],
            &older["message"],
            &older["minimum_version"]
        ),
        (
            &json!(false),
            &json!("unsupported_input"),
            &json!("Image input requires Codex CLI 999.0.0 or newer."),
            &json!("999.0.0")
        )
    );
    let refused = "Image input has no live-qualified route for this request.";
    for closed in [
        images(None, Value::Null),
        images(Some([0, 1, 0]), json!(refused)),
    ] {
        assert_eq!(
            (
                &closed["available"],
                &closed["code"],
                &closed["message"],
                &closed["minimum_version"]
            ),
            (
                &json!(false),
                &json!("unsupported_input"),
                &json!(refused),
                &Value::Null
            )
        );
    }
}

#[test]
fn images_with_a_usage_guard_need_their_own_receipt_on_windows() {
    let routes =
        ["usage_headroom", "image_input"].map(|name| format!("prompt_only/ephemeral/{name}"));
    let asked = candidate(
        "claude",
        &routes.each_ref().map(|route| (route.as_str(), Value::Null)),
    );
    let rows = || {
        [
            ("usage_headroom", "session"),
            ("usage_headroom", "weekly"),
            ("image_input", ""),
            ("usage_headroom_with_images", ""),
        ]
        .map(|(name, window)| row(name, "claude", "win32", window, Some([0, 100, 0])))
        .to_vec()
    };
    let images = |selected: &[&str]| {
        status(
            &asked,
            Platform::Win32,
            rows(),
            "image_input",
            run(selected),
        )
    };
    assert_eq!(images(&[])["available"], true);
    let combined = images(&["usage_headroom"]);
    assert_eq!(
        (&combined["available"], &combined["code"]),
        (&json!(false), &json!("unsupported_input"))
    );
}

#[test]
fn short_names_are_closed_where_workspace_reads_are() {
    let asked = candidate("codex", &[]);
    let arguments = json!({"operation": "run", "permissions": "workspace_read"});
    for platform in [Platform::Linux, Platform::Win32] {
        let closed = status(&asked, platform, Vec::new(), "codex_model_aliases", arguments.clone());
        assert_eq!(
            (&closed["reason"], &closed["message"]),
            (
                &json!("unsupported_route"),
                &json!(crate::rules::run_rules::table::STATUS_WORKSPACE_READ_OS)
            )
        );
    }
}

#[test]
fn live_text_of_a_restricted_codex_run_names_its_floor() {
    let asked_of = |version: &str, name: &str| {
        let mut asked = candidate("codex", &[]);
        // Every check of one candidate names the same release.
        let mut entry = asked.entry.to_string().replace("codex-cli 0.200.0", &format!("codex-cli {version}"));
        if version.is_empty() {
            entry = entry.replace("\"version\":\"codex-cli \"", "\"version\":null");
        }
        asked.entry = serde_json::from_str(&entry).unwrap();
        let receipts = asked.entry["feature_checks"]["run"]["evidence"].as_array_mut().unwrap();
        receipts.push(json!(["answer_deltas", "prompt_only", "ephemeral"]));
        // A model row is listed only where the question selects it.
        let mut selected = vec!["answer_deltas"];
        if name == crate::rules::model_catalog::ALIASES {
            selected.push(name);
        }
        status(&asked, Platform::Linux, Vec::new(), name, run(&selected))
    };
    let row = |version: &str| asked_of(version, "answer_deltas");
    let open = row("0.180.0");
    assert_eq!((&open["available"], &open["minimum_version"]), (&json!(true), &json!("0.180.0")), "{open}");
    let old = row("0.179.0");
    assert_eq!((&old["available"], &old["code"]), (&json!(false), &json!("unsupported_setting")), "{old}");
    assert_eq!(old["message"], "Live text of a restricted Codex run requires Codex CLI 0.180.0 or newer.");
    // Nothing else of a selection that asks for it is available either.
    assert_eq!(asked_of("0.180.0", "text")["available"], true);
    let other = asked_of("0.179.0", "text");
    assert_eq!((&other["available"], &other["message"]), (&json!(false), &old["message"]), "{other}");
    assert_eq!(other["minimum_version"], json!(null));
    // A CLI that names no version is not known to meet the floor.
    let unread = row("");
    assert_eq!((&unread["available"], &unread["message"]), (&json!(false), &old["message"]), "{unread}");
    // The model rows of the selection close with it.
    let alias = crate::rules::model_catalog::ALIASES;
    assert_eq!(asked_of("0.180.0", alias)["available"], true);
    let closed = asked_of("0.179.0", alias);
    assert_eq!((&closed["available"], &closed["message"]), (&json!(false), &old["message"]), "{closed}");
}
