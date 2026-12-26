//! Provider adapters: Codex and Claude Code arguments, the child
//! environment, native event decoding and error classification.

use crate::rules::evidence::{self, RunOptIn};
use crate::base::failure::Failure;
use crate::run::operation::check_answer_bytes;
use crate::system::platform::{self, Platform};
use crate::run::run_usage::{self, ExecScope, RunUsage};
use crate::run::reports::{BlockId, Output as ReportOutput, Parser as ReportParser, ReportSpec};
pub use crate::screening::user_cli::child_environment;
use codex_app_server::held::TurnUpdate;
use serde::Deserialize;
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

pub(crate) mod claude_session;
pub(crate) mod codex_app_server;
mod session_events;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Codex,
    Claude,
}

impl Provider {
    pub const ALL: [Self; 2] = [Self::Codex, Self::Claude];

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "codex" => Some(Self::Codex),
            "claude" => Some(Self::Claude),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
        }
    }

    /// The variable that moves the CLI's configuration folder.
    pub(crate) fn store_variable(self) -> &'static str {
        match self {
            Self::Claude => "CLAUDE_CONFIG_DIR",
            Self::Codex => "CODEX_HOME",
        }
    }

    /// Locate the native store from the environment and cwd used to launch the CLI.
    pub(crate) fn store(self, env: &[(OsString, OsString)], cwd: &Path) -> Option<PathBuf> {
        let variable = self.store_variable();
        let directory = match self {
            Self::Claude => ".claude",
            Self::Codex => ".codex",
        };
        let get = |name: &str| {
            env.iter()
                .rfind(|(key, _)| {
                    if cfg!(windows) {
                        key.eq_ignore_ascii_case(OsStr::new(name))
                    } else {
                        key == name
                    }
                })
                .map(|(_, value)| value.clone())
                .filter(|value| !value.is_empty())
        };
        // Codex 0.175.0 reads CODEX_HOME with std::env::var and ignores non-Unicode values.
        // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/utils/home-dir/src/lib.rs
        let configured =
            get(variable).filter(|path| self != Self::Codex || path.to_str().is_some());
        let path = match configured {
            Some(path) => path.into(),
            None => self.store_home(&get)?.join(directory),
        };
        Some(cwd.join(path))
    }

    #[cfg(unix)]
    fn store_home(self, get: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
        let _ = self;
        get("HOME")
            .or_else(platform::account_home)
            .map(PathBuf::from)
    }

    #[cfg(windows)]
    fn store_home(self, get: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
        use windows_sys::Win32::UI::Shell::FOLDERID_Profile;
        // Codex uses the profile folder even when USERPROFILE is overridden.
        let home = match self {
            Self::Claude => get("USERPROFILE").map(PathBuf::from),
            #[cfg(debug_assertions)]
            Self::Codex => crate::base::hooks::get(crate::base::hooks::CONFINE)
                .map(|root| PathBuf::from(root).join("elsewhere")),
            #[cfg(not(debug_assertions))]
            Self::Codex => None,
        };
        home.or_else(|| platform::known_folder(&FOLDERID_Profile))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    PromptOnly,
    WorkspaceRead,
}

impl Permission {
    /// The profile's request spelling.
    pub const fn name(self) -> &'static str {
        match self {
            Self::PromptOnly => "prompt_only",
            Self::WorkspaceRead => "workspace_read",
        }
    }
}

/// Whether a run keeps its native session, and which one it continues.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Session<'a> {
    Ephemeral,
    Persistent,
    Resume(&'a str),
}

/// One CLI invocation. It drives both the argv and the options to verify.
pub struct Launch {
    pub globals: Vec<String>,
    pub scope: Vec<String>,
    pub args: Vec<String>,
    pub nested: Option<Nested>,
    pub(crate) run_feature: Option<RunOptIn>,
}

/// A subcommand after a launch's `args`. Each side of it is checked against
/// its own help, so the options before it stay with the parent subcommand.
pub struct Nested {
    /// The full scope, parent words included.
    pub scope: Vec<String>,
    pub args: Vec<String>,
    /// The positional arguments the nested help's usage line must name. A
    /// CLI that answers an unknown subcommand with its parent's help fails.
    pub positionals: &'static [&'static str],
}

/// What one subcommand's help has to show.
pub struct Requirement<'a> {
    pub scope: &'a [String],
    pub options: Vec<&'a str>,
    pub positionals: Option<&'static [&'static str]>,
}

/// The option tokens among launch arguments, exactly as they are passed.
fn options(args: &[String]) -> Vec<&str> {
    args.iter()
        .map(String::as_str)
        .filter(|arg| arg.starts_with('-') && *arg != "-")
        .collect()
}

impl Launch {
    fn new(scope: &[&str], args: Vec<String>) -> Self {
        Self {
            globals: Vec::new(),
            scope: scope.iter().map(|&word| word.to_owned()).collect(),
            args,
            nested: None,
            run_feature: None,
        }
    }

    pub fn argv(&self) -> impl Iterator<Item = &String> {
        let nested = self.nested.iter().flat_map(|nested| {
            let words = nested.scope.get(self.scope.len()..).unwrap_or_default();
            words.iter().chain(&nested.args)
        });
        self.globals
            .iter()
            .chain(&self.scope)
            .chain(&self.args)
            .chain(nested)
    }

    /// Update the restricted allowlist and let the existing help probe check both switches.
    pub(crate) fn enable_claude_web_search(&mut self, permissions: Permission) {
        let baseline: &[&str] = match permissions {
            Permission::WorkspaceRead => &CLAUDE_READ_TOOLS,
            Permission::PromptOnly => &[],
        };
        let tools = baseline
            .iter()
            .copied()
            .chain([CLAUDE_WEB_SEARCH])
            .collect::<Vec<_>>()
            .join(",");
        for flag in ["--tools", "--allowedTools"] {
            if let Some(position) = self.args.iter().position(|argument| argument == flag) {
                self.args[position + 1] = tools.clone();
            } else {
                self.args.extend([flag.to_owned(), tools.clone()]);
            }
        }
    }

    /// What each subcommand's help has to show.
    pub fn required(&self) -> impl Iterator<Item = Requirement<'_>> {
        let plain = |scope, args| Requirement {
            scope,
            options: options(args),
            positionals: None,
        };
        let globals = (!self.globals.is_empty()).then(|| plain(&[][..], &self.globals));
        let nested = self.nested.iter().map(move |nested| Requirement {
            positionals: Some(nested.positionals),
            ..plain(&nested.scope, &nested.args)
        });
        globals
            .into_iter()
            .chain([plain(&self.scope, &self.args)])
            .chain(nested)
    }
}

/// Claude lists this option only in prose. Its declared counterpart is `--system-prompt`.
pub(crate) const SYSTEM_PROMPT_FILE_FLAG: &str = "--system-prompt-file";

pub(crate) struct FileOperand(usize);

impl Launch {
    /// Include the flag in the same scoped requirements as the other options.
    /// Fill the operand at launch so a Codex schema path stays native.
    ///
    /// Process listings can expose inline Claude schemas and both providers'
    /// report instructions. Keep secrets out of those values. Prompts stay on stdin.
    pub(crate) fn add_output_schema(&mut self, provider: Provider) -> FileOperand {
        self.run_feature = Some(RunOptIn::OutputSchema);
        self.add_run_option(RunOptIn::OutputSchema.flag(provider), String::new())
    }

    /// Add the option a run opt-in needs, for a help check without a payload.
    pub(crate) fn add_opt_in_option(&mut self, provider: Provider, opt_in: RunOptIn) {
        self.run_feature = Some(opt_in);
        // Claude's partial-message switch is already present on every clean launch.
        if opt_in != RunOptIn::AnswerDeltas {
            self.add_run_option(opt_in.flag(provider), String::new());
        }
    }

    /// Replace the default prompt. The text stays in a file, out of process listings.
    pub(crate) fn add_system_prompt_file(&mut self) -> FileOperand {
        self.add_run_option(SYSTEM_PROMPT_FILE_FLAG, String::new())
    }

    fn add_run_option(&mut self, flag: &str, value: String) -> FileOperand {
        // Codex exec options stay before the prompt positional or nested resume.
        let insertion =
            self.args.len() - usize::from(self.args.last().is_some_and(|arg| arg == "-"));
        self.args
            .splice(insertion..insertion, [flag.to_owned(), value]);
        FileOperand(self.globals.len() + self.scope.len() + insertion + 1)
    }

    /// Add the instruction to the already restricted launch without changing its tools.
    pub(crate) fn add_reports(&mut self, provider: Provider, spec: &crate::run::reports::ReportSpec) {
        self.run_feature = Some(RunOptIn::Reports);
        let value = match provider {
            Provider::Claude => spec.claude_instruction(),
            Provider::Codex => format!("developer_instructions={}", json_string(&spec.instruction())),
        };
        self.add_run_option(RunOptIn::Reports.flag(provider), value);
    }
}

impl RunOptIn {
    /// The CLI option that carries this opt-in, named when help lacks it.
    pub(crate) fn flag(self, provider: Provider) -> &'static str {
        match (self, provider) {
            (Self::OutputSchema, Provider::Claude) => "--json-schema",
            (Self::OutputSchema, Provider::Codex) => "--output-schema",
            (Self::Reports, Provider::Claude) => "--append-system-prompt",
            (Self::Reports, Provider::Codex) => "--config",
            (Self::AnswerDeltas, Provider::Claude) => "--include-partial-messages",
            (Self::AnswerDeltas, Provider::Codex) => {
                unreachable!("clean Codex D is excluded before launch selection")
            }
        }
    }
}

impl FileOperand {
    pub(crate) fn bind(self, launch_args: &mut [OsString], value: &OsStr) {
        launch_args[self.0] = value.to_owned();
    }
}

/// Request settings that select the provider command line.
pub struct Settings<'a> {
    pub provider: Provider,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub permissions: &'a str,
    pub persistent: bool,
    pub resume_session_id: Option<&'a str>,
}

/// Whether `value` is a UUID in canonical lowercase form, the only session
/// reference a run accepts: names and paths never reach the CLI.
pub fn is_session_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        })
}

pub(crate) const CLAUDE_READ_TOOLS: [&str; 3] = ["Read", "Glob", "Grep"];

