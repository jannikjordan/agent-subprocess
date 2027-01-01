//! The restricted Claude Code command lines.

use super::{CLAUDE_READ_TOOLS, Launch};
use crate::providers::{Permission, Session};

/// Blocks the CLI's own commands, `/compact` among them.
const NO_COMMANDS: &str = "--disable-slash-commands";

/// Build the Claude Code launch that reads account status.
pub fn claude_status_launch() -> Launch {
    Launch {
        globals: ["--safe-mode", "--restricted"].map(str::to_owned).into(),
        ..Launch::new(&["auth", "status"], vec!["--json".to_owned()])
    }
}

/// Build a restricted local Claude process for a prompt or control messages.
pub fn claude_launch(
    permissions: Permission,
    model: Option<&str>,
    effort: Option<&str>,
    input_format: &str,
    session: Session,
) -> Launch {
    let mut args: Vec<String> = [
        "--print",
        "--input-format",
        input_format,
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--no-session-persistence",
        "--safe-mode",
        "--restricted",
        "--no-chrome",
        NO_COMMANDS,
        "--strict-mcp-config",
        "--mcp-config",
        r#"{"mcpServers":{}}"#,
        "--settings",
        r#"{"disableAllHooks":true,"disableClaudeAiConnectors":true,"fastMode":false}"#,
        "--permission-prompts",
        "none",
        "--permission-mode",
        "dontAsk",
    ]
    .iter()
    .filter(|&&arg| arg != "--no-session-persistence" || session == Session::Ephemeral)
    .map(|arg| (*arg).to_owned())
    .collect();
    if session != Session::Ephemeral {
        // With the default `on`, every resume reuses the first turn's system
        // prompt, so the instructions this launch sends would be ignored.
        args.extend(["--system-prompt-snapshot", "off"].map(str::to_owned));
    }
    if let Session::Resume(id) = session {
        args.extend(["--resume".to_owned(), id.to_owned()]);
    }
    if permissions == Permission::WorkspaceRead {
        let tools = CLAUDE_READ_TOOLS.join(",");
        args.extend([
            "--tools".to_owned(),
            tools.clone(),
            "--allowedTools".to_owned(),
            tools,
        ]);
    } else {
        args.extend(["--tools".to_owned(), String::new()]);
    }
    if let Some(model) = model.filter(|model| !model.is_empty()) {
        args.extend(["--model".to_owned(), model.to_owned()]);
    }
    if let Some(effort) = effort.filter(|effort| !effort.is_empty()) {
        args.extend(["--effort".to_owned(), effort.to_owned()]);
    }
    Launch::new(&[], args)
}

/// Let this one launch take `/compact`. The proof before the command then has
/// to show that the CLI offers nothing but its own commands.
pub(crate) fn allow_compact_command(launch: &mut Launch) {
    launch.args.retain(|arg| arg != NO_COMMANDS);
}
