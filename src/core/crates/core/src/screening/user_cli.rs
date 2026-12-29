//! Child environment shared by the restricted and user CLI launch profiles.

pub(crate) mod filesystem;
pub(crate) mod screen;

use crate::base::failure::Failure;
use crate::rules::run_rules::table::MAX_ENV_NAMES;
use crate::system::platform::{self, Environment};
use crate::system::process;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::OnceLock;

pub(crate) const NONESSENTIAL_ENV: [(&str, &str); 3] = [
    ("DO_NOT_TRACK", "1"),
    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ("CODEX_INTERNAL_APP_SERVER_REMOTE_CONTROL_DISABLED", "1"),
];
const CLAUDE_SKIP_CRITICAL_PATH_PROMPT: &str = "CLAUDE_CODE_EVEN_MORE_DANGEROUSLY_SKIP_PERMISSIONS";
const ENV_KEYS: [&str; 8] = [
    "HOME", "LANG", "LC_ALL", "LC_CTYPE", "LOGNAME", "PATH", "TMPDIR", "USER",
];
const WINDOWS_ENV_KEYS: [&str; 10] = [
    "APPDATA",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "WINDIR",
];

const USER_CONFIG_KEYS: &[&str] = &[
    "SHELL",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
];

fn reserved_name(key: &OsStr) -> bool {
    // The Claude setting weakens a prompt without changing the mode. The core's
    // own variable is an instruction from the SDK, not a user setting.
    [CLAUDE_SKIP_CRITICAL_PATH_PROMPT, process::INHERIT_TERMINAL]
        .iter()
        .any(|name| key == *name)
        || NONESSENTIAL_ENV.iter().any(|(name, _)| key == *name)
}

/// Build a `user_cli` child environment from the platform-normalized host environment.
pub(crate) fn launch_environment(
    source: &Environment,
    env_passthrough: &[String],
) -> Result<Vec<(OsString, OsString)>, Failure> {
    let names = passthrough_names(env_passthrough, cfg!(windows))?;
    Ok(build_child_environment(source, |key| {
        key.to_str().is_some_and(|key| {
            key.starts_with("LC_") || USER_CONFIG_KEYS.contains(&key) || names.contains(key)
        })
    }))
}

/// The spelling of an environment variable a request may name.
pub(crate) fn is_env_name(name: &str) -> bool {
    name.len() <= 128
        && name.as_bytes().split_first().is_some_and(|(&first, rest)| {
            (first.is_ascii_alphabetic() || first == b'_')
                && rest.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        })
}

/// The variables a request may pass through, folded as a system compares them.
pub(crate) fn passthrough_names(
    input: &[String],
    windows: bool,
) -> Result<HashSet<String>, Failure> {
    let invalid = |message| Failure::invalid_request(message);
    if input.len() > MAX_ENV_NAMES {
        return Err(invalid("env_passthrough accepts at most 64 names."));
    }

    let mut names = HashSet::new();
    for name in input {
        if !is_env_name(name) {
            return Err(invalid(
                "env_passthrough requires explicit environment variable names.",
            ));
        }
        let name = if windows {
            name.to_ascii_uppercase()
        } else {
            name.clone()
        };
        if reserved_name(OsStr::new(&name)) {
            return Err(invalid("env_passthrough cannot include a reserved name."));
        }
        if !names.insert(name) {
            return Err(invalid("env_passthrough cannot include duplicate names."));
        }
    }
    Ok(names)
}

/// The allowlisted environment for existing restricted launches.
///
/// Built once from the core's own environment. Discovery reads the full
/// trusted environment separately.
pub fn child_environment() -> Vec<(OsString, OsString)> {
    static ENVIRONMENT: OnceLock<Vec<(OsString, OsString)>> = OnceLock::new();
    ENVIRONMENT
        .get_or_init(|| build_child_environment(&platform::environment(), |_| false))
        .clone()
}

