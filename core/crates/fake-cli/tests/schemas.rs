//! Validate the protocol schemas, every conformance case and the sample
//! frames in docs/protocol.md.

mod common;

use common::{errors, files, read_json, registry, repository, schemas, validator};
use serde_json::{Value, json};
use std::fs;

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
    ] {
        assert!(
            types.iter().any(|seen| seen == kind),
            "docs/protocol.md has no {kind} sample"
        );
    }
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
    ];
    for frame in valid {
        let problems = errors(&validator, &frame);
        assert!(problems.is_empty(), "{frame}\n{}", problems.join("\n"));
    }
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
