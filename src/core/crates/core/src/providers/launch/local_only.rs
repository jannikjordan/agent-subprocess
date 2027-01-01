//! The switches of "local calls only", in one place: Claude Code's flag
//! settings and their `env`, Codex's pins, and the process environment. The
//! proof before the prompt asks for the same values.

use super::Launch;
use super::codex::{CODEX_SUBAGENTS_DISABLED, codex_config_settings, codex_private_settings, config_args};
use crate::providers::Provider;
use crate::system::policy::LocalOnly;
use serde_json::{Map, Value, json};
use std::ffi::OsString;

const FLAG: &str = "--settings";

/// Set in the process environment and again in the flag `env`, which wins over
/// a settings `env`.
const LOCAL_ONLY_ENV: [(&str, &str); 2] =
    [("CLAUDE_CODE_DISABLE_AGENT_VIEW", "1"), ("CLAUDE_CODE_DISABLE_CRON", "1")];

/// Codex without a local environment: no thread, resumed ones included, gets a
/// place to run a command or touch a file.
pub(crate) const CODEX_NO_ENVIRONMENT: (&str, &str) = ("CODEX_EXEC_SERVER_URL", "none");

/// Every Codex feature the mode pins off, and whether Codex has to report it.
/// Required is each one that starts a process, loads code or connects
/// elsewhere. The rest only shape the prompt or the display.
const CODEX_LOCAL_ONLY_FEATURES: [(&str, bool); 35] = [
    ("apps", true),
    ("browser_use", true),
    ("browser_use_external", true),
    ("browser_use_full_cdp_access", true),
    ("code_mode", true),
    ("code_mode_host", true),
    ("computer_use", true),
    ("daemon_auto_start", true),
    ("executor_capability_discovery_v2", true),
    ("external_agent_memory_import", true),
    ("hooks", true),
    ("image_generation", true),
    ("in_app_browser", true),
    ("in_app_local_automation", true),
    ("in_app_updates", true),
    ("memories", true),
    ("multi_agent", true),
    ("multi_agent_v2", true),
    ("plugin_sharing", true),
    ("plugins", true),
    ("remote_control", true),
    ("remote_plugin", true),
    ("shell_snapshot", true),
    ("shell_tool", true),
    ("skill_mcp_dependency_install", true),
    ("statsig_gates", true),
    ("view_image", true),
    ("workspace_dependencies", true),
    ("auth_elicitation", false),
    ("bedrock_setup_wizard", false),
    ("gateway_setup_wizard", false),
    ("gcp_setup_wizard", false),
    ("guardian_approval", false),
    ("sleep_tool", false),
    ("tool_suggest", false),
];
/// Settings beside the features that the thread has to echo.
const CODEX_LOCAL_ONLY_CONFIG: [&str; 3] =
    ["skills.include_instructions=false", "cloud.skills.enabled=false", "notify=[]"];

/// The features Codex has to report as off.
pub(crate) fn codex_required_features() -> impl Iterator<Item = &'static str> {
    CODEX_LOCAL_ONLY_FEATURES.iter().filter(|(_, required)| *required).map(|(name, _)| *name)
}

/// The other pins, for the configuration of a thread, where Codex ignores a
/// name it does not know. On the command line it would not start. Each has its
/// own dotted key: a `features` table would replace the pins of the launch.
pub(crate) fn codex_thread_features() -> impl Iterator<Item = String> {
    let off = CODEX_LOCAL_ONLY_FEATURES.iter().filter(|(_, required)| !required);
    off.map(|(name, _)| format!("features.{name}"))
}

/// The switch of the mode that the CLI, as its last words say, does not know.
pub(crate) fn unknown_required_switch(stderr: &str) -> Option<&str> {
    stderr.split_once("unknown configuration field `features.")
        .and_then(|(_, rest)| rest.split_once('`'))
        .map(|(name, _)| name)
        .filter(|name| codex_required_features().any(|known| known == *name))
}

/// The pin among `settings` that the CLI, as its last words say, does not know.
pub(crate) fn unknown_launch_pin<'a>(stderr: &str, settings: &'a [String]) -> Option<&'a str> {
    let (_, rest) = stderr.split_once("unknown configuration field `")?;
    let (unknown, _) = rest.split_once('`')?;
    settings.iter()
        .filter_map(|setting| setting.split_once('=').map(|(key, _)| key))
        .find(|key| *key == unknown)
}

/// The settings every Codex launch of the mode has on its command line.
fn codex_mode_settings() -> impl Iterator<Item = String> {
    // Its feature pin is one of the table's.
    CODEX_SUBAGENTS_DISABLED.into_iter()
        .filter(|setting| !setting.starts_with("features."))
        .chain(CODEX_LOCAL_ONLY_CONFIG)
        .map(str::to_owned)
        .chain(codex_required_features().map(|name| format!("features.{name}=false")))
}

/// The settings of a Codex text thread of the mode, in the private folder `cwd`.
pub(crate) fn codex_local_only_settings(cwd: &str) -> Vec<String> {
    let mut settings: Vec<String> = codex_config_settings(cwd, &codex_private_settings(cwd)).collect();
    for setting in codex_mode_settings() {
        if !settings.contains(&setting) {
            settings.push(setting);
        }
    }
    settings
}

/// An account or sign-in launch of Codex with the settings of the mode.
pub(crate) fn restrict_codex_launch(launch: &mut Launch, local_only: LocalOnly) {
    if local_only == LocalOnly::Off {
        return;
    }
    let missing: Vec<_> = codex_mode_settings().filter(|setting| !launch.args.contains(setting)).collect();
    launch.args.extend(config_args(missing));
}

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

