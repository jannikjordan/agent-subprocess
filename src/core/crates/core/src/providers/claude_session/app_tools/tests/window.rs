//! The context window and `compact()` in an app-only session.

use super::session::{chat_with, outcomes, playing, prompt, send, session_result};
use super::*;

const FLAG: &str = "--autocompact";

/// The window of each Claude launch that named one.
fn windows(fake: &Fake) -> Vec<String> {
    let log = fs::read_to_string(fake.directory.join("observations.jsonl")).unwrap();
    log.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|row| {
            let argv = row["argv"].as_array()?;
            let flag = argv.iter().position(|arg| arg == FLAG)?;
            (argv.last()? != "--help").then(|| argv[flag + 1].as_str().map(str::to_owned))?
        })
        .collect()
}

#[tokio::test]
async fn app_tools_session_names_the_window_only_when_set_and_refuses_compact() {
    for window in [None, Some(150_000)] {
        let fake = playing(|fake| vec![prompt("first"), init(fake, &[]), session_result()]);
        let settings = window.map_or_else(|| json!({}), |tokens| json!({"context_window":tokens}));
        let compact = json!({"type":"compact", "expect_error":"unsupported_operation"});
        let steps = [
            ("session", compact),
            // No event follows the refusal; the launch is long done.
            ("file:observations.jsonl", send("first")),
            ("turn_finished", json!({"type":"close"})),
        ];
        let (finished, events) = chat_with(&fake, settings, &steps).await;
        assert_eq!(finished["session"]["status"], "closed", "{finished} {events:?}");
        assert_eq!(outcomes(&events), ["completed"], "{events:?}");
        let refused = events.iter().find(|event| event["kind"] == "command_result").unwrap();
        assert_eq!(refused["data"]["error"]["message"], crate::providers::compaction::APP_ONLY);
        let named: Vec<String> = window.iter().map(u64::to_string).collect();
        assert_eq!(windows(&fake), named);
    }
}

#[tokio::test]
async fn app_tools_session_refuses_a_window_its_cli_has_no_flag_for() {
    let fake = playing(|_| Vec::new());
    update(&fake, |scenario| scenario["help"] = json!({"omit": [FLAG]}));
    let (finished, events) = chat_with(&fake, json!({"context_window":150_000}), &[]).await;
    assert_eq!(finished["session"]["error"]["code"], "unsupported_setting", "{finished} {events:?}");
    assert!(windows(&fake).is_empty());
}
