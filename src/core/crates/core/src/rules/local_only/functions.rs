//! What `local_only_status` says about each function a CLI could use to reach
//! beyond this computer.

use serde_json::{Value, json};

const SWITCH: &str = "closed_by_switch";
const NO_CALL: &str = "closed_no_call";
const UNCHECKED: &str = "not_checked";

const SET: &str = "a switch turns it off and is checked before the prompt";
const NEVER: &str = "no call of this library starts it";

const FUNCTIONS: &[(&str, &str, &str)] = &[
    ("remote_control", SWITCH, SET),
    ("agent_view", SWITCH, SET),
    ("hooks", SWITCH, SET),
    ("connectors", SWITCH, SET),
    ("deep_links", SWITCH, SET),
    ("cron", SWITCH, SET),
    ("channels", NO_CALL, NEVER),
    ("cloud_sessions", NO_CALL, NEVER),
    ("teleport", NO_CALL, NEVER),
    ("routines", NO_CALL, NEVER),
    ("runner", NO_CALL, NEVER),
    ("gateway", NO_CALL, NEVER),
    ("remote_control_server", NO_CALL, NEVER),
    ("exec_server", NO_CALL, NEVER),
    ("app_server_daemon", NO_CALL, NEVER),
    ("daemon_updates", NO_CALL, "only the daemon, which is never started, updates itself"),
    (
        "other_processes",
        UNCHECKED,
        "a daemon or remote control that you or another program started as the same user is neither stopped nor searched",
    ),
    (
        "detached_helpers",
        UNCHECKED,
        "on macOS a helper that detaches completely cannot be proven ended",
    ),
];

/// One row per function, in a fixed order.
pub(crate) fn rows() -> Vec<Value> {
    FUNCTIONS
        .iter()
        .map(|(name, state, reason)| json!({"name": name, "state": state, "reason": reason}))
        .collect()
}
