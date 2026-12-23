//! Validate the protocol schemas, every conformance case and the sample
//! frames in docs/protocol.md.

mod common;

use common::{errors, files, read_json, registry, repository, schemas, validator};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::ops::Range;

/// Lines of every ```jsonl block in a Markdown document.
fn sample_frames(markdown: &str) -> Vec<String> {
    let mut frames = Vec::new();
    let mut inside = false;
    for line in markdown.lines() {
        if inside {
            if line.starts_with("```") {
                inside = false;
            } else if !line.trim().is_empty() {
                frames.push(line.to_owned());
            }
        } else if line.trim_end() == "```jsonl" {
            inside = true;
        }
    }
    frames
}

#[test]
fn the_embedded_schemas_are_the_schema_files() {
    let embedded: Vec<(String, String)> = fake_cli::schemas::SCHEMAS
        .iter()
        .map(|(name, text)| ((*name).to_owned(), (*text).to_owned()))
        .collect();
    let on_disk: Vec<(String, String)> = files(&repository().join("protocol/schema"), "json")
        .into_iter()
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, fs::read_to_string(&path).unwrap())
        })
        .collect();
    assert_eq!(embedded, on_disk);
}

#[test]
fn schemas_are_valid_2020_12() {
    for (name, schema) in schemas() {
        assert_eq!(
            schema["$schema"],
            json!("https://json-schema.org/draft/2020-12/schema"),
            "{name}"
        );
        if let Err(error) = jsonschema::meta::validate(&schema) {
            panic!("{name}: {error}");
        }
    }
}

#[test]
fn case_features_match_the_hello_manifest() {
    let root = repository();
    let manifest = read_json(&root.join("protocol/conformance/core-features.json"));
    let schema = read_json(&root.join("protocol/schema/conformance-case.schema.json"));
    assert_eq!(
        schema["$defs"]["feature"]["enum"], manifest["debug"],
        "Run python scripts/gen_protocol_tables.py write after changing hello features"
    );
}

