//! The app_tools profile. The predicates of a server live with the profile
//! (`providers/claude_session/app_tools`); here is their order.

use super::setting::{AppTools, Setting};
use super::{Checked, Selection, invalid, turn_range};
use crate::base::failure::Failure;
use crate::providers::claude_session::app_tools::config::{
    ServerConfig, launch_bytes, native_names_ok, server_name,
};
use crate::providers::claude_session::app_tools::{MAX_LAUNCH_BYTES, MAX_SYSTEM_PROMPT_BYTES};
use crate::rules::run_rules::table;
use crate::rules::turn_limit;
use std::collections::HashSet;

/// Whether the run uses the profile, refusing its settings where they are
/// wrong and where another profile names them.
pub(super) fn check(run: &Selection) -> Checked<bool> {
    let named = |name| !run.get(name).is_null();
    if !run.get("permissions").eq_text("app_tools") {
        if named("app_tools") {
            return Err(Failure::unsupported(table::CHECK_APP_TOOLS_OUTSIDE));
        }
        if named("system_prompt") {
            return Err(Failure::unsupported(table::CHECK_SYSTEM_PROMPT_OUTSIDE));
        }
        return Ok(false);
    }
    if named("max_turns") {
        turn_range(run.get("max_turns"))?;
        return Err(turn_limit::app_tools_conflict());
    }
    if !run.get("provider").eq_text("claude") {
        return Err(Failure::unsupported(table::CHECK_APP_TOOLS_PROVIDER));
    }
    let outside = [
        "resume_session_id",
        "artifact_dir",
        "approval_policy",
        "approval_timeout_seconds",
        "output_schema",
        "reports",
    ]
    .into_iter()
    .any(named);
    if outside
        || !run.get("session").eq_text("ephemeral")
        || *run.get("native_tools") != Setting::Tuple(Vec::new())
        || *run.get("workspace_trusted") != Setting::Bool(false)
        || *run.get("answer_deltas") != Setting::Bool(false)
    {
        return Err(Failure::unsupported(table::CHECK_APP_TOOLS_SHAPE));
    }
    servers(run.get("app_tools"))?;
    system_prompt(run.get("system_prompt"))?;
    Ok(true)
}

fn bad_config() -> Failure {
    invalid(table::CHECK_APP_CONFIG)
}

/// An absolute command and distinct tool names, as `str` and tuples only.
fn server(config: &AppTools) -> Checked<ServerConfig> {
    // Only the lengths of a long text matter past the launch limit.
    let exact = |setting: &Setting| match setting {
        Setting::Long(_) => Ok("x".repeat(MAX_LAUNCH_BYTES + 1)),
        other => other.exact().map(str::to_owned).ok_or_else(bad_config),
    };
    let tuple = |setting: &Setting| match setting {
        Setting::Tuple(items) => items.iter().map(exact).collect::<Checked<Vec<_>>>(),
        _ => Err(bad_config()),
    };
    let command = match &config.command {
        Setting::Path(path) => path.clone(),
        other => exact(other)?,
    };
    Ok(ServerConfig {
        command,
        args: tuple(&config.args)?,
        allowed_tools: tuple(&config.allowed_tools)?,
        native_tools: Vec::new(),
    })
}

fn checked_server(config: &AppTools, name: Option<&String>) -> Checked<usize> {
    let server = server(config)?;
    let bytes = launch_bytes(name, &server);
    // One server stays within the limit without its name.
    if !server.valid() || launch_bytes(None, &server) > MAX_LAUNCH_BYTES {
        return Err(bad_config());
    }
    native_tools(&config.native_tools)?;
    Ok(bytes)
}

fn native_tools(value: &Setting) -> Checked {
    let names: Option<Vec<String>> = match value {
        Setting::Tuple(items) => items.iter().map(|item| item.exact().map(str::to_owned)).collect(),
        _ => None,
    };
    match names {
        Some(names) if native_names_ok(&names) => Ok(()),
        _ => Err(Failure::unsupported(table::CHECK_APP_NATIVE_TOOLS)),
    }
}

fn servers(value: &Setting) -> Checked {
    let wrapper = match value {
        Setting::Servers(wrapper) => wrapper,
        Setting::App(config) => return checked_server(config, None).map(drop),
        _ => return Err(bad_config()),
    };
    let bad_servers = || invalid(table::CHECK_APP_SERVERS);
    let pairs = match &wrapper.servers {
        Setting::Pairs(pairs) if (1..=8).contains(&pairs.len()) => pairs,
        _ => return Err(bad_servers()),
    };
    let mut names = HashSet::new();
    let mut total = 0;
    for (name, config) in pairs {
        let name = name.exact().map(str::to_owned);
        match (name, config) {
            (Some(name), Setting::App(config))
                if server_name(&name) && !config.native_tools.truthy() && names.insert(name.clone()) =>
            {
                total += checked_server(config, Some(&name))?;
            }
            _ => return Err(bad_servers()),
        }
    }
    if total > MAX_LAUNCH_BYTES {
        return Err(bad_servers());
    }
    native_tools(&wrapper.native_tools)
}

/// The app's replacement for Claude's default prompt, never repeated.
fn system_prompt(value: &Setting) -> Checked {
    let valid = value.is_null()
        || value.exact().is_some_and(|text| {
            !text.chars().all(crate::run::operation::is_python_space)
                && !text.contains('\0')
                && text.len() <= MAX_SYSTEM_PROMPT_BYTES
        });
    if valid { Ok(()) } else { Err(invalid(table::CHECK_SYSTEM_PROMPT)) }
}