const CODEX_COMMON_CONFIG: [&str; 7] = [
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
const CODEX_ROUTING_CONFIG: [&str; 5] = [
    "model_provider='openai'",
    "chatgpt_base_url='https://chatgpt.com/backend-api/'",
    "openai_base_url=''",
    "cli_auth_credentials_store='auto'",
    "check_for_update_on_startup=false",
];
const CODEX_SEARCH_DISABLED: &str = "web_search='disabled'";
/// Codex refuses an isolated thread with this pin as soon as one managed hook exists
/// (`validate_explicit_enablement` in
/// https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/hooks/src/registry.rs).
const CODEX_HOOKS_DISABLED: &str = "features.hooks=false";
const CODEX_RESTRICTED_CAPABILITY_CONFIG: [&str; 18] = [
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
const CODEX_SUBAGENTS_DISABLED: [&str; 2] = ["agents.enabled=false", "features.multi_agent_v2=false"];

/// True for a plain model, effort or native identifier.
pub fn is_token(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && rest.len() <= 199
        && rest
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:/+-".contains(byte))
}

/// Split a Claude selector into its model and extended-context flag.
pub(crate) fn claude_context_selector(value: &str) -> (&str, bool) {
    value.strip_suffix("[1m]").map_or((value, false), |base| (base, true))
}

pub(crate) fn is_model_token(provider: Provider, value: &str) -> bool {
    let base = match provider {
        Provider::Claude => claude_context_selector(value).0,
        Provider::Codex => value,
    };
    value.len() <= 200 && is_token(base)
}

fn workspace_has_codex_config(cwd: &Path) -> bool {
    // The user's default CLI configuration is suppressed by --ignore-user-config.
    let home = platform::home_directory().map(|home| platform::resolve_lenient(&home));
    cwd.ancestors()
        .filter(|directory| home.as_deref() != Some(*directory))
        .any(|directory| directory.join(".codex").symlink_metadata().is_ok())
}

/// JSON string syntax, which TOML accepts for basic strings.
fn json_string(value: &str) -> String {
    Value::String(value.to_owned()).to_string()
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

fn config_args(settings: impl IntoIterator<Item = String>) -> Vec<String> {
    settings.into_iter().flat_map(|setting| ["--config".to_owned(), setting]).collect()
}

fn codex_config_settings(cwd: &str, extra: &[String]) -> impl Iterator<Item = String> {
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
const CODEX_PROBE_DISCOVERY: &str = "features.api_key_model_discovery=false";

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

/// An App Server in the private folder `cwd`, which also keeps its logs.
fn codex_private_settings(cwd: &str) -> [String; 3] {
    [
        CODEX_PROBE_DISCOVERY.to_owned(),
        "features.shell_tool=false".to_owned(),
        format!("log_dir={}", json_string(cwd)),
    ]
}

/// Auth uses the restricted stdio route and Codex's own diagnostic locations.
pub(crate) fn codex_auth_launch(cwd: &str) -> Launch {
    codex_app_server_stdio(codex_config_options(
        cwd,
        &[
            CODEX_PROBE_DISCOVERY.to_owned(),
            "features.shell_tool=false".to_owned(),
        ],
    ))
}

/// Settings of the image generation run beyond the restricted ones: nothing
/// else that could act stays on, and Codex keeps the image bytes inline.
const CODEX_IMAGE_GENERATION_PINS: [&str; 10] = [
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

fn codex_app_server_stdio(config_args: impl IntoIterator<Item = String>) -> Launch {
    let mut args: Vec<String> = ["--listen", "stdio://"].map(str::to_owned).into();
    args.extend(config_args);
    Launch::new(&["app-server"], args)
}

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
        "--disable-slash-commands",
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

pub(crate) fn validate_model_effort(
    provider: Provider,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(), Failure> {
    if model.is_some_and(|model| !is_model_token(provider, model))
        || effort.is_some_and(|effort| !is_token(effort))
    {
        return Err(Failure::new(
            "invalid_request",
            "Model or effort is not a valid identifier.",
        ));
    }
    Ok(())
}

/// Validate run selectors without inspecting the workspace or starting a CLI.
pub(crate) fn select_run<'a>(
    settings: &Settings<'a>,
    schema: bool,
) -> Result<(Permission, Session<'a>), Failure> {
    if !schema {
        validate_model_effort(settings.provider, settings.model, settings.effort)?;
    }
    let permissions = match settings.permissions {
        "prompt_only" => Permission::PromptOnly,
        "workspace_read" => Permission::WorkspaceRead,
        _ => {
            return Err(Failure::new(
                if schema {
                    "invalid_request"
                } else {
                    "unsupported_setting"
                },
                "Unknown permission profile.",
            ));
        }
    };
    if !schema
        && permissions == Permission::WorkspaceRead
        && platform::current() != Some(Platform::Darwin)
    {
        return Err(Failure::new(
            "unsupported_setting",
            "Workspace-only reads are supported on macOS.",
        ));
    }
    Ok((permissions, run_session(settings)?))
}

/// Apply workspace policy and build the provider command from validated selectors.
pub(crate) fn run_launch(
    settings: &Settings<'_>,
    cwd: &Path,
    (permissions, session): (Permission, Session<'_>),
) -> Result<Launch, Failure> {
    if session != Session::Ephemeral && !evidence::supports(settings.provider, evidence::SESSION) {
        return Err(Failure::new(
            "unsupported_setting",
            "This provider does not support persistent sessions.",
        ));
    }
    let model = settings.model.filter(|model| !model.is_empty());
    let effort = settings.effort.filter(|effort| !effort.is_empty());
    match settings.provider {
        Provider::Codex => {
            if workspace_has_codex_config(cwd) {
                return Err(Failure::new(
                    "permission_denied",
                    "Choose a workspace without project Codex configuration.",
                ));
            }
            Ok(codex_run_launch(
                permissions,
                model,
                effort,
                config_path(cwd)?,
                session,
            ))
        }
        Provider::Claude => Ok(claude_launch(permissions, model, effort, "text", session)),
    }
}

/// Parse retention and resume selectors before checking provider evidence.
fn run_session<'a>(settings: &Settings<'a>) -> Result<Session<'a>, Failure> {
    let session = match (settings.persistent, settings.resume_session_id) {
        (false, None) => return Ok(Session::Ephemeral),
        (false, Some(_)) => {
            return Err(Failure::new(
                "invalid_request",
                "Resuming a session needs a persistent session.",
            ));
        }
        (true, None) => Session::Persistent,
        (true, Some(id)) if is_session_id(id) => Session::Resume(id),
        (true, Some(_)) => {
            return Err(Failure::new(
                "invalid_request",
                "A session ID must be a lowercase UUID.",
            ));
        }
    };
    Ok(session)
}

/// Whether `diagnostic` is the provider's startup report that it found no
/// session `id` (S0 C3 and X4). `id` is a canonical UUID.
fn missing_session(provider: Provider, diagnostic: &str, id: &str) -> bool {
    let phrase = match provider {
        Provider::Claude => "no conversation found with session id: ",
        Provider::Codex => "no rollout found for thread id ",
    };
    let message = diagnostic.to_lowercase();
    let named = format!("{phrase}{id}");
    message.match_indices(&named).any(|(index, _)| {
        // The ID ends where the UUID ends, not inside a longer token.
        message[index + named.len()..]
            .chars()
            .next()
            .is_none_or(|next| !next.is_ascii_alphanumeric() && next != '-')
    })
}

pub(crate) fn missing_session_failure(
    provider: Provider,
    diagnostic: &str,
    id: &str,
) -> Option<Failure> {
    missing_session(provider, diagnostic, id).then(|| {
        Failure::new(
            "session_not_found",
            "The CLI found no session with this ID.",
        )
    })
}

/// Classify a provider diagnostic into a public failure, if recognized.
pub fn recognized_error(diagnostic: &str) -> Option<Failure> {
    let message = diagnostic.to_lowercase();
    let contains = |phrases: &[&str]| phrases.iter().any(|phrase| message.contains(phrase));
    if contains(&[
        "unknown option",
        "unknown configuration field",
        "unexpected argument",
        "invalid value",
        "invalid effort",
        "unknown model",
        "model not found",
        "model is not supported",
        "model is not available",
        "does not support this model",
        "not supported when using codex",
    ]) {
        return Some(Failure::new(
            "unsupported_setting",
            "The CLI rejected a requested setting.",
        ));
    }
    if contains(&[
        "not logged in",
        "please log in",
        "please login",
        "authentication required",
        "unauthorized",
        "invalid api key",
        "missing api key",
        "please run /login",
        "not authenticated",
        "authentication_error",
        "login required",
    ]) {
        return Some(Failure::new(
            "auth_required",
            "Sign in using the provider CLI and retry.",
        ));
    }
    if contains(&[
        "rate limit",
        "rate_limit",
        "usage limit",
        "hit your limit",
        "quota exceeded",
        "insufficient_quota",
        "credit balance",
        "resource_exhausted",
        "status 429",
    ]) {
        return Some(Failure::new(
            "quota_exceeded",
            "The provider reported a usage or rate limit.",
        ));
    }
    None
}

fn token(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| is_token(text))
        .map(str::to_owned)
}

fn usage(value: Option<&Value>) -> Option<Map<String, Value>> {
    let counts: Map<String, Value> = value?
        .as_object()?
        .iter()
        .filter(|(key, count)| USAGE_SHAPE.member(key).is_some() && count.is_u64())
        .map(|(key, count)| (key.clone(), count.clone()))
        .collect();
    (!counts.is_empty()).then_some(counts)
}

/// The part of a provider's JSON message the core reads. The parser builds
/// only this part and skips every other member without nesting limits, so
/// large or deeply nested metadata the core ignores cannot fail a run or a
/// probe.
pub enum Shape {
    /// Keep each member and reject duplicate keys at every depth.
    Unique,
    /// A scalar. A nested value here becomes an empty one of the same kind.
    Leaf,
    /// A token count, read from its exact JSON text: a whole number from 0
    /// to 2^64-1, with `-0` as 0. Anything else becomes null, so only this
    /// count is lost.
    Count,
    /// Keep a payload as raw JSON text and reject repeated occurrences.
    Raw,
    Identity,
    /// A string identity whose malformed value can only affect accounting.
    AccountingId,
    Array(&'static Shape),
    Object(&'static [(&'static str, Shape)]),
    Extended(&'static Shape, &'static [(&'static str, Shape)]),
}

const USAGE_SHAPE: Shape = Shape::Object(&[
    ("input_tokens", Shape::Count),
    ("output_tokens", Shape::Count),
    ("cached_input_tokens", Shape::Count),
    ("cache_write_input_tokens", Shape::Count),
    ("cache_read_input_tokens", Shape::Count),
    ("cache_creation_input_tokens", Shape::Count),
    ("reasoning_output_tokens", Shape::Count),
]);

const CODEX_ITEM: Shape = Shape::Object(&[("type", Shape::Leaf), ("text", Shape::Leaf)]);
const ACCOUNTED_CODEX_ITEM: Shape = Shape::Object(&[
    ("type", Shape::Leaf),
    ("text", Shape::Leaf),
    ("id", Shape::AccountingId),
    ("thread_id", Shape::AccountingId),
    ("turn_id", Shape::AccountingId),
]);
const CODEX_EVENT: Shape = Shape::Object(&[
    ("type", Shape::Leaf),
    ("thread_id", Shape::Leaf),
    ("message", Shape::Leaf),
    ("usage", USAGE_SHAPE),
    ("error", Shape::Object(&[("message", Shape::Leaf)])),
    ("item", CODEX_ITEM),
]);

const IDENTIFIED_CODEX_EVENT: Shape = Shape::Extended(
    &CODEX_EVENT,
    &[
        ("turn_id", Shape::Leaf),
        (
            "item",
            Shape::Extended(
                &CODEX_ITEM,
                &[
                    ("id", Shape::Leaf),
                    ("phase", Shape::Leaf),
                    ("thread_id", Shape::Leaf),
                    ("turn_id", Shape::Leaf),
                ],
            ),
        ),
    ],
);

const CLAUDE_BLOCK: Shape = Shape::Object(&[("type", Shape::Leaf), ("name", Shape::Leaf)]);
const CLAUDE_PARTIAL: Shape = Shape::Object(&[
    ("type", Shape::Leaf),
    ("content_block", CLAUDE_BLOCK),
    (
        "delta",
        Shape::Object(&[("type", Shape::Leaf), ("text", Shape::Leaf)]),
    ),
]);

const CLAUDE_EVENT: Shape = Shape::Object(&[
    ("type", Shape::Leaf),
    ("subtype", Shape::Leaf),
    ("session_id", Shape::Leaf),
    ("model", Shape::Leaf),
    ("tools", Shape::Array(&Shape::Leaf)),
    ("mcp_servers", Shape::Array(&Shape::Leaf)),
    ("parent_tool_use_id", Shape::Leaf),
    ("result", Shape::Leaf),
    ("is_error", Shape::Leaf),
    ("errors", Shape::Array(&Shape::Leaf)),
    ("usage", USAGE_SHAPE),
    ("event", CLAUDE_PARTIAL),
    (
        "message",
        Shape::Object(&[("content", Shape::Array(&CLAUDE_BLOCK))]),
    ),
]);

const ATTRIBUTED_CLAUDE_EVENT: Shape = Shape::Extended(
    &CLAUDE_EVENT,
    &[("agent_id", Shape::Leaf), ("isReplay", Shape::Leaf)],
);

const SCHEMA_CLAUDE_EVENT: Shape = Shape::Extended(
    &ATTRIBUTED_CLAUDE_EVENT,
    &[
        ("structured_output", Shape::Raw),
        ("api_error_status", Shape::Leaf),
    ],
);

const CLAUDE_TEXT_BLOCK: Shape = Shape::Extended(&CLAUDE_BLOCK, &[("text", Shape::Leaf)]);

const REPORT_CLAUDE_EVENT: Shape = Shape::Extended(
    &ATTRIBUTED_CLAUDE_EVENT,
    &[
        ("error", Shape::Leaf),
        ("uuid", Shape::Identity),
        (
            "event",
            Shape::Extended(
                &CLAUDE_PARTIAL,
                &[
                    ("index", Shape::Leaf),
                    ("message", Shape::Object(&[("id", Shape::Identity)])),
                    ("content_block", CLAUDE_TEXT_BLOCK),
                ],
            ),
        ),
        (
            "message",
            Shape::Object(&[
                ("id", Shape::Identity),
                ("model", Shape::Leaf),
                ("content", Shape::Array(&CLAUDE_TEXT_BLOCK)),
            ]),
        ),
    ],
);

const CAPPED_CLAUDE_EVENT: Shape =
    Shape::Extended(&REPORT_CLAUDE_EVENT, &[("terminal_reason", Shape::Leaf)]);

const NATIVE_CLAUDE_EVENT: Shape = Shape::Extended(
    &CLAUDE_EVENT,
    &[
        ("permissionMode", Shape::Leaf),
        ("tool_name", Shape::Leaf),
        ("task_type", Shape::Leaf),
        (
            "event",
            Shape::Extended(
                &CLAUDE_PARTIAL,
                &[(
                    "message",
                    Shape::Object(&[("content", Shape::Array(&CLAUDE_BLOCK))]),
                )],
            ),
        ),
    ],
);

const CLAUDE_SCHEMA_RETRIES: &str = "error_max_structured_output_retries";

fn claude_api_status(status: u64) -> Option<Failure> {
    match status {
        401 => recognized_error("authentication required"),
        429 => recognized_error("status 429"),
        _ => None,
    }
}

fn claude_api_diagnostic(text: &str) -> Option<Failure> {
    let text = text.trim().to_ascii_lowercase();
    let diagnostic = text.strip_prefix("api error: ").unwrap_or(&text);
    // Schema diagnostics can include arbitrary field names and values. Only
    // classify a status at the diagnostic boundary or a native account message.
    let status = text
        .strip_prefix("api error: ")
        .or_else(|| text.strip_prefix("status "))
        .and_then(|status| status.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|code| code.parse().ok());
    status
        .and_then(claude_api_status)
        .or_else(|| match diagnostic.trim_end_matches('.') {
            "please log in" | "not logged in" | "authentication required" => claude_api_status(401),
            "rate limit exceeded" | "usage limit exceeded" | "quota exceeded" => {
                claude_api_status(429)
            }
            _ => None,
        })
}

impl Shape {
    fn member(&self, name: &str) -> Option<&'static Shape> {
        match self {
            Self::Unique => Some(&Self::Unique),
            Self::Object(members) => members
                .iter()
                .find(|(member, _)| *member == name)
                .map(|(_, shape)| shape),
            Self::Extended(base, members) => members
                .iter()
                .find(|(member, _)| *member == name)
                .map(|(_, shape)| shape)
                .or_else(|| base.member(name)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
struct Projection {
    shape: &'static Shape,
    accounting: &'static [(&'static str, Shape)],
    strict: bool,
}

impl<'de> DeserializeSeed<'de> for Projection {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        match self.shape {
            Shape::Count => Box::<RawValue>::deserialize(deserializer).map(|raw| count(raw.get())),
            Shape::Raw => <&RawValue>::deserialize(deserializer).map(crate::base::exact_json::raw_text),
            Shape::AccountingId => <&RawValue>::deserialize(deserializer).map(|raw| {
                serde_json::from_str::<String>(raw.get()).map_or(Value::Null, Value::String)
            }),
            _ => deserializer.deserialize_any(self),
        }
    }
}

impl<'de> Visitor<'de> for Projection {
    type Value = Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        let mut kept = Vec::new();
        let shape = match self.shape {
            Shape::Array(item) => Some(*item),
            Shape::Unique => Some(self.shape),
            _ => None,
        };
        if let Some(shape) = shape {
            while let Some(value) = items.next_element_seed(Self { shape, ..self })? {
                kept.push(value);
            }
        } else {
            while items.next_element::<IgnoredAny>()?.is_some() {}
        }
        Ok(Value::Array(kept))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<Value, A::Error> {
        let mut kept = Map::new();
        while let Some(name) = members.next_key::<String>()? {
            let observed = self.accounting.iter()
                .find(|(member, _)| *member == name)
                .map(|(_, shape)| shape);
            match observed.or_else(|| self.shape.member(&name)) {
                Some(shape) => {
                    if kept.contains_key(&name) {
                        if observed.is_some() && self.shape.member(&name).is_none() {
                            members.next_value::<IgnoredAny>()?;
                            let ambiguous = if name == "num_turns" { Value::Null } else { Value::Bool(true) };
                            kept.insert(name, ambiguous);
                            continue;
                        }
                        if self.strict
                            || (!matches!(shape, Shape::Identity | Shape::AccountingId)
                                && (matches!(self.shape, Shape::Unique | Shape::Extended(..))
                                    || matches!(shape, Shape::Raw)))
                        {
                            return Err(serde::de::Error::custom("duplicate JSON field"));
                        }
                        if matches!(shape, Shape::Identity | Shape::AccountingId) {
                            members.next_value::<IgnoredAny>()?;
                            kept.insert(name, Value::Null);
                            continue;
                        }
                    }
                    kept.insert(name, members.next_value_seed(Self { shape, accounting: &[], ..self })?);
                }
                None => {
                    members.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Value::Object(kept))
    }
}

/// The count a JSON number's text gives, as [`Shape::Count`] reads it.
fn count(text: &str) -> Value {
    let zero = text
        .strip_prefix('-')
        .is_some_and(|digits| digits.bytes().all(|digit| digit == b'0'));
    let digits = if zero { "0" } else { text };
    digits.parse::<u64>().map_or(Value::Null, Value::from)
}

/// Parse one JSON object, keeping only the members `shape` names. `None`
/// when the text is not one JSON object.
pub fn parse_object(text: &str, shape: &'static Shape) -> Option<Map<String, Value>> {
    match parse_value(text, shape)? {
        Value::Object(members) => Some(members),
        _ => None,
    }
}

fn parse_value(text: &str, shape: &'static Shape) -> Option<Value> {
    parse_projection(
        text,
        Projection {
            shape,
            accounting: &[],
            strict: false,
        },
    )
}

fn parse_projection(text: &str, projection: Projection) -> Option<Value> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let value = projection.deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    Some(value)
}

/// The kind of a decoded live event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    Started,
    Activity,
    AnswerDelta,
    AnswerSnapshot,
}

impl EventKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Activity => "activity",
            Self::AnswerDelta => "answer_delta",
            Self::AnswerSnapshot => "answer_snapshot",
        }
    }
}

pub type Decoded = Option<(EventKind, String)>;

#[derive(Default)]
struct CodexScope<'a> {
    thread: Option<&'a str>,
    turn: Option<&'a str>,
}

impl<'a> CodexScope<'a> {
    fn read(event: &'a Map<String, Value>) -> Result<Self, Failure> {
        Ok(Self {
            thread: event.get("thread_id").map(nonempty_text).transpose()?,
            turn: event.get("turn_id").map(nonempty_text).transpose()?,
        })
    }

    fn merge(self, other: Self) -> Result<Self, Failure> {
        fn same_id<'a>(
            first: Option<&'a str>,
            second: Option<&'a str>,
        ) -> Result<Option<&'a str>, Failure> {
            match (first, second) {
                (Some(first), Some(second)) if first != second => Err(Failure::protocol(
                    "Codex sent events for conflicting threads or turns.",
                )),
                _ => Ok(first.or(second)),
            }
        }
        Ok(Self {
            thread: same_id(self.thread, other.thread)?,
            turn: same_id(self.turn, other.turn)?,
        })
    }
}

