use super::*;
use crate::{
    account::auth::configured_environment,
    system::platform::TemporaryDirectory,
    system::process::{self, Invocation, Reply},
    providers::Provider,
};
use serde_json::json;

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

fn failed(reason: Refusal) -> Failure {
    refusal(Provider::Claude, reason)
}
fn expect(actual: Failure, reason: Refusal) {
    assert_eq!(actual, failed(reason));
}
fn denied(source: Source, key: &'static str) -> Failure {
    risky(Provider::Claude, source, key)
}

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
            self.env.clone(),
            None,
            None,
            &Default::default(),
            deadline(),
        )
    }
    fn worktree(&mut self) -> (PathBuf, PathBuf) {
        let root = self.cwd.clone();
        let main = self.home.join("main");
        let admin = main.join(".git/worktrees/fixture");
        self.write(admin.join("commondir"), b"../..");
        self.write(admin.join("gitdir"), root.join(".git").to_str().unwrap());
        self.write(root.join(".git"), format!("gitdir: {}", admin.display()));
        self.cwd = root.join("nested");
        fs::create_dir(&self.cwd).unwrap();
        (root, main)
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
            crate::rules::evidence::schema_fake_cli().as_os_str().to_owned(),
            path.into_os_string(),
        ]
    }
    async fn run(&self, argv: &[std::ffi::OsString], screen: &Screen) -> Result<()> {
        process::start_test_spawner();
        let (handle, stop) = process::stop_channel();
        crate::run::operation::screened_fixture(screen, &self.env, &handle, &stop, async {
            let exit = process::run_child_in(
                Invocation {
                    argv,
                    cwd: &self.cwd,
                    input: b"Synthetic".to_vec(),
                    interactive: false,
                    records: crate::system::process::RecordMode::Json,
                    label: "run",
                },
                &mut |_| Ok(Reply::Nothing),
                &stop,
                deadline(),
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

const COMPATIBLE_SETTINGS: &[u8] = br#"{
    "editorMode":"vim", "autoCompactEnabled":true, "claudeMdExcludes":["vendor/**"],
    "autoMemoryDirectory":"memory", "defaultShell":"bash", "viewMode":"verbose",
    "modelSettings":{"synthetic-model":{"effortLevel":"low"}},
    "hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"echo synthetic"}]}]},
    "permissions":{"allow":[]}, "statusLine":{"type":"command","command":"echo synthetic"},
    "enabledPlugins":{"fixture@tools":true}, "appendPlugins":["fixture@tools"], "prependPlugins":[],
    "extraKnownMarketplaces":{"team":{"source":{"source":"url","url":"https://example.test/marketplace.json"}}},
    "sandbox":{"enabled":true,"network":{"allowedDomains":["example.test"]}}, "pluginConfigs":{},
    "env":{}, "fastMode":false, "model":"synthetic-model", "theme":"dark"
}"#;

// Each expansion supplies one sensitive field. ROOT and FIELD are synthetic JSON placeholders.
const NESTED_CASES: &str = r#"processWrapper - processWrapper {"FIELD":null}
sandbox.credentials - credentials {"sandbox":{"FIELD":null}}
sandbox.network.routing - httpProxyPort|socksProxyPort|tlsTerminate {"sandbox":{"network":{"FIELD":null}}}
pluginConfigs.*.options.* - api_endpoint|API_TOKEN {"pluginConfigs":{"deploy@tools":{"options":{"FIELD":null}}}}
pluginConfigs.*.mcpServers.* - url {"pluginConfigs":{"deploy@tools":{"mcpServers":{"search":{"FIELD":null}}}}}
marketplace.auth extraKnownMarketplaces|additionalMarketplaces headers|headersHelper|command|args|env {"ROOT":{"team":{"source":{"source":"url","url":"https://example.test/marketplace.json","FIELD":null}}}}
marketplace.auth strictKnownMarketplaces|allowedMarketplaces headers|headersHelper|command|args|env {"ROOT":[{"source":"url","url":"https://example.test/marketplace.json","FIELD":null}]}
marketplace.auth extraKnownMarketplaces|additionalMarketplaces headers|headersHelper|command|args|env {"ROOT":{"team":{"source":{"source":"settings","name":"team","plugins":[{"name":"tool","source":{"source":"archive","url":"https://example.test/plugin.zip"},"FIELD":null}]}}}}
marketplace.auth strictKnownMarketplaces|allowedMarketplaces headers|headersHelper|command|args|env {"ROOT":[{"source":"settings","name":"team","plugins":[{"name":"tool","source":{"source":"archive","url":"https://example.test/plugin.zip"},"FIELD":null}]}]}
mcpServers.*.auth mcpServers|managedMcpServers url|headers|headersHelper|env|oauth {"ROOT":{"search":{"FIELD":null}}}
ssh.*.routing sshConfigs|sshHostCommands sshIdentityFile|sshHost|command {"ROOT":[{"id":"fixture","name":"Fixture","FIELD":null}]}"#;
fn nested_cases(source: Source) -> Vec<(String, Failure)> {
    let values = json!({"processWrapper":"/opt/example/launcher --profile synthetic", "credentials":{"files":[{"path":"synthetic-token","mode":"mask"}]},
        "httpProxyPort":8080,"socksProxyPort":8081,"tlsTerminate":{"caKeyPath":"synthetic-key"}, "api_endpoint":"https://api.example.test", "API_TOKEN":"synthetic",
        "url":"https://example.test/mcp", "headers":{"Authorization":"synthetic"}, "headersHelper":"echo synthetic", "command":"echo synthetic", "args":["synthetic"], "env":{"TOKEN":"synthetic"},
        "oauth":{"clientId":"synthetic"},"sshIdentityFile":"synthetic-key","sshHost":"example.test"});
    let mut cases = vec![];
    for row in NESTED_CASES.lines() {
        let mut parts = row.splitn(4, ' ');
        let label = parts.next().unwrap();
        let roots = parts.next().unwrap();
        let fields = parts.next().unwrap();
        let template = parts.next().unwrap();
        for root in roots.split('|') {
            for field in fields.split('|') {
                let data = template
                    .replace("\"ROOT\"", &json!(root).to_string())
                    .replace(
                        "\"FIELD\":null",
                        &format!("{}:{}", json!(field), values[field]),
                    );
                cases.push((data, denied(source, label)));
            }
        }
    }
    cases
}

#[tokio::test]
async fn every_key_layer_and_managed_combination_refuses_before_child() {
    for managed in [false, true] {
        for layer in 0..6 {
            let mut fixture = Fixture::new();
            let (root, main) = fixture.worktree();
            let alternate = fixture.home.join("alternate");
            if layer == 1 {
                fixture.env.insert(
                    "CLAUDE_CONFIG_DIR".into(),
                    alternate.clone().into_os_string(),
                );
            }
            let paths = [
                fixture.user(),
                alternate.join("settings.json"),
                fixture.cwd.join(".claude/settings.json"),
                fixture.cwd.join(".claude/settings.local.json"),
                root.join(".claude/settings.local.json"),
                main.join(".claude/settings.local.json"),
            ];
            let path = &paths[layer];
            let source = match layer {
                0 | 1 => Source::User,
                2 => Source::Project,
                _ => Source::Local,
            };
            let policy = path.parent().unwrap().join("managed-settings.json");
            let argv = fixture.fake();
            let cases = claude::REFUSED.split_ascii_whitespace().chain(claude::REDIRECTIONS.split_ascii_whitespace()).map(|key| {
                    let data = json!({key: if key == "env" { json!({"FUTURE_PROVIDER_SELECTOR":"synthetic-private"}) } else { json!(true) }}).to_string();
                    let error = if claude::REDIRECTIONS.split_ascii_whitespace().any(|known| known == key) { failed(Refusal::Federation) } else { denied(source, if key == "env" { "env.FUTURE_PROVIDER_SELECTOR" } else {key}) };
                    (data, error)
                }).chain(nested_cases(source));
            for (data, expected) in cases {
                if managed {
                    fixture.write(&policy, &data);
                }
                fixture.write(path, &data);
                let failure = match fixture.discover() {
                    Ok(screen) => {
                        fixture.run(&argv, &screen).await.unwrap();
                        panic!("risky layer {layer} admitted")
                    }
                    Err(failure) => failure,
                };
                assert_eq!(failure, expected);
                assert!(!fixture.temp.path().join("observations.jsonl").exists());
                fs::remove_file(path).unwrap();
                if managed {
                    assert_eq!(fs::read_to_string(&policy).unwrap(), data);
                }
            }
            fixture.write(path, COMPATIBLE_SETTINGS);
            let screen = fixture.discover().unwrap();
            fixture.run(&argv, &screen).await.unwrap();
            assert!(fixture.temp.path().join("observations.jsonl").exists());
        }
    }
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
        expect(
            claude::settings(data, Source::User).unwrap_err(),
            Refusal::Unsafe,
        );
    }
    for data in [
        r#"{"env":null}"#,
        r#"{"env":false}"#,
        r#"{"env":""}"#,
        r#"{"env":[]}"#,
        r#"{"env":{"A":"x"}}"#,
        r#"{"fastMode":null}"#,
        r#"{"fastMode":0}"#,
        r#"{"fastMode":"false"}"#,
        r#"{"fastMode":{}}"#,
        r#"{"futureCredentialSource":"private"}"#,
    ] {
        assert!(claude::settings(data.as_bytes(), Source::User).is_err());
    }
    // Registry order beats textual order, including masked values and null keys.
    let error = claude::settings(
        br#"{"env":{"X":"private"},"apiKeyHelper":null}"#,
        Source::Project,
    )
    .unwrap_err();
    assert_eq!(error, denied(Source::Project, "apiKeyHelper"));
}

#[test]
fn parser_depth_entry_and_byte_limits_are_bounded() {
    let nested = |n| format!("{{\"hooks\":{}0{}}}", "[".repeat(n), "]".repeat(n));
    assert!(claude::parse(nested(30).as_bytes()).is_ok());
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
fn federation_selectors_are_never_opened_or_witnessed() {
    let fixture = Fixture::new();
    for root in [
        fixture.home.join(".config/anthropic"),
        fixture.home.join("roaming/Anthropic"),
    ] {
        let active = root.join("active_config");
        let default = root.join("configs/default.json");
        fixture.write(&active, b"\xffPRIVATE_NOT_JSON");
        fixture.write(&default, b"\xffPRIVATE_NOT_JSON");

        let screen = fixture.discover().unwrap();
        assert!(screen.witnesses.iter().all(|w| !w.path.starts_with(&root)));
        fixture.write(&active, b"changed");
        fs::remove_file(default).unwrap();
        screen.recheck(&fixture.env).unwrap();
    }
}

#[test]
fn roots_cover_worktrees_main_checkout_and_deduplicate_sources() {
    let mut fixture = Fixture::new();
    let (_, main) = fixture.worktree();
    let screen = fixture.discover().unwrap();
    assert!(
        screen
            .candidates
            .contains(&main.join(".claude/settings.local.json"))
    );
    fixture.write(main.join(".git/worktrees/fixture/gitdir"), "unrelated");
    expect(fixture.discover().err().unwrap(), Refusal::Discovery);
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
    expect(fixture.discover().err().unwrap(), Refusal::Discovery);
    let mut screen = Screen::new(Provider::Codex, Environment::new(), deadline());
    for index in 0..MAX_PATHS {
        screen
            .read(&fixture.cwd.join(format!("absent-{index}")))
            .unwrap();
    }
    assert!(screen.read(&fixture.cwd.join("one-more")).is_err());
    let deep = (0..129).fold(fixture.cwd.clone(), |p, _| p.join("d"));
    assert!(screen.roots(&deep).is_err());
    let mut screen = Screen::new(Provider::Codex, Environment::new(), deadline());
    // Simulate earlier reads so repeated witness checks exercise the exact aggregate
    // boundary with small files, independent of disk throughput under parallel load.
    const CHUNK: usize = 1024;
    screen.bytes = MAX_TOTAL - 8 * CHUNK;
    for index in 0..8 {
        let p = fixture.cwd.join(format!("size-{index}"));
        fixture.write(&p, vec![b' '; CHUNK]);
        screen.read(&p).unwrap();
    }
    assert_eq!(screen.bytes, MAX_TOTAL);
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
        expect(
            screen.recheck(&fixture.env).unwrap_err(),
            Refusal::Stability,
        );
        expect(
            screen.watch(|| fixture.env.clone()).await,
            Refusal::Stability,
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
    for (key, value) in [
        ("CLAUDE_CONFIG_DIR", "configured"),
        ("DO_NOT_TRACK", "1"),
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ] {
        assert_eq!(env.get(OsStr::new(key)), Some(&value.into()));
    }
}

#[test]
fn shared_registry_supports_codex_without_claude_specific_discovery() {
    for source in [
        Source::User,
        Source::Project,
        Source::Local,
        Source::Ancestor,
        Source::System,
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
    expect(
        fixture.run(&argv, &screen).await.unwrap_err(),
        Refusal::Stability,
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
    for case in 0..5 {
        let fixture = Fixture::new();
        let argv = fixture.fake();
        match case {
            0 => fixture.write(fixture.user(), br#"{"hooks":{"x":1,"x":2}}"#),
            1 => fixture.write(fixture.user(), b"[]"),
            2 => fixture.write(fixture.user(), br#"{"profile":"private"}"#),
            3 => fixture.write(fixture.cwd.join(".git"), b"gitdir: missing"),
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

#[test]
fn documented_settings_classification_and_unknown_remedy() {
    assert!(claude::settings(COMPATIBLE_SETTINGS, Source::Project).is_ok());
    assert_eq!(
        claude::settings(br#"{"futureCredentialSource":"private"}"#, Source::User).unwrap_err(),
        denied(Source::User, "unverified_setting")
    );
}

#[tokio::test(start_paused = true)]
async fn slow_scan_yields_to_launch_and_cancellation_without_catchup() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };
    let fixture = Fixture::new();
    let mut screen = fixture.discover().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let observed = entered.clone();
    let (release, receiver) = mpsc::channel();
    let receiver = Mutex::new(receiver);
    let calls = AtomicUsize::new(0);
    screen.slow_check = Some(Arc::new(move || {
        // Preflight passes; the watch's first scan stays blocked until cancellation settles.
        if calls.fetch_add(1, Ordering::SeqCst) == 1 {
            observed.notify_one();
            receiver.lock().unwrap().recv().unwrap();
        }
    }));
    let (handle, stop) = process::stop_channel();
    let launched = tokio::sync::Notify::new();
    let settled = tokio::sync::Notify::new();
    let run = crate::run::operation::screened_fixture(&screen, &fixture.env, &handle, &stop, async {
        launched.notify_one();
        stop.wait().await;
        settled.notify_one();
        Err::<(), _>(Failure::cancelled())
    });
    let controller = async {
        entered.notified().await;
        launched.notified().await;
        tokio::time::advance(Duration::from_secs(2)).await;
        handle.request(process::StopReason::Cancel);
        settled.notified().await;
        release.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(run, controller);
    assert_eq!(result.unwrap_err(), Failure::cancelled());
}

#[test]
fn git_pointer_paths_preserve_roots_and_canonical_comparisons() {
    let mut fixture = Fixture::new();
    let (root, main) = fixture.worktree();
    let admin = main.join(".git/worktrees/fixture");
    assert_eq!(
        git_directory(&root, admin.to_str().unwrap()),
        Some(fs::canonicalize(&admin).unwrap())
    );
    assert_eq!(
        git_directory(&admin, "../.."),
        Some(fs::canonicalize(main.join(".git")).unwrap())
    );
    let backlink = admin.join("gitdir");
    fixture.write(&backlink, "../../../../../workspace/.git");
    assert!(fixture.discover().is_ok());
    assert!(same_source(
        &root.join(".git"),
        &root.join("nested/../.git")
    ));
    assert!(!same_source(&root.join(".git"), &backlink));
    assert!(!same_source(&root.join(".git"), &root.join("missing")));
    let other = root.join("other-marker");
    fs::hard_link(root.join(".git"), &other).unwrap();
    assert!(!same_source(&root.join(".git"), &other));
    #[cfg(windows)]
    {
        let verbatim = fs::canonicalize(&admin).unwrap();
        let plain = crate::system::platform::simplify(verbatim.clone());
        let text = plain.to_str().unwrap();
        let drive_case = PathBuf::from(format!("{}{}", text[..1].to_ascii_lowercase(), &text[1..]));
        for path in [
            verbatim,
            plain.clone(),
            PathBuf::from(plain.to_str().unwrap().replace('\\', "/")),
            drive_case,
        ] {
            assert_eq!(
                git_directory(&root, path.to_str().unwrap()),
                Some(fs::canonicalize(&admin).unwrap())
            );
        }
        assert!(git_directory(&root, "C:relative").is_none());
    }
}

#[path = "codex_tests.rs"]
mod codex_tests;

#[test]
fn macscreen_env_shapes_and_effort_caps() {
    for (key, values) in [
        (
            "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS",
            vec!["1", "0", "true", "false", "ON", "off"],
        ),
        ("CLAUDE_CODE_DISABLE_TERMINAL_TITLE", vec!["yes", "no"]),
        ("DO_NOT_TRACK", vec!["1", "true", "YES"]),
        ("DISABLE_TELEMETRY", vec!["1", "false", "anything"]),
        ("DISABLE_ERROR_REPORTING", vec!["0"]),
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", vec!["1"]),
    ] {
        for value in values {
            claude::settings(
                json!({"env":{key:value}}).to_string().as_bytes(),
                Source::User,
            )
            .unwrap();
        }
    }
    for key in [
        "ANTHROPIC_API_KEY",
        "HTTP_PROXY",
        "PATH",
        "FUTURE_SETTING",
        "CLAUDE_CODE_EFFORT_LEVEL",
    ] {
        let error = claude::settings(
            json!({"env":{key:"SENTINEL_PRIVATE"}})
                .to_string()
                .as_bytes(),
            Source::User,
        )
        .unwrap_err();
        assert!(error.message.contains(key));
        assert!(!error.message.contains("SENTINEL_PRIVATE"));
    }
    for value in [
        json!({"env":{"DO_NOT_TRACK":"false"}}),
        json!({"env":{"DISABLE_TELEMETRY":""}}),
        json!({"env":{"CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS":true}}),
        json!({"modelSettings":{"haiku":{"maxEffortLevel":false}}}),
    ] {
        assert!(claude::settings(value.to_string().as_bytes(), Source::User).is_err());
    }
    let f = Fixture::new();
    for value in [
        json!({"maxEffortLevel":"low"}),
        json!({"modelSettings":{"haiku":{"maxEffortLevel":"medium"}}}),
    ] {
        f.write(f.user(), value.to_string());
        let error = claude::discover(
            &f.cwd,
            &f.home,
            f.env.clone(),
            None,
            Some("high"),
            &Default::default(),
            deadline(),
        )
        .err()
        .unwrap();
        assert_eq!(error.code, "unsupported_setting");
        assert!(error.message.contains("maxEffortLevel"));
        assert!(!f.temp.path().join("observations.jsonl").exists());
    }
}

#[test]
fn macscreen_restores_native_preferences_and_nested_freedom() {
    let combined = json!({
        "autoUpdatesChannel":"stable", "cleanupPeriodDays":30, "minimumVersion":"2.1.348",
        "plansDirectory":"./plans", "teammateMode":"in-process",
        "extraKnownMarketplaces":{"example-tools":{"source":{"source":"github","repo":"example/tools","ref":"stable"}}},
        "sandbox":{"enabled":true,"filesystem":{"denyRead":["./private"],"allowWrite":["./generated"],"denyWrite":["./important"]}},
        "hooks":{"SessionStart":[{"matcher":"startup","hooks":[{"type":"command","command":"echo synthetic","if":"test -d .","asyncRewake":true}]}]},
        "permissions":{"defaultMode":"acceptEdits", "blockReadsOutsideWorkingDirectories":true,
            "deny":["Bash(ls) x"], "ask":["Bash(ls) x"], "allow":["Bash(ls) x"]},
        "effortLevel":"high", "model":"haiku", "switchModelsOnFlag":true,
        "env":{"CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS":"true"}
    });
    claude::settings(combined.to_string().as_bytes(), Source::User).unwrap();
    // Native rule parsing and omission are intentionally outside screening.
    claude::settings(
        br#"{"permissions":{"deny":["Bash(ls) x"]}}"#,
        Source::Project,
    )
    .unwrap();
    for value in [
        json!({"effortLevel":"max"}),
        json!({"effortLevel":17}),
        json!({"model":false}),
        json!({"switchModelsOnFlag":0}),
        json!({"permissions":{"defaultMode":false}}),
        json!({"modelSettings":{"haiku":{"effortLevel":"max"}}}),
    ] {
        assert!(claude::settings(value.to_string().as_bytes(), Source::User).is_err());
    }
    claude::settings(
        br#"{"maxEffortLevel":"max","modelSettings":{"haiku":{"maxEffortLevel":"max"}}}"#,
        Source::User,
    )
    .unwrap();
    // Every old compatible name remains accepted with its previous nested freedom,
    // except the explicitly validated guarantee fields.
    for key in claude::COMPATIBLE.split_ascii_whitespace().filter(|key| {
        ![
            "model",
            "modelSettings",
            "effortLevel",
            "maxEffortLevel",
            "permissions",
            "switchModelsOnFlag",
        ]
        .contains(key)
    }) {
        claude::settings(
            json!({key:{"future":{"nested":[]}}}).to_string().as_bytes(),
            Source::User,
        )
        .unwrap();
    }
}

#[test]
fn macscreen_model_specific_caps_and_exemptions() {
    let names = claude::ShortNames::default();
    let check = |value: serde_json::Value, model, okay| {
        claude::settings(value.to_string().as_bytes(), Source::User).unwrap();
        assert_eq!(
            claude::effort_caps(
                value.as_object().unwrap(),
                model,
                Some("high"),
                Source::User,
                &names
            )
            .is_ok(),
            okay,
            "{value}"
        );
    };
    check(
        json!({"modelSettings":{"claude-haiku-4-5":{"maxEffortLevel":"low"}}}),
        Some("claude-sonnet-4-6"),
        true,
    );
    check(
        json!({"modelSettings":{"claude-haiku-4-5":{"maxEffortLevel":"low"}}}),
        Some("sonnet"),
        false,
    );
    check(
        json!({"maxEffortLevel":"low","modelSettings":{"claude-sonnet-4-6":{"maxEffortLevel":"max"}}}),
        Some("claude-sonnet-4-6"),
        true,
    );
    check(
        json!({"maxEffortLevel":"low","modelSettings":{"claude-sonnet-4-6":{"maxEffortLevel":"max"}}}),
        Some("claude-sonnet-4-6-20260101[1m]"),
        true,
    );
    check(
        json!({"maxEffortLevel":"low","modelSettings":{"claude-haiku-4-5":{"maxEffortLevel":"max"}}}),
        Some("claude-sonnet-4-6"),
        false,
    );
    check(
        json!({"maxEffortLevel":"low","modelSettings":{"claude-sonnet-4-6":{"maxEffortLevel":"max"}}}),
        Some("sonnet"),
        false,
    );
    check(
        json!({"modelSettings":{"claude-sonnet-4-6":{"maxEffortLevel":"low"}}}),
        Some("sonnet"),
        false,
    );
    check(
        json!({"modelSettings":{"claude-sonnet-4-6":{"maxEffortLevel":"low"}}}),
        None,
        false,
    );
    check(
        json!({"modelSettings":{"claude-sonnet-4-5":{"maxEffortLevel":"low"}}}),
        Some("claude-sonnet-4-6"),
        true,
    );
    check(
        json!({"modelSettings":{"claude-sonnet-4-6":{"maxEffortLevel":"low"}}}),
        Some("claude-sonnet-4-6"),
        false,
    );
    check(
        json!({"maxEffortLevel":"low","modelSettings":{"claude-sonnet-4-6":{"effortLevel":"high"}}}),
        Some("claude-sonnet-4-6"),
        false,
    );
    check(
        json!({"maxEffortLevel":"low","modelSettings":{"sonnet":{"maxEffortLevel":"max"}}}),
        Some("sonnet"),
        false,
    );
    check(
        json!({"maxEffortLevel":"low","modelSettings":{"custom":{"maxEffortLevel":"max"}}}),
        Some("custom"),
        false,
    );
    // A user exemption does not exempt a separate project/global source.
    let project = json!({"maxEffortLevel":"low"});
    assert!(
        claude::effort_caps(
            project.as_object().unwrap(),
            Some("claude-sonnet-4-6"),
            Some("high"),
            Source::Project,
            &names
        )
        .is_err()
    );
}

#[test]
fn a_short_name_is_compared_by_the_id_the_model_list_gives() {
    let listed = || claude::ShortNames::listed(
        [("sonnet", "claude-sonnet-5-5"), ("mythos", "claude-mythos-1[2m]")]
            .map(|(name, id)| (name.to_owned(), id.to_owned()))
            .into(),
    );
    let caps = |key: &str, model: &str, names: &claude::ShortNames| {
        let value = json!({"modelSettings":{key:{"maxEffortLevel":"low"}}});
        claude::effort_caps(value.as_object().unwrap(), Some(model), Some("high"), Source::User, names).is_ok()
    };
    // Asked for only where the list can lift a refusal.
    for (key, model, wanted) in [
        ("claude-haiku-4-5", "sonnet", true),
        ("sonnet", "claude-haiku-4-5", true),
        ("claude-haiku-4-5", "claude-sonnet-4-6", false),
        ("claude-sonnet-4-6", "claude-sonnet-4-6", false),
    ] {
        let names = claude::ShortNames::default();
        caps(key, model, &names);
        assert_eq!(names.wanted(), wanted, "{key} {model}");
    }
    let names = listed();
    assert!(caps("claude-haiku-4-5", "sonnet", &names));
    assert!(caps("claude-haiku-4-5", "mythos", &names));
    assert!(caps("claude-haiku-4-5", "mythos[2m]", &names));
    assert!(caps("sonnet", "claude-haiku-4-5", &names));
    assert!(!caps("claude-mythos-1", "mythos", &names));
    assert!(!caps("claude-sonnet-5-5", "sonnet", &names));
    assert!(!caps("claude-haiku-4-5", "opusplan", &names));
    assert!(!caps("opusplan", "claude-haiku-4-5", &names));
}

#[test]
fn git_config_distinguishes_comment_backslashes_from_continuation() {
    for comment in ["# comment", "; comment"] {
        let config = format!("[core] {comment}\\\n bare = \"false\" {comment}\\\n");
        assert!(super::ordinary_git_config(config.as_bytes()));
    }
    assert!(super::ordinary_git_config(
        b"[remote \"a#b;c\"]\n url = \"https://example.test/a#b;c\" # comment\\\n"
    ));
    assert!(!super::ordinary_git_config(
        b"[core]\n bare = false\\\n[include]\n path = other\n"
    ));
    assert!(!super::ordinary_git_config(
        b"[core]\n bare = \"false#still quoted\\\n[include]\n path = other\n"
    ));
}

/// Claude screens the settings of the Git root it found at the start, so an empty
/// `.git` folder is a change there. Only Codex's Linux sandbox gets the exception.
#[test]
fn claude_empty_folders_that_appear_are_drift() {
    for name in [".git", ".claude"] {
        let fixture = Fixture::new();
        let screen = fixture.discover().unwrap();
        fs::create_dir(fixture.cwd.join(name)).unwrap();
        assert_eq!(
            screen.recheck(&fixture.env).unwrap_err(),
            refusal(Provider::Claude, Refusal::Stability),
            "{name}"
        );
    }
}
