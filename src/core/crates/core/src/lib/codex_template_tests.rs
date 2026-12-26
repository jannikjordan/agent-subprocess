//! Image generation with template images. They go into the thread before the
//! prompt, and Codex's raw events are only used to confirm them.

use super::*;
use crate::providers::codex_app_server::held::Route;
use crate::providers::codex_app_server::image_generation::{held_turn, launch};
use crate::rules::run_rules::TEST_ADMISSION_ROUTES;
use std::path::Path;
use crate::providers::{codex_app_server_launch, codex_image_generation_settings};

/// The raw event of an image that a tool call returned.
fn raw_result(result: Value) -> Value {
    emitted(raw(THREAD, json!({"type":"image_generation_call", "id":"i1", "status":"completed", "result":result})))
}

fn templates(data: &[&'static str]) -> Gen {
    let mut server = Gen { templates: data.to_vec(), ..Gen::default() };
    server.features["data"].as_array_mut().unwrap()
        .push(json!({"name":"unified_image_budget", "enabled":true}));
    server.config["config"]["model_auto_compact_token_limit"] = json!(1_000_000_000);
    server.config["config"]["model_post_turn_compact_threshold_percent"] = json!(0);
    server
}

#[test]
fn codex_generation_pins_image_input_only_for_templates() {
    let args = |launch: crate::providers::Launch| launch.argv().cloned().collect::<Vec<_>>();
    let plain = args(codex_app_server_launch(&codex_image_generation_settings("/private")));
    assert_eq!(args(launch("/private", false)), plain);
    let with = args(launch("/private", true));
    assert!(with.iter().any(|arg| arg == IMAGE_PIN) && !plain.iter().any(|arg| arg == IMAGE_PIN));
}

/// Without this a tool output that repeats every image would be decoded.
#[test]
fn codex_generation_leaves_raw_events_unread_only_with_templates() {
    let folder = Path::new("/synthetic");
    let raw = br#"{"method":"rawResponseItem/completed","params":{"item":{}}}"#;
    let request = br#"{"id":1,"method":"rawResponseItem/completed","params":{}}"#;
    let other = br#"{"method":"item/completed","params":{}}"#;
    let none = (&[] as &[_], &[] as &[_]);
    let with = held_turn("plus".into(), (None, None), "", "/private", folder, Some(none)).route;
    assert!(with.unread(raw) && !with.unread(request) && !with.unread(other));
    let without = held_turn("plus".into(), (None, None), "", "/private", folder, None).route;
    assert!(!without.unread(raw));
}

#[tokio::test]
async fn codex_generation_sends_the_templates_before_the_prompt_in_order() {
    for data in [&["AAAA"][..], &["AAAA", "AAAB", "AAAC"]] {
        let outcome = templates(data).run().await;
        outcome.published("templates", 1);
        assert_eq!(outcome.sent("thread/inject_items"), 1);
        assert_eq!(outcome.sent("turn/start"), 1);
    }
}

#[tokio::test]
async fn codex_generation_refuses_templates_that_codex_did_not_keep() {
    let both = ["AAAA", "AAAB"];
    let cases = [
        ("swapped", vec![part("AAAB"), part("AAAA")]),
        ("one dropped", vec![part("AAAA")]),
        ("replaced by text", vec![part("AAAA"), placeholder()]),
    ];
    for (name, parts) in cases {
        let server = Gen { recorded: Some(vec![kept(parts), respond(8, json!({}))]), ..templates(&both) };
        let outcome = server.run().await;
        outcome.failed(name, "unsupported_input", "");
        assert_eq!(outcome.sent("turn/start"), 0, "{name}");
    }

    let silent = Gen { recorded: Some(vec![respond(8, json!({})), json!({"sleep_ms":20_000})]), ..templates(&both) };
    let outcome = TEST_ACCEPTANCE_LIMIT.scope(Duration::from_secs(3), silent.run()).await;
    outcome.failed("no record", "unsupported_input", "");
    assert!(outcome.result["error"]["message"].as_str().unwrap().contains("did not confirm the images"));
    assert_eq!(outcome.sent("turn/start"), 0);
}

#[tokio::test]
async fn codex_generation_refuses_bad_templates_and_failed_checks_before_sending_them() {
    let outcome = templates(&["AAAA"])
        .run_with(|request, _| request, |_| vec![json!({"read_stdin":{}}), json!({"exit":3})], |_, _| ready(()))
        .await;
    outcome.failed("invalid template", "invalid_request", "");
    // Only the media check ran, no Codex process.
    assert!(outcome.observations.iter().all(|row| row["kind"] == "run"));

    let mut server = templates(&["AAAA"]);
    server.features["data"][0]["enabled"] = json!("false");
    let outcome = server.run().await;
    outcome.refused("feature check", "tools_not_isolated");
    assert_eq!(outcome.sent("thread/inject_items"), 0);
}

#[tokio::test]
async fn codex_generation_takes_templates_only_in_a_fresh_plain_run() {
    let closed: [(&str, fn(&mut RunFrame)); 3] = [
        ("persistent", |request| request.persistent = true),
        ("answer deltas", |request| request.answer_deltas = true),
        ("turn limit", |request| request.max_turns = Some(3)),
    ];
    for (name, edit) in closed {
        let outcome = templates(&["AAAA"])
            .run_with(|mut request, _| { edit(&mut request); request }, |_| Vec::new(), |_, _| ready(()))
            .await;
        outcome.failed(name, "unsupported_input", "");
        assert!(outcome.observations.is_empty(), "{name}");
    }
}

#[tokio::test]
async fn codex_generation_reads_the_template_pins_back() {
    type Edit = fn(&mut Gen);
    let edits: [(&str, Edit); 3] = [
        ("image budget", |g| g.features["data"].as_array_mut().unwrap().last_mut().unwrap()["enabled"] = json!(false)),
        ("compaction limit", |g| g.config["config"]["model_auto_compact_token_limit"] = json!(1000)),
        ("compaction after the turn",
            |g| g.config["config"]["model_post_turn_compact_threshold_percent"] = json!(80)),
    ];
    for (name, edit) in edits {
        let mut server = templates(&["AAAA"]);
        edit(&mut server);
        let outcome = server.run().await;
        outcome.refused(name, "tools_not_isolated");
        assert_eq!(outcome.sent("thread/inject_items"), 0, "{name}");
    }
}

#[tokio::test]
async fn codex_generation_takes_the_floor_of_the_combination() {
    let row = |feature, minimum| (feature, "codex", crate::system::platform::current().unwrap().name(),
        "prompt_only", "ephemeral", "", Some(minimum));
    let rows = vec![row("image_input", [0, 180, 0]), row("image_generation_with_images", [9, 0, 0])];
    let outcome = TEST_ADMISSION_ROUTES.scope(rows, templates(&["AAAA"]).run()).await;
    outcome.failed("older than the combination", "unsupported_input", "");
    assert_eq!(outcome.sent("turn/start"), 0);
}

#[tokio::test]
async fn codex_generation_skips_raw_events_and_takes_no_image_from_them() {
    let repeated = json!({"$repeat":"a", "count":13 * 1024 * 1024});
    let large = raw_result(json!([repeated, repeated, repeated, repeated]));
    let server = Gen { turn: turn(vec![large, image("i1", json!({}))]), ..templates(&["AAAA"]) };
    server.run().await.published("raw record above the item limit", 1);

    let only_raw = Gen { turn: turn(vec![raw_result(json!(DATA))]), ..templates(&["AAAA"]) };
    only_raw.run().await.failed("no typed item", "image_generation_failed", "no_image");
}
