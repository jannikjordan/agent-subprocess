//! The restricted Codex command lines and the settings they pin.

use super::{Launch, Nested, json_string};
use crate::base::failure::Failure;
use crate::providers::{Permission, Session};
use crate::system::platform;
use std::path::Path;

pub(in crate::providers) const CODEX_COMMON_CONFIG: [&str; 7] = [
    "analytics.enabled=false",
    "feedback.enabled=false",
    "otel.exporter='none'",
    "otel.trace_exporter='none'",
    "otel.metrics_exporter='none'",
    "features.exec_permission_approvals=false",
    "features.request_permissions_tool=false",
];

/// Settings restricted Codex launches pin above user and profile configuration.
///
/// The endpoint keys are the credential-routing keys Codex itself refuses
/// from project config (`PROJECT_LOCAL_CONFIG_DENYLIST` in
/// https://github.com/openai/codex/blob/rust-v0.174.0/codex-rs/config/src/loader/mod.rs).
/// `chatgpt_base_url` gets Codex's default, `DEFAULT_CHATGPT_BASE_URL` in
/// https://github.com/openai/codex/blob/rust-v0.174.0/codex-rs/model-provider/src/chatgpt_base_url.rs;
/// pinned, it only loses the FedRAMP fallback for API-key accounts, which
/// the subscription check refuses anyway. An empty `openai_base_url` is
/// read as unset, so the built-in `openai` provider keeps its default
/// routing (`config/mod.rs` and `network-proxy/src/config.rs` at that tag).
/// Managed requirements still take precedence. Configured App Server launches
/// reuse the same routing pins; their approval policy comes from the thread.
pub(in crate::providers) const CODEX_ROUTING_CONFIG: [&str; 5] = [
    "model_provider='openai'",
    "chatgpt_base_url='https://chatgpt.com/backend-api/'",
    "openai_base_url=''",
    "cli_auth_credentials_store='auto'",
    "check_for_update_on_startup=false",
];
pub(in crate::providers) const CODEX_SEARCH_DISABLED: &str = "web_search='disabled'";
/// Codex refuses an isolated thread with this pin as soon as one managed hook exists
/// (`validate_explicit_enablement` in
/// https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/hooks/src/registry.rs).
pub(in crate::providers) const CODEX_HOOKS_DISABLED: &str = "features.hooks=false";
pub(in crate::providers) const CODEX_RESTRICTED_CAPABILITY_CONFIG: [&str; 18] = [
    CODEX_SEARCH_DISABLED,
    "project_doc_max_bytes=0",
    "project_root_markers=[]",
    "features.apps=false",
    "features.apply_patch_freeform=false",
    "features.browser_use=false",
    "features.code_mode=false",
    "features.computer_use=false",
    "features.fast_mode=false",
    "features.goals=false",
    CODEX_HOOKS_DISABLED,
    "features.image_generation=false",
    "features.memories=false",
    "features.multi_agent=false",
    "features.remote_control=false",
    "features.shell_snapshot=false",
    "features.ultrafast_mode=false",
    "features.view_image=false",
];

/// Sub-agents stay off where a restricted launch starts a turn.
/// `features.multi_agent=false` alone lets the model's catalog entry select
/// them; `agents.enabled=false` wins over that, but not over
/// `multi_agent_v2`, which a system config could enable
/// (`multi_agent_version_override` in
/// https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/core/src/config/mod.rs).
/// Codex before 0.145.0 reads `agents.enabled` as a broken role and ends.
/// The account and sign-in launches start no turn and keep running there:
/// `codex exec` already needs a newer CLI for its strict feature pins, and
/// image input has its own floor. `--no-subagents` is not used, because
/// `codex exec` refuses it on resume and App Server does not have it.
pub(in crate::providers) const CODEX_SUBAGENTS_DISABLED: [&str; 2] = ["agents.enabled=false", "features.multi_agent_v2=false"];

