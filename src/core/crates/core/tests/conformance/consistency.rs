//! What a frame of the core may say for the request it answers. The SDKs do
//! not check this: they pass on what the core sends, so the guarantee is here.

use serde_json::{Value, json};

macro_rules! ensure {
    ($condition:expr, $($message:tt)+) => {
        if !$condition {
            return Err(format!($($message)+));
        }
    };
}

pub(super) type Outcome = Result<(), String>;

/// The pseudo field of a configured run, which may claim a session and answer
/// controls as a chat does.
const CONFIGURED: &str = "configured";
/// Opt-in request fields, which the harness sends as given.
pub(super) const OPT_IN_FIELDS: [&str; 17] = [
    "model_selector",
    "model_literal",
    "output_schema",
    "session",
    "resume_session_id",
    "reports",
    "answer_deltas",
    "native_tools",
    "artifact_dir",
    "run_usage",
    "max_turns",
    "max_used_percent",
    "on_unavailable",
    "images",
    "tool_inventory",
    "app_tools",
    "system_prompt",
];
/// Values a core sends only for a request that carried the opt-in field
/// named here (docs/protocol/versioning.md): event kinds, result fields,
/// error codes.
const OPT_IN_EVENT_KINDS: [(&str, &str); 4] = [
    ("report", "reports"), ("usage", "run_usage"), ("tool_inventory", "tool_inventory"), ("app_tool", "app_tools"),
];
const OPT_IN_RESULT_FIELDS: [(&str, &str); 8] = [
    ("artifacts", "artifact_dir"),
    ("structured_output", "output_schema"), ("usage_summary", "run_usage"), ("tool_inventory", "tool_inventory"),
    ("limits_hit", "max_turns"), ("partial_text", "max_turns"),
    ("usage_readings", "max_used_percent"), ("image_cleanup_error", "images"),
];
const OPT_IN_ERROR_CODES: [(&str, &str); 16] = [
    ("image_generation_failed", "artifact_dir"),
    ("model_catalog_unavailable", "model_literal"),
    ("unknown_model_family", "model_literal"),
    ("model_family_unverifiable", "model_literal"),
    ("model_effort_unsupported", "model_literal"),
    ("model_selection_mismatch", "model_literal"),
    ("output_invalid", "output_schema"),
    ("session_not_found", "resume_session_id"),
    ("session_busy", "resume_session_id"),
    ("limit_turns", "max_turns"),
    ("usage_headroom", "max_used_percent"),
    ("usage_unavailable", "max_used_percent"),
    ("usage_probe_failed", "max_used_percent"),
    ("unsupported_input", "images"),
    ("image_validation_failed", "images"),
    ("image_cleanup_failed", "images"),
];
/// The pseudo field for an interactive session: its operation frame opts
/// into every interactive value at once.
pub(super) const INTERACTIVE: &str = "open_session";

/// The reasons an error carries alone: (reason, opt-in field, provider, code).
const REASONS: [(&str, &str, &str, &str); 7] = [
    ("workspace_untrusted", "workspace_trusted", "codex", "unsupported_setting"),
    ("managed_mcp_conflict", "app_tools", "claude", "unsupported_setting"),
    ("mcp_sideload_disabled", "app_tools", "claude", "unsupported_setting"),
    ("mcp_server_filtered", "app_tools", "claude", "unsupported_setting"),
    ("app_server_startup", "app_tools", "claude", "provider_error"),
    ("app_server_lost", "app_tools", "claude", "provider_error"),
    ("app_mcp_timeout", "app_tools", "claude", "provider_error"),
];
/// The codes an error with a tool, a reason and a remedy may have.
const NATIVE_TOOL_CODES: [&str; 5] = [
    "image_generation_failed",
    "invalid_request",
    "permission_denied",
    "quota_exceeded",
    "unsupported_setting",
];
/// The usage windows in the order a result lists them, with their minutes.
const WINDOWS: [(&str, u64); 2] = [("session", 300), ("weekly", 10080)];

/// The opt-in fields a case's request carries. A family selector of an older
/// SDK asks for the same model errors as `model_literal: false`.
pub(super) fn opt_ins(request: &Value) -> Vec<&'static str> {
    let mut opted: Vec<&'static str> = OPT_IN_FIELDS
        .into_iter()
        .filter(|field| {
            request.get(*field).is_some()
                && (*field != "answer_deltas" || request[*field] == true)
                && (*field != "model_literal" || request[*field] == false)
        })
        .collect();
    if opted.contains(&"model_selector") && !opted.contains(&"model_literal") {
        opted.push("model_literal");
    }
    opted
}

