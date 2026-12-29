//! The visible command line of a session and what it requires.

use super::*;
use crate::rules::sub_agents::SubAgents;

const AUTO_REVIEW: &str = "auto_review";

const FULL_ACCESS: &str = "full_access";

pub(super) const OPT_IN_MODES: &[&str] = &[AUTO_REVIEW, FULL_ACCESS];

fn native_mode(mode: &str) -> &str {
    match mode {
        "ask" => "manual",
        "accept_edits" => "acceptEdits",
        "plan" => "plan",
        AUTO_REVIEW => "auto",
        FULL_ACCESS => "bypassPermissions",
        _ => unreachable!("session validates approval modes"),
    }
}

pub(super) fn check_mode(requested: &str, effective: &Value) -> Result<()> {
    if effective == native_mode(requested) || (requested == "ask" && effective == "default") {
        return Ok(());
    }
    Err(Failure::unsupported("Claude reported a different permission mode.")
    .into())
}

/// The recorded Claude support decision used before probing or opening a session.
pub(crate) fn supported(provider: Provider) -> bool {
    provider == Provider::Claude
        && crate::rules::evidence::supports(provider, crate::rules::evidence::INTERACTIVE)
}

/// The options and environment the `sub_agents` setting adds. The CLI's own
/// limits hold back what it can; its workflows escape them, so they are off.
pub(super) fn sub_agent_launch(sub_agents: SubAgents) -> (Vec<&'static str>, Vec<(&'static str, u64)>) {
    match sub_agents {
        SubAgents::Native => (Vec::new(), Vec::new()),
        SubAgents::Off => (vec!["--disallowedTools", "Agent,Workflow"], Vec::new()),
        SubAgents::On(limits) => (
            vec!["--forward-subagent-text", "--disallowedTools", "Workflow"],
            vec![
                ("CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS", limits.max_active),
                ("CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH", limits.max_depth),
            ],
        ),
    }
}

/// Visible options for open and reopen, shared by inventory and launch.
pub(crate) fn requirements() -> Launch {
    requirements_for(false, false)
}

/// Name the window the app set; the same flag at start, resume and reopen.
pub(crate) fn add_window(launch: &mut Launch, window: Option<u64>) {
    if let Some(tokens) = window {
        launch.args.extend(["--autocompact".to_owned(), tokens.to_string()]);
    }
}

/// Derive capability requirements from the same builder as the real launch.
pub(crate) fn requirements_for(ephemeral: bool, title: bool) -> Launch {
    let selection = ModelSelection {
        model: Some(String::new()),
        effort: Some(String::new()),
    };
    launch("ask", &selection, Some(""), title.then_some(""), ephemeral)
}

/// Required flags for one configured turn, without unrelated chat controls.
pub(crate) fn configured_requirements() -> Launch {
    configured_overlay(launch(
        "ask",
        &ModelSelection {
            model: Some(String::new()),
            effort: Some(String::new()),
        },
        None,
        None,
        true,
    ))
}

/// Keep configured-run lifecycle and main-model selection independent of preferences.
pub(super) fn configured_overlay(mut launch: Launch) -> Launch {
    launch.args.extend([
        "--settings".to_owned(),
        serde_json::json!({
            "env":{"CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS":"0"},
            "switchModelsOnFlag":false
        })
        .to_string(),
    ]);
    launch
}

pub(super) fn launch(
    mode: &str,
    selection: &ModelSelection,
    resume: Option<&str>,
    title: Option<&str>,
    ephemeral: bool,
) -> Launch {
    let mut args = [
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--permission-prompts",
        "host",
        "--permission-mode",
        native_mode(mode),
    ]
    .map(str::to_owned)
    .to_vec();
    if ephemeral {
        args.push("--no-session-persistence".into());
    }
    for (flag, value) in [
        ("--model", selection.model.as_deref()),
        ("--effort", selection.effort.as_deref()),
        ("--resume", resume),
        ("--name", title),
    ] {
        if let Some(value) = value {
            args.extend([flag.to_owned(), value.to_owned()]);
        }
    }
    Launch::new(&[], args)
}