enum CodexObservation<'a> {
    Other,
    TurnStarted,
    Item {
        id: &'a str,
        assistant: Option<AssistantItem<'a>>,
    },
}

struct AssistantItem<'a> {
    phase: Option<&'a str>,
    completed_text: Option<&'a str>,
}

struct AssistantCompletion {
    reported_phase: Option<String>,
    text: String,
    display: Option<String>,
}

enum CodexItem {
    Other,
    Assistant {
        phase: Option<String>,
        completion: Option<AssistantCompletion>,
    },
}

/// Both transports use the same item lifecycle. Exec learns IDs from records,
/// while App Server must supply both IDs from the acknowledged turn.
#[derive(Default)]
struct CodexAuthority {
    thread: Option<String>,
    turn: Option<String>,
    requires_scope: bool,
    turn_started: bool,
    has_phase: bool,
    items: HashMap<String, CodexItem>,
    item_bytes: usize,
}

impl CodexAuthority {
    fn acknowledged(thread: &str, turn: &str) -> Result<Self, Failure> {
        if thread.is_empty() || turn.is_empty() {
            return Err(Failure::protocol(
                "Codex acknowledged an empty thread or turn ID.",
            ));
        }
        Ok(Self {
            thread: Some(thread.to_owned()),
            turn: Some(turn.to_owned()),
            requires_scope: true,
            ..Self::default()
        })
    }

    fn observe(
        &mut self,
        scope: CodexScope<'_>,
        observation: CodexObservation<'_>,
        terminal: bool,
    ) -> Result<bool, Failure> {
        if self.requires_scope && (scope.thread.is_none() || scope.turn.is_none()) {
            return Err(Failure::protocol(
                "Codex omitted the assistant item's turn scope.",
            ));
        }
        CodexScope {
            thread: self.thread.as_deref(),
            turn: self.turn.as_deref(),
        }
        .merge(CodexScope {
            thread: scope.thread,
            turn: scope.turn,
        })?;
        if self.thread.is_none() {
            self.thread = scope.thread.map(str::to_owned);
        }
        if self.turn.is_none() {
            self.turn = scope.turn.map(str::to_owned);
        }
        let (id, assistant) = match observation {
            CodexObservation::TurnStarted => {
                if terminal
                    || self.turn_started
                    || self
                        .items
                        .values()
                        .any(|item| matches!(item, CodexItem::Assistant { .. }))
                {
                    return Err(Failure::protocol("Codex started another turn."));
                }
                self.turn_started = true;
                return Ok(false);
            }
            CodexObservation::Item { id, assistant } if !id.is_empty() => (id, assistant),
            CodexObservation::Item { .. } => return Err(invalid_record()),
            CodexObservation::Other => return Ok(false),
        };
        let existing = self.items.get(id);
        let mut item_bytes = self.item_bytes;
        let phase = match (existing, &assistant) {
            (Some(CodexItem::Assistant { phase, completion }), Some(item)) => {
                // A completion can inherit a phase for selection, but a
                // replay has to preserve the phase the completion reported.
                if let Some(completion) = completion {
                    if item.phase == completion.reported_phase.as_deref()
                        && item.completed_text == Some(completion.text.as_str())
                    {
                        return Ok(true);
                    }
                    return Err(Failure::protocol(
                        "Codex changed a completed assistant item.",
                    ));
                }
                item_bytes -= phase.as_ref().map_or(0, String::len);
                item.phase.or(phase.as_deref())
            }
            (Some(CodexItem::Other), Some(_)) | (Some(CodexItem::Assistant { .. }), None) => {
                return Err(Failure::protocol(
                    "Codex reused an item ID for another item type.",
                ));
            }
            (_, Some(item)) => item.phase,
            (_, None) => None,
        };
        if terminal && assistant.is_some() {
            return Err(Failure::protocol(
                "Codex sent an assistant item after the turn ended.",
            ));
        }
        // Empty assistant text must not make the identity ledger unbounded.
        if existing.is_none() {
            item_bytes += id.len() + std::mem::size_of::<(String, CodexItem)>();
        }
        let reported_phase = assistant
            .as_ref()
            .filter(|item| item.completed_text.is_some())
            .and_then(|item| item.phase);
        item_bytes += phase.map_or(0, str::len) + reported_phase.map_or(0, str::len);
        if item_bytes > crate::run::operation::MAX_ANSWER_BYTES {
            return Err(Failure::protocol(
                "Codex exceeded the assistant item metadata limit.",
            ));
        }
        self.has_phase |= phase.is_some();
        let item = match assistant {
            Some(item) => CodexItem::Assistant {
                phase: phase.map(str::to_owned),
                completion: item.completed_text.map(|text| AssistantCompletion {
                    reported_phase: reported_phase.map(str::to_owned),
                    text: text.to_owned(),
                    display: None,
                }),
            },
            None => CodexItem::Other,
        };
        self.items.insert(id.to_owned(), item);
        self.item_bytes = item_bytes;
        Ok(false)
    }

    fn final_candidates(&self) -> impl Iterator<Item = Option<&AssistantCompletion>> {
        self.items.values().filter_map(|item| match item {
            CodexItem::Assistant { phase, completion }
                if !self.has_phase || phase.as_deref() == Some("final_answer") =>
            {
                Some(completion.as_ref())
            }
            _ => None,
        })
    }

    fn final_completion(&self) -> Option<&AssistantCompletion> {
        let mut candidates = self.final_candidates().flatten();
        let answer = candidates.next()?;
        candidates.next().is_none().then_some(answer)
    }

    fn final_text(&self) -> Option<&str> {
        self.final_completion()
            .map(|completion| completion.text.as_str())
    }

    fn set_display(&mut self, id: &str, display: String) {
        let Some(CodexItem::Assistant {
            completion: Some(completion),
            ..
        }) = self.items.get_mut(id)
        else {
            return;
        };
        if display != completion.text {
            completion.display = Some(display);
        }
    }
}

/// App Server assistant items on one acknowledged turn, under the exec final-item rule.
pub(crate) struct CodexTurnAnswer(CodexAuthority);

impl CodexTurnAnswer {
    pub(crate) fn new(thread: &str, turn: &str) -> Result<Self, Failure> {
        CodexAuthority::acknowledged(thread, turn).map(Self)
    }

    /// Observe `item/started` or `item/completed`; true for an identical replay.
    pub(crate) fn observe(
        &mut self,
        method: &str,
        params: &Value,
        terminal: bool,
    ) -> Result<bool, Failure> {
        let completed = match method {
            "item/started" => false,
            "item/completed" => true,
            _ => return Ok(false),
        };
        let scope_field = |key| params.get(key).map(nonempty_text).transpose();
        let scope = CodexScope {
            thread: scope_field("threadId")?,
            turn: scope_field("turnId")?,
        };
        let item = params["item"].as_object().ok_or_else(invalid_record)?;
        let assistant = if item.get("type").and_then(Value::as_str) == Some("agentMessage") {
            Some(AssistantItem {
                phase: match item.get("phase") {
                    None | Some(Value::Null) => None,
                    Some(phase)
                        if matches!(phase.as_str(), Some("commentary" | "final_answer")) =>
                    {
                        phase.as_str()
                    }
                    Some(_) => return Err(invalid_record()),
                },
                completed_text: if completed {
                    Some(
                        item.get("text")
                            .and_then(Value::as_str)
                            .ok_or_else(invalid_record)?,
                    )
                } else {
                    None
                },
            })
        } else {
            None
        };
        let observation = match item.get("id") {
            Some(id) => CodexObservation::Item {
                id: nonempty_text(id)?,
                assistant,
            },
            None if assistant.is_none() => CodexObservation::Other,
            None => return Err(invalid_record()),
        };
        self.0.observe(scope, observation, terminal)
    }

    /// Validate a delta and return it if the assistant item can stream to callers.
    pub(crate) fn delta<'a>(
        &self,
        params: &'a Value,
        terminal: bool,
    ) -> Result<Option<(&'a str, &'a str)>, Failure> {
        let id = nonempty_text(&params["itemId"])?;
        let text = params["delta"].as_str().ok_or_else(invalid_record)?;
        if terminal {
            return Err(invalid_record());
        }
        match self.0.items.get(id) {
            Some(CodexItem::Assistant {
                phase,
                completion: None,
            }) => Ok((phase.as_deref() != Some("commentary")).then_some((id, text))),
            Some(CodexItem::Assistant { .. }) => Ok(None),
            _ => Err(Failure::protocol(
                "Codex sent a delta without a matching assistant item.",
            )),
        }
    }

    pub(crate) fn final_text(&self) -> Result<Option<&str>, Failure> {
        if self.0.items.values().any(|item| {
            matches!(
                item,
                CodexItem::Assistant {
                    completion: None,
                    ..
                }
            )
        }) {
            return Err(Failure::protocol(
                "Codex completed the turn with an unfinished assistant item.",
            ));
        }
        let mut candidates = self.0.final_candidates();
        match (candidates.next(), candidates.next()) {
            (None, _) => Ok(None),
            (Some(Some(answer)), None) => Ok(Some(&answer.text)),
            _ => Err(Failure::protocol(
                "Codex completed the turn with an incomplete or ambiguous final answer.",
            )),
        }
    }
}

fn observe_codex_exec(
    authority: &mut CodexAuthority,
    kind: &str,
    event: &Map<String, Value>,
    terminal: bool,
    turn_scope_from_start: bool,
) -> Result<bool, Failure> {
    let mut scope = CodexScope::read(event)?;
    let observation = match kind {
        "turn.started" => CodexObservation::TurnStarted,
        "item.started" | "item.updated" | "item.completed" => {
            let item = event
                .get("item")
                .and_then(Value::as_object)
                .ok_or_else(invalid_record)?;
            scope = scope.merge(CodexScope::read(item)?)?;
            let assistant = if item.get("type").and_then(Value::as_str) == Some("agent_message") {
                Some(AssistantItem {
                    phase: item.get("phase").map(nonempty_text).transpose()?,
                    completed_text: if kind == "item.completed" {
                        Some(
                            item.get("text")
                                .and_then(Value::as_str)
                                .ok_or_else(invalid_record)?,
                        )
                    } else {
                        None
                    },
                })
            } else {
                None
            };
            match item.get("id") {
                Some(id) => CodexObservation::Item {
                    id: nonempty_text(id)?,
                    assistant,
                },
                None if assistant.is_none() => CodexObservation::Other,
                None => return Err(invalid_record()),
            }
        }
        _ => CodexObservation::Other,
    };
    if turn_scope_from_start && kind != "turn.started"
        && scope.turn.is_some() && authority.turn.is_none()
    {
        return Err(Failure::protocol(
            "Codex supplied a turn ID that was absent from turn.started.",
        ));
    }
    authority.observe(scope, observation, terminal)
}

fn nonempty_text(value: &Value) -> Result<&str, Failure> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(invalid_record)
}

pub(crate) fn output_invalid() -> Failure {
    Failure::new(
        "output_invalid",
        "The CLI did not return valid structured output.",
    )
}

type ClaudeSlot = (usize, usize);

#[derive(Default)]
struct ClaudeText {
    id: Option<BlockId>,
    source: String,
    shown: String,
    streamed: bool,
    completed: bool,
}

struct ClaudeOpen {
    index: Option<usize>,
    slot: Option<ClaudeSlot>,
    draft: Option<String>,
    ended: bool,
}

#[derive(Default)]
struct ClaudeEdit {
    replace: bool,
    record: ReportRecord,
}

#[derive(Clone, Copy)]
struct ClaudeCompletion {
    slot: ClaudeSlot,
    width: usize,
    text_count: usize,
}

struct CappedClaudeCompletion {
    message: Option<String>,
    width: usize,
    complete_text: bool,
    text: Vec<(usize, String)>,
}