fn build_child_environment(
    source: &Environment,
    additional: impl Fn(&OsStr) -> bool,
) -> Vec<(OsString, OsString)> {
    let windows = cfg!(windows);
    let allowed = |key: &OsStr| {
        let listed = |keys: &[&str]| keys.iter().any(|name| key == *name);
        (listed(&ENV_KEYS) || (windows && listed(&WINDOWS_ENV_KEYS)) || additional(key))
            && !reserved_name(key)
            && key != "PATH"
    };
    let mut env: Vec<(OsString, OsString)> = source
        .iter()
        .filter(|(key, _)| allowed(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    env.extend(
        NONESSENTIAL_ENV
            .iter()
            .map(|(key, value)| ((*key).into(), (*value).into())),
    );
    let entries = source
        .get(OsStr::new("PATH"))
        .into_iter()
        .flat_map(|path| platform::split_list(path).filter(|entry| Path::new(entry).is_absolute()));
    let mut path = OsString::new();
    for entry in entries {
        if !path.is_empty() {
            path.push(platform::LIST_SEPARATOR);
        }
        path.push(entry);
    }
    if path.is_empty() && !windows {
        path.push("/bin:/usr/bin");
    }
    env.push(("PATH".into(), path));
    // Codex resolves the folder of its system settings with it.
    platform::set_system_drive(&mut env);
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn the_child_gets_the_drive_of_windows_and_not_the_applications_value() {
        let source = [("SYSTEMDRIVE", "Z:")]
            .map(|(key, value)| (key.into(), value.into()))
            .into();
        let drive = platform::system_drive().unwrap();
        for env in [
            build_child_environment(&source, |_| false),
            launch_environment(&source, &["SystemDrive".into()]).unwrap(),
        ] {
            let values: Vec<_> = env
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case("SystemDrive"))
                .map(|(_, value)| value)
                .collect();
            assert_eq!(values, [&drive]);
        }
    }

    #[test]
    fn child_environment_is_allowlisted() {
        let source = [
            ("HOME", "/home/user"),
            ("SECRET", "x"),
            ("PATH", "relative:/usr/bin::/bin"),
            ("DO_NOT_TRACK", "0"),
        ]
        .map(|(key, value)| (key.into(), value.into()))
        .into();
        let env = build_child_environment(&source, |_| false);
        let get = |name: &str| {
            env.iter()
                .find(|(key, _)| key == name)
                .map(|(_, v)| v.to_str().unwrap())
        };
        assert_eq!(get("SECRET"), None);
        assert_eq!(get("DO_NOT_TRACK"), Some("1"));
        assert_eq!(get("HOME"), Some("/home/user"));
        if cfg!(unix) {
            assert_eq!(get("PATH"), Some("/usr/bin:/bin"));
        }
        assert_eq!(env.iter().filter(|(key, _)| key == "PATH").count(), 1);
    }

    #[test]
    fn extra_allow_rule_cannot_forward_the_reserved_claude_setting() {
        let name = OsStr::new(CLAUDE_SKIP_CRITICAL_PATH_PROMPT);
        let source = [(name.to_owned(), "1".into())].into();
        let env = build_child_environment(&source, |key| key == name);
        assert!(env.iter().all(|(key, _)| key != name));
    }

    #[cfg(unix)]
    #[test]
    fn child_environment_keeps_values_that_are_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let odd = OsStr::from_bytes(b"/opt/caf\xe9/bin");
        let mut path = odd.to_os_string();
        path.push(":relative:/usr/bin");
        let source: Environment = [("PATH".into(), path), ("LANG".into(), odd.into())].into();
        let env = build_child_environment(&source, |_| false);
        let get = |name: &str| env.iter().find(|(key, _)| key == name).map(|(_, v)| v);
        let mut expected = odd.to_os_string();
        expected.push(":/usr/bin");
        assert_eq!(get("PATH"), Some(&expected));
        assert_eq!(get("LANG").map(OsString::as_os_str), Some(odd));
    }

    #[test]
    fn user_cli_forwards_only_base_config_and_explicit_names() {
        let mut source: Environment = USER_CONFIG_KEYS
            .iter()
            .map(|&name| {
                let name = if cfg!(windows) {
                    name.to_ascii_uppercase()
                } else {
                    name.into()
                };
                (name.into(), "configured".into())
            })
            .collect();
        let configured = source.clone();
        for key in [
            "HOME",
            "LANG",
            "LC_MESSAGES",
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "MCP_TOKEN",
        ] {
            source.insert(key.into(), "synthetic".into());
        }
        for (key, _) in NONESSENTIAL_ENV {
            source.insert(key.into(), "0".into());
        }
        for key in WINDOWS_ENV_KEYS {
            source.insert(key.into(), "platform".into());
        }

        let explicit = if cfg!(windows) {
            "mcp_token"
        } else {
            "MCP_TOKEN"
        };
        let env: Environment = launch_environment(&source, &[explicit.into()])
            .unwrap()
            .into_iter()
            .collect();
        for (key, value) in configured {
            assert_eq!(env.get(&key), Some(&value));
        }
        for key in ["HOME", "LANG", "LC_MESSAGES", "MCP_TOKEN"] {
            assert_eq!(env.get(OsStr::new(key)), source.get(OsStr::new(key)));
        }
        for key in WINDOWS_ENV_KEYS {
            assert_eq!(env.contains_key(OsStr::new(key)), cfg!(windows));
        }
        for (key, value) in NONESSENTIAL_ENV {
            assert_eq!(
                env.get(OsStr::new(key)).and_then(|v| v.to_str()),
                Some(value)
            );
        }
        for key in ["OPENAI_API_KEY", "AWS_SECRET_ACCESS_KEY"] {
            assert!(!env.contains_key(OsStr::new(key)));
        }
    }

    #[test]
    fn passthrough_rejects_invalid_duplicate_and_core_managed_names() {
        let source = Environment::new();
        for name in [
            "",
            "A*",
            "A?",
            "A=B",
            "A B",
            "1A",
            "A\0B",
            "Ü",
            &"A".repeat(129),
        ] {
            let failure = launch_environment(&source, &[name.into()]).unwrap_err();
            assert_eq!(failure.code, "invalid_request");
        }
        for (key, _) in NONESSENTIAL_ENV {
            assert!(launch_environment(&source, &[key.into()]).is_err());
            if cfg!(windows) {
                assert!(launch_environment(&source, &[key.to_ascii_lowercase()]).is_err());
            }
        }
        assert!(launch_environment(&source, &["KEY".into(), "KEY".into()]).is_err());
        let mut names: Vec<_> = (0..64).map(|i| format!("KEY_{i}")).collect();
        names[0] = format!("_{}", "A".repeat(127));
        assert!(launch_environment(&source, &names).is_ok());
        names.push("LAST".into());
        assert!(launch_environment(&source, &names).is_err());
    }

    #[test]
    fn the_terminal_variable_never_reaches_a_provider() {
        let name = process::INHERIT_TERMINAL;
        let source: Environment = [(name.into(), "1".into())].into();
        let failure = launch_environment(&source, &[name.into()]).unwrap_err();
        assert_eq!(failure.code, "invalid_request");
        // Even a filter that lets every other name through.
        for env in [
            launch_environment(&source, &[]).unwrap(),
            build_child_environment(&source, |_| true),
        ] {
            assert!(env.iter().all(|(key, _)| key != name));
        }
    }

    #[test]
    fn synthetic_secret_reaches_provider_and_descendant_only_when_named() {
        use std::{env, process::Command};

        const STAGE: &str = "AGENT_SUBPROCESS_TEST_USER_CLI_STAGE";
        const EXPECT: &str = "AGENT_SUBPROCESS_TEST_USER_CLI_EXPECT";
        const SECRET: &str = "AGENT_SUBPROCESS_TEST_MCP_SECRET";
        let mut child = Command::new(env::current_exe().unwrap());
        child.args([
            "--exact",
            "screening::user_cli::tests::synthetic_secret_reaches_provider_and_descendant_only_when_named",
        ]);
        if let Some(stage) = env::var_os(STAGE) {
            assert_eq!(env::var_os(SECRET).is_some(), env::var_os(EXPECT).is_some());
            if stage == "provider" {
                crate::child_test::assert_ran_one_test(
                    &child.env(STAGE, "descendant").output().unwrap(),
                );
            }
            return;
        }

        let source = [(SECRET.into(), "synthetic-secret-value".into())].into();
        for names in [vec![], vec![SECRET.into()]] {
            child
                .env_clear()
                .envs(launch_environment(&source, &names).unwrap())
                .env(STAGE, "provider");
            if !names.is_empty() {
                child.env(EXPECT, "1");
            }
            let output = child.output().unwrap();
            crate::child_test::assert_ran_one_test(&output);
            for stream in [&output.stdout, &output.stderr] {
                let stream = String::from_utf8_lossy(stream);
                assert!(!stream.contains("synthetic-secret-value"));
            }
        }
    }
}
