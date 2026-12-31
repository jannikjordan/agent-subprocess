//! The switches of "local calls only" for Claude Code, in one place: the flag
//! settings, the `env` they carry and the process environment. The proof before
//! the prompt asks for the same values.

use super::Launch;
use crate::system::policy::LocalOnly;
use serde_json::{Map, Value, json};
use std::ffi::OsString;

const FLAG: &str = "--settings";

/// Set in the process environment and again in the flag `env`, which wins over
/// a settings `env`.
const LOCAL_ONLY_ENV: [(&str, &str); 2] =
    [("CLAUDE_CODE_DISABLE_AGENT_VIEW", "1"), ("CLAUDE_CODE_DISABLE_CRON", "1")];

/// Every setting the mode adds, with the value Claude must report back.
pub(crate) fn local_only_switches() -> Map<String, Value> {
    let env: Map<String, Value> = LOCAL_ONLY_ENV
        .iter()
        .map(|&(name, value)| (name.to_owned(), json!(value)))
        .collect();
    [
        ("disableRemoteControl", json!(true)),
        ("disableAgentView", json!(true)),
        ("disableAllHooks", json!(true)),
        ("disableClaudeAiConnectors", json!(true)),
        ("disableDeepLinkRegistration", json!("disable")),
        ("env", Value::Object(env)),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect()
}

/// The flag settings of `launch` with the switches added, or the switches
/// alone for a launch without settings, such as the account status.
pub(crate) fn restrict_launch(launch: &mut Launch, local_only: LocalOnly) {
    if local_only == LocalOnly::Off {
        return;
    }
    let position = launch.args.iter().position(|arg| arg == FLAG);
    let mut settings = position
        .and_then(|at| serde_json::from_str::<Map<String, Value>>(&launch.args[at + 1]).ok())
        .unwrap_or_default();
    settings.extend(local_only_switches());
    let value = Value::Object(settings).to_string();
    match position {
        Some(at) => launch.args[at + 1] = value,
        None => launch.globals.extend([FLAG.to_owned(), value]),
    }
}

/// Sign-in, sign-out and account status also read no ordinary settings source.
pub(crate) fn close_sources(launch: &mut Launch, local_only: LocalOnly) {
    if local_only == LocalOnly::Off {
        return;
    }
    for flag in ["--restricted", "--setting-sources="] {
        if !launch.globals.iter().chain(&launch.args).any(|arg| arg == flag) {
            launch.globals.push(flag.to_owned());
        }
    }
}

/// The options of an account command that is not built as a `Launch`.
pub(crate) fn local_only_account_arguments(local_only: LocalOnly) -> Vec<String> {
    let mut launch = Launch::new(&[], Vec::new());
    restrict_launch(&mut launch, local_only);
    close_sources(&mut launch, local_only);
    launch.globals
}

/// The settings option of a command that is not built as a `Launch`.
pub(crate) fn local_only_arguments(local_only: LocalOnly) -> Vec<String> {
    let mut launch = Launch::new(&[], Vec::new());
    restrict_launch(&mut launch, local_only);
    launch.globals
}

/// The environment of a Claude process: unchanged without the mode.
pub(crate) fn restrict_environment(env: &mut Vec<(OsString, OsString)>, local_only: LocalOnly) {
    if local_only == LocalOnly::Off {
        return;
    }
    env.retain(|(name, _)| {
        !LOCAL_ONLY_ENV.iter().any(|(ours, _)| name.eq_ignore_ascii_case(ours))
    });
    env.extend(LOCAL_ONLY_ENV.map(|(name, value)| (name.into(), value.into())));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{Permission, Session, claude_launch, claude_status_launch};
    use crate::system::policy::Source;

    const ON: LocalOnly = LocalOnly::On(Source::Client);

    fn settings(args: &[String]) -> Value {
        let at = args.iter().position(|arg| arg == FLAG).unwrap();
        serde_json::from_str(&args[at + 1]).unwrap()
    }

    #[test]
    fn a_run_keeps_its_own_settings_and_gets_every_switch() {
        let mut launch = claude_launch(Permission::PromptOnly, None, None, "text", Session::Ephemeral);
        restrict_launch(&mut launch, ON);
        let settings = settings(&launch.args);
        assert_eq!(settings["fastMode"], false);
        for (name, value) in local_only_switches() {
            assert_eq!(settings[&name], value, "{name}");
        }
        assert_eq!(launch.args.iter().filter(|arg| *arg == FLAG).count(), 1);
    }

    #[test]
    fn a_launch_without_settings_gets_them_before_its_subcommand() {
        let mut launch = claude_status_launch();
        restrict_launch(&mut launch, ON);
        assert_eq!(settings(&launch.globals)["disableRemoteControl"], true);
        assert_eq!(local_only_arguments(ON)[0], FLAG);
    }

    #[test]
    fn without_the_mode_nothing_changes() {
        let mut launch = claude_status_launch();
        restrict_launch(&mut launch, LocalOnly::Off);
        assert_eq!(launch.globals, claude_status_launch().globals);
        assert!(local_only_arguments(LocalOnly::Off).is_empty());
        let mut env = vec![("CLAUDE_CODE_DISABLE_CRON".into(), "0".into())];
        restrict_environment(&mut env, LocalOnly::Off);
        assert_eq!(env.len(), 1);
    }

    #[test]
    fn the_environment_replaces_a_looser_value() {
        let mut env = vec![("claude_code_disable_cron".into(), "0".into())];
        restrict_environment(&mut env, ON);
        let env: Vec<_> = env.iter().map(|(name, value)| (name.to_str(), value.to_str())).collect();
        assert_eq!(env, LOCAL_ONLY_ENV.map(|(name, value)| (Some(name), Some(value))));
    }
}