struct ClaudeReports {
    parser: ReportParser,
    message: Option<String>,
    open: Option<ClaudeOpen>,
    messages: HashMap<String, usize>,
    completions: HashMap<[u8; 36], Option<ClaudeCompletion>>,
    capped_completions: HashMap<[u8; 36], CappedClaudeCompletion>,
    blocks: BTreeMap<ClaudeSlot, ClaudeText>,
    next_group: usize,
    frozen: bool,
    metadata_bytes: usize,
    source_bytes: usize,
}

impl ClaudeReports {
    fn new(parser: ReportParser) -> Self {
        Self {
            parser,
            message: None,
            open: None,
            messages: HashMap::new(),
            completions: HashMap::new(),
            capped_completions: HashMap::new(),
            blocks: BTreeMap::new(),
            next_group: 0,
            frozen: false,
            metadata_bytes: 0,
            source_bytes: 0,
        }
    }

    fn charge_metadata(&mut self, added: usize) -> Result<(), Failure> {
        self.metadata_bytes += added;
        if self.metadata_bytes > crate::run::operation::MAX_ANSWER_BYTES {
            return Err(Failure::protocol(
                "Claude exceeded the answer block metadata limit.",
            ));
        }
        Ok(())
    }

    fn slot(&mut self, id: Option<BlockId>) -> Result<ClaudeSlot, Failure> {
        let slot = if let Some(id) = &id {
            let group = match self.messages.get(&id.message) {
                Some(&group) => group,
                None => {
                    self.charge_metadata(
                        std::mem::size_of::<(String, usize)>() + id.message.len(),
                    )?;
                    let group = self.next_group;
                    self.next_group += 1;
                    self.messages.insert(id.message.clone(), group);
                    group
                }
            };
            (group, id.index)
        } else {
            let group = self.next_group;
            self.next_group += 1;
            (group, 0)
        };
        if !self.blocks.contains_key(&slot) {
            self.charge_metadata(
                std::mem::size_of::<(ClaudeSlot, ClaudeText)>()
                    + id.as_ref().map_or(0, |id| id.message.len()),
            )?;
            self.blocks.insert(
                slot,
                ClaudeText {
                    id,
                    ..ClaudeText::default()
                },
            );
        }
        Ok(slot)
    }

    fn charge_source(&mut self, added: usize, replaced: usize) -> Result<(), Failure> {
        let next = self.source_bytes - replaced + added;
        check_answer_bytes(next, crate::run::operation::MAX_ANSWER_BYTES)?;
        self.source_bytes = next;
        Ok(())
    }

    fn publish(&self, mut edit: ClaudeEdit, record: &mut ReportRecord) {
        if edit.replace {
            edit.record
                .events
                .retain(|part| matches!(part, ReportOutput::Report(_)));
            edit.record.events.push(ReportOutput::Snapshot(
                self.blocks
                    .values()
                    .map(|block| block.shown.as_str())
                    .collect(),
            ));
        }
        record.original_answer_bytes += edit.record.original_answer_bytes;
        record.events.append(&mut edit.record.events);
    }

    fn apply(&mut self, slot: ClaudeSlot, parts: Vec<ReportOutput>, edit: &mut ClaudeEdit) {
        let tail = self
            .blocks
            .last_key_value()
            .is_some_and(|(key, _)| *key == slot);
        let shown = &mut self.blocks.get_mut(&slot).expect("known block").shown;
        for part in parts {
            match part {
                ReportOutput::Delta(text) => {
                    shown.push_str(&text);
                    edit.replace |= !tail;
                    if !edit.replace {
                        edit.record.events.push(ReportOutput::Delta(text));
                    }
                }
                ReportOutput::Snapshot(text) if *shown != text => {
                    *shown = text;
                    edit.replace = true;
                }
                ReportOutput::Snapshot(_) => {}
                report => edit.record.events.push(report),
            }
        }
    }

    fn flush(&mut self, edit: &mut ClaudeEdit) {
        let parts = self.parser.interrupt();
        if let Some(open) = &mut self.open
            && let Some(slot) = open.slot
        {
            let draft = open.draft.take().filter(|draft| !draft.is_empty());
            self.apply(slot, parts, edit);
            if let Some(draft) = draft {
                self.blocks
                    .get_mut(&slot)
                    .expect("known block")
                    .source
                    .push_str(&draft);
                self.apply(slot, vec![ReportOutput::Delta(draft)], edit);
            }
        }
    }

    fn close(&mut self, edit: &mut ClaudeEdit) {
        self.flush(edit);
        self.open = None;
    }

    fn freeze(&mut self, edit: &mut ClaudeEdit) {
        if !self.frozen {
            self.flush(edit);
            self.frozen = true;
        }
    }

    fn append(&mut self, text: &str, edit: &mut ClaudeEdit) -> Result<(), Failure> {
        if text.is_empty() {
            return Ok(());
        }
        self.charge_source(text.len(), 0)?;
        if let Some(open) = &mut self.open
            && let Some(slot) = open.slot
        {
            if let Some(draft) = &mut open.draft {
                draft.push_str(text);
                return Ok(());
            }
            let parts = self.parser.append(text)?;
            self.blocks
                .get_mut(&slot)
                .expect("known block")
                .source
                .push_str(text);
            self.apply(slot, parts, edit);
        }
        Ok(())
    }

    fn start_block(
        &mut self,
        index: Option<usize>,
        text: bool,
        edit: &mut ClaudeEdit,
    ) -> Result<(), Failure> {
        if self.open.as_ref().is_some_and(|open| !open.ended) {
            self.freeze(edit);
        }
        self.close(edit);
        let mut open = ClaudeOpen {
            index,
            slot: None,
            draft: None,
            ended: false,
        };
        if text {
            let id = self
                .message
                .clone()
                .zip(index)
                .map(|(message, index)| BlockId { message, index });
            if id.is_none() {
                self.freeze(edit);
            }
            let slot = self.slot(id.clone())?;
            self.blocks.get_mut(&slot).expect("known block").streamed = true;
            if !self.frozen {
                if self.blocks[&slot].source.is_empty() {
                    self.parser.begin(id);
                } else {
                    // A replay's deltas are provisional until its own completion arrives.
                    open.draft = Some(String::new());
                }
            }
            open.slot = Some(slot);
        }
        self.open = Some(open);
        Ok(())
    }

    fn stream(
        &mut self,
        event: &Map<String, Value>,
        record: &mut ReportRecord,
        remaining: usize,
    ) -> Result<(), Failure> {
        let mut edit = ClaudeEdit::default();
        let index = event
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        match event.get("type").and_then(Value::as_str) {
            Some("message_start" | "message_stop") => {
                if event["type"] == "message_start"
                    && self.open.as_ref().is_some_and(|open| !open.ended)
                {
                    self.freeze(&mut edit);
                }
                self.close(&mut edit);
                self.message = event
                    .get("message")
                    .filter(|_| event["type"] == "message_start")
                    .and_then(message_id)
                    .map(str::to_owned);
                if self.message.is_none() && event["type"] == "message_start" {
                    self.freeze(&mut edit);
                }
            }
            Some("content_block_start") => {
                let block = event.get("content_block").unwrap_or(&Value::Null);
                let is_text = block["type"] == "text";
                let initial = block["text"].as_str().filter(|_| is_text);
                let bytes = initial.map_or(0, str::len);
                check_answer_bytes(bytes, remaining)?;
                self.start_block(index, is_text, &mut edit)?;
                if let Some(text) = initial {
                    self.append(text, &mut edit)?;
                }
                edit.record.original_answer_bytes = bytes;
            }
            Some("content_block_delta")
                if let Some(delta) = event.get("delta")
                    && delta["type"] == "text_delta"
                    && let Some(text) = delta["text"].as_str() =>
            {
                if self.open.as_ref().is_some_and(|open| {
                    index.is_some() && open.index == index && open.slot.is_none()
                }) {
                    return Ok(());
                }
                check_answer_bytes(text.len(), remaining)?;
                if self
                    .open
                    .as_ref()
                    .is_none_or(|open| open.ended || open.slot.is_none() || open.index != index)
                {
                    self.freeze(&mut edit);
                    self.close(&mut edit);
                    let slot = self.slot(None)?;
                    self.open = Some(ClaudeOpen {
                        index,
                        slot: Some(slot),
                        draft: None,
                        ended: false,
                    });
                }
                self.append(text, &mut edit)?;
                edit.record.original_answer_bytes = text.len();
            }
            Some("content_block_stop") if let Some(open) = &mut self.open => {
                if index.is_some() && open.index == index {
                    open.ended = true;
                    if let Some(slot) = open.slot {
                        let parts = self.parser.complete()?;
                        self.apply(slot, parts, &mut edit);
                    }
                } else {
                    self.freeze(&mut edit);
                    self.close(&mut edit);
                }
            }
            _ => {}
        }
        self.publish(edit, record);
        Ok(())
    }

    fn assistant(
        &mut self,
        event: &Map<String, Value>,
        record: &mut ReportRecord,
        remaining: usize,
        close_unmatched: bool,
    ) -> Result<(), Failure> {
        let mut edit = ClaudeEdit::default();
        let message = event.get("message").unwrap_or(&Value::Null);
        let Some(blocks) = message["content"].as_array() else {
            self.freeze(&mut edit);
            self.publish(edit, record);
            return Ok(());
        };
        let text_blocks = || {
            blocks.iter().enumerate().filter_map(|(index, block)| {
                block["text"]
                    .as_str()
                    .filter(|_| block["type"] == "text")
                    .map(|text| (index, text))
            })
        };
        let text_count = text_blocks().count();
        let complete_text = blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .count()
            == text_count;
        let id = message_id(message);
        let uuid = event
            .get("uuid")
            .and_then(Value::as_str)
            .filter(|uuid| is_session_id(uuid))
            .and_then(|uuid| <[u8; 36]>::try_from(uuid.as_bytes()).ok());
        let bytes = text_blocks().map(|(_, text)| text.len()).sum();
        if close_unmatched && let Some(uuid) = uuid {
            if let Some(prior) = self.capped_completions.get(&uuid) {
                if prior.complete_text == complete_text
                    && prior.message.as_deref() == id && prior.width == blocks.len()
                    && prior.text.len() == text_count
                    && prior.text.iter().zip(text_blocks()).all(|((stored_index, stored), (index, text))| {
                        *stored_index == index && stored == text
                    })
                {
                    return Ok(());
                }
                return Err(Failure::protocol("Claude changed a completed assistant record."));
            }
            check_answer_bytes(bytes, remaining)?;
            self.charge_metadata(
                std::mem::size_of::<([u8; 36], CappedClaudeCompletion)>()
                    + id.map_or(0, str::len) + bytes
                    + text_count * std::mem::size_of::<(usize, String)>(),
            )?;
            self.capped_completions.insert(uuid, CappedClaudeCompletion {
                message: id.map(str::to_owned),
                width: blocks.len(),
                complete_text,
                text: text_blocks().map(|(index, text)| (index, text.to_owned())).collect(),
            });
        }
        check_answer_bytes(bytes, remaining)?;
        edit.record.original_answer_bytes = bytes;
        if !complete_text {
            self.freeze(&mut edit);
        }
        let prior = uuid.and_then(|uuid| self.completions.get(&uuid).copied());
        if let Some(prior) = prior {
            let replay = prior.is_some_and(|prior| {
                complete_text
                    && id.and_then(|id| self.messages.get(id)) == Some(&prior.slot.0)
                    && blocks.len() == prior.width
                    && text_count == prior.text_count
                    && text_blocks().all(|(index, text)| {
                        let key = if blocks.len() == 1 {
                            prior.slot
                        } else {
                            (prior.slot.0, index)
                        };
                        self.blocks
                            .get(&key)
                            .is_some_and(|block| block.source == text)
                    })
            });
            self.freeze(&mut edit);
            if replay {
                self.publish(edit, record);
                return Ok(());
            }
        } else if !close_unmatched && let Some(uuid) = uuid {
            self.charge_metadata(std::mem::size_of::<([u8; 36], Option<ClaudeCompletion>)>())?;
            self.completions.insert(uuid, None);
        }
        if text_count == 0 {
            self.publish(edit, record);
            return Ok(());
        }
        let native_index = self
            .open
            .as_ref()
            .filter(|open| open.slot.is_some())
            .and_then(|open| open.index);
        let singleton = blocks.len() == 1;
        if close_unmatched && singleton && uuid.is_some() && id != self.message.as_deref()
            && let Some((group, (_, text))) = id.and_then(|id| self.messages.get(id).copied())
                .zip(text_blocks().next())
        {
            let mut candidates = self.blocks.range((group, 0)..=(group, usize::MAX))
                .filter(|(_, block)| block.streamed && !block.completed);
            let candidate = candidates.next().map(|(&slot, block)| (slot, block.source.len()));
            if candidates.next().is_some() {
                // There is no native block index on this singleton.
                return Ok(());
            }
            if let Some((slot, previous_bytes)) = candidate {
                // This snapshot completes a closed message. Keep the active
                // message's parser and draft open for its next stream record.
                self.charge_source(text.len(), previous_bytes)?;
                let block = self.blocks.get_mut(&slot).expect("known block");
                block.source = text.to_owned();
                block.completed = true;
                self.apply(slot, vec![ReportOutput::Snapshot(text.to_owned())], &mut edit);
                self.publish(edit, record);
                return Ok(());
            }
        }
        let singleton_index_known = native_index.is_some()
            && self.message.as_deref() == id;
        let associated = complete_text
            && id.is_some()
            && self
                .message
                .as_deref()
                .is_none_or(|active| Some(active) == id)
            && uuid.is_some()
            && prior.is_none()
            && (!singleton || singleton_index_known)
            && (singleton
                || native_index.is_none_or(|index| text_blocks().any(|(i, _)| i == index)));
        if !associated {
            self.freeze(&mut edit);
            if close_unmatched {
                // Later deltas cannot amend a block preceding this snapshot.
                self.close(&mut edit);
            }
        }
        let mut completion = None;
        for (index, text) in text_blocks() {
            let block_id = id.filter(|_| associated).map(|message| BlockId {
                message: message.to_owned(),
                index: if singleton {
                    native_index.expect("associated singleton")
                } else {
                    index
                },
            });
            let slot = self.slot(block_id.clone())?;
            let draft = self
                .open
                .as_mut()
                .filter(|open| open.slot == Some(slot))
                .and_then(|open| open.draft.take());
            self.charge_source(
                text.len(),
                self.blocks[&slot].source.len() + draft.as_ref().map_or(0, String::len),
            )?;
            let parts = if !self.frozen {
                self.parser.replace(block_id, text)?
            } else {
                vec![ReportOutput::Snapshot(text.to_owned())]
            };
            let block = self.blocks.get_mut(&slot).expect("known block");
            block.source = text.to_owned();
            block.completed = true;
            self.apply(slot, parts, &mut edit);
            completion.get_or_insert(slot);
        }
        if associated {
            if !close_unmatched && let Some((uuid, slot)) = uuid.zip(completion) {
                self.completions.insert(
                    uuid,
                    Some(ClaudeCompletion {
                        slot,
                        width: blocks.len(),
                        text_count,
                    }),
                );
            }
            self.close(&mut edit);
        }
        self.publish(edit, record);
        Ok(())
    }

