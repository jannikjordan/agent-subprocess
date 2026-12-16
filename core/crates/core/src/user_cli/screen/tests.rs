use super::*;
use crate::{
    auth::configured_environment,
    platform::{Platform, TemporaryDirectory},
    process::{self, Invocation, Reply},
    providers::Provider,
};
use serde_json::json;

struct Fixture {
    temp: TemporaryDirectory,
    home: PathBuf,
    cwd: PathBuf,
    env: Environment,
}
impl Fixture {
    fn new() -> Self {
        let temp = TemporaryDirectory::for_test();
        let base = fs::canonicalize(temp.path()).unwrap();
        let home = base.join("home");
        let cwd = base.join("workspace");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let source = [
            ("HOME".into(), home.clone().into_os_string()),
            ("USERPROFILE".into(), home.clone().into_os_string()),
        ]
        .into();
        let env = configured_environment(&source).unwrap();
        Self {
            temp,
            home,
            cwd,
            env,
        }
    }
    fn write(&self, path: impl AsRef<Path>, data: impl AsRef<[u8]>) {
        fs::create_dir_all(path.as_ref().parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
    fn discover(&self) -> Result<Screen> {
        claude::discover(
            &self.cwd,
            &self.home,
            Some(&self.home.join("roaming")),
            Platform::Linux,
            self.env.clone(),
            Instant::now() + Duration::from_secs(10),
        )
    }
    fn user(&self) -> PathBuf {
        self.home.join(".claude/settings.json")
    }
    fn fake(&self) -> Vec<std::ffi::OsString> {
        let path = self.temp.path().join("scenario.json");
        self.write(
            &path,
            json!({"record_env":["CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST","ANTHROPIC_API_KEY","DO_NOT_TRACK"],"run":{"steps":[{"read_stdin":{"expect":"Synthetic"}},{"stdout":"safe"}]}})
                .to_string(),
        );
        vec![
            crate::evidence::schema_fake_cli().as_os_str().to_owned(),
            path.into_os_string(),
        ]
    }
    async fn run(&self, argv: &[std::ffi::OsString], screen: &Screen) -> Result<()> {
        process::start_test_spawner();
        let (handle, stop) = process::stop_channel();
        crate::operation::screened_fixture(screen, &self.env, &handle, &stop, async {
            let exit = process::run_child_in(
                Invocation {
                    argv,
                    cwd: &self.cwd,
                    input: b"Synthetic".to_vec(),
                    interactive: false,
                    blank_records: false,
                    label: "run",
                },
                &mut |_| Ok(Reply::Nothing),
                &stop,
                Instant::now() + Duration::from_secs(10),
                None::<&mut fn()>,
                self.env.clone().into_iter().collect(),
                std::convert::identity,
            )
            .await
            .map_err(|e| e.into_failure())?;
            assert_eq!(exit.code, 0);
            Ok(())
        })
        .await
    }
}

#[tokio::test]
async fn every_ordinary_key_refuses_before_any_child_and_safe_settings_reach_fake() {
    let fixture = Fixture::new();
    let argv = fixture.fake();
    for key in claude::REFUSED {
        for (path, label) in [
            (fixture.user(), "user"),
            (fixture.cwd.join(".claude/settings.json"), "project"),
            (fixture.cwd.join(".claude/settings.local.json"), "local"),
        ] {
            fixture.write(&path, json!({*key: if *key == "env" { json!({"FUTURE_PROVIDER_SELECTOR":"synthetic-private"}) } else { json!(true) }}).to_string());
            let failure = match fixture.discover() {
                Ok(screen) => {
                    fixture.run(&argv, &screen).await.unwrap();
                    panic!("risky source admitted")
                }
                Err(f) => f,
            };
            assert_eq!(
                failure,
                risky(
                    Provider::Claude,
                    match label {
                        "user" => Source::User,
                        "project" => Source::Project,
                        _ => Source::Local,
                    },
                    key
                )
            );
            assert!(!failure.message.contains("synthetic-private"));
            assert!(!fixture.temp.path().join("observations.jsonl").exists());
            fs::remove_file(path).unwrap();
        }
    }
    fixture.write(fixture.user(), br#"{"hooks":{},"mcpServers":{},"enabledPlugins":{},"env":{},"fastMode":false,"model":"synthetic-model"}"#);
    let screen = fixture.discover().unwrap();
    fixture.run(&argv, &screen).await.unwrap();
    let observations = fs::read_to_string(fixture.temp.path().join("observations.jsonl")).unwrap();
    let record: serde_json::Value =
        serde_json::from_str(observations.lines().next().unwrap()).unwrap();
    assert!(record["env"]["CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST"].is_null());
    assert!(record["env"]["ANTHROPIC_API_KEY"].is_null());
    assert_eq!(record["env"]["DO_NOT_TRACK"], "1");
}

#[test]
fn parser_rejects_duplicate_decoded_keys_and_all_malformed_inputs() {
    for data in [
        br#"{"env":{},"\u0065nv":{}}"#.as_slice(),
        br#"{"hooks":{"x":1,"\u0078":2}}"#,
        br#"{"hooks":[{"a":1,"a":2}]}"#,
        b"[]",
        b"null",
        b"{} trailing",
        b"{",
        b"\xff",
        b"\xef\xbb\xbf{}",
    ] {
        assert_eq!(
            claude::settings(data, Source::User).unwrap_err(),
            refusal(Provider::Claude, Refusal::Unsafe)
        );
    }
    for value in [
        json!(null),
        json!(false),
        json!(""),
        json!([]),
        json!({"A":"x"}),
    ] {
        assert!(
            claude::settings(json!({"env":value}).to_string().as_bytes(), Source::User).is_err()
        );
    }
    for value in [json!(null), json!(0), json!("false"), json!({})] {
        assert!(
            claude::settings(
                json!({"fastMode":value}).to_string().as_bytes(),
                Source::User
            )
            .is_err()
        );
    }
    for key in [
        "config",
        "profile",
        "profiles",
        "include",
        "includes",
        "extends",
        "configRoot",
        "settingsSources",
    ] {
        assert_eq!(
            claude::settings(json!({key:"private"}).to_string().as_bytes(), Source::User)
                .unwrap_err(),
            refusal(Provider::Claude, Refusal::Federation)
        );
    }
    assert!(claude::settings(br#"{"futureCredentialSource":"private"}"#, Source::User).is_err());
    // Registry order beats textual order, including masked values and null keys.
    let error = claude::settings(
        br#"{"env":{"X":"private"},"apiKeyHelper":null}"#,
        Source::Project,
    )
    .unwrap_err();
    assert_eq!(
        error,
        risky(Provider::Claude, Source::Project, "apiKeyHelper")
    );
}

#[test]
fn parser_depth_entry_and_byte_limits_are_bounded() {
    let nested = |n| format!("{{\"hooks\":{}0{}}}", "[".repeat(n), "]".repeat(n));
    assert!(claude::settings(nested(30).as_bytes(), Source::User).is_ok());
    assert!(claude::settings(nested(33).as_bytes(), Source::User).is_err());
    assert!(
        claude::settings(
            format!("{{\"hooks\":[{}]}}", vec!["0"; 16_384].join(",")).as_bytes(),
            Source::User
        )
        .is_err()
    );
    assert!(claude::settings(&vec![b' '; MAX_FILE + 1], Source::User).is_err());
}

#[test]
fn discovery_order_overrides_and_managed_policy_are_separate() {
    let mut fixture = Fixture::new();
    fixture.write(fixture.user(), br#"{"env":{"PRIVATE":"x"}}"#);
    fixture.write(
        fixture.cwd.join(".claude/settings.json"),
        br#"{"apiKeyHelper":"x"}"#,
    );
    assert_eq!(
        fixture.discover().err().unwrap(),
        risky(Provider::Claude, Source::User, "env")
    );
    let alternate = fixture.home.join("alternate");
    fixture.write(alternate.join("settings.json"), b"{}");
    fixture
        .env
        .insert("CLAUDE_CONFIG_DIR".into(), alternate.into_os_string());
    assert_eq!(
        fixture.discover().err().unwrap(),
        risky(Provider::Claude, Source::Project, "apiKeyHelper")
    );
    fs::remove_file(fixture.cwd.join(".claude/settings.json")).unwrap();
    // Native managed authority remains untouched even when it contains refused ordinary keys.
    let managed = fixture.home.join("alternate/managed-settings.json");
    let policy =
        br#"{"env":{"CLAUDE_CODE_USE_BEDROCK":"1"},"modelOverrides":{},"model":"managed-model"}"#;
    fixture.write(&managed, policy);
    assert!(fixture.discover().is_ok());
    assert_eq!(fs::read(managed).unwrap(), policy);
    fixture.write(
        fixture.home.join("alternate/settings.json"),
        br#"{"modelOverrides":{}}"#,
    );
    assert!(fixture.discover().is_err());
}

#[test]
fn federation_presence_is_refused_without_reading_selector_contents_on_every_os() {
    for platform in [Platform::Darwin, Platform::Linux, Platform::Win32] {
        for file in ["active_config", "configs/default.json"] {
            let fixture = Fixture::new();
            let roaming = fixture.home.join("roaming");
            let root = claude::federation_root(platform, &fixture.home, Some(&roaming)).unwrap();
            fixture.write(root.join(file), b"\xffPRIVATE_NOT_JSON");
            assert_eq!(
                claude::discover(
                    &fixture.cwd,
                    &fixture.home,
                    Some(&roaming),
                    platform,
                    fixture.env.clone(),
                    Instant::now() + Duration::from_secs(2)
                )
                .err()
                .unwrap(),
                refusal(Provider::Claude, Refusal::Federation)
            );
        }
    }
    assert!(claude::federation_root(Platform::Win32, Path::new("/home"), None).is_err());
}

#[test]
fn roots_cover_worktrees_main_checkout_and_deduplicate_sources() {
    let fixture = Fixture::new();
    let main = fixture.home.join("main");
    let admin = main.join(".git/worktrees/fixture");
    fixture.write(admin.join("commondir"), b"../..\n");
    fixture.write(
        admin.join("gitdir"),
        fixture.cwd.join(".git").to_str().unwrap(),
    );
    fixture.write(
        fixture.cwd.join(".git"),
        format!("gitdir: {}\n", admin.display()),
    );
    fixture.write(
        main.join(".claude/settings.local.json"),
        br#"{"apiKeyHelper":false}"#,
    );
    assert_eq!(
        fixture.discover().err().unwrap(),
        risky(Provider::Claude, Source::Local, "apiKeyHelper")
    );
    fs::remove_file(main.join(".claude/settings.local.json")).unwrap();
    let screen = fixture.discover().unwrap();
    assert!(
        screen
            .candidates
            .contains(&main.join(".claude/settings.local.json"))
    );
    fixture.write(admin.join("gitdir"), "unrelated");
    assert_eq!(
        fixture.discover().err().unwrap(),
        refusal(Provider::Claude, Refusal::Discovery)
    );
    let fixture = Fixture::new();
    fs::create_dir(fixture.cwd.join(".git")).unwrap();
    let screen = fixture.discover().unwrap();
    assert_eq!(
        screen
            .candidates
            .iter()
            .filter(|p| **p == fixture.cwd.join(".claude/settings.local.json"))
            .count(),
        1
    );
}

#[test]
fn nonregular_files_aliases_unknown_roots_and_limits_refuse() {
    let mut fixture = Fixture::new();
    fs::create_dir_all(fixture.user()).unwrap();
    assert!(fixture.discover().is_err());
    fs::remove_dir(fixture.user()).unwrap();
    fixture.write(fixture.user(), vec![b' '; MAX_FILE + 1]);
    assert!(fixture.discover().is_err());
    fs::remove_file(fixture.user()).unwrap();
    fixture
        .env
        .insert("CLAUDE_CONFIG_DIR".into(), "relative".into());
    assert_eq!(
        fixture.discover().err().unwrap(),
        refusal(Provider::Claude, Refusal::Discovery)
    );
    let mut screen = Screen::new(
        Provider::Codex,
        Environment::new(),
        Instant::now() + Duration::from_secs(10),
    );
    for index in 0..MAX_PATHS {
        screen
            .read(&fixture.cwd.join(format!("absent-{index}")))
            .unwrap();
    }
    assert!(screen.read(&fixture.cwd.join("one-more")).is_err());
    let deep = (0..129).fold(fixture.cwd.clone(), |p, _| p.join("d"));
    assert!(screen.roots(&deep).is_err());
    let mut screen = Screen::new(
        Provider::Codex,
        Environment::new(),
        Instant::now() + Duration::from_secs(10),
    );
    for index in 0..8 {
        let p = fixture.cwd.join(format!("size-{index}"));
        fixture.write(&p, vec![b' '; MAX_FILE]);
        screen.read(&p).unwrap();
    }
    fixture.write(fixture.cwd.join("excess"), b"x");
    assert!(screen.read(&fixture.cwd.join("excess")).is_err());
}

#[cfg(unix)]
#[test]
fn symlink_files_and_directory_aliases_refuse() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    fixture.write(fixture.home.join("safe.json"), b"{}");
    fs::create_dir_all(fixture.user().parent().unwrap()).unwrap();
    symlink(fixture.home.join("safe.json"), fixture.user()).unwrap();
    assert!(fixture.discover().is_err());
    fs::remove_file(fixture.user()).unwrap();
    fs::remove_dir(fixture.home.join(".claude")).unwrap();
    symlink(&fixture.cwd, fixture.home.join(".claude")).unwrap();
    assert!(fixture.discover().is_err());
}

#[tokio::test(start_paused = true)]
async fn stability_checks_absence_content_replacement_roots_environment_and_deadline() {
    for change in 0..5 {
        let fixture = Fixture::new();
        fixture.write(fixture.user(), b"{}");
        let screen = fixture.discover().unwrap();
        match change {
            0 => fixture.write(fixture.user(), b"{ }"),
            1 => {
                fs::remove_file(fixture.user()).unwrap();
                fixture.write(fixture.user(), b"{}");
            }
            2 => fixture.write(fixture.cwd.join(".claude/settings.local.json"), b"{}"),
            3 => {
                fs::rename(&fixture.cwd, fixture.cwd.with_extension("old")).unwrap();
                fs::create_dir(&fixture.cwd).unwrap();
            }
            _ => {
                fs::remove_file(fixture.user()).unwrap();
            }
        }
        assert_eq!(
            screen.recheck(&fixture.env).unwrap_err(),
            refusal(Provider::Claude, Refusal::Stability)
        );
        assert_eq!(
            screen.watch(|| fixture.env.clone()).await,
            refusal(Provider::Claude, Refusal::Stability)
        );
    }
    let fixture = Fixture::new();
    let screen = fixture.discover().unwrap();
    let mut changed = fixture.env.clone();
    changed.insert(
        "CLAUDE_CONFIG_DIR".into(),
        fixture.cwd.clone().into_os_string(),
    );
    assert!(screen.recheck(&changed).is_err());
    tokio::time::advance(Duration::from_secs(11)).await;
    assert_eq!(
        screen.recheck(&fixture.env).unwrap_err(),
        Failure::timeout()
    );
}

#[test]
fn configured_environment_preserves_authority_and_drops_ambient_credentials() {
    let source = [
        ("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST".into(), "1".into()),
        ("ANTHROPIC_API_KEY".into(), "private".into()),
        ("CLAUDE_CONFIG_DIR".into(), "configured".into()),
    ]
    .into();
    let env = configured_environment(&source).unwrap();
    for key in ["CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "ANTHROPIC_API_KEY"] {
        assert!(!env.contains_key(OsStr::new(key)));
    }
    assert_eq!(
        env.get(OsStr::new("CLAUDE_CONFIG_DIR")),
        Some(&"configured".into())
    );
    assert_eq!(env.get(OsStr::new("DO_NOT_TRACK")), Some(&"1".into()));
    assert_eq!(
        env.get(OsStr::new("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")),
        Some(&"1".into())
    );
}

#[test]
fn shared_registry_supports_codex_without_claude_specific_discovery() {
    for source in [
        Source::User,
        Source::Project,
        Source::Local,
        Source::Ancestor,
        Source::System,
        Source::Federation,
    ] {
        let error = risky(Provider::Codex, source, "model_provider");
        assert!(
            error
                .message
                .starts_with("Codex user configuration contains unsupported model_provider in ")
        );
        assert_eq!(error.code, "unsupported_setting");
    }
}

#[tokio::test]
async fn drift_stops_the_fake_and_waits_for_cleanup_without_replaying() {
    let fixture = Fixture::new();
    fixture.write(fixture.user(), b"{}");
    let argv = fixture.fake();
    fixture.write(
        fixture.temp.path().join("scenario.json"),
        json!({"run":{"steps":[
            {"touch":"home/.claude/settings.json"},
            {"wait_for_file":"never-released", "timeout_ms":5000}
        ]}})
        .to_string(),
    );
    let screen = fixture.discover().unwrap();
    assert_eq!(
        fixture.run(&argv, &screen).await.unwrap_err(),
        refusal(Provider::Claude, Refusal::Stability)
    );
    let observed = fs::read_to_string(fixture.temp.path().join("observations.jsonl")).unwrap();
    assert_eq!(
        observed
            .lines()
            .filter(|line| line.contains("\"kind\":\"run\""))
            .count(),
        1
    );
}

#[tokio::test]
async fn non_key_refusals_never_execute_the_fake() {
    for case in 0..6 {
        let fixture = Fixture::new();
        let argv = fixture.fake();
        match case {
            0 => fixture.write(fixture.user(), br#"{"hooks":{"x":1,"x":2}}"#),
            1 => fixture.write(fixture.user(), b"[]"),
            2 => fixture.write(fixture.user(), br#"{"profile":"private"}"#),
            3 => fixture.write(
                fixture.home.join(".config/anthropic/active_config"),
                b"private",
            ),
            4 => fixture.write(fixture.cwd.join(".git"), b"gitdir: missing"),
            _ => fixture.write(fixture.user(), vec![b' '; MAX_FILE + 1]),
        }
        if let Ok(screen) = fixture.discover() {
            fixture.run(&argv, &screen).await.unwrap();
        }
        assert!(!fixture.temp.path().join("observations.jsonl").exists());
    }
    let fixture = Fixture::new();
    let argv = fixture.fake();
    let screen = fixture.discover().unwrap();
    fixture.write(fixture.user(), b"{}");
    assert!(fixture.run(&argv, &screen).await.is_err());
    assert!(!fixture.temp.path().join("observations.jsonl").exists());
}