/// The options of the CLI's own update in "local calls only". It reads no
/// settings source, so `kept` carries what it still has to follow.
pub(crate) fn local_only_update_arguments(
    local_only: LocalOnly,
    kept: Map<String, Value>,
) -> Vec<String> {
    if local_only == LocalOnly::Off {
        return Vec::new();
    }
    let mut launch = Launch::new(&[], vec![FLAG.to_owned(), Value::Object(kept).to_string()]);
    restrict_launch(&mut launch, local_only);
    close_sources(&mut launch, local_only);
    launch.globals.append(&mut launch.args);
    launch.globals
}

/// The options of an account command, a sign-in or a version or help probe that
/// is not built as a `Launch`.
pub(crate) fn local_only_account_arguments(local_only: LocalOnly) -> Vec<String> {
    let mut launch = Launch::new(&[], Vec::new());
    restrict_launch(&mut launch, local_only);
    close_sources(&mut launch, local_only);
    launch.globals
}

/// The option of the mode that a probe of Claude Code, as its last words say,
/// does not know. Only Claude Code is started with these.
pub(crate) fn unknown_probe_option(provider: Provider, stderr: &str) -> Option<&'static str> {
    ["--restricted", "--setting-sources"]
        .into_iter()
        .filter(|_| provider == Provider::Claude)
        // The whole name, with or without the `=` of an empty value.
        .find(|option| {
            ["'", "='"].iter().any(|end| stderr.contains(&format!("unknown option '{option}{end}")))
        })
}

/// Codex without a local environment.
pub(crate) fn close_codex_environment(env: &mut Vec<(OsString, OsString)>) {
    replace(env, &[CODEX_NO_ENVIRONMENT]);
}

fn replace(env: &mut Vec<(OsString, OsString)>, ours: &[(&str, &str)]) {
    env.retain(|(name, _)| !ours.iter().any(|(ours, _)| name.eq_ignore_ascii_case(ours)));
    env.extend(ours.iter().map(|(name, value)| ((*name).into(), (*value).into())));
}

/// The environment of a provider process: unchanged without the mode.
pub(crate) fn restrict_environment(
    env: &mut Vec<(OsString, OsString)>,
    provider: Provider,
    local_only: LocalOnly,
) {
    if local_only == LocalOnly::Off {
        return;
    }
    match provider {
        Provider::Claude => replace(env, &LOCAL_ONLY_ENV),
        Provider::Codex => close_codex_environment(env),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{
        Permission, Session, claude_launch, claude_status_launch, codex_account_launch,
        codex_app_server_launch, codex_auth_launch,
    };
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
        assert_eq!(local_only_account_arguments(ON)[0], FLAG);
    }

    #[test]
    fn only_claude_code_reports_a_missing_option_by_its_whole_name() {
        let claude = |words: &str| unknown_probe_option(Provider::Claude, words);
        for name in ["--restricted", "--setting-sources", "--setting-sources="] {
            assert!(claude(&format!("error: unknown option '{name}'")).is_some(), "{name}");
        }
        assert_eq!(claude("error: unknown option '--restricted-mode'"), None);
        assert_eq!(unknown_probe_option(Provider::Codex, "unknown option '--restricted'"), None);
    }

    #[test]
    fn without_the_mode_nothing_changes() {
        let mut launch = claude_status_launch();
        restrict_launch(&mut launch, LocalOnly::Off);
        assert_eq!(launch.globals, claude_status_launch().globals);
        assert!(local_only_account_arguments(LocalOnly::Off).is_empty());
        let mut env = vec![("CLAUDE_CODE_DISABLE_CRON".into(), "0".into())];
        restrict_environment(&mut env, Provider::Claude, LocalOnly::Off);
        assert_eq!(env.len(), 1);
    }

    #[test]
    fn the_environment_replaces_a_looser_value() {
        let mut env = vec![("claude_code_disable_cron".into(), "0".into())];
        restrict_environment(&mut env, Provider::Claude, ON);
        let env: Vec<_> = env.iter().map(|(name, value)| (name.to_str(), value.to_str())).collect();
        assert_eq!(env, LOCAL_ONLY_ENV.map(|(name, value)| (Some(name), Some(value))));
    }

    /// Every argument list the mode can build for Codex: an App Server over
    /// stdio with settings, each of the mode's exactly once.
    #[test]
    fn every_codex_launch_of_the_mode_is_a_pinned_app_server() {
        let mut account = codex_account_launch("/private");
        restrict_codex_launch(&mut account, ON);
        let mut sign_in = codex_auth_launch("/private");
        restrict_codex_launch(&mut sign_in, ON);
        let run = codex_app_server_launch(&codex_local_only_settings("/private"));
        for launch in [account, sign_in, run] {
            let argv: Vec<&str> = launch.argv().map(String::as_str).collect();
            assert_eq!(argv[..3], ["app-server", "--listen", "stdio://"], "{argv:?}");
            let pairs = argv[3..].chunks(2);
            for pair in pairs.clone() {
                assert!(pair.len() == 2 && pair[0] == "--config" && pair[1].contains('='), "{argv:?}");
            }
            for setting in codex_mode_settings() {
                assert_eq!(pairs.clone().filter(|pair| pair[1] == setting).count(), 1, "{setting}: {argv:?}");
            }
        }
    }
}