#[test]
fn conformance_cases_match_the_schema() {
    let registry = registry();
    let validator = validator(&registry, "conformance-case.schema.json");
    let cases = files(&repository().join("protocol/conformance/cases"), "json");
    assert!(
        cases.len() >= 50,
        "expected the full case set, found {}",
        cases.len()
    );
    let mut failures = Vec::new();
    for path in &cases {
        for error in errors(&validator, &read_json(path)) {
            failures.push(format!("{}: {error}", path.display()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn control_gate_requires_an_adapter_backed_interactive_case() {
    let registry = registry();
    let validator = validator(&registry, "conformance-case.schema.json");
    let cases = repository().join("protocol/conformance/cases");
    let mut run = read_json(&cases.join("argv/codex_inline_prompt.json"));
    assert!(validator.is_valid(&run));
    run["requires"] = json!(["x_test_interactive_control"]);
    assert!(!validator.is_valid(&run));
    for path in [
        "frames/full_event_lane_ends_the_turn.json",
        "session/approval_reply_rejections.json",
        "session/close_denies_open_approval.json",
    ] {
        let mut case = read_json(&cases.join(path));
        assert!(validator.is_valid(&case), "{path}");
        case["requires"] = json!(["x_test_interactive_control"]);
        assert!(!validator.is_valid(&case), "{path}");
    }
}

#[test]
fn interrupt_schema_describes_pending_send_rejection() {
    let schemas = repository().join("protocol/schema");
    let commands = read_json(&schemas.join("session-command.schema.json"));
    let interrupt = commands["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|command| command["title"] == "interrupt")
        .unwrap();
    let cases = read_json(&schemas.join("session-case.schema.json"));
    for description in [
        &interrupt["description"],
        &cases["$defs"]["step"]["properties"]["interrupt"]["description"],
    ] {
        let text = description.as_str().unwrap();
        assert!(
            text.contains("rejects a pending send") && text.contains("without turn boundaries"),
            "{text}"
        );
    }
}

#[test]
fn protocol_doc_frames_match_the_schema() {
    let registry = registry();
    let validator = validator(&registry, "message.schema.json");
    let markdown =
        fs::read_to_string(repository().join("docs/protocol.md")).expect("docs/protocol.md");
    let frames = sample_frames(&markdown);
    let mut types = Vec::new();
    for frame in &frames {
        let value: Value =
            serde_json::from_str(frame).unwrap_or_else(|error| panic!("{frame}: {error}"));
        let problems = errors(&validator, &value);
        assert!(problems.is_empty(), "{frame}\n{}", problems.join("\n"));
        types.push(value["type"].as_str().unwrap_or_default().to_owned());
    }
    for kind in [
        "hello",
        "run",
        "list_providers",
        "cancel",
        "event",
        "finished",
        "open_session",
        "send",
        "approval_reply",
        "interrupt",
        "set_mode",
        "set_title",
        "close",
        "session_event",
    ] {
        assert!(
            types.iter().any(|seen| seen == kind),
            "docs/protocol.md has no {kind} sample"
        );
    }
}

#[test]
fn protocol_error_reference_lists_session_reasons() {
    let markdown = fs::read_to_string(repository().join("docs/protocol.md")).unwrap();
    let reference = markdown.split_once("## Error codes").unwrap().1;
    let reference = reference.split_once("\n## ").unwrap().0;
    let schema = read_json(&repository().join("protocol/schema/common.schema.json"));
    for reason in schema["$defs"]["error_reason"]["enum"].as_array().unwrap() {
        let reason = reason.as_str().unwrap();
        assert!(
            reference.contains(&format!("`{reason}`")),
            "Undocumented reason: {reason}"
        );
    }
}

#[test]
fn app_tools_rejects_configured_launch_fields_and_wrong_error_pairs() {
    let registry = registry();
    let run = validator(&registry, "run.schema.json");
    let request = json!({
        "type":"run", "run_id":"synthetic", "provider":"claude", "cwd":"/w", "prompt":"Fixture",
        "permissions":"app_tools","deadline_seconds": 1,
        "app_tools":{"command":"/synthetic/server", "allowed_tools":["ping"]}
    });
    assert!(run.is_valid(&request));
    for field in ["approval_mode", "acknowledge_unrestricted", "env_passthrough", "trust_workspace", "host_policy_attested"] {
        let mut frame = request.clone();
        frame[field] = Value::Null;
        assert!(!run.is_valid(&frame), "{field}");
    }
    let mut codex = request.clone();
    codex["provider"] = json!("codex");
    assert!(!run.is_valid(&codex));
    let finished = validator(&registry, "finished.schema.json");
    for (reason, correct, wrong) in [
        ("managed_mcp_conflict", "unsupported_setting", "provider_error"),
        ("app_server_lost", "provider_error", "unsupported_setting"),
    ] {
        let mut result = json!({"type":"finished","result":{
            "run_id":"synthetic","provider":"claude","status":"failed","text":null,
            "error":{"code":correct,"reason":reason,"message":"Fixture"}
        }});
        assert!(finished.is_valid(&result));
        result["result"]["error"]["code"] = json!(wrong);
        assert!(!finished.is_valid(&result));
    }
}

#[test]
fn app_tools_session_allows_only_an_empty_nested_native_list() {
    let registry = registry();
    let open = validator(&registry, "open-session.schema.json");
    let mut request = json!({
        "type": "open_session", "session_ref": "synthetic", "provider": "claude",
        "cwd": "/w", "permissions": "app_tools", "session": "ephemeral",
        "app_tools": {"command": "/synthetic/server", "allowed_tools": ["ping"]}
    });
    assert!(open.is_valid(&request));
    request["app_tools"]["native_tools"] = json!([]);
    assert!(open.is_valid(&request));
    request["app_tools"]["native_tools"] = json!(["Read"]);
    assert!(!open.is_valid(&request));
    request["app_tools"]["native_tools"] = json!([]);
    request["native_tools"] = json!([]);
    assert!(!open.is_valid(&request));
}

#[test]
fn invalid_frames_are_rejected() {
    let registry = registry();
    let validator = validator(&registry, "message.schema.json");
    let result = json!({
        "run_id": "r1", "provider": "codex", "status": "succeeded", "text": "Ready.", "error": null,
    });
    let invalid = [
        json!({ "type": "hello", "protocol": 2, "core_version": "0.4.0" }),
        json!({ "type": "hello", "protocol": 1, "core_version": "0.4.0", "features": "session" }),
        json!({ "type": "hello", "protocol": 1, "core_version": "0.4.0", "features": [1] }),
        json!({ "type": "hello", "protocol": 1, "core_version": "0.4.0", "features": ["a", "a"] }),
        json!({ "type": "event", "run_id": "r1", "provider": "codex", "sequence": 1, "kind": "finished" }),
        json!({ "type": "event", "run_id": "r1", "provider": "codex", "sequence": 0, "kind": "started" }),
        json!({ "type": "event", "run_id": "r1", "provider": "codex", "sequence": 1, "kind": "answer_delta" }),
        // stream_truncated is reserved for the SDK; the core uses finished.truncated.
        json!({ "type": "event", "run_id": "r1", "provider": "codex", "sequence": 2, "kind": "activity",
                "activity": "stream_truncated" }),
        json!({ "type": "list_providers", "include_usage": false, "deadline_seconds": 15,
                "executables": { "codex": ["", "--profile"] } }),
        json!({ "type": "list_providers", "include_usage": false, "deadline_seconds": 15,
                "executables": { "codex": [] } }),
        json!({ "type": "run", "run_id": "r1", "provider": "codex", "cwd": "/w", "prompt": "Hi",
                "permissions": "prompt_only", "deadline_seconds": 0 }),
        json!({ "type": "finished", "result": result, "providers": [] }),
        json!({ "type": "finished", "result": { "run_id": "r1", "provider": "codex", "status": "failed",
                "text": null, "error": { "code": "unknown_code", "message": "x" } } }),
        json!({ "type": "finished", "result": { "run_id": "r1", "provider": "codex", "status": "succeeded",
                "text": null, "error": null } }),
        json!({ "type": "unknown" }),
    ];
    for frame in invalid {
        assert!(!validator.is_valid(&frame), "accepted {frame}");
    }
    let unknown_fields = json!({ "type": "finished", "result": result, "future_field": true });
    assert!(
        validator.is_valid(&unknown_fields),
        "readers ignore unknown fields"
    );
}

#[test]
fn valid_edge_frames_are_accepted() {
    let registry = registry();
    let validator = validator(&registry, "message.schema.json");
    let valid = [
        // The Python Client accepts empty fixed launcher arguments after the path.
        json!({ "type": "run", "run_id": "r1", "provider": "codex", "cwd": "/w", "prompt": "Hi",
                "permissions": "prompt_only", "deadline_seconds": 1, "executable": ["/opt/codex", ""] }),
        json!({ "type": "list_providers", "include_usage": false, "deadline_seconds": 15,
                "executables": { "claude": ["/opt/launcher", "", "claude"] } }),
        json!({ "type": "event", "run_id": "r1", "provider": "codex", "sequence": 1, "kind": "activity",
                "activity": "turn_started" }),
        json!({ "type": "hello", "protocol": 1, "core_version": "0.5.0", "features": [] }),
        json!({ "type": "hello", "protocol": 1, "core_version": "0.5.0", "features": ["output_schema", "a_future_one"] }),
    ];
    for frame in valid {
        let problems = errors(&validator, &frame);
        assert!(problems.is_empty(), "{frame}\n{}", problems.join("\n"));
    }
}

/// A session event of `kind` with `data`, outside a turn unless `turn_id` is given.
fn session_event(kind: &str, turn_id: Value, data: Value) -> Value {
    json!({ "type": "session_event", "session_ref": "s1", "provider": "claude", "sequence": 1,
            "kind": kind, "turn_id": turn_id, "data": data })
}

fn open_session(changes: Value) -> Value {
    let mut frame = json!({ "type": "open_session", "session_ref": "s1", "provider": "codex", "cwd": "/w",
                            "permissions": "user_cli", "workspace_trusted": true, "approval_mode": "ask" });
    for (key, value) in changes.as_object().unwrap() {
        if value.is_null() {
            frame.as_object_mut().unwrap().remove(key);
        } else {
            frame[key] = value.clone();
        }
    }
    frame
}

#[test]
fn session_frames_follow_their_schemas() {
    let registry = registry();
    let validator = validator(&registry, "message.schema.json");
    let t1 = json!("t1");
    let failed = json!({ "code": "turn_active", "message": "A turn is running." });
    let snapshot = json!({ "native_session_id": null, "state": "attested", "approval_mode": "ask", "model": null,
                           "cwd": "/w", "title": null, "title_source": "unknown" });
    let request = json!({ "request_id": "a1", "kind": "command", "decisions": ["accept", "decline"],
                          "preview_complete": true, "action": { "command": "ls", "cwd": "/w", "network": null } });
    let valid = [
        open_session(
            json!({ "env_passthrough": ["AWS_PROFILE"], "trust_workspace": true, "startup_timeout_seconds": 1 }),
        ),
        // Command values are open identifiers: the core, not the schema, refuses them.
        open_session(json!({ "approval_mode": "bypassPermissions" })),
        open_session(json!({ "approval_mode": "full_access", "acknowledge_unrestricted": true })),
        json!({ "type": "set_mode", "command_id": "c1", "approval_mode": "full_access",
                "acknowledge_unrestricted": false }),
        json!({ "type": "approval_reply", "command_id": "c1", "request_id": "a1", "decision": "maybe" }),
        json!({ "type": "approval_reply", "command_id": "c1", "request_id": "a1", "decision": "answer",
                "answers": { "q1": "Yes" } }),
        session_event("session", Value::Null, snapshot.clone()),
        session_event("approval_request", t1.clone(), request.clone()),
        session_event(
            "command_result",
            Value::Null,
            json!({ "command_id": "c1", "outcome": "rejected", "error": failed }),
        ),
        session_event(
            "turn_finished",
            t1.clone(),
            json!({ "outcome": "plan_accepted", "error": null, "next_mode": "accept_edits" }),
        ),
        session_event(
            "notice",
            Value::Null,
            json!({ "reason": "events_discarded", "count": 3 }),
        ),
        session_event(
            "answer_delta",
            t1.clone(),
            json!({ "text": "a", "future_member": 1 }),
        ),
        json!({ "type": "finished", "session": { "session_ref": "s1", "provider": "codex", "status": "closed",
                "error": null, "native_session_id": null } }),
    ];
    for frame in valid {
        let problems = errors(&validator, &frame);
        assert!(problems.is_empty(), "{frame}\n{}", problems.join("\n"));
    }
    let invalid = [
        open_session(json!({ "permissions": "workspace_read" })),
        open_session(json!({ "approval_mode": "full_access", "acknowledge_unrestricted": "true" })),
        json!({ "type": "set_mode", "command_id": "c1", "approval_mode": "full_access",
                "acknowledge_unrestricted": null }),
        session_event(
            "approval_review_started",
            t1.clone(),
            json!({ "request_id": "a1" }),
        ),
        session_event(
            "approval_review_completed",
            t1.clone(),
            json!({ "review_id": "r1" }),
        ),
        session_event(
            "command_result",
            Value::Null,
            json!({ "command_id": "c1", "outcome": "rejected", "error": {
                "code": "unsupported_setting", "message": "Refused.", "reason": "unrestricted_ack_required"
            }}),
        ),
        open_session(json!({ "workspace_trusted": null })),
        open_session(json!({ "env_passthrough": ["AWS_*"] })),
        open_session(
            json!({ "env_passthrough": (0..65).map(|n| format!("V{n}")).collect::<Vec<_>>() }),
        ),
        open_session(json!({ "idle_close_seconds": 0 })),
        json!({ "type": "send", "text": "Hi" }),
        json!({ "type": "approval_reply", "command_id": "c1", "request_id": "a1" }),
        json!({ "type": "close", "command_id": "" }),
        session_event("progress", Value::Null, json!({})),
        session_event("answer_delta", t1.clone(), json!({})),
        session_event(
            "tool_call",
            t1.clone(),
            json!({ "call_id": "k1", "tool": "Bash", "category": "command", "status": "running" }),
        ),
        session_event(
            "command_result",
            Value::Null,
            json!({ "command_id": "c1", "outcome": "accepted", "error": failed }),
        ),
        session_event(
            "command_result",
            Value::Null,
            json!({ "command_id": "c1", "outcome": "rejected", "error": null }),
        ),
        session_event(
            "command_result",
            t1.clone(),
            json!({ "command_id": "c1", "outcome": "accepted", "error": null }),
        ),
        // consumer_stalled is reserved for SDKs.
        session_event(
            "command_result",
            Value::Null,
            json!({ "command_id": "c1", "outcome": "rejected",
                      "error": { "code": "consumer_stalled", "message": "x" } }),
        ),
        session_event("turn_started", Value::Null, json!({ "command_id": "c1" })),
        session_event(
            "turn_finished",
            t1.clone(),
            json!({ "outcome": "failed", "error": null }),
        ),
        session_event(
            "turn_finished",
            t1.clone(),
            json!({ "outcome": "plan_accepted", "error": null }),
        ),
        session_event(
            "turn_finished",
            t1.clone(),
            json!({ "outcome": "completed", "error": null, "next_mode": "ask" }),
        ),
        // stream_truncated is reserved for the SDK.
        session_event(
            "notice",
            Value::Null,
            json!({ "reason": "stream_truncated", "count": 1 }),
        ),
        session_event("session", Value::Null, json!({ "state": "attested" })),
        session_event(
            "approval_request",
            t1.clone(),
            json!({ "request_id": "a1", "kind": "command", "decisions": [],
                      "preview_complete": true, "action": {} }),
        ),
        session_event(
            "approval_request",
            t1.clone(),
            json!({ "request_id": "a1", "kind": "command",
                      "decisions": ["approve"], "preview_complete": true, "action": {} }),
        ),
        session_event(
            "approval_request",
            t1.clone(),
            json!({ "request_id": "a1", "kind": "command", "decisions": ["accept"],
                      "preview_complete": true, "action": { "command": ["ls"] } }),
        ),
        session_event(
            "approval_resolved",
            t1.clone(),
            json!({ "request_id": "a1", "reason": "answered", "decision": "approve" }),
        ),
        session_event(
            "notice",
            Value::Null,
            json!({ "reason": "updates_dropped" }),
        ),
        session_event(
            "notice",
            Value::Null,
            json!({ "reason": "unsupported_request" }),
        ),
        json!({ "type": "finished", "session": { "session_ref": "s1", "provider": "codex", "status": "closed",
                "error": failed, "native_session_id": null } }),
        json!({ "type": "finished", "session": { "session_ref": "s1", "provider": "codex", "status": "failed",
                "error": null, "native_session_id": null } }),
        json!({ "type": "finished", "result": { "run_id": "r1", "provider": "codex", "status": "succeeded",
                "text": "Ready.", "error": null }, "session": { "session_ref": "s1", "provider": "codex",
                "status": "closed", "error": null, "native_session_id": null } }),
    ];
    for frame in invalid {
        assert!(!validator.is_valid(&frame), "accepted {frame}");
    }
}

/// Whether `text` has no whitespace outside its strings (the compact form).
fn compact(text: &str) -> bool {
    let (mut inside, mut escaped) = (false, false);
    text.chars().all(|c| {
        if inside {
            (inside, escaped) = (escaped || c != '"', !escaped && c == '\\');
            true
        } else {
            inside = c == '"';
            !c.is_whitespace()
        }
    })
}

/// The bytes of one vector input: raw text, base64 or a generated frame.
fn vector_input(step: &Value) -> Vec<u8> {
    if let Some(text) = step["input"].as_str() {
        return text.as_bytes().to_vec();
    }
    if let Some(encoded) = step["input_base64"].as_str() {
        return base64(encoded);
    }
    let generate = &step["generate"];
    let count = usize::try_from(generate["count"].as_u64().unwrap()).unwrap();
    let mut text = generate["prefix"].as_str().unwrap().to_owned();
    text.push_str(&generate["repeat"].as_str().unwrap().repeat(count));
    text.push_str(generate["suffix"].as_str().unwrap());
    text.into_bytes()
}

fn base64(encoded: &str) -> Vec<u8> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut bytes, mut buffer, mut bits) = (Vec::new(), 0u32, 0);
    for symbol in encoded.bytes().filter(|&symbol| symbol != b'=') {
        let value = ALPHABET
            .iter()
            .position(|&a| a == symbol)
            .expect("base64 symbol");
        buffer = (buffer << 6) | u32::try_from(value).unwrap();
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push(u8::try_from((buffer >> bits) & 0xff).unwrap());
        }
    }
    bytes
}

fn string_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start + 1;
    while bytes[end] != b'"' {
        end += if bytes[end] == b'\\' { 2 } else { 1 };
    }
    end + 1
}

fn number_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && matches!(bytes[i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
        i += 1;
    }
    i
}

fn number_start(byte: u8) -> bool {
    matches!(byte, b'-' | b'0'..=b'9')
}

/// Byte spans of retained number tokens, in source order for replacement.
fn number_tokens(text: &str) -> Vec<(String, Range<usize>)> {
    fn visit(
        raw: &RawValue,
        base: usize,
        path: &mut Vec<String>,
        out: &mut Vec<(String, Range<usize>)>,
    ) {
        match raw.get().as_bytes()[0] {
            b'{' => {
                let fields: BTreeMap<String, &RawValue> = raw_members(raw)
                    .map(|(key, value)| (serde_json::from_str(key).unwrap(), value))
                    .collect();
                for (key, value) in fields {
                    path.push(key);
                    visit(value, base, path, out);
                    path.pop();
                }
            }
            b'[' => {
                for (index, value) in raw_items(raw).into_iter().enumerate() {
                    path.push(index.to_string());
                    visit(value, base, path, out);
                    path.pop();
                }
            }
            byte if number_start(byte) => {
                // RawValue borrows its original token from the source string.
                let start = raw.get().as_ptr() as usize - base;
                out.push((path.join("."), start..start + raw.get().len()));
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    visit(
        serde_json::from_str(text).unwrap(),
        text.as_ptr() as usize,
        &mut Vec::new(),
        &mut out,
    );
    out.sort_unstable_by_key(|(_, span)| span.start);
    out
}

struct DecimalToken {
    negative: bool,
    digits: String,
    exponent: i64,
}

impl DecimalToken {
    /// Decode a syntax-checked JSON number with the Python Decimal constructor's
    /// exponent limits. The upper limit applies after adjusting for precision.
    fn parse(token: &str) -> Option<Self> {
        const MAX_ADJUSTED: i64 = 999_999_999_999_999_999;
        const MIN_EXPONENT: i64 = -1_999_999_999_999_999_997;
        let (negative, token) = token
            .strip_prefix('-')
            .map_or((false, token), |rest| (true, rest));
        let (mantissa, exponent) = token.split_once(['e', 'E']).unwrap_or((token, "0"));
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits = format!("{whole}{fraction}");
        let digits = digits.trim_start_matches('0');
        let digits = if digits.is_empty() { "0" } else { digits };
        let exponent = exponent
            .parse::<i64>()
            .ok()?
            .checked_sub(i64::try_from(fraction.len()).ok()?)?;
        let adjusted = exponent.checked_add(i64::try_from(digits.len() - 1).ok()?)?;
        (exponent >= MIN_EXPONENT && adjusted <= MAX_ADJUSTED).then(|| Self {
            negative,
            digits: digits.to_owned(),
            exponent,
        })
    }

    /// Get the exact integer if it fits a protocol field of at most 20 digits.
    fn integral(&self) -> Option<i128> {
        let trimmed = self.digits.trim_end_matches('0');
        if trimmed.is_empty() {
            return Some(0);
        }
        let scale = self.exponent + i64::try_from(self.digits.len() - trimmed.len()).ok()?;
        if !(0..=20).contains(&scale) || i64::try_from(trimmed.len()).ok()? > 20 - scale {
            return None;
        }
        let value = trimmed.parse::<i128>().ok()? * 10i128.pow(u32::try_from(scale).ok()?);
        Some(if self.negative { -value } else { value })
    }

    /// Format like Python's str(Decimal), retaining the stored precision.
    fn text(&self) -> String {
        let sign = if self.negative { "-" } else { "" };
        let adjusted = self.exponent + i64::try_from(self.digits.len() - 1).unwrap();
        if self.exponent == 0 {
            return format!("{sign}{}", self.digits);
        }
        if self.exponent > 0 || adjusted < -6 {
            let (first, rest) = self.digits.split_at(1);
            let point = if rest.is_empty() { "" } else { "." };
            return format!("{sign}{first}{point}{rest}E{adjusted:+}");
        }
        if adjusted < 0 {
            let zeros = "0".repeat(usize::try_from(-adjusted - 1).unwrap());
            return format!("{sign}0.{zeros}{}", self.digits);
        }
        let (whole, fraction) = self.digits.split_at(usize::try_from(adjusted + 1).unwrap());
        format!("{sign}{whole}.{fraction}")
    }
}

type ExactIntegers = Vec<(String, i128)>;

/// Normalize bounded integer fields before serde or the schema can round them.
fn normalize_session_integers<'a>(
    text: Cow<'a, str>,
    kind: &str,
) -> Result<(Cow<'a, str>, ExactIntegers), String> {
    let unsigned = 0..=i128::from(u64::MAX);
    let mut found = Vec::new();
    let mut normalized = String::new();
    let mut offset = 0;
    for (path, span) in number_tokens(&text) {
        let range = match (kind, path.as_str()) {
            (_, "sequence") | ("notice", "data.count") => unsigned.clone(),
            ("usage", usage) if usage.starts_with("data.usage.") => unsigned.clone(),
            ("tool_call", "data.exit_code") => i128::from(i64::MIN)..=i128::from(i64::MAX),
            _ => continue,
        };
        let token = &text[span.clone()];
        let value = DecimalToken::parse(token)
            .and_then(|decimal| decimal.integral())
            .filter(|value| range.contains(value))
            .ok_or_else(|| format!("{path}: {token} is no exact integer in range"))?;
        normalized.push_str(&text[offset..span.start]);
        normalized.push_str(&value.to_string());
        offset = span.end;
        found.push((path, value));
    }
    if offset == 0 {
        return Ok((text, found));
    }
    normalized.push_str(&text[offset..]);
    Ok((normalized.into(), found))
}

const OUTBOUND_CAP: usize = 8 * 1024 * 1024;
const INBOUND_CAP: usize = 32 * 1024 * 1024;
const SEND_TEXT_CAP: usize = 1024 * 1024;

/// Keep the serialized order so eagerly decoded duplicates can still fail.
fn raw_members(raw: &RawValue) -> impl Iterator<Item = (&str, &RawValue)> {
    let mut remaining = raw.get().strip_prefix('{').unwrap_or("}").trim_start();
    std::iter::from_fn(move || {
        if remaining.starts_with('}') {
            return None;
        }
        let end = string_end(remaining.as_bytes(), 0);
        let key = &remaining[..end];
        remaining = remaining[end..].trim_start()[1..].trim_start();
        let mut stream = serde_json::Deserializer::from_str(remaining).into_iter::<&RawValue>();
        // The enclosing RawValue already established the JSON syntax.
        let value = stream.next().unwrap().unwrap();
        remaining = remaining[stream.byte_offset()..].trim_start();
        if let Some(next) = remaining.strip_prefix(',') {
            remaining = next.trim_start();
        }
        Some((key, value))
    })
}

fn raw_items(raw: &RawValue) -> Vec<&RawValue> {
    serde_json::from_str(raw.get()).unwrap()
}

/// Follow a protocol content path while retaining source byte spans.
fn raw_values<'a>(root: &'a RawValue, path: &str) -> Vec<&'a RawValue> {
    let mut nodes = vec![root];
    for member in path.split('.') {
        nodes = nodes
            .into_iter()
            .flat_map(|node| match node.get().as_bytes()[0] {
                b'[' => {
                    let entries = raw_items(node);
                    if member == "*" {
                        entries
                    } else {
                        member
                            .parse::<usize>()
                            .ok()
                            .and_then(|index| entries.get(index).copied())
                            .into_iter()
                            .collect()
                    }
                }
                b'{' => raw_members(node)
                    .filter(|(key, _)| {
                        serde_json::from_str::<String>(key).is_ok_and(|key| key == member)
                    })
                    .last()
                    .map(|(_, value)| value)
                    .into_iter()
                    .collect(),
                _ => Vec::new(),
            })
            .collect();
    }
    nodes
}

fn raw_string(root: &RawValue, path: &str) -> Option<String> {
    let node = raw_values(root, path).into_iter().next()?;
    serde_json::from_str(node.get()).ok()
}

fn opaque_payload_paths(kind: &str) -> &'static [&'static str] {
    match kind {
        "tool_call" => &["data.input"],
        "approval_request" => &[
            "data.action.input",
            "data.action.command_actions",
            "data.action.permissions",
        ],
        _ => &[],
    }
}

/// Check the representation of a syntax-checked scalar.
fn validate_scalar(text: &str) -> Result<(), String> {
    let first = text.as_bytes()[0];
    if first == b'"' {
        serde_json::from_str::<String>(text).map_err(|error| error.to_string())?;
    } else if number_start(first) && DecimalToken::parse(text).is_none() {
        return Err("decimal number out of range".into());
    }
    Ok(())
}

/// Validate the scalars within an opaque value without recursing into containers.
fn validate_opaque_scalars(text: &str) -> Result<(), String> {
    let bytes = text.as_bytes();
    let mut end = 0;
    while end < bytes.len() {
        let start = end;
        end = match bytes[start] {
            b'"' => string_end(bytes, start),
            byte if number_start(byte) => number_end(bytes, start),
            _ => {
                end += 1;
                continue;
            }
        };
        validate_scalar(&text[start..end])?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct FrameShape<'a> {
    document: &'a Value,
    node: &'a Value,
    common: &'a Value,
}

impl<'a> FrameShape<'a> {
    fn lookup(self, pick: impl Fn(&'a Value) -> Option<&'a Value> + Copy) -> Option<Self> {
        if let Some(node) = pick(self.node) {
            return Some(Self { node, ..self });
        }
        if let Some(reference) = self.node["$ref"].as_str() {
            let (file, pointer) = reference.split_once('#').unwrap();
            let document = match file {
                "" => self.document,
                "common.schema.json" => self.common,
                _ => panic!("unexpected session event schema reference {reference}"),
            };
            let node = document.pointer(pointer).unwrap();
            if let Some(found) = (Self {
                document,
                node,
                ..self
            })
            .lookup(pick)
            {
                return Some(found);
            }
        }
        ["allOf", "oneOf"]
            .iter()
            .flat_map(|keyword| self.node[keyword].as_array().into_iter().flatten())
            .find_map(|node| Self { node, ..self }.lookup(pick))
    }
}

/// Decode eager members in order. Deferred members only use their retained span.
fn project_members<'a, 'schema>(
    raw: &'a RawValue,
    shape: FrameShape<'schema>,
    defer: impl Fn(&str) -> bool,
    mut project: impl FnMut(&str, &'a RawValue, FrameShape<'schema>) -> Result<Cow<'a, str>, String>,
) -> Result<Cow<'a, str>, String> {
    let mut fields = BTreeMap::new();
    let mut pending = BTreeMap::new();
    let additional = shape.lookup(|node| {
        node.get("additionalProperties")
            .filter(|schema| schema.is_object())
    });
    for (key, value) in raw_members(raw) {
        let key: String = match serde_json::from_str(key) {
            Ok(key) => key,
            Err(error) if additional.is_some() => return Err(error.to_string()),
            // A key with a lone surrogate can only name an unknown member.
            Err(_) => continue,
        };
        let Some(member) = shape
            .lookup(|node| node["properties"].get(&key))
            .or(additional)
        else {
            continue;
        };
        if defer(&key) {
            pending.insert(key, (value, member));
        } else {
            let value = project(&key, value, member)?;
            fields.insert(key, value);
        }
    }
    for (key, (value, member)) in pending {
        let value = project(&key, value, member)?;
        fields.insert(key, value);
    }

    let mut text = String::from("{");
    for (index, (key, value)) in fields.into_iter().enumerate() {
        if index != 0 {
            text.push(',');
        }
        text.push_str(&serde_json::to_string(&key).unwrap());
        text.push(':');
        text.push_str(&value);
    }
    text.push('}');
    Ok(text.into())
}

fn project_field<'a>(
    raw: &'a RawValue,
    shape: FrameShape<'_>,
    path: &str,
    budgeted: bool,
    opaque: &[&str],
) -> Result<Cow<'a, str>, String> {
    let text = raw.get();
    if opaque.contains(&path) {
        validate_opaque_scalars(text)?;
        // The schema still checks the payload type, while assertions use the original bytes.
        return Ok(match text.as_bytes()[0] {
            b'[' => "[]",
            b'{' => "{}",
            byte if number_start(byte) => "0",
            _ => text,
        }
        .into());
    }
    match text.as_bytes()[0] {
        b'{' => project_members(
            raw,
            shape,
            |_| budgeted,
            |key, value, member| {
                project_field(value, member, &format!("{path}.{key}"), budgeted, opaque)
            },
        ),
        b'[' => {
            let Some(items) = shape.lookup(|node| node.get("items")) else {
                return Ok("[]".into());
            };
            let objects = items.node["type"] == "object";
            let projected = raw_items(raw)
                .into_iter()
                .map(|entry| {
                    if objects && !entry.get().starts_with('{') {
                        // Python syntax-skips entries where it expected an object.
                        Ok("null".into())
                    } else {
                        project_field(entry, items, path, budgeted, opaque)
                    }
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(format!("[{}]", projected.join(",")).into())
        }
        _ => {
            validate_scalar(text)?;
            Ok(text.into())
        }
    }
}

/// The event envelope decodes the retained data after it knows the event kind.
fn project_session_event<'a>(
    frame: &'a RawValue,
    kind: &str,
    schema: &Value,
    common: &Value,
) -> Result<Cow<'a, str>, String> {
    let spec = &schema["x-tool-data"];
    let fields = spec["fields"][kind].as_array();
    let size: usize = fields
        .into_iter()
        .flatten()
        .flat_map(|path| raw_values(frame, &format!("data.{}", path.as_str().unwrap())))
        .map(|value| value.get().len())
        .sum();
    if size as u64 > spec["limit_bytes"].as_u64().unwrap() {
        return Err("over the tool data cap".into());
    }

    let root = FrameShape {
        document: schema,
        node: schema,
        common,
    };
    let data = schema["allOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|rule| rule["if"]["properties"]["kind"]["const"] == kind)
        .map_or(&Value::Null, |rule| &rule["then"]["properties"]["data"]);
    let data = FrameShape { node: data, ..root };
    let mut saw_type = false;
    project_members(
        frame,
        root,
        |key| key == "data",
        |key, value, shape| {
            if key == "type" {
                if saw_type {
                    return Err("duplicate frame type".into());
                }
                saw_type = true;
            }
            if key == "data" {
                return project_field(
                    value,
                    data,
                    key,
                    fields.is_some(),
                    opaque_payload_paths(kind),
                );
            }
            project_field(value, shape, key, false, &[])
        },
    )
}

/// Render a decoded scalar for an assertion, without rounding opaque numbers.
fn field_text(raw: &RawValue) -> String {
    let text = raw.get();
    if number_start(text.as_bytes()[0]) {
        // The SDK uses a Python int for short integer tokens.
        if text.len() <= 18 && !text.contains(['.', 'e', 'E']) {
            return text.parse::<i64>().unwrap().to_string();
        }
        return DecimalToken::parse(text).unwrap().text();
    }
    match serde_json::from_str::<Value>(text).unwrap() {
        Value::String(text) => text,
        value => value.to_string(),
    }
}

/// A reference decoder for the codec vectors: the rules every SDK codec applies,
/// written once so each vector's expectation is checked, rejections included.
struct ReferenceCodec<'a> {
    frames: &'a jsonschema::Validator,
    session_schema: &'a Value,
    common_schema: &'a Value,
    context: Value,
    started: bool,
    sequence: i128,
    finished: bool,
    integers: ExactIntegers,
    barrier: Option<Value>,
    receipts: BTreeMap<String, bool>,
}

