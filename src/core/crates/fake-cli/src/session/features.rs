//! What Codex does with the features a thread configuration names.

use serde_json::Value;

/// Codex's apps server, which starts when the pin of its feature is lost.
pub(super) const APPS_STARTING: &str = r#"{"method":"mcpServer/startupStatus/updated","params":{"name":"codex_apps","status":"starting"}}"#;

/// Like Codex: a `features` table in the configuration of a thread replaces
/// every feature pin of the launch.
pub(super) fn replaces_features(frame: &Value) -> bool {
    matches!(frame["method"].as_str(), Some("thread/start" | "thread/resume"))
        && frame["params"]["config"]["features"].is_object()
        && std::env::args().any(|argument| argument == "features.apps=false")
}