    fn interrupt(&mut self) -> Vec<ReportOutput> {
        let mut record = ReportRecord::default();
        let mut edit = ClaudeEdit::default();
        self.close(&mut edit);
        self.publish(edit, &mut record);
        record.events
    }
}

fn message_id(message: &Value) -> Option<&str> {
    message["id"].as_str().filter(|id| !id.is_empty())
}

enum ReportAdapter {
    Claude(Box<ClaudeReports>),
    Codex(Box<ReportParser>),
}

/// The ordered updates and source bytes accepted for one native record.
#[derive(Default)]
pub(crate) struct ReportRecord {
    pub(crate) original_answer_bytes: usize,
    pub(crate) events: Vec<ReportOutput>,
}

/// Interprets native events without exporting raw diagnostics or reasoning.
const CLAUDE_WEB_SEARCH: &str = "WebSearch";

pub struct Decoder {
    collect_usage: bool,
    exec_scope: ExecScope,
    pub(crate) usage_summary: Option<RunUsage>,
    pub(crate) tool_inventory: Option<crate::rules::tool_inventory::ToolInventory>,
    provider: Provider,
    permissions: Permission,
    pub text: Option<String>,
    pub native_session_id: Option<String>,
    pub actual_model: Option<String>,
    pub usage: Option<Map<String, Value>>,
    pub error: Option<Failure>,
    pub hint: Option<Failure>,
    pub terminal: bool,
    claude_initialized: bool,
    max_turns: Option<i32>,
    capped_answer: Option<Box<ClaudeReports>>,
    pub(crate) turn_cutoff: bool,
    app_tools: bool,
    native_web_search: bool,
    output_schema: bool,
    codex_authority: Option<CodexAuthority>,
    reports: Option<ReportAdapter>,
    report_record: ReportRecord,
    pub(crate) schema_payload: Option<String>,
    /// The provider reported that the session started.
    started: bool,
    persistent: bool,
    resume: Option<String>,
}

