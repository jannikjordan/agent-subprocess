//! Provider adapters: Codex and Claude Code arguments, the child
//! environment, native event decoding and error classification.

use crate::system::platform;
pub use crate::screening::user_cli::child_environment;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

pub(crate) mod claude_session;
pub(crate) mod codex_app_server;
pub(crate) mod compaction;
pub(crate) mod context;
pub(crate) mod decode;
mod launch;
pub(crate) mod session_events;
#[cfg(test)]
mod tests;

use decode::{refusal_marks, refused_command};
pub(crate) use decode::{foreign_tool, turn_failed};
pub(crate) use decode::codex_items::{CodexTurnAnswer, other_turn};
pub use decode::diagnostics::recognized_error;
pub(crate) use decode::diagnostics::{missing_session_failure, output_invalid};
pub use decode::shape::{Shape, parse_object};
use decode::shape::parse_value;
use decode::usage;
pub use decode::{Decoded, Decoder, EventKind};
pub(crate) use launch::claude::allow_compact_command;
pub use launch::claude::{claude_launch, claude_status_launch};
pub(crate) use launch::local_only::{
    CODEX_NO_ENVIRONMENT, close_sources, codex_local_only_settings, codex_required_features, codex_thread_features,
    unknown_required_switch, unknown_launch_pin, local_only_account_arguments, local_only_switches, unknown_probe_option,
    local_only_update_arguments, restrict_codex_launch,
    restrict_environment, restrict_launch, close_codex_environment,
};
pub use launch::codex::{codex_account_launch, codex_config_options, codex_run_launch, config_path};
pub(crate) use launch::codex::{codex_app_server_launch, codex_auth_launch, codex_image_generation_settings};
use launch::codex::{
    CODEX_COMMON_CONFIG, CODEX_HOOKS_DISABLED, CODEX_ROUTING_CONFIG, CODEX_SUBAGENTS_DISABLED,
    codex_app_server_stdio, codex_config_settings, codex_private_settings, config_args,
};
pub(crate) use launch::select::{
    RunLaunch, is_model_token, run_launch, select_run, split_variant, validate_model_effort,
};
pub use launch::select::{Settings, is_session_id, is_token};
pub use launch::{Launch, Nested, Requirement};
pub(crate) use launch::{CLAUDE_READ_TOOLS, FileOperand, SYSTEM_PROMPT_FILE_FLAG};

/// Why a command that needs a free session is refused.
pub(crate) fn turn_active() -> crate::base::failure::Failure {
    crate::base::failure::Failure::new("turn_active", "A turn is already running.")
}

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

    /// Windows names are case-insensitive.
    pub(crate) fn is_store_variable(self, name: &OsStr) -> bool {
        is_name(name, self.store_variable())
    }

    /// The folder `env` sets for this provider. An empty value counts as unset.
    pub(crate) fn configured_folder(self, env: &[(OsString, OsString)]) -> Option<OsString> {
        variable(env, self.store_variable())
    }

    /// The folder of the CLI's state file: the one the app set, else beside
    /// Claude's default store, and Codex's store itself.
    pub(crate) fn state_folder<'a>(self, configured: Option<&'a Path>, store: &'a Path) -> Option<&'a Path> {
        configured.or_else(|| match self {
            Self::Codex => Some(store),
            Self::Claude => store.parent(),
        })
    }

    /// Locate the native store from the environment and cwd used to launch the CLI.
    pub(crate) fn store(self, env: &[(OsString, OsString)], cwd: &Path) -> Option<PathBuf> {
        let directory = match self {
            Self::Claude => ".claude",
            Self::Codex => ".codex",
        };
        let get = |name: &str| variable(env, name);
        // Codex 0.175.0 reads CODEX_HOME with std::env::var and ignores non-Unicode values.
        // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/utils/home-dir/src/lib.rs
        let configured = self
            .configured_folder(env)
            .filter(|path| self != Self::Codex || path.to_str().is_some());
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

fn is_name(key: &OsStr, name: &str) -> bool {
    if cfg!(windows) {
        key.eq_ignore_ascii_case(name)
    } else {
        key == name
    }
}

/// The last nonempty value of `name` in a launch environment.
fn variable(env: &[(OsString, OsString)], name: &str) -> Option<OsString> {
    env.iter()
        .rfind(|(key, _)| is_name(key, name))
        .map(|(_, value)| value.clone())
        .filter(|value| !value.is_empty())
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