impl ReferenceCodec<'_> {
    fn decode(&self, bytes: &[u8], cap: usize) -> Result<(Value, ExactIntegers), String> {
        if bytes.len() + 1 > cap {
            return Err("over the frame cap".into());
        }
        if bytes.starts_with(b"\xef\xbb\xbf") {
            return Err("byte order mark".into());
        }
        let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
        let mut projected = Cow::Borrowed(text);
        let mut integers = Vec::new();
        if self.context["operation"] == "session" && cap == INBOUND_CAP {
            let raw: &RawValue = serde_json::from_str(text).map_err(|error| error.to_string())?;
            if raw_string(raw, "type").as_deref() == Some("commands_done") {
                let mut seen = std::collections::BTreeSet::new();
                for (raw_key, value) in raw_members(raw) {
                    let key: String =
                        serde_json::from_str(raw_key).map_err(|error| error.to_string())?;
                    if [
                        "type",
                        "session_ref",
                        "provider",
                        "last_sequence",
                        "ordinary_count",
                        "close_id",
                        "status",
                        "error_code",
                    ]
                    .contains(&key.as_str())
                        && !seen.insert(key.to_owned())
                    {
                        return Err("repeated barrier member".into());
                    }
                    if ["last_sequence", "ordinary_count"].contains(&key.as_str())
                        && !value.get().bytes().all(|byte| byte.is_ascii_digit())
                    {
                        return Err("barrier count is not unsigned".into());
                    }
                }
            }
            if raw_string(raw, "type").as_deref() == Some("session_event") {
                let kind = raw_string(raw, "kind").unwrap_or_default();
                (projected, integers) = normalize_session_integers(
                    project_session_event(raw, &kind, self.session_schema, self.common_schema)?,
                    &kind,
                )?;
            }
        }
        let frame: Value = serde_json::from_str(&projected).map_err(|error| error.to_string())?;
        let problems = errors(self.frames, &frame);
        if !problems.is_empty() {
            return Err(problems.join("; "));
        }
        Ok((frame, integers))
    }

    fn inbound(&mut self, bytes: &[u8]) -> Result<Value, String> {
        let (frame, integers) = self.decode(bytes, INBOUND_CAP)?;
        if self.finished {
            return Err("frame after finished".into());
        }
        let context = &self.context;
        let kind = frame["type"].as_str().unwrap_or_default();
        if !self.started {
            self.started = true;
            return if kind == "hello" {
                Ok(frame)
            } else {
                Err("first frame is not hello".into())
            };
        }
        let (member, id) = match context["operation"].as_str() {
            Some("session") => ("session", "session_ref"),
            Some("run") => ("result", "run_id"),
            _ => ("providers", ""),
        };
        let identity = |node: &Value| {
            id.is_empty() || (node[id] == context[id] && node["provider"] == context["provider"])
        };
        let credited = context["event_credit"] == true;
        match kind {
            "commands_done" if member == "session" && credited && identity(&frame) => {
                let definitions = &self.common_schema["$defs"];
                if definitions["configured_run_only_error_code"]["enum"]
                    .as_array()
                    .expect("configured run error codes")
                    .contains(&frame["error_code"])
                {
                    return Err("configured run error code on an interactive barrier".into());
                }
                let count = frame["ordinary_count"]
                    .as_u64()
                    .ok_or("invalid receipt count")? as usize;
                let commands = context["sent_commands"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let ordinary: Vec<_> = commands
                    .iter()
                    .filter(|command| command["closing"] == false)
                    .collect();
                let mut expected = std::collections::BTreeSet::new();
                if count > ordinary.len()
                    || self.barrier.is_some()
                    || frame["last_sequence"].as_u64().map(i128::from) != Some(self.sequence)
                {
                    return Err("invalid barrier prefix".into());
                }
                expected.extend(
                    ordinary[..count]
                        .iter()
                        .map(|command| command["command_id"].as_str().unwrap()),
                );
                if let Some(close) = frame["close_id"].as_str() {
                    if !commands
                        .iter()
                        .any(|command| command["closing"] == true && command["command_id"] == close)
                        || (frame["status"] == "closed" && self.receipts.get(close) != Some(&true))
                    {
                        return Err("invalid close receipt".into());
                    }
                    expected.insert(close);
                }
                if expected != self.receipts.keys().map(String::as_str).collect() {
                    return Err("barrier receipt set mismatch".into());
                }
                self.barrier = Some(frame.clone());
                Ok(frame)
            }
            "finished" if frame.get(member).is_some() && identity(&frame[member]) => {
                if member == "result"
                    && matches!(
                        frame[member]["error"]["code"].as_str(),
                        Some("session_busy" | "session_not_found")
                    )
                {
                    return Err("resume error without a resume request".into());
                }
                if member == "result"
                    && frame[member]["error"]["reason"] == "workspace_untrusted"
                    && frame[member]["error"].get("tool").is_none()
                    && context["workspace_trusted"] != true
                {
                    return Err("workspace trust reason without a configured run".into());
                }
                if credited {
                    let done = self.barrier.as_ref().ok_or("missing barrier")?;
                    if done["status"] != frame[member]["status"]
                        || done["error_code"] != frame[member]["error"]["code"]
                    {
                        return Err("terminal barrier mismatch".into());
                    }
                }
                self.finished = true;
                Ok(frame)
            }
            "session_event" if member == "session" && identity(&frame) => {
                if credited && frame["kind"] == "command_result" {
                    let id = frame["data"]["command_id"].as_str().unwrap();
                    if bytes.len() + 1 > 2048
                        || self.barrier.is_some()
                        || self.receipts.contains_key(id)
                        || !context["sent_commands"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|command| command["command_id"] == id)
                    {
                        return Err("invalid negotiated receipt".into());
                    }
                    self.receipts
                        .insert(id.to_owned(), frame["data"]["outcome"] == "accepted");
                }
                self.integers = integers;
                let sequence = self.integers.iter().find(|(path, _)| path == "sequence");
                if sequence.map(|(_, value)| *value) != Some(self.sequence + 1) {
                    return Err("sequence gap".into());
                }
                self.sequence += 1;
                Ok(frame)
            }
            "event" if member == "result" && identity(&frame) => Ok(frame),
            _ => Err(format!("{kind} does not belong to this operation")),
        }
    }

    fn outbound(&mut self, bytes: &[u8]) -> Result<Value, String> {
        let (frame, _) = self.decode(bytes, OUTBOUND_CAP)?;
        if frame["type"] == "send"
            && frame["text"]
                .as_str()
                .is_some_and(|text| text.len() > SEND_TEXT_CAP)
        {
            return Err("send text over 1 MiB of UTF-8".into());
        }
        Ok(frame)
    }
}