/// Fail when `frame` carries an opt-in value whose request field is not in
/// `opted`. `hello.features` and inventory `features` are always-on.
pub(super) fn check_solicited(frame: &Value, opted: &[&str]) -> Outcome {
    let find = |table: &[(&str, &'static str)], key: Option<&str>| {
        table
            .iter()
            .find(|(name, _)| Some(*name) == key)
            .map(|(_, feature)| *feature)
    };
    let configured = opted.contains(&CONFIGURED);
    // Image and guard runs never reach the control route, which claims the CLI's session.
    let claims = configured && !opted.contains(&"images") && !opted.contains(&"max_used_percent");
    let result = &frame["result"];
    let mut errors: Vec<&Value> = vec![&result["error"]];
    errors.extend(
        frame["providers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| &entry["error"]),
    );
    for error in &errors {
        let code = error["code"].as_str().unwrap_or_default();
        if code == "limit_unsupported" {
            ensure!(opted.contains(&"max_turns") || opted.contains(&"max_used_percent"),
                "unsolicited limit refusal");
            ensure!(
                error["remedy"].as_str().is_some_and(|text| !text.is_empty())
                    && error.get("tool").is_none() && error.get("reason").is_none(),
                "inconsistent turn-limit error details: {error}"
            );
        } else if ["reason", "tool", "remedy"]
            .iter()
            .any(|key| error.get(key).is_some())
        {
            // A configured Codex run may name its untrusted workspace.
            let untrusted = configured && error["reason"] == "workspace_untrusted"
                && error.get("tool").is_none() && error.get("remedy").is_none();
            ensure!(
                untrusted || (opted.contains(&"app_tools") && error["reason"].is_string() && error.get("tool").is_none() && error.get("remedy").is_none()) || ["native_tools", "artifact_dir"]
                    .iter()
                    .any(|key| opted.contains(key))
                    && ["reason", "tool", "remedy"]
                        .iter()
                        .all(|key| error[*key].is_string()),
                "unsolicited or incomplete native tool error: {error}"
            );
        }
        ensure!(
            claims && code == "session_busy"
                || !session_only_codes().iter().any(|only| only == code),
            "a run or inventory error with the session code {code}"
        );
    }
    let mut used: Vec<(String, &str)> = Vec::new();
    if frame["type"] == "session_event" && !claims || frame.get("session").is_some() {
        used.push(("a session frame".to_owned(), INTERACTIVE));
    }
    if frame["type"] == "event" {
        used.extend(
            find(&OPT_IN_EVENT_KINDS, frame["kind"].as_str())
                .map(|f| (format!("event kind {}", frame["kind"]), f)),
        );
        if frame.get("usage_summary").is_some() {
            used.push(("an event usage summary".to_owned(), "run_usage"));
        }
        if frame.get("report").is_some() {
            used.push(("an event report".to_owned(), "reports"));
        }
    }
    for (field, feature) in OPT_IN_RESULT_FIELDS {
        if result.get(field).is_some() {
            used.push((format!("result.{field}"), feature));
        }
    }
    for code in errors.iter().filter_map(|error| error["code"].as_str()) {
        if claims && code == "session_busy" {
            continue;
        }
        used.extend(
            find(&OPT_IN_ERROR_CODES, Some(code)).map(|f| (format!("error code {code}"), f)),
        );
    }
    for (value, field) in used {
        ensure!(
            opted.contains(&field),
            "the core sent {value} for a request without {field}"
        );
    }
    Ok(())
}

/// The codes only a session error carries, read from the schema so the
/// list is written once.
pub(super) fn session_only_codes() -> &'static [String] {
    static CODES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    CODES.get_or_init(|| {
        let text = include_str!("../../../../../protocol/schema/common.schema.json");
        let schema: Value = serde_json::from_str(text).unwrap();
        schema["$defs"]["session_error_code"]["anyOf"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|branch| branch["enum"].as_array())
            .flatten()
            .filter_map(|code| code.as_str().map(str::to_owned))
            .collect()
    })
}

/// Fail when a run's event or result does not fit `request`.
pub(super) fn check_run_frame(
    frame: &Value,
    request: &Value,
    opted: &[&str],
    provider: &str,
) -> Outcome {
    let mut solicited = opted.to_vec();
    if request["permissions"] == "user_cli" && request["workspace_trusted"] == true {
        solicited.push(CONFIGURED);
    }
    check_solicited(frame, &solicited)?;
    // Trust is a setting of every configured run, not an opt-in field of its own.
    let has = |field: &str| {
        opted.contains(&field) || field == "workspace_trusted" && request[field] == true
    };
    if frame["type"] == "event" {
        ensure!(
            frame["app_tool"].get("server").is_none()
                || request["app_tools"].get("servers").is_some(),
            "a server name for one unnamed server: {frame}"
        );
        ensure!(
            frame["kind"] != "answer_delta" || !has("workspace_trusted") || has("answer_deltas"),
            "an unsolicited configured delta: {frame}"
        );
        return Ok(());
    }
    if frame["type"] != "finished" || frame.get("result").is_none() {
        return Ok(());
    }
    let result = &frame["result"];
    let succeeded = result["status"] == "succeeded";
    for (field, opt_in) in [("structured_output", "output_schema"), ("artifacts", "artifact_dir")] {
        ensure!(
            result.get(field).is_some() == (succeeded && has(opt_in)),
            "{field} does not fit the outcome: {frame}"
        );
    }
    let error = &result["error"];
    check_error_details(error, &has, provider)?;
    let cutoff = error["code"] == "limit_turns";
    ensure!(
        result.get("limits_hit").is_some() == cutoff
            && result.get("partial_text").is_some() == cutoff
            && (!cutoff
                || provider == "claude"
                    && result["limits_hit"] == json!(["max_turns"])
                    && result["partial_text"].is_string()
                    && result["status"] == "failed"
                    && error.get("remedy").is_none()),
        "an inconsistent turn cutoff: {frame}"
    );
    check_usage(result, request)
}

fn check_error_details(error: &Value, has: &impl Fn(&str) -> bool, provider: &str) -> Outcome {
    let details = ["reason", "tool", "remedy"].map(|name| error.get(name).is_some());
    let code = error["code"].as_str().unwrap_or_default();
    ensure!(
        error.get("resets_at").is_none()
            || has("artifact_dir") && code == "quota_exceeded" && error["tool"] == "image_generation",
        "an unsolicited reset time: {error}"
    );
    ensure!(
        code != "quota_exceeded" || details == [false; 3] || has("artifact_dir"),
        "unsolicited quota details: {error}"
    );
    if code == "limit_unsupported" {
        return Ok(()); // check_solicited judges its remedy
    }
    if details == [true, false, false] {
        let fits = REASONS.iter().any(|&(reason, opt_in, of, expected)| {
            error["reason"] == reason && has(opt_in) && provider == of && code == expected
        });
        ensure!(fits, "a reason that does not fit its error: {error}");
    } else if details != [false; 3] {
        ensure!(
            details == [true; 3]
                && (has("native_tools") || has("artifact_dir"))
                && NATIVE_TOOL_CODES.contains(&code),
            "inconsistent native tool details: {error}"
        );
    }
    Ok(())
}

fn check_usage(result: &Value, request: &Value) -> Outcome {
    let thresholds = &request["max_used_percent"];
    let readings = result["usage_readings"].as_array().cloned().unwrap_or_default();
    let mut windows = WINDOWS.iter();
    let mut over = false;
    for reading in &readings {
        let window = windows.find(|(kind, _)| reading["kind"] == *kind);
        ensure!(
            window.is_some_and(|&(kind, minutes)| {
                thresholds.get(kind).is_some() && reading["window_minutes"] == minutes
            }) && reading["resets_at"].is_string(),
            "an invalid usage reading: {reading}"
        );
        let limit = thresholds[reading["kind"].as_str().unwrap_or_default()].as_f64();
        over |= reading["used_percent"].as_f64() > limit;
    }
    let code = result["error"]["code"].as_str();
    let missing = readings.len() != thresholds.as_object().map_or(0, |all| all.len());
    let refuses = request.get("on_unavailable").is_none_or(|policy| policy == "refuse");
    ensure!(
        over == (code == Some("usage_headroom"))
            && (code != Some("usage_unavailable") || missing)
            && !(code.is_none() && missing && refuses)
            && (readings.is_empty()
                || !matches!(
                    code,
                    Some("usage_probe_failed" | "limit_unsupported" | "unsupported_input")
                )),
        "a result that contradicts the usage guard: {result}"
    );
    Ok(())
}

/// Fail when an inventory entry carries facts the request did not ask for, or
/// lacks one it asked for.
pub(super) fn check_inventory(frame: &Value, request: &Value) -> Outcome {
    for entry in frame["providers"].as_array().into_iter().flatten() {
        ensure!(
            entry.get("operation_facts_v1").is_some() == (request["operation"] == "auth"),
            "operation facts do not fit the request: {entry}"
        );
        let reported = ["models", "model_catalog_error"]
            .iter()
            .filter(|name| entry.get(**name).is_some())
            .count();
        ensure!(
            reported == usize::from(request["include_models"] == true),
            "model catalog facts do not fit the request: {entry}"
        );
        let named = request["model_names"] == true;
        for row in entry["models"].as_array().into_iter().flatten() {
            ensure!(
                ["family", "is_latest", "is_default"].iter().all(|name| row.get(name).is_some() == named)
                    && ["model", "aliases"].iter().all(|name| row.get(name).is_some() != named),
                "a model row does not fit the request: {row}"
            );
        }
    }
    Ok(())
}

/// A failed Claude result with this error.
fn failed(error: Value) -> Value {
    json!({ "type": "finished", "result": { "status": "failed", "text": null, "error": error } })
}

#[track_caller]
fn refused(frame: Value, request: Value) {
    assert!(
        check_run_frame(&frame, &request, &opt_ins(&request), "claude").is_err(),
        "accepted {frame} for {request}"
    );
}

#[test]
fn a_result_that_does_not_fit_its_request_fails() {
    let succeeded = |extra: Value| {
        let mut result = json!({ "status": "succeeded", "text": "", "error": null });
        for (name, value) in extra.as_object().unwrap() {
            result[name] = value.clone();
        }
        json!({ "type": "finished", "result": result })
    };
    let schema = json!({ "output_schema": {} });
    let image = json!({ "native_tools": ["image_generation"], "artifact_dir": "/d" });
    refused(succeeded(json!({})), schema.clone());
    refused(succeeded(json!({ "structured_output": {} })), json!({}));
    let mut output = failed(json!({ "code": "output_invalid" }));
    output["result"]["structured_output"] = json!({});
    refused(output, schema.clone());
    refused(succeeded(json!({ "artifacts": [] })), json!({}));
    refused(succeeded(json!({ "tool_inventory": {} })), json!({}));
    refused(succeeded(json!({ "usage_summary": { "turns": 1 } })), json!({}));
    for code in ["output_invalid", "session_not_found", "image_generation_failed"] {
        refused(failed(json!({ "code": code })), json!({}));
    }
    for code in ["session_not_found", "session_busy"] {
        refused(failed(json!({ "code": code })), json!({ "session": "persistent" }));
    }
    let resets = json!({ "code": "quota_exceeded", "resets_at": "2030-03-17T17:46:40Z" });
    refused(failed(resets.clone()), json!({}));
    refused(failed(resets), image);
    let details = |code: &str| {
        failed(json!({ "code": code, "tool": "image_generation", "reason": "image_limit", "remedy": "Wait." }))
    };
    refused(details("quota_exceeded"), json!({ "native_tools": ["web_search"] }));
    refused(details("timeout"), json!({ "native_tools": ["web_search"] }));
    let reason = |code: &str, reason: &str| failed(json!({ "code": code, "reason": reason }));
    let app = json!({ "app_tools": {} });
    refused(reason("provider_error", "managed_mcp_conflict"), app.clone());
    refused(reason("unsupported_setting", "app_server_lost"), app);
    refused(reason("unsupported_setting", "workspace_untrusted"), json!({}));
    refused(reason("unsupported_setting", "effort_mismatch"), json!({ "workspace_trusted": true }));
    refused(reason("unsupported_setting", "workspace_untrusted"), json!({ "workspace_trusted": true }));
}

#[test]
fn only_a_configured_run_on_the_control_route_may_find_its_session_busy() {
    let busy = failed(json!({ "code": "session_busy" }));
    let configured = json!({ "permissions": "user_cli", "workspace_trusted": true });
    assert!(check_run_frame(&busy, &configured, &opt_ins(&configured), "claude").is_ok());
    for (field, value) in [("images", json!([])), ("max_used_percent", json!({ "session": 80 }))] {
        let mut request = configured.clone();
        request[field] = value;
        refused(busy.clone(), request);
    }
}

#[test]
fn a_turn_cutoff_that_does_not_fit_fails() {
    let turns = json!({ "max_turns": 2 });
    let complete = json!({ "type": "finished", "result": {
        "status": "failed", "text": null, "error": { "code": "limit_turns" },
        "limits_hit": ["max_turns"], "partial_text": "",
    } });
    assert!(check_run_frame(&complete, &turns, &opt_ins(&turns), "claude").is_ok());
    refused(complete.clone(), json!({}));
    for (name, value) in [
        ("limits_hit", json!([])),
        ("partial_text", Value::Null),
        ("status", json!("cancelled")),
        ("error", json!({ "code": "provider_error" })),
        ("error", json!({ "code": "limit_turns", "remedy": "Omit it." })),
    ] {
        let mut frame = complete.clone();
        frame["result"][name] = value;
        refused(frame, turns.clone());
    }
    for name in ["limits_hit", "partial_text"] {
        let mut frame = complete.clone();
        frame["result"].as_object_mut().unwrap().remove(name);
        refused(frame, turns.clone());
    }
    refused(failed(json!({ "code": "limit_unsupported" })), turns);
}

#[test]
fn a_usage_reading_that_does_not_fit_fails() {
    let request = json!({ "max_used_percent": { "session": 80, "weekly": 90 } });
    let reading = json!({ "kind": "session", "used_percent": 85, "window_minutes": 300, "resets_at": "2030-01-01T00:00:00Z" });
    let result = |code: Option<&str>, readings: Value| {
        let mut frame = match code {
            Some(code) => failed(json!({ "code": code })),
            None => json!({ "type": "finished", "result": { "status": "succeeded", "error": null } }),
        };
        frame["result"]["usage_readings"] = readings;
        frame
    };
    assert!(check_run_frame(&result(Some("usage_headroom"), json!([reading])), &request, &opt_ins(&request), "claude").is_ok());
    let with = |name: &str, value: Value| {
        let mut other = reading.clone();
        other[name] = value;
        json!([other])
    };
    // An unreadable window refuses under both policies; a missing one passes only with "allow".
    for policy in ["refuse", "allow"] {
        let mut asked = request.clone();
        asked["on_unavailable"] = json!(policy);
        let frame = result(Some("usage_unavailable"), json!([]));
        assert!(check_run_frame(&frame, &asked, &opt_ins(&asked), "claude").is_ok(), "{policy}");
        let passed = check_run_frame(&result(None, json!([])), &asked, &opt_ins(&asked), "claude");
        assert_eq!(passed.is_ok(), policy == "allow", "{policy}");
    }
    refused(result(Some("usage_headroom"), json!([])), request.clone());
    refused(result(Some("usage_unavailable"), json!([reading, reading])), request.clone());
    refused(result(Some("usage_headroom"), json!([reading, reading])), request.clone());
    refused(result(Some("usage_headroom"), with("window_minutes", json!(301))), request.clone());
    refused(result(Some("usage_headroom"), with("resets_at", Value::Null)), request.clone());
    refused(result(None, json!([reading])), request);
    refused(result(Some("usage_headroom"), json!([reading])), json!({}));
}

#[test]
fn an_event_or_an_entry_that_does_not_fit_fails() {
    let delta = json!({ "type": "event", "kind": "answer_delta" });
    refused(delta, json!({ "workspace_trusted": true }));
    refused(json!({ "type": "event", "kind": "usage", "usage_summary": {} }), json!({}));
    let named = json!({ "type": "event", "kind": "app_tool", "app_tool": { "server": "one" } });
    refused(named, json!({ "app_tools": {} }));
    let cleanup = failed(json!({ "code": "image_cleanup_failed" }));
    refused(cleanup, json!({}));
    for entry in [json!({ "operation_facts_v1": {} }), json!({ "models": [] })] {
        let frame = json!({ "providers": [entry] });
        assert!(check_inventory(&frame, &json!({})).is_err(), "accepted {frame}");
    }
}