fn tool_label(name: Option<&str>) -> &str {
    name.filter(|name| {
        name.len() <= 64
            && name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
    .unwrap_or("unknown_tool")
}

fn invalid_record() -> Failure {
    Failure::protocol("The CLI sent an invalid event record.")
}

fn claude_turn_failed() -> Failure {
    Failure::new("provider_error", "Claude reported a failed turn.")
}

impl Decoder {
    pub fn new(provider: Provider, permissions: Permission) -> Self {
        Self {
            provider,
            permissions,
            collect_usage: false,
            exec_scope: ExecScope::default(),
            usage_summary: None,
            tool_inventory: None,
            text: None,
            native_session_id: None,
            actual_model: None,
            usage: None,
            error: None,
            hint: None,
            terminal: false,
            claude_initialized: false,
            max_turns: None,
            capped_answer: None,
            turn_cutoff: false,
            app_tools: false,
            native_web_search: false,
            output_schema: false,
            codex_authority: None,
            reports: None,
            report_record: ReportRecord::default(),
            schema_payload: None,
            started: false,
            persistent: false,
            resume: None,
        }
    }

    /// A decoder for a persistent run, which keeps every session ID it
    /// observes, and that resumes `resume` when given.
    pub fn persistent(self, persistent: bool, resume: Option<&str>) -> Self {
        Self {
            persistent,
            resume: resume.map(str::to_owned),
            ..self
        }
    }

    pub(crate) fn collect_usage(mut self, enabled: bool) -> Self {
        self.collect_usage = enabled;
        self
    }

    pub(crate) fn expect_max_turns(mut self, limit: Option<i32>) -> Self {
        self.max_turns = limit;
        // Capped print runs need the same native message/block reconciliation
        // as reports. A parser without a spec keeps all answer text as prose.
        self.capped_answer = limit.map(|_| Box::new(ClaudeReports::new(
            ReportParser::new(None, crate::run::operation::MAX_ANSWER_BYTES),
        )));
        self
    }

    /// Accept Claude's synthetic result tool only on a schema launch.
    pub(crate) fn enable_output_schema(&mut self) {
        self.output_schema = true;
        self.enable_codex_authority();
    }

    fn enable_codex_authority(&mut self) {
        if self.provider == Provider::Codex {
            self.codex_authority = Some(CodexAuthority {
                thread: self.resume.clone(),
                ..CodexAuthority::default()
            });
        }
    }

    /// Interpret task reports only on the opt-in route.
    pub(crate) fn enable_reports(&mut self, spec: ReportSpec) {
        let parser = ReportParser::new(Some(spec), crate::run::operation::MAX_ANSWER_BYTES);
        self.enable_codex_authority();
        self.reports = Some(match self.provider {
            Provider::Claude => ReportAdapter::Claude(Box::new(ClaudeReports::new(parser))),
            Provider::Codex => ReportAdapter::Codex(Box::new(parser)),
        });
    }

    pub(crate) fn take_report_record(&mut self) -> ReportRecord {
        std::mem::take(&mut self.report_record)
    }

    /// Preserve pending prose when the runner stops processing native records.
    pub(crate) fn interrupt_reports(&mut self) -> Vec<ReportOutput> {
        match &mut self.reports {
            Some(ReportAdapter::Claude(claude)) => claude.interrupt(),
            _ => Vec::new(),
        }
    }

    /// Classify a provider diagnostic for this run, if recognized. Only the
    /// provider's own report, before the session started, that it found no
    /// session with the requested ID ends `session_not_found`.
    pub fn recognize(&self, diagnostic: &str) -> Option<Failure> {
        self.recognize_missing_session(diagnostic)
            .or_else(|| recognized_error(diagnostic))
    }

    fn recognize_missing_session(&self, diagnostic: &str) -> Option<Failure> {
        self.resume
            .as_deref()
            .filter(|_| !self.started)
            .and_then(|id| missing_session_failure(self.provider, diagnostic, id))
    }

    pub(crate) fn recognize_run_stderr(&self, diagnostic: &str) -> Option<Failure> {
        if self.provider == Provider::Claude && self.output_schema {
            return self.recognize_missing_session(diagnostic)
                .or_else(|| claude_api_diagnostic(diagnostic));
        }
        self.recognize(diagnostic)
    }

    /// Record that the session started. A not-found hint from before the
    /// start no longer describes this run.
    fn start(&mut self) {
        self.started = true;
        if self.hint.as_ref().map(|hint| hint.code) == Some("session_not_found") {
            self.hint = None;
        }
    }

    pub(crate) fn require_web_search(&mut self) {
        self.native_web_search = true;
    }

    fn restricted_tool_failure(
        &self,
        message: &'static str,
        name: Option<&str>,
        reason: &'static str,
    ) -> Failure {
        if !self.native_web_search {
            return Failure::new("permission_denied", message);
        }
        let tool = tool_label(name);
        Failure::new("permission_denied", format!("{message} Tool: {tool}.")).with_native_tool(
            tool,
            reason,
            "Review the CLI's effective tools and permissions before retrying.",
        )
    }

    pub(crate) fn attest_app_init(&mut self, id: &str, model: &str) {
        self.start();
        self.claude_initialized = true;
        self.native_session_id = Some(id.to_owned());
        self.actual_model = Some(model.to_owned());
        self.app_tools = true;
    }

    fn allows_claude_tool(&self, name: &str) -> bool {
        if self.app_tools {
            // The app_tools driver checks every tool record before decoding it.
            return true;
        }
        if self.output_schema && name == "StructuredOutput" {
            return true;
        }
        let tools: &[&str] = match self.permissions {
            Permission::WorkspaceRead => &CLAUDE_READ_TOOLS,
            Permission::PromptOnly => &[],
        };
        tools.contains(&name) || (self.native_web_search && name == CLAUDE_WEB_SEARCH)
    }

    pub fn decode(&mut self, record: &[u8]) -> Result<Decoded, Failure> {
        self.decode_record(record, crate::run::operation::MAX_ANSWER_BYTES)
    }

    /// Check the native text against the run budget before editing report state.
    pub(crate) fn decode_with_report_budget(
        &mut self,
        record: &[u8],
        remaining: usize,
    ) -> Result<Decoded, Failure> {
        self.decode_record(record, remaining)
    }

    fn decode_record(&mut self, record: &[u8], remaining: usize) -> Result<Decoded, Failure> {
        let text = std::str::from_utf8(record).map_err(|_| invalid_record())?;
        let shape = match self.provider {
            Provider::Codex => &CODEX_EVENT,
            Provider::Claude => &CLAUDE_EVENT,
        };
        let shape = if self.output_schema {
            match self.provider {
                Provider::Codex => &IDENTIFIED_CODEX_EVENT,
                Provider::Claude => &SCHEMA_CLAUDE_EVENT,
            }
        } else {
            shape
        };
        let shape = if self.reports.is_some() {
            match self.provider {
                Provider::Codex => &IDENTIFIED_CODEX_EVENT,
                Provider::Claude => &REPORT_CLAUDE_EVENT,
            }
        } else {
            shape
        };
        let native_tools = self.provider == Provider::Claude && self.native_web_search;
        let shape = if native_tools {
            &NATIVE_CLAUDE_EVENT
        } else if self.capped_answer.is_some() {
            &CAPPED_CLAUDE_EVENT
        } else {
            shape
        };
        let accounting: &[(_, _)] = match (self.collect_usage || self.max_turns.is_some(), self.provider) {
            (false, _) => &[],
            (true, Provider::Codex) if self.codex_authority.is_none() =>
                &[("turn_id", Shape::AccountingId), ("item", ACCOUNTED_CODEX_ITEM)],
            (true, Provider::Codex) => &[],
            (true, Provider::Claude) => &[
                ("agent_id", Shape::Leaf), ("isReplay", Shape::Leaf), ("num_turns", Shape::Count),
            ],
        };
        let strict = native_tools || self.max_turns.is_some();
        let Some(Value::Object(event)) = parse_projection(text, Projection { shape, accounting, strict })
        else {
            return Err(invalid_record());
        };
        let Some(kind) = event.get("type").and_then(Value::as_str).map(str::to_owned) else {
            return Err(invalid_record());
        };
        if native_tools
            && !matches!(
                kind.as_str(),
                "system"
                    | "result"
                    | "assistant"
                    | "user"
                    | "stream_event"
                    | "tool_progress"
                    | "rate_limit_event"
            )
        {
            return Err(self.restricted_tool_failure(
                "The CLI reported an unknown event kind.",
                Some(&kind),
                "unexpected_tool",
            ));
        }
        let attributed = self.provider != Provider::Claude
            || !(self.output_schema || self.reports.is_some())
            || self.claude_invocation_record(&event, event.get("session_id").and_then(Value::as_str));
        let decoded = match self.provider {
            Provider::Codex => self.codex(&kind, &event),
            Provider::Claude => self.claude(&kind, &event, attributed),
        }?;
        if self.reports.is_some() && attributed {
            return self.report_event(&kind, &event, decoded, remaining);
        }
        if self.capped_answer.is_some() {
            self.capped_claude_answer(&kind, &event, remaining)?;
        }
        Ok(decoded)
    }

    fn capped_claude_answer(
        &mut self,
        kind: &str,
        event: &Map<String, Value>,
        remaining: usize,
    ) -> Result<(), Failure> {
        if !self.claude_invocation_record(event, event.get("session_id").and_then(Value::as_str)) {
            return Ok(());
        }
        let answer = self.capped_answer.as_mut().expect("capped Claude run");
        let record = &mut self.report_record;
        if self.terminal {
            if kind == "result" && self.turn_cutoff {
                record.events.extend(answer.interrupt());
            }
            return Ok(());
        }
        if event.get("error").is_some_and(|error| !error.is_null()) {
            return Ok(());
        }
        match kind {
            "stream_event" if let Some(stream) = event.get("event").and_then(Value::as_object) => {
                answer.stream(stream, record, remaining)?;
            }
            "assistant" if event.get("message").is_some_and(|message| message["model"] != "<synthetic>") => {
                answer.assistant(event, record, remaining, true)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn report_event(
        &mut self,
        kind: &str,
        event: &Map<String, Value>,
        decoded: Decoded,
        remaining: usize,
    ) -> Result<Decoded, Failure> {
        let record = &mut self.report_record;
        match self.reports.as_mut().expect("report route") {
            ReportAdapter::Claude(claude) => {
                if kind == "result" {
                    if let Some((EventKind::AnswerSnapshot, raw)) = &decoded {
                        check_answer_bytes(raw.len(), remaining)?;
                        record.original_answer_bytes += raw.len();
                    }
                    record.events.extend(claude.interrupt());
                    if let Some((EventKind::AnswerSnapshot, raw)) = decoded {
                        let text = if claude.frozen {
                            raw
                        } else {
                            claude.parser.strip_aggregate(
                                &raw,
                                claude
                                    .blocks
                                    .values()
                                    .map(|block| (block.id.as_ref(), block.source.as_str())),
                            )
                        };
                        self.text = Some(text.clone());
                        record.events.push(ReportOutput::Snapshot(text));
                    }
                    return Ok(None);
                }
                if !self.terminal && event.get("error").is_none_or(Value::is_null) {
                    match kind {
                        "stream_event"
                            if let Some(stream) = event.get("event").and_then(Value::as_object) =>
                        {
                            claude.stream(stream, record, remaining)?
                        }
                        "assistant" => claude.assistant(event, record, remaining, false)?,
                        _ => {}
                    }
                }
                Ok(decoded.filter(|(kind, _)| *kind != EventKind::AnswerDelta))
            }
            ReportAdapter::Codex(parser) => {
                let bytes = event
                    .get("item")
                    .filter(|item| kind == "item.completed" && item["type"] == "agent_message")
                    .and_then(|item| item["text"].as_str())
                    .map_or(0, str::len);
                check_answer_bytes(bytes, remaining)?;
                let decoded = if let Some((EventKind::AnswerSnapshot, raw)) = decoded {
                    // CodexAuthority already checked the ID, scope and completion.
                    let id = event["item"]["id"]
                        .as_str()
                        .expect("checked assistant item ID");
                    let block = BlockId {
                        message: id.to_owned(),
                        index: 0,
                    };
                    let parts = parser.replace(Some(block), &raw)?;
                    let authority = self.codex_authority.as_mut().expect("report authority");
                    for part in &parts {
                        if let ReportOutput::Snapshot(display) = part {
                            authority.set_display(id, display.clone());
                            self.text = Some(display.clone());
                        }
                    }
                    record.events.extend(parts);
                    None
                } else {
                    decoded
                };
                record.original_answer_bytes += bytes;
                Ok(decoded)
            }
        }
    }

    /// Take over what the App Server turn of an image run reported.
    pub(crate) fn codex_turn(&mut self, update: TurnUpdate) -> Result<Decoded, Failure> {
        match update {
            TurnUpdate::Thread { id, model } => {
                self.start();
                self.native_session_id = Some(id);
                self.actual_model = Some(model);
            }
            TurnUpdate::Rerouted(model) => self.actual_model = model,
            TurnUpdate::Started => return Ok(Some((EventKind::Activity, "turn_started".to_owned()))),
            TurnUpdate::Usage(usage) if self.collect_usage => self.usage_summary = Some(usage),
            TurnUpdate::Usage(_) => {}
            TurnUpdate::Answered(text) => {
                self.complete()?;
                self.text = text.clone();
                return Ok(text.map(|text| (EventKind::AnswerSnapshot, text)));
            }
            TurnUpdate::Failed(failure) => {
                self.complete()?;
                self.error = Some(failure);
            }
        }
        Ok(None)
    }

    fn complete(&mut self) -> Result<(), Failure> {
        if self.terminal {
            return Err(Failure::protocol(
                "The CLI sent more than one terminal result.",
            ));
        }
        self.terminal = true;
        Ok(())
    }

    fn codex(&mut self, kind: &str, event: &Map<String, Value>) -> Result<Decoded, Failure> {
        let item = event.get("item").and_then(Value::as_object);
        let item_type = item
            .and_then(|item| item.get("type"))
            .and_then(Value::as_str);
        let check_item = matches!(kind, "item.started" | "item.completed")
            || (kind == "item.updated" && self.codex_authority.is_some());
        let activity = if check_item {
            let activity = self.codex_tool_activity(item_type)?;
            if kind == "item.updated" {
                None
            } else {
                activity
            }
        } else {
            None
        };
        // A scope or replay defect must not defer an enforceable tool refusal.
        let persistent_schema = self.output_schema && (self.persistent || self.resume.is_some());
        if persistent_schema
            && let Some(authority) = &self.codex_authority
        {
            let ordered = match kind {
                "thread.started" => self.native_session_id.is_none()
                    && !authority.turn_started && !self.terminal
                    && token(event.get("thread_id")).is_some_and(|id| {
                        is_session_id(&id) && self.resume.as_ref().is_none_or(|resume| id == *resume)
                    }),
                "turn.started" | "turn.completed" => self.native_session_id.is_some()
                    && (kind == "turn.started" || authority.turn_started),
                "item.started" | "item.updated" | "item.completed"
                    if item_type == Some("agent_message") =>
                    authority.turn_started && !self.terminal,
                _ => true,
            };
            if !ordered {
                return Err(Failure::protocol(
                    "Codex did not establish the current structured-output turn.",
                ));
            }
        }
        if let Some(authority) = &mut self.codex_authority
            && observe_codex_exec(authority, kind, event, self.terminal, persistent_schema)?
        {
            return Ok(None);
        }
        if self.collect_usage && !self.terminal
            && matches!(kind, "item.started" | "item.updated" | "item.completed")
        {
            self.exec_scope.item(kind, event);
        }
        match kind {
            "thread.started" => {
                self.start();
                self.native_session_id = token(event.get("thread_id"));
                if self.collect_usage {
                    self.exec_scope.thread(self.native_session_id.as_deref(), self.resume.as_deref());
                }
            }
            "turn.started" => {
                if self.collect_usage {
                    self.exec_scope.start(event);
                }
                self.start();
                return Ok(Some((EventKind::Activity, "turn_started".to_owned())));
            }
            "turn.completed" => {
                self.complete()?;
                self.usage = usage(event.get("usage"));
                if self.collect_usage {
                    self.usage_summary = self.exec_scope.completed(event);
                }
                if let Some(authority) = &self.codex_authority {
                    if self.output_schema {
                        self.text = authority.final_text().map(str::to_owned);
                        self.schema_payload = self.text.clone();
                    }
                    if !self.output_schema {
                        let final_text = authority.final_completion().map(|completion| {
                            completion
                                .display
                                .as_ref()
                                .unwrap_or(&completion.text)
                                .clone()
                        });
                        if self.text != final_text
                            && let Some(text) = &final_text
                        {
                            self.report_record
                                .events
                                .push(ReportOutput::Snapshot(text.clone()));
                        }
                        self.text = final_text;
                    }
                }
            }
            "turn.failed" => {
                let message = event
                    .get("error")
                    .and_then(Value::as_object)
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str);
                if self.output_schema && message.is_none() {
                    return Err(invalid_record());
                }
                self.complete()?;
                if let Some(message) = message {
                    self.error = self.recognize(message);
                }
                if self.error.is_none() {
                    self.error = Some(self.hint.clone().unwrap_or_else(|| {
                        Failure::new("provider_error", "Codex reported a failed turn.")
                    }));
                }
            }
            "error" => {
                if let Some(message) = event.get("message").and_then(Value::as_str)
                    && let Some(hint) = self.recognize(message)
                {
                    self.hint = Some(hint);
                }
            }
            "item.started" | "item.completed" => {
                if item_type == Some("agent_message") && kind == "item.completed" {
                    if self.terminal {
                        return Err(Failure::protocol(
                            "Codex sent assistant text after the turn ended.",
                        ));
                    }
                    let Some(text) = item
                        .and_then(|item| item.get("text"))
                        .and_then(Value::as_str)
                    else {
                        return Err(Failure::protocol(
                            "Codex emitted a malformed assistant message.",
                        ));
                    };
                    self.text = Some(text.to_owned());
                    return Ok(Some((EventKind::AnswerSnapshot, text.to_owned())));
                }
                let Some(activity) = activity else {
                    return Ok(None);
                };
                let suffix = if kind == "item.started" {
                    "started"
                } else {
                    "completed"
                };
                return Ok(Some((EventKind::Activity, format!("{activity}_{suffix}"))));
            }
            _ => {}
        }
        Ok(None)
    }

    fn codex_tool_activity(
        &self,
        item_type: Option<&str>,
    ) -> Result<Option<&'static str>, Failure> {
        match item_type {
            Some("command_execution") if self.permissions == Permission::WorkspaceRead => {
                Ok(Some("command"))
            }
            Some("todo_list") => Ok(Some("plan")),
            Some("agent_message" | "reasoning" | "error") => Ok(None),
            Some("command_execution" | "file_change" | "mcp_tool_call" | "web_search") => {
                Err(Failure::new(
                    "permission_denied",
                    "Codex used a tool outside the requested profile.",
                ))
            }
            _ => Ok(None),
        }
    }

    fn claude(&mut self, kind: &str, event: &Map<String, Value>, attributed: bool) -> Result<Decoded, Failure> {
        if kind == "system" && event.get("subtype").and_then(Value::as_str) == Some("init") {
            return self.claude_init(event);
        }
        if self.native_web_search
            && kind == "system"
            && event.get("subtype").and_then(Value::as_str) == Some("status")
            && event
                .get("permissionMode")
                .is_some_and(|mode| mode != "dontAsk")
        {
            return Err(self.restricted_tool_failure(
                "Claude changed the requested permission mode.",
                Some(CLAUDE_WEB_SEARCH),
                "capability_mismatch",
            ));
        }
        if self.native_web_search && kind == "tool_progress" {
            let name = event.get("tool_name").and_then(Value::as_str);
            if !name.is_some_and(|name| self.allows_claude_tool(name) || name == "web_search") {
                return Err(self.restricted_tool_failure(
                    "Claude reported progress for an unrequested tool.",
                    name,
                    "unexpected_tool",
                ));
            }
        }
        if self.native_web_search
            && kind == "system"
            && event.get("subtype").and_then(Value::as_str) == Some("task_started")
        {
            return Err(self.restricted_tool_failure(
                "Claude started an unrequested background task.",
                event.get("task_type").and_then(Value::as_str),
                "unexpected_tool",
            ));
        }
        if kind == "result" {
            // Before init the CLI can still report a primary startup failure.
            if !attributed {
                let reported_session = event.get("session_id").and_then(Value::as_str);
                let foreign = self.resume.as_deref().zip(reported_session)
                    .is_some_and(|(requested, reported)| requested != reported);
                if self.claude_initialized || foreign || !run_usage::claude_invocation(event) {
                    return Ok(None);
                }
                if event.get("is_error") == Some(&Value::Bool(false)) {
                    return Err(invalid_record());
                }
            }
            return self.claude_result(event);
        }
        // A plain legacy run only checks tool records after the registry arrives.
        if !(self.native_web_search
            || self.claude_initialized
            || self.output_schema
            || self.reports.is_some())
        {
            return Ok(None);
        }
        // Scope controls what we publish. Tool checks below apply even to
        // nested, foreign-session and replayed records.
        let primary = attributed
            && self.claude_initialized && event.get("parent_tool_use_id").is_none_or(Value::is_null);
        if kind == "stream_event" {
            let Some(stream) = event.get("event").and_then(Value::as_object) else {
                return if self.native_web_search {
                    Err(invalid_record())
                } else {
                    Ok(None)
                };
            };
            let stream_type = stream.get("type").and_then(Value::as_str);
            if self.native_web_search && stream_type == Some("message_start") {
                self.check_claude_message(stream.get("message"), false)?;
            }
            if stream_type == Some("content_block_start") {
                self.claude_tool_use(stream.get("content_block"), false)?;
            }
            if self.native_web_search
                && !matches!(
                    stream_type,
                    Some(
                        "message_start"
                            | "message_delta"
                            | "message_stop"
                            | "content_block_start"
                            | "content_block_delta"
                            | "content_block_stop"
                    )
                )
            {
                return Err(self.restricted_tool_failure(
                    "Claude reported an unknown stream event.",
                    stream_type,
                    "unexpected_tool",
                ));
            }
            if primary && self.capped_answer.is_none()
                && stream_type == Some("content_block_delta")
                && let Some(delta) = stream.get("delta").and_then(Value::as_object)
                && delta.get("type").and_then(Value::as_str) == Some("text_delta")
                && let Some(text) = delta.get("text").and_then(Value::as_str)
            {
                return Ok(Some((EventKind::AnswerDelta, text.to_owned())));
            }
        }
        if kind == "assistant" {
            if self.check_claude_message(event.get("message"), false)? && primary {
                return Ok(Some((EventKind::Activity, "tool_started".to_owned())));
            }
        } else if kind == "user" {
            if self.native_web_search {
                self.check_claude_message(event.get("message"), true)?;
            }
            if primary
                && event
                    .get("message")
                    .and_then(|message| message.get("content"))
                    .and_then(Value::as_array)
                    .is_some_and(|content| {
                        content.iter().any(|item| {
                            item.get("type").and_then(Value::as_str) == Some("tool_result")
                        })
                    })
            {
                return Ok(Some((EventKind::Activity, "tool_completed".to_owned())));
            }
        }
        Ok(None)
    }

    fn claude_init(&mut self, event: &Map<String, Value>) -> Result<Decoded, Failure> {
        let attributed_run = self.output_schema || self.reports.is_some();
        let persistent_schema = self.output_schema && (self.persistent || self.resume.is_some());
        let id = token(event.get("session_id"));
        let valid_id = id.as_deref().is_some_and(|id| !persistent_schema || is_session_id(id));
        let primary = !attributed_run || run_usage::claude_invocation(event)
            && self.resume.as_ref().is_none_or(|resume| id.as_ref() == Some(resume))
            && self.native_session_id.as_ref().is_none_or(|current| id.as_ref() == Some(current));
        if primary && !attributed_run {
            self.start();
        }
        if primary && self.persistent && !self.claude_initialized && (!persistent_schema || valid_id) {
            // A persistent session exists even when this launch is refused,
            // so the caller gets its ID with the refusal.
            self.native_session_id = id.clone();
        }
        let tools = event.get("tools").and_then(Value::as_array);
        let servers = event.get("mcp_servers").and_then(Value::as_array);
        let invalid_capabilities = || {
            if self.native_web_search {
                self.restricted_tool_failure(
                    "Claude sent invalid tool capability metadata.",
                    Some(CLAUDE_WEB_SEARCH),
                    "capability_mismatch",
                )
            } else {
                Self::invalid_capabilities()
            }
        };
        let (Some(tools), Some(servers)) = (tools, servers) else {
            return Err(invalid_capabilities());
        };
        if !tools.iter().all(Value::is_string) {
            return Err(invalid_capabilities());
        }
        if let Some(tool) = tools
            .iter()
            .filter_map(Value::as_str)
            .find(|tool| !self.allows_claude_tool(tool))
        {
            return Err(self.restricted_tool_failure(
                "Claude exposed tools outside the requested profile.",
                Some(tool),
                "capability_mismatch",
            ));
        }
        if !servers.is_empty() {
            return Err(self.restricted_tool_failure(
                "Claude loaded an unexpected tool server.",
                Some("mcp"),
                "capability_mismatch",
            ));
        }
        if self.native_web_search
            && (event.get("permissionMode").and_then(Value::as_str) != Some("dontAsk")
                || tools
                    .iter()
                    .filter(|tool| *tool == CLAUDE_WEB_SEARCH)
                    .count()
                    != 1)
        {
            return Err(invalid_capabilities());
        }
        if !primary {
            return Ok(None);
        }
        if self.claude_initialized || attributed_run && !valid_id {
            return Err(invalid_capabilities());
        }
        self.start();
        self.native_session_id = id;
        self.actual_model = event
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| is_model_token(Provider::Claude, model))
            .map(str::to_owned);
        self.tool_inventory = crate::rules::tool_inventory::ToolInventory::from_init(&Value::Object(event.clone()));
        self.claude_initialized = true;
        Ok(Some((EventKind::Activity, "turn_started".to_owned())))
    }

    fn invalid_capabilities() -> Failure {
        Failure::protocol("Claude sent invalid tool capability metadata.")
    }

    fn claude_invocation_record(&self, event: &Map<String, Value>, session: Option<&str>) -> bool {
        self.claude_initialized
            && session.is_some()
            && session == self.native_session_id.as_deref()
            && self.resume.as_deref().is_none_or(|resume| Some(resume) == session)
            && run_usage::claude_invocation(event)
    }

    fn claude_result(&mut self, event: &Map<String, Value>) -> Result<Decoded, Failure> {
        let schema_failure = if self.output_schema {
            self.claude_schema_failure(event)?
        } else {
            None
        };
        self.complete()?;
        // The print invocation submits one text input and does not request
        // replay. Correlate with the init before updating the legacy identity.
        let result_id = token(event.get("session_id"));
        let attributable = self.claude_invocation_record(event, result_id.as_deref());
        if self.collect_usage
            && attributable
            && event.get("subtype").and_then(Value::as_str).is_some()
            && event.get("is_error").and_then(Value::as_bool).is_some()
        {
            let mut summary = RunUsage::claude(event);
            if self.permissions == Permission::PromptOnly && !self.native_web_search && !self.output_schema && !self.app_tools {
                summary.tool_calls = Some(0);
            }
            self.usage_summary = Some(summary);
        }
        if !(self.output_schema || self.reports.is_some()) {
            self.native_session_id = result_id.or(self.native_session_id.take());
        }
        self.usage = usage(event.get("usage"));
        if let Some(failure) = schema_failure {
            self.error = Some(failure);
            return Ok(None);
        }
        let text = event.get("result");
        let subtype = event.get("subtype");
        let is_error = event.get("is_error");
        if let Some(max_turns) = self.max_turns {
            let turns = event.get("num_turns").and_then(Value::as_u64);
            let bound = max_turns as u64;
            let subtype = subtype.and_then(Value::as_str);
            // Claude can count one extra turn in the terminal cutoff record.
            let cutoff_count = subtype == Some("error_max_turns")
                && event.get("terminal_reason").and_then(Value::as_str) == Some("max_turns")
                && turns == Some(bound + 1);
            if turns.is_some_and(|turns| turns > bound) && !cutoff_count {
                return Err(Failure::protocol("Claude reported more turns than the requested limit."));
            }
            match subtype {
                Some("error_max_turns") => {
                    if !attributable || is_error != Some(&Value::Bool(true))
                        || (turns != Some(bound) && !cutoff_count)
                    {
                        return Err(Failure::protocol("Claude emitted an invalid native turn cutoff."));
                    }
                    self.turn_cutoff = true;
                    return Ok(None);
                }
                Some("success") if is_error == Some(&Value::Bool(false))
                    && (!attributable || !turns.is_some_and(|turns| turns > 0)) =>
                {
                    return Err(Failure::protocol("Claude did not confirm the requested turn limit."));
                }
                _ => {}
            }
        }
        let failed_subtype = subtype
            .and_then(Value::as_str)
            .is_some_and(|subtype| subtype != "success");
        if is_error == Some(&Value::Bool(true)) || failed_subtype {
            let mut hint = text
                .and_then(Value::as_str)
                .and_then(|text| self.recognize(text));
            if hint.is_none()
                && let Some(errors) = event.get("errors").and_then(Value::as_array)
            {
                hint = errors
                    .iter()
                    .filter_map(Value::as_str)
                    .find_map(|error| self.recognize(error));
            }
            self.error = Some(hint.unwrap_or_else(claude_turn_failed));
            return Ok(None);
        }
        let Some(text) = text.and_then(Value::as_str).filter(|_| {
            subtype.and_then(Value::as_str) == Some("success")
                && is_error == Some(&Value::Bool(false))
        }) else {
            return Err(Failure::protocol(
                "Claude emitted a malformed terminal result.",
            ));
        };
        if !self.claude_initialized {
            let message = "Claude did not report its tool capabilities.";
            return Err(if self.native_web_search {
                self.restricted_tool_failure(message, Some(CLAUDE_WEB_SEARCH), "capability_missing")
            } else {
                Failure::protocol(message)
            });
        }
        if self.output_schema {
            self.schema_payload = event
                .get("structured_output")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        self.text = Some(text.to_owned());
        Ok(Some((EventKind::AnswerSnapshot, text.to_owned())))
    }

    fn claude_schema_failure(
        &self,
        event: &Map<String, Value>,
    ) -> Result<Option<Failure>, Failure> {
        let subtype = nonempty_text(event.get("subtype").ok_or_else(invalid_record)?)?;
        let is_error = event
            .get("is_error")
            .and_then(Value::as_bool)
            .ok_or_else(invalid_record)?;
        let status = match event.get("api_error_status") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_u64().ok_or_else(invalid_record)?),
        };
        let text = event.get("result");
        if subtype == "success" {
            let text = text.and_then(Value::as_str).ok_or_else(invalid_record)?;
            if is_error {
                return Ok(Some(
                    self.recognize_missing_session(text)
                        .or_else(|| status.and_then(claude_api_status))
                        .or_else(|| claude_api_diagnostic(text))
                        .unwrap_or_else(claude_turn_failed),
                ));
            }
            return if self.claude_initialized {
                Ok(None)
            } else {
                Err(invalid_record())
            };
        }
        if !is_error || text.is_some_and(|value| !value.is_string()) {
            return Err(invalid_record());
        }
        let retry = subtype == CLAUDE_SCHEMA_RETRIES;
        let errors = match event.get("errors") {
            Some(Value::Array(errors)) if errors.iter().all(Value::is_string) => errors.as_slice(),
            None if !retry => &[],
            _ => return Err(invalid_record()),
        };
        let error_lines = || errors.iter().filter_map(Value::as_str);
        let failure = text.and_then(Value::as_str).into_iter().chain(error_lines())
            .find_map(|text| self.recognize_missing_session(text))
            .or_else(|| status.and_then(claude_api_status))
            .or_else(|| text.filter(|_| !retry).and_then(Value::as_str).into_iter()
                .chain(error_lines()).find_map(claude_api_diagnostic));
        Ok(Some(failure.unwrap_or_else(|| {
            if retry {
                output_invalid()
            } else {
                claude_turn_failed()
            }
        })))
    }

    fn check_claude_message(
        &self,
        message: Option<&Value>,
        allow_tool_result: bool,
    ) -> Result<bool, Failure> {
        if self.native_web_search && !message.is_some_and(Value::is_object) {
            return Err(invalid_record());
        }
        let Some(content) = message.and_then(|message| message.get("content")) else {
            return Ok(false);
        };
        let Some(blocks) = content.as_array() else {
            return self.claude_tool_use(None, allow_tool_result);
        };
        let mut used_tool = false;
        for block in blocks {
            used_tool |= self.claude_tool_use(Some(block), allow_tool_result)?;
        }
        Ok(used_tool)
    }

    fn claude_tool_use(
        &self,
        block: Option<&Value>,
        allow_tool_result: bool,
    ) -> Result<bool, Failure> {
        let block_type = block
            .and_then(|block| block.get("type"))
            .and_then(Value::as_str);
        if !self.native_web_search && !matches!(block_type, Some("tool_use" | "server_tool_use")) {
            return Ok(false);
        }
        let name = block
            .and_then(|block| block.get("name"))
            .and_then(Value::as_str);
        if matches!(block_type, Some("text" | "thinking" | "redacted_thinking"))
            || (self.native_web_search && block_type == Some("web_search_tool_result"))
            || (allow_tool_result && block_type == Some("tool_result"))
        {
            return Ok(false);
        }
        let allowed = match (block_type, name) {
            (Some("tool_use"), Some(name)) => self.allows_claude_tool(name),
            (Some("server_tool_use"), Some("web_search")) => self.native_web_search,
            _ => false,
        };
        if !allowed
            || !(self.claude_initialized
                || (self.native_web_search
                    && matches!(name, Some(CLAUDE_WEB_SEARCH | "web_search"))))
        {
            return Err(self.restricted_tool_failure(
                "Claude used a tool outside the requested profile.",
                name.or(block_type),
                "unexpected_tool",
            ));
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_block_index_keeps_distinct_messages_out_of_lookup() {
        let mut claude = ClaudeReports::new(ReportParser::new(None, 0));
        for group in 0..16_000 {
            let message = group.to_string();
            let slot = claude.slot(Some(BlockId { message, index: 3 })).unwrap();
            assert_eq!(slot, (group, 3));
        }
        let key = |index| {
            Some(BlockId {
                message: "0".into(),
                index,
            })
        };
        assert_eq!(claude.slot(key(1)).unwrap(), (0, 1));
        assert_eq!(claude.slot(key(3)).unwrap(), (0, 3));
        assert_eq!(claude.blocks.keys().next(), Some(&(0, 1)));
        assert_eq!(claude.blocks.keys().next_back(), Some(&(15_999, 3)));
        assert_eq!(claude.messages.len(), 16_000);
    }

    #[test]
    fn unidentified_claude_slots_charge_metadata() {
        let mut claude = ClaudeReports::new(ReportParser::new(None, 0));
        claude.metadata_bytes =
            crate::run::operation::MAX_ANSWER_BYTES - std::mem::size_of::<(ClaudeSlot, ClaudeText)>();
        assert_eq!(claude.slot(None), Ok((0, 0)));
        assert_eq!(claude.slot(None).unwrap_err().code, "protocol_error");
        assert_eq!(claude.blocks.len(), 1);
    }

    #[test]
    fn plain_codex_usage_identity_does_not_change_legacy_decoding() {
        for collect_usage in [false, true] {
            let mut decoder = Decoder::new(Provider::Codex, Permission::PromptOnly)
                .collect_usage(collect_usage);
            decoder.decode(br#"{"type":"thread.started","thread_id":"thread"}"#).unwrap();
            decoder.decode(br#"{"type":"turn.started"}"#).unwrap();
            decoder.decode(br#"{"type":"item.completed","item":{"type":"agent_message","text":"Ready.","id":1e1000,"thread_id":1e1000,"turn_id":1e1000}}"#).unwrap();
            decoder.decode(br#"{"type":"turn.completed","usage":{"input_tokens":2}}"#).unwrap();
            assert!(decoder.terminal);
            assert_eq!(decoder.text.as_deref(), Some("Ready."));
            assert_eq!(decoder.usage.unwrap()["input_tokens"], 2);
            assert_eq!(decoder.usage_summary.is_some(), collect_usage);
        }
    }

    #[test]
    fn codex_tool_update_without_completion_leaves_tool_count_unknown() {
        for complete in [false, true] {
            let mut decoder = Decoder::new(Provider::Codex, Permission::WorkspaceRead)
                .collect_usage(true);
            decoder.decode(br#"{"type":"thread.started","thread_id":"thread"}"#).unwrap();
            decoder.decode(br#"{"type":"turn.started","turn_id":"turn"}"#).unwrap();
            decoder.decode(br#"{"type":"item.updated","thread_id":"thread","turn_id":"turn","item":{"type":"command_execution","id":"read"}}"#).unwrap();
            if complete {
                decoder.decode(br#"{"type":"item.completed","thread_id":"thread","turn_id":"turn","item":{"type":"command_execution","id":"read"}}"#).unwrap();
            }
            decoder.decode(br#"{"type":"turn.completed","thread_id":"thread","turn_id":"turn","usage":{"input_tokens":2}}"#).unwrap();
            let summary = decoder.usage_summary.unwrap();
            assert_eq!(summary.input_tokens, Some(2));
            assert_eq!(summary.tool_calls, complete.then_some(1));
        }
    }

    #[test]
    fn codex_selection_and_replay_share_exec_and_acknowledged_scope() {
        let scope = || CodexScope {
            thread: Some("thread"),
            turn: Some("turn"),
        };
        let item = |id, phase, completed_text| CodexObservation::Item {
            id,
            assistant: Some(AssistantItem {
                phase,
                completed_text,
            }),
        };
        for mut selection in [
            CodexAuthority::default(),
            CodexAuthority::acknowledged("thread", "turn").unwrap(),
        ] {
            assert!(
                !selection
                    .observe(
                        scope(),
                        item("comment", Some("commentary"), Some("earlier")),
                        false
                    )
                    .unwrap()
            );
            assert!(
                !selection
                    .observe(scope(), item("answer", Some("final_answer"), None), false)
                    .unwrap()
            );
            assert!(
                !selection
                    .observe(scope(), item("answer", None, Some("final text")), false)
                    .unwrap()
            );
            assert!(
                selection
                    .observe(scope(), item("answer", None, Some("final text")), false)
                    .unwrap()
            );
            assert!(
                selection
                    .observe(scope(), item("answer", None, Some("changed")), false)
                    .is_err()
            );
            assert_eq!(selection.final_text(), Some("final text"));
        }
        assert!(CodexAuthority::acknowledged("", "turn").is_err());
        let mut acknowledged = CodexAuthority::acknowledged("thread", "turn").unwrap();
        for scope in [
            CodexScope::default(),
            CodexScope {
                thread: None,
                turn: Some("turn"),
            },
            CodexScope {
                thread: Some("thread"),
                turn: None,
            },
            CodexScope {
                thread: Some("foreign"),
                turn: Some("turn"),
            },
            CodexScope {
                thread: Some("thread"),
                turn: Some("foreign"),
            },
        ] {
            assert!(
                acknowledged
                    .observe(scope, item("answer", None, Some("untrusted")), false)
                    .is_err()
            );
        }
        assert!(acknowledged.final_text().is_none());
    }
    use crate::base::exact_json::{MAX_OUTPUT_BYTES, Payload, ReadError};

    #[test]
    fn raw_provider_projection_keeps_exact_payload_and_rejects_repetition() {
        const RESULT: &Shape =
            &Shape::Object(&[("type", Shape::Leaf), ("structured_output", Shape::Raw)]);
        let line = r#"{"type":"result","ignored":1e999,"ignored":[true],"structured_output":{"x":1e-308}}"#;
        let projected = parse_object(line, RESULT).unwrap();
        assert_eq!(projected["type"], "result");
        assert!(!projected.contains_key("ignored"));
        let raw = projected["structured_output"].as_str().unwrap();
        assert_eq!(
            Payload::read(raw.as_bytes(), MAX_OUTPUT_BYTES)
                .unwrap()
                .compact(),
            r#"{"x":1e-308}"#
        );

        let duplicate = r#"{"structured_output":{},"structured_\u006futput":{}}"#;
        assert!(parse_object(duplicate, RESULT).is_none());
        let nested = r#"{"structured_output":{"entries":[{"x":1,"\u0078":2}]}}"#;
        let projected = parse_object(nested, RESULT).unwrap();
        let raw = projected["structured_output"].as_str().unwrap();
        assert_eq!(
            Payload::read(raw.as_bytes(), MAX_OUTPUT_BYTES).err(),
            Some(ReadError::DuplicateMember)
        );

        let huge = r#"{"structured_output":{"x":1e309}}"#;
        let projected = parse_object(huge, RESULT).unwrap();
        let raw = projected["structured_output"].as_str().unwrap();
        assert_eq!(
            Payload::read(raw.as_bytes(), MAX_OUTPUT_BYTES).err(),
            Some(ReadError::Number)
        );
    }

    #[test]
    fn tokens_follow_the_reference_pattern() {
        assert!(is_token("gpt-6-luna"));
        assert!(is_token("claude-haiku:1/2+3.4_5"));
        assert!(!is_token(""));
        assert!(!is_token("-low"));
        assert!(!is_token("low effort"));
        assert!(is_token(&"a".repeat(200)));
        assert!(!is_token(&"a".repeat(201)));
    }

    const RESUME_ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

    #[test]
    fn session_ids_are_canonical_lowercase_uuids() {
        assert!(is_session_id(RESUME_ID));
        for refused in [
            "0F8FAD5B-D9CB-469F-A165-70867728950E",
            "{0f8fad5b-d9cb-469f-a165-70867728950e}",
            "0f8fad5bd9cb469fa16570867728950e",
            "0f8fad5b-d9cb-469f-a165-70867728950",
            "0f8fad5b-d9cb-469f-a165-70867728950e0",
            "0f8fad5b-d9cb-469f-a165_70867728950e",
            "0f8fad5b-d9cb-469f-a165-70867728950g",
            "../sessions/0f8fad5b-d9cb-469f-a165",
            "my-session",
            "",
        ] {
            assert!(!is_session_id(refused), "{refused}");
        }
    }

    #[test]
    fn resume_options_stay_before_the_nested_subcommand() {
        let launch = codex_run_launch(
            Permission::PromptOnly,
            Some("m"),
            None,
            "/w",
            Session::Resume(RESUME_ID),
        );
        let argv: Vec<&str> = launch.argv().map(String::as_str).collect();
        assert_eq!(argv[..2], ["exec", "--json"]);
        assert_eq!(
            argv[argv.len() - 5..],
            ["-C", "/w", "resume", RESUME_ID, "-"]
        );
        assert!(!argv.contains(&"--ephemeral"));
        let required: Vec<Requirement> = launch.required().collect();
        assert_eq!(required.len(), 2);
        assert_eq!(required[0].scope, ["exec"]);
        let options = &required[0].options;
        assert!(options.contains(&"-C") && options.contains(&"--sandbox"));
        assert_eq!(required[0].positionals, None);
        assert_eq!(required[1].scope, ["exec", "resume"]);
        assert!(required[1].options.is_empty());
        assert_eq!(required[1].positionals, Some(&["SESSION_ID", "PROMPT"][..]));

        let claude = claude_launch(
            Permission::PromptOnly,
            None,
            None,
            "text",
            Session::Resume(RESUME_ID),
        );
        let argv: Vec<&str> = claude.argv().map(String::as_str).collect();
        assert!(!argv.contains(&"--no-session-persistence"));
        let after = |flag: &str| {
            argv.iter()
                .position(|arg| *arg == flag)
                .map(|index| argv[index + 1])
        };
        assert_eq!(after("--system-prompt-snapshot"), Some("off"));
        assert_eq!(after("--resume"), Some(RESUME_ID));
    }

    #[test]
    fn missing_sessions_are_classified_only_for_the_requested_id_before_start() {
        const OTHER: &str = "11111111-2222-4333-8444-555555555555";
        let claude = |id: &str| format!("No conversation found with session ID: {id}");
        let codex = |id: &str| {
            format!(
                "Error: thread/resume: thread/resume failed: no rollout found for thread id {id} (code -32600)"
            )
        };
        let decoder = |provider, resume| {
            Decoder::new(provider, Permission::PromptOnly).persistent(true, resume)
        };
        let code = |decoder: &Decoder, text: &str| decoder.recognize(text).map(|f| f.code);
        for (provider, own, foreign) in [
            (Provider::Claude, claude(RESUME_ID), codex(RESUME_ID)),
            (Provider::Codex, codex(RESUME_ID), claude(RESUME_ID)),
        ] {
            let resumed = decoder(provider, Some(RESUME_ID));
            assert_eq!(code(&resumed, &own), Some("session_not_found"));
            assert_eq!(
                code(&resumed, &own.to_uppercase()),
                Some("session_not_found")
            );
            // Another provider's wording, another ID, a longer token, no resume.
            assert_eq!(code(&resumed, &foreign), None);
            assert_eq!(code(&resumed, &own.replace(RESUME_ID, OTHER)), None);
            assert_eq!(
                code(&resumed, &own.replace(RESUME_ID, &format!("{RESUME_ID}0"))),
                None
            );
            assert_eq!(code(&decoder(provider, None), &own), None);
            assert_eq!(code(&resumed, "please log in"), Some("auth_required"));
        }
        // After the session started, the same text is an ordinary failure.
        let mut started = decoder(Provider::Codex, Some(RESUME_ID));
        started.decode(br#"{"type":"turn.started"}"#).unwrap();
        assert_eq!(code(&started, &codex(RESUME_ID)), None);
        // A not-found hint seen before the start does not survive it.
        let mut hinted = decoder(Provider::Codex, Some(RESUME_ID));
        let error = serde_json::json!({"type": "error", "message": codex(RESUME_ID)}).to_string();
        hinted.decode(error.as_bytes()).unwrap();
        assert_eq!(
            hinted.hint.as_ref().map(|hint| hint.code),
            Some("session_not_found")
        );
        hinted
            .decode(br#"{"type":"thread.started","thread_id":"t"}"#)
            .unwrap();
        assert!(hinted.hint.is_none());
    }

    #[test]
    fn a_refused_persistent_claude_init_keeps_its_session_id() {
        let init = format!(
            r#"{{"type":"system","subtype":"init","session_id":"{RESUME_ID}","tools":["Bash"],"mcp_servers":[]}}"#
        );
        for (persistent, kept) in [(true, Some(RESUME_ID)), (false, None)] {
            let mut claude =
                Decoder::new(Provider::Claude, Permission::PromptOnly).persistent(persistent, None);
            assert_eq!(
                claude.decode(init.as_bytes()).unwrap_err().code,
                "permission_denied"
            );
            assert_eq!(claude.native_session_id.as_deref(), kept);
        }
    }

    #[test]
    fn codex_never_combines_the_sandbox_with_workspace_permission_keys() {
        // S0 X4: with both, a resumed session read outside the workspace.
        let sessions = [Session::Ephemeral, Session::Resume(RESUME_ID)];
        let profiles = [Permission::PromptOnly, Permission::WorkspaceRead];
        for (permissions, session) in profiles.into_iter().flat_map(|p| sessions.map(|s| (p, s))) {
            let launch = codex_run_launch(permissions, None, None, "/work", session);
            let args: Vec<&str> = launch.argv().map(String::as_str).collect();
            // Separate or attached values: --sandbox x, --sandbox=x, -s x, -sx.
            let sandbox = args.iter().any(|arg| {
                arg.starts_with("--sandbox") || (arg.starts_with("-s") && !arg.starts_with("--"))
            });
            let workspace_keys = args.iter().any(|arg| {
                arg.contains("default_permissions") || arg.contains("permissions.provider-proxy")
            });
            assert_ne!(sandbox, workspace_keys, "{permissions:?}: {args:?}");
        }
    }

    #[test]
    fn every_restricted_turn_launch_turns_sub_agents_off() {
        let sessions = [
            Session::Ephemeral,
            Session::Persistent,
            Session::Resume(RESUME_ID),
        ];
        let turns = [Permission::PromptOnly, Permission::WorkspaceRead]
            .into_iter()
            .flat_map(|p| sessions.map(|s| codex_run_launch(p, None, None, "/w", s)))
            .chain([codex_app_server::images::launch("/w")]);
        for launch in turns {
            for setting in CODEX_SUBAGENTS_DISABLED {
                assert!(launch.argv().any(|arg| arg == setting), "{setting}");
            }
        }
        // These start no turn and must keep running on older Codex versions.
        for launch in [codex_account_launch("/w"), codex_auth_launch("/w")] {
            assert!(!launch.argv().any(|arg| arg.starts_with("agents.")));
        }
    }

    fn nested(depth: usize) -> String {
        format!("{}{}", "[".repeat(depth), "]".repeat(depth))
    }

    #[test]
    fn deeply_nested_ignored_members_do_not_fail_decoding() {
        let deep = nested(10_000);
        let mut codex = Decoder::new(Provider::Codex, Permission::PromptOnly);
        let record = format!(
            r#"{{"type":"turn.completed","meta":{deep},"usage":{{"input_tokens":3,"x":{deep}}}}}"#
        );
        assert_eq!(codex.decode(record.as_bytes()), Ok(None));
        let usage = codex.usage.expect("usage");
        assert_eq!(Value::Object(usage), serde_json::json!({"input_tokens": 3}));

        let mut claude = Decoder::new(Provider::Claude, Permission::WorkspaceRead);
        let init = r#"{"type":"system","subtype":"init","tools":["Read"],"mcp_servers":[]}"#;
        claude.decode(init.as_bytes()).unwrap();
        let tool = format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Read","input":{deep}}}]}}}}"#
        );
        assert_eq!(
            claude.decode(tool.as_bytes()),
            Ok(Some((EventKind::Activity, "tool_started".to_owned())))
        );
    }

    #[test]
    fn an_unusable_count_drops_only_itself() {
        let big = "9".repeat(401);
        let usage = format!(
            r#"{{"input_tokens":{big},"output_tokens":-0,"cached_input_tokens":1.0,"reasoning_output_tokens":18446744073709551615,"cache_read_input_tokens":-3}}"#
        );
        let mut codex = Decoder::new(Provider::Codex, Permission::PromptOnly);
        let record = format!(r#"{{"type":"turn.completed","usage":{usage}}}"#);
        assert_eq!(codex.decode(record.as_bytes()), Ok(None));
        let expected = serde_json::json!({
            "output_tokens": 0,
            "reasoning_output_tokens": u64::MAX,
        });
        assert_eq!(Value::Object(codex.usage.unwrap()), expected);

        let mut claude = Decoder::new(Provider::Claude, Permission::PromptOnly);
        let init = r#"{"type":"system","subtype":"init","tools":[],"mcp_servers":[]}"#;
        claude.decode(init.as_bytes()).unwrap();
        let result = format!(
            r#"{{"type":"result","subtype":"success","is_error":false,"result":"Done.","usage":{usage}}}"#
        );
        assert_eq!(
            claude.decode(result.as_bytes()),
            Ok(Some((EventKind::AnswerSnapshot, "Done.".to_owned())))
        );
        assert_eq!(Value::Object(claude.usage.unwrap()), expected);
    }

    #[test]
    fn kept_members_keep_their_kind() {
        let mut claude = Decoder::new(Provider::Claude, Permission::PromptOnly);
        let servers = format!(
            r#"{{"type":"system","subtype":"init","tools":[],"mcp_servers":[{{"name":{}}}]}}"#,
            nested(1_000)
        );
        assert_eq!(
            claude.decode(servers.as_bytes()).unwrap_err().code,
            "permission_denied"
        );
        let mut claude = Decoder::new(Provider::Claude, Permission::PromptOnly);
        let tools = format!(
            r#"{{"type":"system","subtype":"init","tools":[{}],"mcp_servers":[]}}"#,
            nested(1_000)
        );
        assert_eq!(
            claude.decode(tools.as_bytes()).unwrap_err().code,
            "protocol_error"
        );
        assert!(claude.decode(b"{\"type\":\"result\"} x").is_err());
    }

    #[test]
    fn recognized_errors_are_classified() {
        assert_eq!(
            recognized_error("Error: Unknown option --x").unwrap().code,
            "unsupported_setting"
        );
        assert_eq!(
            recognized_error("Please LOG IN").unwrap().code,
            "auth_required"
        );
        assert_eq!(
            recognized_error("status 429").unwrap().code,
            "quota_exceeded"
        );
        assert!(recognized_error("something else").is_none());
    }
}

#[test]
fn non_unicode_codex_home_uses_the_same_store_as_the_restricted_launch() {
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStringExt;
    #[cfg(unix)]
    let invalid = OsString::from_vec(vec![0xff]);
    #[cfg(windows)]
    let invalid = OsString::from_wide(&[0xd800]);

    let cwd = std::env::current_dir().unwrap();
    let restricted = [("HOME".into(), cwd.clone().into_os_string())];
    let mut interactive = restricted.to_vec();
    interactive.push(("CODEX_HOME".into(), invalid));
    assert_eq!(
        Provider::Codex.store(&interactive, &cwd),
        Provider::Codex.store(&restricted, &cwd),
    );
}

/// Exhaustive launch policy for the private one-turn fixture. Restricted permissions stay closed.
pub(crate) enum RunLaunch<'a> {
    Restricted(Permission, Session<'a>),
    Configured,
}

impl<'a> RunLaunch<'a> {
    pub(crate) fn select(
        request: &'a crate::wire::protocol::RunFrame,
        consent: bool,
    ) -> Result<Self, crate::base::failure::Failure> {
        if request.permissions != "user_cli" {
            return select_run(
                &Settings {
                    provider: request.provider,
                    model: request.selection.model.as_deref(),
                    effort: request.selection.effort.as_deref(),
                    permissions: &request.permissions,
                    persistent: request.persistent,
                    resume_session_id: request.resume_session_id.as_deref(),
                },
                false,
            )
            .map(|(permission, session)| Self::Restricted(permission, session));
        }
        if request
            .event_window
            .as_ref()
            .is_some_and(|window| crate::wire::protocol::validate_event_window(window).is_err())
        {
            return Err(crate::base::failure::Failure::invalid_frame());
        }
        if !consent {
            return Err(crate::base::failure::Failure::invalid_frame());
        }
        if let Some(failure) = crate::run::operation::configured_feature_refusal(request) {
            return Err(failure);
        }
        if request.persistent || request.resume_session_id.is_some() {
            return Err(crate::base::failure::Failure::new(
                "unsupported_setting",
                crate::rules::run_rules::CONFIGURED_SHAPE,
            ));
        }
        validate_model_effort(
            request.provider,
            request.selection.model.as_deref(),
            request.selection.effort.as_deref(),
        )?;
        Ok(Self::Configured)
    }
}
