//! What `local_only_status` says about each function a CLI could use to reach
//! beyond this computer.

use serde_json::{Value, json};

const SWITCH: &str = "closed_by_switch";
const NO_CALL: &str = "closed_no_call";
const UNCHECKED: &str = "not_checked";

const SET: &str = "a switch turns it off; checked at every run before the prompt";
const HOST_OR_NEVER: &str =
    "closed by a switch the host sets, else because no call can start it; checked at every run";
const NEVER: &str = "no call of this library starts it";

const FUNCTIONS: &[(&str, &str, &str)] = &[
    ("remote_control", SWITCH, SET),
    ("agent_view", SWITCH, SET),
    ("hooks", SWITCH, SET),
    ("connectors", SWITCH, SET),
    ("deep_links", SWITCH, SET),
    ("cron", SWITCH, SET),
    (
        "codex_environment",
        SWITCH,
        "Codex gets no place to run a command or change a file; checked at every run",
    ),
    ("codex_code_tool", SWITCH, "the code tool of Codex runs nothing; checked at every run"),
    ("channels", NO_CALL, HOST_OR_NEVER),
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
        "program_ownership",
        UNCHECKED,
        "the host must own the core, the provider programs, their folders and the start environment",
    ),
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

const OFF: &str = "local calls only is not on, so nothing is claimed as closed";

/// One row per function, in a fixed order. Only with the mode on is a function
/// named as closed.
pub(crate) fn rows(on: bool) -> Vec<Value> {
    FUNCTIONS
        .iter()
        .map(|&(name, state, reason)| {
            let (state, reason) = if on { (state, reason) } else { (UNCHECKED, OFF) };
            json!({"name": name, "state": state, "reason": reason})
        })
        .collect()
}
