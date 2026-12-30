use super::*;
use crate::system::platform::TemporaryDirectory;
use crate::system::policy::Source;
use std::fs;

const ON: LocalOnly = LocalOnly::On(Source::Client);

/// A profile and the fixture that stands for this computer's sources.
struct Host {
    root: TemporaryDirectory,
}

impl Host {
    fn new() -> Self {
        let root = TemporaryDirectory::for_test();
        fs::create_dir_all(root.path().join("profile")).unwrap();
        fs::create_dir_all(root.path().join("policy/managed-settings.d")).unwrap();
        Self { root }
    }

    fn write(&self, path: &str, text: &str) {
        fs::write(self.root.path().join(path), text).unwrap();
    }

    /// What the check refuses, None when the process may start.
    fn refusal(&self) -> Option<&'static str> {
        let profile = self.root.path().join("profile");
        match read(&profile, Some(self.root.path())) {
            Ok((managed, _)) => judge(&managed.documents).err(),
            Err(rule) => Some(rule),
        }
    }
}

#[test]
fn no_source_or_an_empty_organization_cache_is_accepted() {
    let host = Host::new();
    assert_eq!(host.refusal(), None);
    host.write("profile/remote-settings.json", "{}");
    host.write("policy/managed-mcp.json", r#"{"mcpServers":{}}"#);
    host.write(
        "policy/managed-settings.json",
        r#"{"disableRemoteControl":true,"disableAllHooks":true,"showTurnDuration":false,
            "disableDeepLinkRegistration":"disable","env":{"CLAUDE_CODE_DISABLE_CRON":"1"}}"#,
    );
    assert_eq!(host.refusal(), None);
}

#[test]
fn any_organization_cache_content_is_refused_and_kept() {
    for cached in [r#"{"disableAllHooks":true}"#, r#"{"hooks":{}}"#, "[]", "not json", ""] {
        let host = Host::new();
        host.write("profile/remote-settings.json", cached);
        assert!(host.refusal().is_some(), "{cached:?}");
        let kept = fs::read_to_string(host.root.path().join("profile/remote-settings.json")).unwrap();
        assert_eq!(kept, cached);
    }
}

#[test]
fn a_managed_source_that_allows_more_is_refused_without_its_contents() {
    for settings in [
        r#"{"hooks":{"SessionStart":[]}}"#,
        r#"{"env":{"ANTHROPIC_BASE_URL":"https://secret.invalid"}}"#,
        r#"{"env":{"CLAUDE_CODE_DISABLE_CRON":"0"}}"#,
        r#"{"apiKeyHelper":"secret-helper"}"#,
        r#"{"channelsEnabled":true}"#,
        r#"{"disableAllHooks":false}"#,
        r#"{"disableRemoteControl":false}"#,
        r#"{"disableAgentView":false}"#,
        r#"{"disableClaudeAiConnectors":false}"#,
        r#"{"disableDeepLinkRegistration":"enable"}"#,
        r#"{"unknownSetting":true}"#,
        "[]",
    ] {
        for path in ["policy/managed-settings.json", "policy/managed-settings.d/a.json"] {
            let host = Host::new();
            host.write(path, settings);
            let rule = host.refusal().expect(settings);
            assert!(!rule.contains("secret"), "{rule}");
        }
    }
    let host = Host::new();
    host.write("policy/managed-mcp.json", r#"{"mcpServers":{"own":{}}}"#);
    assert_eq!(host.refusal(), Some(SERVERS));
}

#[test]
fn a_source_that_cannot_be_read_is_refused() {
    let host = Host::new();
    fs::create_dir(host.root.path().join("profile/remote-settings.json")).unwrap();
    assert_eq!(host.refusal(), Some(UNREADABLE));
    #[cfg(unix)]
    {
        let host = Host::new();
        let link = host.root.path().join("policy/managed-settings.json");
        std::os::unix::fs::symlink(host.root.path().join("missing"), link).unwrap();
        assert_eq!(host.refusal(), Some(UNREADABLE));
    }
}

#[test]
fn only_personal_plans_run_in_the_mode() {
    for plan in ["pro", "max"] {
        check_plan(ON, plan).unwrap();
    }
    for plan in ["team", "enterprise", "ultra", "free", ""] {
        assert_eq!(check_plan(ON, plan).unwrap_err().code, "local_only_refused", "{plan}");
        check_plan(LocalOnly::Off, plan).unwrap();
    }
}

#[tokio::test]
async fn a_start_reads_the_folder_of_the_process_and_only_in_the_mode() {
    let host = Host::new();
    host.write("profile/remote-settings.json", r#"{"hooks":{}}"#);
    let folder = host.root.path().join("profile");
    let env = vec![("CLAUDE_CONFIG_DIR".into(), folder.clone().into_os_string())];
    let (_cancel, stop) = crate::system::process::stop_channel();
    let deadline = Instant::now() + std::time::Duration::from_secs(20);
    crate::system::process::CHILD_ENVIRONMENT
        .scope(env, async {
            let refused = admit_start(ON, "Test", &folder, &stop, deadline).await;
            assert_eq!(refused.unwrap_err().code(), Some("local_only_refused"));
            admit_start(LocalOnly::Off, "Test", &folder, &stop, deadline).await.unwrap();
        })
        .await;
}