#[test]
fn codec_vectors_match_their_schema_and_the_reference_codec() {
    let registry = registry();
    let vectors_validator = validator(&registry, "codec-vectors.schema.json");
    let frames = validator(&registry, "message.schema.json");
    let session_schema = read_json(&repository().join("protocol/schema/session-event.schema.json"));
    let common_schema = read_json(&repository().join("protocol/schema/common.schema.json"));
    let exit_code = &session_schema["$defs"]["tool_call"]["properties"]["exit_code"];
    assert_eq!(exit_code["minimum"].as_i64(), Some(i64::MIN));
    assert_eq!(exit_code["maximum"].as_i64(), Some(i64::MAX));
    let files = files(&repository().join("protocol/conformance/codec"), "json");
    assert!(!files.is_empty(), "no codec vectors");
    for path in &files {
        let document = read_json(path);
        let problems = errors(&vectors_validator, &document);
        assert!(
            problems.is_empty(),
            "{}\n{}",
            path.display(),
            problems.join("\n")
        );
        let context = document["context"].clone();
        for vector in document["vectors"].as_array().unwrap() {
            let name = &vector["name"];
            let outbound = vector["direction"] == "outbound";
            let mut codec = ReferenceCodec {
                frames: &frames,
                session_schema: &session_schema,
                common_schema: &common_schema,
                started: context["start"] != "before_hello",
                context: context.clone(),
                sequence: 0,
                finished: false,
                integers: Vec::new(),
                barrier: None,
                receipts: BTreeMap::new(),
            };
            let steps = vector["frames"]
                .as_array()
                .cloned()
                .unwrap_or_else(|| vec![vector.clone()]);
            for (index, step) in steps.iter().enumerate() {
                let bytes = vector_input(step);
                let expect = &step["expect"];
                let decoded = if outbound {
                    codec.outbound(&bytes)
                } else {
                    codec.inbound(&bytes)
                };
                match (decoded, expect["accept"] == true) {
                    (Ok(_), true) => {
                        if outbound {
                            assert!(
                                compact(std::str::from_utf8(&bytes).unwrap()),
                                "{name} is not compact"
                            );
                        }
                        for (field, value) in expect["fields"].as_object().into_iter().flatten() {
                            let raw: &RawValue = serde_json::from_slice(&bytes).unwrap();
                            let found = raw_values(raw, field)
                                .into_iter()
                                .next()
                                .unwrap_or_else(|| panic!("{name}: no {field}"));
                            let exact = codec.integers.iter().find(|(path, _)| path == field);
                            let text = exact
                                .map_or_else(|| field_text(found), |(_, value)| value.to_string());
                            assert_eq!(json!(text), *value, "{name}: {field}");
                        }
                    }
                    (Err(_), false) => {
                        let code = if outbound {
                            "invalid_request"
                        } else {
                            "core_error"
                        };
                        assert_eq!(expect["code"], code, "{name}: rejection code");
                        assert_eq!(
                            index + 1,
                            steps.len(),
                            "{name}: a rejected frame ends the vector"
                        );
                    }
                    (Ok(_), false) => panic!("{name}: the reference codec accepts frame {index}"),
                    (Err(error), true) => {
                        panic!("{name}: the reference codec rejects frame {index}: {error}")
                    }
                }
            }
        }
    }
    let invalid = [
        json!({ "description": "x", "vectors": [{ "name": "n", "direction": "inbound", "input": "{}" }] }),
        json!({ "description": "x", "vectors": [{ "name": "n", "direction": "inbound", "input": "{}",
                "expect": { "accept": false } }] }),
        json!({ "description": "x", "vectors": [{ "name": "n", "direction": "inbound", "input": "{}",
                "expect": { "accept": true, "code": "core_error" } }] }),
        json!({ "description": "x", "vectors": [{ "name": "n", "direction": "inbound", "input": "{}",
                "input_base64": "e30=", "expect": { "accept": true } }] }),
        json!({ "description": "x", "vectors": [{ "name": "n", "direction": "inbound", "input": "{}",
                "expect": { "accept": true }, "frames": [{ "input": "{}", "expect": { "accept": true } }] }] }),
        json!({ "description": "x", "context": { "start": "after_hello" },
                "vectors": [{ "name": "n", "direction": "inbound", "input": "{}", "expect": { "accept": true } }] }),
    ];
    for instance in invalid {
        assert!(
            !vectors_validator.is_valid(&instance),
            "accepted {instance}"
        );
    }
    assert_eq!(base64("e30="), b"{}");
    for (token, value) in [
        ("1.0", Some(1)),
        ("1e2", Some(100)),
        ("5.0", Some(5)),
        ("1.000000000000000000000", Some(1)),
        ("-1", Some(-1)),
        ("0.0e5", Some(0)),
        ("18446744073709551615", Some(18_446_744_073_709_551_615)),
        ("1.5", None),
        ("1.0000000000000000001", None),
        ("1e999999999", None),
        ("10e9223372036854775807", None),
        ("1e-1", None),
    ] {
        assert_eq!(
            DecimalToken::parse(token).and_then(|decimal| decimal.integral()),
            value,
            "{token}"
        );
    }
    for token in ["10e999999999999999999", "1.0e-1999999999999999997"] {
        assert!(DecimalToken::parse(token).is_none(), "{token}");
    }
    let tokens = |text: &'static str| {
        number_tokens(text)
            .into_iter()
            .map(|(path, span)| (path, &text[span]))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        tokens(r#"{"a":[1,{"b":-2.5e3}],"c":"x\"9","d":true}"#),
        [("a.0".to_owned(), "1"), ("a.1.b".to_owned(), "-2.5e3")]
    );
    assert_eq!(
        tokens(r#"{"a":{"b":1},"\u0061":{"c":2},"s":3,"s":4}"#),
        [("a.c".to_owned(), "2"), ("s".to_owned(), "4")]
    );
}

#[test]
fn session_cases_follow_the_case_format() {
    let registry = registry();
    let validator = validator(&registry, "conformance-case.schema.json");
    let case = |changes: Value| {
        let mut case = json!({
            "description": "Synthetic session case.",
            "requires": ["x_test_interactive"],
            "operation": "session",
            "request": { "provider": "claude", "approval_mode": "ask" },
            "adapter": { "start": [{ "report": {} }] },
            "script": [{ "send": "Hi", "as": "first" }, { "close": {} }],
            "expect": { "result": { "status": "closed", "error": null } },
        });
        for (key, value) in changes.as_object().unwrap() {
            if value.is_null() {
                case.as_object_mut().unwrap().remove(key);
            } else {
                case[key] = value.clone();
            }
        }
        case
    };
    let valid = case(json!({}));
    let problems = errors(&validator, &valid);
    assert!(problems.is_empty(), "{valid}\n{}", problems.join("\n"));
    let invalid = [
        case(json!({ "requires": null })),
        case(json!({ "requires": ["session"] })),
        case(json!({ "script": null })),
        case(json!({ "script": [{ "send": "Hi", "close": {} }] })),
        case(json!({ "script": [{ "await_event": { "kind": "plan" }, "as": "a" }] })),
        case(json!({ "script": [{ "touch": "f", "capture": "a" }] })),
        case(json!({ "script": [{ "reply": { "decision": "allow" } }] })),
        case(json!({ "adapter": { "turns": [[{ "finish": "completed", "exit": {} }]] } })),
        case(json!({ "fake": { "claude": {} } })),
        case(json!({ "requires": ["interactive"] })),
        case(json!({ "control": { "consume": "stream" } })),
        case(json!({ "operation": "run" })),
        // A raw seam case opens a session, never a run.
        case(
            json!({ "operation": "frames", "script": null, "expect": { "finished": { "type": "finished" } },
            "request": { "frames": [{ "type": "run", "run_id": "{run_id}" }] } }),
        ),
        // Seam routing: a seam case needs its adapter and never the production feature.
        case(json!({ "adapter": null })),
        case(json!({ "requires": ["x_test_interactive", "interactive"] })),
        // Adapter approvals follow the wire's per-kind rules.
        case(json!({ "adapter": { "turns": [[{
            "approval": { "kind": "tool", "preview_complete": true, "decisions": ["accept"], "action": {} }
        }]] } })),
        // Outcomes and errors go together.
        case(json!({ "expect": { "result": { "status": "closed" },
            "commands": { "a": { "outcome": "accepted", "code": "turn_active" } } } })),
        case(json!({ "expect": { "result": { "status": "closed" },
            "commands": { "a": { "outcome": "rejected" } } } })),
    ];
    for instance in invalid {
        assert!(!validator.is_valid(&instance), "accepted {instance}");
    }
    let raw_seam = case(json!({ "operation": "frames", "script": null,
        "expect": { "finished": { "type": "finished" } },
        "request": { "frames": [{ "type": "open_session", "session_ref": "{session_ref}" }] } }));
    assert!(
        validator.is_valid(&raw_seam),
        "{}",
        errors(&validator, &raw_seam).join("\n")
    );
    let stalled = case(json!({ "expect": { "result": { "status": "failed" },
        "commands": { "a": { "outcome": "local_error", "code": "consumer_stalled" } },
        "core_stdin_closed": true } }));
    assert!(
        validator.is_valid(&stalled),
        "{}",
        errors(&validator, &stalled).join("\n")
    );
}

#[test]
fn frames_cases_need_a_terminal_expectation() {
    let registry = registry();
    let validator = validator(&registry, "conformance-case.schema.json");
    let case = |frames: Value, expect: Value| {
        json!({
            "description": "Synthetic frames case.",
            "operation": "frames",
            "request": { "frames": frames },
            "expect": expect,
        })
    };
    let send = json!([{ "type": "send", "command_id": "c1", "text": "Hi" }]);
    for valid in [
        case(send.clone(), json!({ "no_output": true, "exit_status": 2 })),
        case(send.clone(), json!({ "finished": { "type": "finished" } })),
    ] {
        assert!(
            validator.is_valid(&valid),
            "{}",
            errors(&validator, &valid).join("\n")
        );
    }
    for invalid in [
        case(send.clone(), json!({})),
        case(send.clone(), json!({ "exit_status": 0 })),
        case(
            send.clone(),
            json!({ "no_output": true, "finished": { "type": "finished" } }),
        ),
        case(
            json!([{ "type": "list_providers" }]),
            json!({ "finished": { "type": "finished" } }),
        ),
        // Inventory frames are banned at every position, not only first.
        case(
            json!([send[0], { "type": "list_providers" }]),
            json!({ "finished": { "type": "finished" } }),
        ),
        // The terminal matcher only ever meets a finished frame.
        case(send.clone(), json!({ "finished": { "type": "run" } })),
        // No output leaves nothing to count.
        case(
            send.clone(),
            json!({ "no_output": true, "counts": { "turn_started": 1 } }),
        ),
        case(
            json!([{ "touch": "x" }]),
            json!({ "finished": { "type": "finished" } }),
        ),
        case(
            json!([send[0], { "touch": "x", "type": "send" }, { "touch": "x", "extra": 1 }]),
            json!({ "finished": { "type": "finished" } }),
        ),
    ] {
        assert!(!validator.is_valid(&invalid), "accepted {invalid}");
    }
}

#[test]
fn runner_constants_match_their_schema() {
    let registry = registry();
    let validator = validator(&registry, "runner.schema.json");
    let constants = read_json(&repository().join("protocol/conformance/runner.json"));
    let problems = errors(&validator, &constants);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let mut small_reserve = constants.clone();
    small_reserve["control_reserve_bytes"] = json!(32 * 1024 * 1024);
    assert!(
        !validator.is_valid(&small_reserve),
        "a reserve below one frame plus 1 MiB"
    );
}

#[test]
fn invalid_cases_are_rejected() {
    let registry = registry();
    let validator = validator(&registry, "conformance-case.schema.json");
    let case = |fake: Value, expect: Value| {
        json!({
            "description": "Synthetic negative case.",
            "operation": "run",
            "request": { "provider": "codex", "prompt": { "text": "Hi" } },
            "fake": fake,
            "expect": expect,
        })
    };
    let succeeded = json!({ "result": { "status": "succeeded" } });
    assert!(validator.is_valid(&case(json!({}), succeeded.clone())));
    let invalid = [
        case(
            json!({ "codex": { "run": { "steps": [{ "bogus": 1 }] } } }),
            succeeded.clone(),
        ),
        case(json!({ "codex": { "account": {} } }), succeeded.clone()),
        case(json!({ "gemini": {} }), succeeded.clone()),
        case(
            json!({}),
            json!({ "result": { "status": "failed", "error": { "code": "unknown" } } }),
        ),
        case(
            json!({}),
            json!({ "events": { "kinds": ["done"] }, "result": { "status": "failed" } }),
        ),
    ];
    for instance in invalid {
        assert!(!validator.is_valid(&instance), "accepted {instance}");
    }
}

#[test]
fn opt_in_request_fields_need_their_feature_in_requires() {
    let registry = registry();
    let validator = validator(&registry, "conformance-case.schema.json");
    let case = |request: Value, requires: Value| {
        let mut request_value = json!({ "provider": "codex", "prompt": { "text": "Hi" } });
        request_value
            .as_object_mut()
            .unwrap()
            .extend(request.as_object().unwrap().clone());
        json!({
            "description": "Synthetic opt-in case.",
            "requires": requires,
            "operation": "run",
            "request": request_value,
            "expect": {
                "events": { "head": [{ "kind": "report", "report": { "name": "n", "fields": {} } }] },
                "result": { "status": "succeeded", "structured_output": { "a": 1 } },
                "observed": { "codex": { "recorded_file": { "json": {}, "absent_after": true } } },
            },
        })
    };
    let reports = json!({ "reports": [{ "name": "n", "fields": { "done": "boolean" } }] });
    let valid = [
        case(json!({}), json!([])),
        case(json!({ "output_schema": {} }), json!(["output_schema"])),
        case(json!({ "answer_deltas": true }), json!(["answer_deltas"])),
        case(json!({ "answer_deltas": false }), json!([])),
        case(
            json!({ "session": "persistent", "resume_session_id": "x" }),
            json!(["session"]),
        ),
        case(json!({ "reports": reports }), json!(["reports", "session"])),
    ];
    for instance in valid {
        let problems = errors(&validator, &instance);
        assert!(problems.is_empty(), "{instance}\n{}", problems.join("\n"));
    }
    let invalid = [
        case(json!({ "output_schema": {} }), json!([])),
        case(json!({ "answer_deltas": true }), json!([])),
        case(json!({ "answer_deltas": "true" }), json!(["answer_deltas"])),
        case(
            json!({ "resume_session_id": "x" }),
            json!(["output_schema"]),
        ),
        case(json!({ "reports": reports }), json!(["session"])),
        case(json!({ "session": "kept" }), json!(["session"])),
        case(
            json!({ "reports": { "reports": [{ "name": "n", "fields": { "a": "date" } }] } }),
            json!(["reports"]),
        ),
        case(json!({}), json!(["telemetry"])),
    ];
    for instance in invalid {
        assert!(!validator.is_valid(&instance), "accepted {instance}");
    }
}

#[test]
fn fake_core_scenarios_are_validated() {
    let registry = registry();
    let validator = validator(&registry, "fake-core-scenario.schema.json");
    let hello = json!({ "type": "hello", "protocol": 1, "core_version": "0.4.0" });
    let valid = json!({ "observe": "seen.jsonl", "stdin": "on_demand", "steps": [
        { "emit": hello, "repeat": 2, "chunk_bytes": 1 },
        { "stdout": "no line feed" },
        { "stdout_hex": "fffe" },
        { "stderr": "diagnostic" },
        { "flood": { "frame": hello, "bytes": 65536 } },
        { "sleep_ms": 10 },
        { "read_stdin": { "bytes": 4 } },
        { "read_stdin": {} },
        { "touch": "ready" },
        { "wait_for_file": "release", "timeout_ms": 1000 },
        { "close_stdout": true },
        { "spawn": { "hold_ms": 100, "ready": "up", "release": "go" } },
        { "exit": 3 },
    ] });
    let problems = errors(&validator, &valid);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let invalid = [
        json!({ "steps": [{ "bogus": 1 }] }),
        json!({ "steps": [{ "stdout_hex": "abc" }] }),
        json!({ "steps": [{ "stdout_hex": "zz" }] }),
        json!({ "steps": [{ "flood": { "frame": {} } }] }),
        json!({ "steps": [{ "flood": { "frame": {}, "bytes": 0 } }] }),
        json!({ "steps": [{ "spawn": {} }] }),
        json!({ "steps": [{ "spawn": { "hold_ms": 1, "ready": "up" } }] }),
        json!({ "steps": [{ "read_stdin": { "bytes": -1 } }] }),
        json!({ "steps": [{ "emit": {}, "exit": 1 }] }),
        json!({ "stdin": "never", "steps": [] }),
        json!({ "run": {} }),
    ];
    for instance in invalid {
        assert!(!validator.is_valid(&instance), "accepted {instance}");
    }
}

#[test]
fn fake_core_shares_stdout_close_and_keeps_stdin_close_local() {
    let schemas = registry();
    let core_schema = fake_cli::schemas::schema("fake-core-scenario.schema.json").unwrap();
    let cli = validator(&schemas, "fake-cli-scenario.schema.json");
    let core = validator(&schemas, "fake-core-scenario.schema.json");
    let shared = json!({"$ref": "fake-cli-scenario.schema.json#/$defs/step_close_stdout"});
    assert!(
        core_schema["$defs"]["step"]["oneOf"]
            .as_array()
            .unwrap()
            .contains(&shared)
    );
    let stdout = json!({"close_stdout": true});
    let stdin = json!({"close_stdin": true});
    assert!(core.is_valid(&json!({"steps": [stdout]})));
    assert!(cli.is_valid(&json!({"session": {"script": [stdout]}})));
    assert!(core.is_valid(&json!({"steps": [stdin]})));
    assert!(!cli.is_valid(&json!({"session": {"script": [stdin]}})));
}

/// The `sdk` conformance cases as (path below the area without extension, case).
fn sdk_cases() -> Vec<(String, Value)> {
    let root = repository().join("protocol/conformance/sdk");
    files(&root, "json")
        .into_iter()
        .map(|path| {
            let name = path
                .strip_prefix(&root)
                .unwrap()
                .with_extension("")
                .to_string_lossy()
                .replace('\\', "/");
            (name, read_json(&path))
        })
        .collect()
}

fn sdk_case(cases: &[(String, Value)], name: &str) -> Value {
    cases
        .iter()
        .find(|case| case.0 == name)
        .map(|case| case.1.clone())
        .unwrap_or_else(|| panic!("no sdk case {name}"))
}

/// `case` with `key` of the object at `parent` (a JSON pointer) set to `value`.
fn set(mut case: Value, parent: &str, key: &str, value: Value) -> Value {
    case.pointer_mut(parent)
        .and_then(Value::as_object_mut)
        .unwrap_or_else(|| panic!("no object at {parent}"))
        .insert(key.to_owned(), value);
    case
}

/// `case` without `key` in the object at `parent` (a JSON pointer).
fn unset(mut case: Value, parent: &str, key: &str) -> Value {
    case.pointer_mut(parent)
        .and_then(Value::as_object_mut)
        .unwrap_or_else(|| panic!("no object at {parent}"))
        .remove(key);
    case
}

/// A scenario value with every `{"$repeat": text, "count": n}` object
/// replaced by the repeated text, as the fakes expand it.
fn expanded(value: &Value) -> Value {
    match value {
        Value::Object(map) if map.len() == 2 && map.contains_key("$repeat") => {
            let text = map["$repeat"].as_str().expect("repeated text");
            let count = map["count"].as_u64().expect("repeat count");
            Value::String(text.repeat(count as usize))
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), expanded(item)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(expanded).collect()),
        other => other.clone(),
    }
}