pub(in crate::providers) fn workspace_has_codex_config(cwd: &Path) -> bool {
    // The user's default CLI configuration is suppressed by --ignore-user-config.
    let home = platform::home_directory().map(|home| platform::resolve_lenient(&home));
    cwd.ancestors()
        .filter(|directory| home.as_deref() != Some(*directory))
        .any(|directory| directory.join(".codex").symlink_metadata().is_ok())
}

/// A directory as text for Codex settings. They are TOML and cannot carry
/// other bytes, so such a path is refused instead of being passed changed.
pub fn config_path(path: &Path) -> Result<&str, Failure> {
    path.to_str().ok_or_else(|| {
        Failure::new(
            "unsupported_setting",
            "Codex needs a directory path that is valid Unicode.",
        )
    })
}

/// Apply the same provider and credential routing to Codex subprocesses.
pub fn codex_config_options(cwd: &str, extra: &[String]) -> Vec<String> {
    config_args(codex_config_settings(cwd, extra))
}

pub(in crate::providers) fn config_args(settings: impl IntoIterator<Item = String>) -> Vec<String> {
    settings.into_iter().flat_map(|setting| ["--config".to_owned(), setting]).collect()
}

pub(in crate::providers) fn codex_config_settings(cwd: &str, extra: &[String]) -> impl Iterator<Item = String> {
    let project_key = json_string(cwd);
    let project = format!("projects={{{project_key}={{trust_level='untrusted'}}}}");
    ["approval_policy='never'"]
        .iter()
        .chain(&CODEX_ROUTING_CONFIG)
        .chain(&CODEX_COMMON_CONFIG)
        .chain(&CODEX_RESTRICTED_CAPABILITY_CONFIG)
        .map(|setting| (*setting).to_owned())
        .chain(Some(project))
        .chain(extra.iter().cloned())
}

/// Turns off API-key model discovery in the account probe. App Server
/// refreshes the model catalog with the account's credential at startup
/// (https://github.com/openai/codex/blob/rust-v0.174.0/codex-rs/app-server/src/models_refresh_worker.rs);
/// with the feature off, a cached API key fetches nothing
/// (`load_catalog` in
/// https://github.com/openai/codex/blob/rust-v0.174.0/codex-rs/models-manager/src/manager.rs,
/// applied in app-server/src/model_catalog.rs). ChatGPT accounts keep
/// Codex's own catalog routing and cache; a catalog URL in the user's
/// Codex home is limited to ChatGPT hosts by Codex
/// (`merge_configured_model_providers` in model-provider-info/src/lib.rs).
pub(in crate::providers) const CODEX_PROBE_DISCOVERY: &str = "features.api_key_model_discovery=false";

/// Build the App Server launch that reads account status. It opens the user's
/// Codex databases, as every normal `codex` start does: Codex can migrate them,
/// write logs, index sessions or set a corrupt database aside. An empty state
/// directory would avoid that, but App Server then first indexes every saved
/// session again, which took 8 to 10 s with 661 sessions
/// (`wait_for_backfill_gate` in
/// https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/rollout/src/state_db.rs).
/// A `sqlite_home` in the user configuration applies here. A run that ignores
/// that configuration uses the default directory instead.
pub fn codex_account_launch(cwd: &str) -> Launch {
    codex_app_server_stdio(codex_config_options(cwd, &codex_private_settings(cwd)))
}

/// What every App Server start outside a turn pins.
fn codex_probe_settings() -> [String; 2] {
    [
        CODEX_PROBE_DISCOVERY.to_owned(),
        "features.shell_tool=false".to_owned(),
    ]
}

/// An App Server in the private folder `cwd`, which also keeps its logs.
pub(in crate::providers) fn codex_private_settings(cwd: &str) -> [String; 3] {
    let [discovery, shell] = codex_probe_settings();
    [discovery, shell, format!("log_dir={}", json_string(cwd))]
}

/// Auth uses the restricted stdio route and Codex's own diagnostic locations.
pub(crate) fn codex_auth_launch(cwd: &str) -> Launch {
    codex_app_server_stdio(codex_config_options(cwd, &codex_probe_settings()))
}

