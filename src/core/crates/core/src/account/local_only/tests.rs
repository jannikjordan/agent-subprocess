use super::*;
use crate::system::platform::TemporaryDirectory;
use crate::system::policy::Source;
use std::fs;
use std::time::Duration;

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
    async fn refusal(&self) -> Option<String> {
        self.admit().await.err().map(|failure| failure.message)
    }

    /// The gate of an admitted start, or the refusal.
    async fn admit(&self) -> std::result::Result<InputGate, Failure> {
        let root = crate::system::platform::resolve(self.root.path()).unwrap();
        let (_cancel, stop) = crate::system::process::stop_channel();
        let deadline = Instant::now() + Duration::from_secs(20);
        let sources = local_sources(&root.join("profile"), Some(&root), deadline)
            .map_err(|failure| unread("Test", failure))?;
        judge_sources("Test", sources, Some(root), &stop, deadline)
            .await
            .map_err(|error| error.into_failure())
    }
}

#[tokio::test]
async fn no_source_or_one_that_only_repeats_the_mode_is_accepted() {
    let host = Host::new();
    assert_eq!(host.refusal().await, None);
    host.write("profile/remote-settings.json", "{}");
    host.write(
        "policy/managed-settings.json",
        r#"{"disableRemoteControl":true,"disableAllHooks":true,"showTurnDuration":false,
            "disableDeepLinkRegistration":"disable","channelsEnabled":false,
            "env":{"CLAUDE_CODE_DISABLE_CRON":"1"}}"#,
    );
    host.write("policy/managed-settings.d/a.json", r#"{"disableAgentView":true}"#);
    assert_eq!(host.refusal().await, None);
}

#[tokio::test]
async fn any_organization_cache_content_is_refused_and_kept() {
    for cached in [r#"{"disableAllHooks":true}"#, r#"{"hooks":{}}"#, "[]", "not json", ""] {
        let host = Host::new();
        host.write("profile/remote-settings.json", cached);
        assert!(host.refusal().await.unwrap().contains("remote-settings.json"), "{cached:?}");
        let kept = fs::read_to_string(host.root.path().join("profile/remote-settings.json")).unwrap();
        assert_eq!(kept, cached);
    }
}

#[tokio::test]
async fn a_managed_source_that_allows_more_is_refused_without_its_contents() {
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
        "",
    ] {
        for path in ["policy/managed-settings.json", "policy/managed-settings.d/a.json"] {
            let host = Host::new();
            host.write(path, settings);
            let refused = host.refusal().await.expect(settings);
            assert!(!refused.contains("secret"), "{refused}");
        }
    }
    for servers in [r#"{"mcpServers":{}}"#, "{}", r#"{"mcpServers":{"own":{}}}"#] {
        let host = Host::new();
        host.write("policy/managed-mcp.json", servers);
        assert!(host.refusal().await.unwrap().contains("managed-mcp.json"), "{servers}");
    }
}

#[tokio::test]
async fn a_source_that_cannot_be_read_or_is_a_link_is_refused() {
    let host = Host::new();
    fs::create_dir(host.root.path().join("profile/remote-settings.json")).unwrap();
    assert!(host.refusal().await.unwrap().contains("cannot be read safely"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        for (target, link) in [
            ("missing", "policy/managed-settings.json"),
            ("elsewhere", "policy/managed-settings.json"),
            ("elsewhere", "profile/remote-settings.json"),
        ] {
            let host = Host::new();
            host.write("elsewhere", "{}");
            symlink(host.root.path().join(target), host.root.path().join(link)).unwrap();
            assert!(host.refusal().await.unwrap().contains("without links"), "{target} {link}");
        }
        let host = Host::new();
        fs::rename(host.root.path().join("profile"), host.root.path().join("real")).unwrap();
        symlink(host.root.path().join("real"), host.root.path().join("profile")).unwrap();
        assert!(host.refusal().await.is_some(), "a linked account folder");
    }
}

/// Discovery stops at such a refusal instead of naming another CLI's error.
#[tokio::test]
async fn a_refusal_of_a_source_or_of_the_plan_holds_for_every_cli() {
    for (path, text) in [
        ("profile/remote-settings.json", r#"{"hooks":{}}"#),
        ("policy/managed-settings.json", r#"{"hooks":{}}"#),
        ("policy/managed-settings.json", ""),
        ("policy/managed-mcp.json", "{}"),
    ] {
        let host = Host::new();
        host.write(path, text);
        let refused = host.admit().await.err().unwrap();
        assert!(refused.is_account_wide(), "{path} {text:?}: {}", refused.message);
    }
    let host = Host::new();
    fs::create_dir(host.root.path().join("profile/remote-settings.json")).unwrap();
    assert!(host.admit().await.err().unwrap().is_account_wide());
    assert!(check_plan(ON, "team").unwrap_err().is_account_wide());
}

#[tokio::test]
async fn the_start_is_refused_if_a_source_or_the_folder_changed() {
    type Change = fn(&Host);
    let changes: [(&str, Change); 5] = [
        ("cache written", |host| host.write("profile/remote-settings.json", "{}")),
        ("managed added", |host| host.write("policy/managed-settings.json", "{}")),
        ("fragment added", |host| host.write("policy/managed-settings.d/b.json", "{}")),
        ("servers added", |host| host.write("policy/managed-mcp.json", "{}")),
        ("folder replaced", |host| {
            let root = host.root.path();
            fs::rename(root.join("profile"), root.join("old")).unwrap();
            fs::create_dir(root.join("profile")).unwrap();
        }),
    ];
    for (name, change) in changes {
        let host = Host::new();
        let mut gate = host.admit().await.unwrap();
        gate().unwrap();
        change(&host);
        assert_eq!(gate().unwrap_err().code, "local_only_refused", "{name}");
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
    let folder = crate::system::platform::resolve(&host.root.path().join("profile")).unwrap();
    let env = vec![("CLAUDE_CONFIG_DIR".into(), folder.clone().into_os_string())];
    let (_cancel, stop) = crate::system::process::stop_channel();
    let deadline = Instant::now() + Duration::from_secs(20);
    crate::system::process::CHILD_ENVIRONMENT
        .scope(env, async {
            let refused = admit_start(ON, "Test", &folder, &stop, deadline).await;
            assert_eq!(refused.err().unwrap().code(), Some("local_only_refused"));
            let off = admit_start(LocalOnly::Off, "Test", &folder, &stop, deadline).await;
            assert!(off.unwrap().is_open());
        })
        .await;
}