#[test]
fn sdk_cases_match_the_schema() {
    let registry = registry();
    let validator = validator(&registry, "sdk-case.schema.json");
    let cases = sdk_cases();
    assert!(
        cases.len() >= 40,
        "expected the full sdk case set, found {}",
        cases.len()
    );
    let mut failures = Vec::new();
    for (name, case) in &cases {
        for error in errors(&validator, case) {
            failures.push(format!("{name}: {error}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    for scope in ["transport", "public"] {
        assert!(
            cases.iter().any(|case| case.1["scope"] == scope),
            "no {scope} case"
        );
    }
}

#[test]
fn invalid_sdk_cases_are_rejected() {
    let registry = registry();
    let validator = validator(&registry, "sdk-case.schema.json");
    let cases = sdk_cases();
    let plain = sdk_case(&cases, "settle/eof_exit_without_finished");
    let deadline = sdk_case(&cases, "settle/eof_exit_after_deadline");
    let file_deadline = sdk_case(&cases, "handshake/hello_only_after_an_early_write");
    let public = sdk_case(&cases, "public/partial_text_then_eof_exit");
    let buffered = sdk_case(&cases, "frames/finished_buffered_before_exit");
    let launch = sdk_case(&cases, "handshake/hello_wrong_type");
    for valid in [
        &plain,
        &deadline,
        &file_deadline,
        &public,
        &buffered,
        &launch,
    ] {
        assert!(validator.is_valid(valid));
    }

    let result = "/expect/result";
    let invalid = [
        // A status and its error code must agree.
        set(
            deadline.clone(),
            result,
            "error",
            json!({ "code": "core_error" }),
        ),
        set(public.clone(), result, "status", json!("cancelled")),
        set(plain.clone(), result, "status", json!("succeeded")),
        set(plain.clone(), result, "text", json!("not a result")),
        // Scope and the checks a case may make belong together.
        unset(plain.clone(), "", "scope"),
        set(plain.clone(), "", "scope", json!("both")),
        set(
            plain.clone(),
            "/expect",
            "events",
            json!({ "kinds": ["finished"] }),
        ),
        unset(public.clone(), "/expect", "events"),
        // Only the transport layer has the opt-in test hook.
        set(
            public.clone(),
            "/request",
            "opt_in",
            json!(["test_feature"]),
        ),
        // Neither a failure with a cancel or timeout code nor a success without text.
        set(plain.clone(), result, "error", json!({ "code": "timeout" })),
        set(
            plain.clone(),
            result,
            "error",
            json!({ "code": "cancelled" }),
        ),
        set(
            set(
                set(plain.clone(), result, "status", json!("succeeded")),
                result,
                "error",
                Value::Null,
            ),
            result,
            "text",
            Value::Null,
        ),
        set(buffered.clone(), result, "text", json!("both")),
        // A launch check needs a fake CLI for the provider the case runs.
        set(plain.clone(), "/expect", "provider_launched", json!(false)),
        set(launch.clone(), "", "fake", json!({})),
        // The case runs codex, so a claude fake alone is not enough.
        set(
            unset(launch, "/fake", "codex"),
            "/fake",
            "claude",
            json!({ "version": "2.1.330 (Claude Code)" }),
        ),
        set(
            plain.clone(),
            "/expect",
            "truncation",
            json!({ "live_events": 128 }),
        ),
        // The single marker is intrinsic to truncation, not a field.
        set(
            public.clone(),
            "/expect",
            "truncation",
            json!({ "live_events": 128, "markers": 1 }),
        ),
        // A repeated text only describes a success.
        set(
            plain.clone(),
            result,
            "text_repeat",
            json!({ "text": "x", "count": 2 }),
        ),
        // The frame the SDK wrote follows the operation.
        set(
            plain.clone(),
            "/expect",
            "sdk_frame",
            json!({ "type": "list_providers", "fields": {} }),
        ),
        // Only a transport scenario can attach a core that creates the deadline file.
        set(public, "", "control", file_deadline["control"].clone()),
        set(
            file_deadline.clone(),
            "",
            "core",
            json!({ "missing": true }),
        ),
        set(
            file_deadline,
            "/control",
            "deadline_after_started",
            json!({ "seconds": 1 }),
        ),
        set(plain, "", "core", json!({ "binary": true })),
    ];
    for case in invalid {
        assert!(!validator.is_valid(&case), "accepted {case}");
    }
}

#[test]
fn the_frame_cap_cases_sit_exactly_on_the_cap() {
    const CAP: usize = 32 * 1024 * 1024;
    let cases = sdk_cases();
    for (name, expected) in [
        ("handshake/hello_at_frame_cap", CAP),
        ("handshake/hello_over_frame_cap", CAP + 1),
    ] {
        let case = sdk_case(&cases, name);
        let frame = &case["core"]["scenario"]["steps"][0]["emit"];
        // The fake writes the compact JSON and a line feed.
        assert_eq!(expanded(frame).to_string().len() + 1, expected, "{name}");
    }
}

#[test]
fn handshake_failures_prove_no_operation_frame_and_no_launch() {
    let mut checked = 0;
    for (name, case) in sdk_cases() {
        if !name.starts_with("handshake/") || case["expect"]["result"]["status"] == "succeeded" {
            continue;
        }
        checked += 1;
        assert_eq!(
            case["expect"]["provider_launched"],
            json!(false),
            "{name} must check that no provider launched"
        );
        if case["core"].get("scenario").is_some() {
            assert_eq!(
                case["expect"]["core"]["stdin"],
                json!("untouched"),
                "{name} must check that fake-core read nothing"
            );
            assert_eq!(
                case["expect"]["sdk_first_write"],
                json!("none"),
                "{name} must check that the SDK made no write attempt"
            );
            assert_eq!(
                case["expect"]["core"]["reaped_by_sdk"],
                json!(true),
                "{name} must check that the SDK killed the core"
            );
        }
    }
    assert!(checked >= 10, "found only {checked} handshake failures");
}

#[test]
fn handshake_ordering_cases_record_the_first_sdk_write() {
    let cases = sdk_cases();
    for (name, first_write) in [
        ("handshake/reply_right_after_hello", "after_hello"),
        ("handshake/hello_only_after_an_early_write", "none"),
    ] {
        let case = sdk_case(&cases, name);
        assert_eq!(case["scope"], "transport", "{name}");
        assert_eq!(case["expect"]["sdk_first_write"], first_write, "{name}");
    }
}

#[test]
fn reaped_cases_hold_the_core_at_a_barrier_the_runner_releases() {
    let mut checked = 0;
    for (name, case) in sdk_cases() {
        if case["expect"]["core"]["reaped_by_sdk"] != json!(true) {
            continue;
        }
        checked += 1;
        let steps = case["core"]["scenario"]["steps"].as_array().unwrap();
        let barrier = steps
            .iter()
            .find(|step| step.get("wait_for_file").is_some())
            .unwrap_or_else(|| panic!("{name} has no wait_for_file barrier"));
        // The runner's bound for the case is at most 10 s, below this timeout.
        assert!(
            barrier["timeout_ms"].as_u64().unwrap_or(0) >= 20_000,
            "{name}: barrier timeout too short"
        );
        let file = &barrier["wait_for_file"];
        let control = &case["control"];
        assert!(
            control["touch_after_result"] == *file
                || control["touch_on_sdk_write"]["first"] == *file,
            "{name}: nothing releases {file}"
        );
    }
    assert!(checked >= 10, "found only {checked} reaped cases");
}

#[test]
fn cancel_fakes_exit_on_the_cancel_frame_not_on_stdin_eof() {
    let cases = sdk_cases();
    for name in [
        "settle/eof_exit_after_cancel",
        "public/partial_text_then_eof_exit_after_cancel",
    ] {
        let case = sdk_case(&cases, name);
        let steps = case["core"]["scenario"]["steps"].as_array().unwrap();
        // The fake itself reads the request line and the cancel line, so it
        // ends only after the cancel frame reached its stdin.
        assert!(
            steps.iter().any(|step| step["read_stdin"]["lines"] == 2),
            "{name} does not read through the cancel line"
        );
        let reads_to_eof = steps
            .iter()
            .filter_map(|step| step.get("read_stdin"))
            .any(|read| read.get("lines").is_none() && read.get("bytes").is_none());
        assert!(!reads_to_eof, "{name} reads stdin to EOF");
        assert!(
            case["control"].get("touch_on_sdk_write").is_none(),
            "{name} releases on a runner touch"
        );
    }
}

#[test]
fn the_late_reply_and_partial_request_cases_bound_their_settlement() {
    let cases = sdk_cases();
    let late = sdk_case(&cases, "settle/late_finished_after_watchdog");
    assert_eq!(late["expect"]["settle"]["late_reply"], "refused");
    assert_eq!(late["expect"]["settle"]["once"], true);
    // The late emit comes after a release the runner creates once the result settled.
    let steps = late["core"]["scenario"]["steps"].as_array().unwrap();
    let wait = steps
        .iter()
        .position(|step| step.get("wait_for_file").is_some())
        .unwrap();
    assert!(
        steps[wait + 1..]
            .iter()
            .any(|step| step.get("emit").is_some())
    );
    let partial = sdk_case(&cases, "settle/partial_request_cancel");
    assert_eq!(partial["expect"]["settle"]["within_watchdog"], true);
    // Read a prefix, signal it, pause reading until the runner saw the SDK
    // abort stdin, then drain to EOF: the abort barrier, not a sleep.
    let control = &partial["control"];
    let steps: Vec<&Value> = partial["core"]["scenario"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|step| step.get("emit").is_none())
        .collect();
    assert_eq!(steps.len(), 4, "{steps:?}");
    assert!(
        steps[0]["read_stdin"]["bytes"].as_u64().unwrap() > 0,
        "no prefix read"
    );
    assert_eq!(
        steps[1]["touch"], control["cancel"]["after_file"],
        "readiness"
    );
    assert_eq!(
        steps[2]["wait_for_file"], control["touch_on_sdk_abort"],
        "the pause waits for the abort"
    );
    assert_eq!(*steps[3], json!({ "read_stdin": {} }), "the drain to EOF");
}

/// The bytes a `stdout_hex` step writes.
fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hex digits"))
        .collect()
}

#[test]
fn invalid_utf8_cases_fail_only_strict_decoding() {
    let registry = registry();
    let message = validator(&registry, "message.schema.json");
    let cases = sdk_cases();
    for name in ["handshake/hello_invalid_utf8", "frames/invalid_utf8_frame"] {
        let case = sdk_case(&cases, name);
        let steps = case["core"]["scenario"]["steps"].as_array().unwrap();
        let hex = steps
            .iter()
            .find_map(|step| step["stdout_hex"].as_str())
            .unwrap_or_else(|| panic!("{name} has no stdout_hex step"));
        let bytes = hex_bytes(hex);
        assert!(
            String::from_utf8(bytes.clone()).is_err(),
            "{name} is valid UTF-8"
        );
        let lossy = String::from_utf8_lossy(&bytes);
        let frame: Value = serde_json::from_str(lossy.trim_end())
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(
            message.is_valid(&frame),
            "{name}: replacement decoding gives an invalid frame, so it would not be caught"
        );
    }
}

#[test]
fn image_schema_accepts_only_the_decoded_cap_at_the_final_encoded_length() {
    let registry = registry();
    let validator = validator(&registry, "message.schema.json");
    let prefix = "A".repeat(1_398_100);
    let mut frame = json!({
        "type":"run", "run_id":"image", "provider":"claude", "cwd":"/workspace",
        "prompt":"Synthetic.", "permissions":"prompt_only", "deadline_seconds":2,
        "images":[{"data":""}],
    });
    for (ending, valid) in [("AA==", true), ("AAA=", false), ("AAAA", false), ("AQ==\n", false)] {
        frame["images"][0]["data"] = json!(format!("{prefix}{ending}"));
        assert_eq!(validator.is_valid(&frame), valid, "final quartet {ending:?}");
    }
}