/// Settings of the image generation run beyond the restricted ones: nothing
/// else that could act stays on, and Codex keeps the image bytes inline.
pub(in crate::providers) const CODEX_IMAGE_GENERATION_PINS: [&str; 10] = [
    "features.plugins=false",
    "features.sleep_tool=false",
    "features.skill_mcp_dependency_install=false",
    "features.executor_capability_discovery_v2=false",
    "features.omit_app_server_notification_media=false",
    "features.image_generation_animation=false",
    "features.defer_image_generation=false",
    "skills.include_instructions=false",
    "cloud.skills.enabled=false",
    "notify=[]",
];

/// The settings of an image generation run in the private folder `cwd`.
pub(crate) fn codex_image_generation_settings(cwd: &str) -> Vec<String> {
    let extra = codex_private_settings(cwd).into_iter()
        .chain(CODEX_SUBAGENTS_DISABLED.map(str::to_owned))
        .chain(CODEX_IMAGE_GENERATION_PINS.map(str::to_owned))
        .collect::<Vec<_>>();
    codex_config_settings(cwd, &extra)
        .map(|setting| match setting.as_str() {
            "features.image_generation=false" => "features.image_generation=true".to_owned(),
            _ => setting,
        })
        .collect()
}

/// The App Server launch with these settings.
pub(crate) fn codex_app_server_launch(settings: &[String]) -> Launch {
    codex_app_server_stdio(config_args(settings.iter().cloned()))
}

pub(in crate::providers) fn codex_app_server_stdio(config_args: impl IntoIterator<Item = String>) -> Launch {
    let mut args: Vec<String> = ["--listen", "stdio://"].map(str::to_owned).into();
    args.extend(config_args);
    Launch::new(&["app-server"], args)
}

/// Build a restricted `codex exec` process reading the prompt from stdin.
///
/// A resumed session gets the fresh run's restrictions again: every option
/// stays before `resume <id> -`, where `codex exec` applies it (S0b R1, R2).
pub fn codex_run_launch(
    permissions: Permission,
    model: Option<&str>,
    effort: Option<&str>,
    cwd: &str,
    session: Session,
) -> Launch {
    let mut config = CODEX_SUBAGENTS_DISABLED.map(str::to_owned).to_vec();
    if let Some(effort) = effort {
        config.push(format!("model_reasoning_effort={}", json_string(effort)));
    }
    let mut args: Vec<String> = [
        "--json",
        "--ephemeral",
        "--ignore-user-config",
        "--ignore-rules",
        "--strict-config",
        "--skip-git-repo-check",
        "--color",
        "never",
    ]
    .iter()
    .filter(|&&arg| arg != "--ephemeral" || session == Session::Ephemeral)
    .map(|arg| (*arg).to_owned())
    .collect();
    if permissions == Permission::WorkspaceRead {
        config.extend(
            [
                "features.shell_tool=true",
                "default_permissions='provider-proxy'",
                "permissions.provider-proxy.filesystem={':root'='deny', ':minimal'='read', ':workspace_roots'={'.'='read'}, ':slash_tmp'='deny', ':tmpdir'='deny', '/private/var/tmp'='deny'}",
                "permissions.provider-proxy.network.enabled=false",
                "shell_environment_policy.inherit='none'",
            ]
            .map(str::to_owned),
        );
    } else {
        args.extend(["--sandbox".to_owned(), "read-only".to_owned()]);
        config.push("features.shell_tool=false".to_owned());
    }
    args.extend(codex_config_options(cwd, &config));
    if let Some(model) = model {
        args.extend(["--model".to_owned(), model.to_owned()]);
    }
    let Session::Resume(id) = session else {
        args.push("-".to_owned());
        return Launch::new(&["exec"], args);
    };
    args.extend(["-C".to_owned(), cwd.to_owned()]);
    Launch {
        nested: Some(Nested {
            scope: ["exec", "resume"].map(str::to_owned).into(),
            args: [id, "-"].map(str::to_owned).into(),
            // `<id> -`: the session, then the prompt read from stdin.
            positionals: &["SESSION_ID", "PROMPT"],
        }),
        ..Launch::new(&["exec"], args)
    }
}
