use super::*;
use crate::system::platform::Platform;
use crate::screening::user_cli::screen::codex::{self, Selection};

fn settings(data: &str) -> Result<()> {
    codex::settings(data.as_bytes(), Source::User, Selection::default())
}
fn discover(f: &Fixture, system: &Path) -> Result<Screen> {
    codex::discover(
        &f.cwd,
        &f.home,
        system,
        f.env.clone(),
        Selection::default(),
        deadline(),
    )
}

#[tokio::test]
async fn each_codex_key_at_each_ordinary_location_refuses_before_child() {
    for platform in [Platform::Darwin, Platform::Linux, Platform::Win32] {
        for layer in 0..7 {
            let mut f = Fixture::new();
            let (root, _) = f.worktree();
            let system = if platform == Platform::Win32 {
                f.home.join("ProgramData/OpenAI/Codex")
            } else {
                f.home.join("etc/codex")
            };
            let alternate = f.home.join("alternate");
            if layer == 2 {
                f.env
                    .insert("CODEX_HOME".into(), alternate.clone().into_os_string());
            }
            // Every layer gets a single risky key, including root and intermediate ancestors.
            let paths = [
                system.join("config.toml"),
                f.home.join(".codex/config.toml"),
                alternate.join("config.toml"),
                root.parent().unwrap().join(".codex/config.toml"),
                root.join(".codex/config.toml"),
                f.cwd.join(".codex/config.toml"),
                f.cwd.join("config.toml"),
            ];
            let source = match layer {
                0 => Source::System,
                1 | 2 => Source::User,
                6 => Source::Project,
                _ => Source::Ancestor,
            };
            let argv = f.fake();
            let mut cases: Vec<_> = codex::REFUSED
                .split_ascii_whitespace()
                .map(|k| (format!("{k} = {{}}"), k))
                .collect();
            cases.extend([
                (
                    "model_aliases = {synthetic = 'other'}".into(),
                    "model_aliases",
                ),
                ("model_alias = 'private'".into(), "model_aliases"),
                ("model = 1".into(), "model"),
            ]);
            for (data, key) in cases {
                for managed in [false, true] {
                    if managed {
                        f.write(system.join("managed_config.toml"), &data);
                        f.write(system.join("requirements.toml"), &data);
                    }
                    if !managed {
                        assert!(!system.join("managed_config.toml").exists());
                        assert!(!system.join("requirements.toml").exists());
                    }
                    f.write(&paths[layer], &data);
                    let error = match codex::discover(
                        &f.cwd,
                        &f.home,
                        &system,
                        f.env.clone(),
                        Selection {
                            model: Some("synthetic"),
                        },
                        deadline(),
                    ) {
                        Err(e) => e,
                        Ok(screen) => {
                            f.run(&argv, &screen).await.unwrap();
                            panic!("risky {key} admitted");
                        }
                    };
                    assert_eq!(error, risky(Provider::Codex, source, key));
                    assert!(!f.temp.path().join("observations.jsonl").exists());
                    if managed {
                        assert_eq!(
                            fs::read_to_string(system.join("managed_config.toml")).unwrap(),
                            data
                        );
                    }
                    fs::remove_file(&paths[layer]).unwrap();
                    if managed {
                        fs::remove_file(system.join("managed_config.toml")).unwrap();
                        fs::remove_file(system.join("requirements.toml")).unwrap();
                    }
                }
            }
            for key in codex::REDIRECTIONS
                .split_ascii_whitespace()
                .chain(["profile", "profiles"])
            {
                f.write(&paths[layer], format!("{key}='named.config.toml'"));
                assert_eq!(
                    discover(&f, &system).err().unwrap(),
                    refusal(Provider::Codex, Refusal::Federation)
                );
                assert!(!f.temp.path().join("observations.jsonl").exists());
                fs::remove_file(&paths[layer]).unwrap();
            }
            f.write(&paths[layer], "model='synthetic'\nmodel_reasoning_effort='low'\n[features]\nplugins=true\n[mcp_servers.synthetic]\ncommand='fixture'");
            // Invalid managed TOML is not an ordinary screening failure.
            f.write(system.join("managed_config.toml"), b"\xff");
            let screen = discover(&f, &system).unwrap();
            f.run(&argv, &screen).await.unwrap();
            assert!(f.temp.path().join("observations.jsonl").exists());
        }
    }
}

#[test]
fn codex_duplicate_tables_and_decoded_aliases_are_never_recovered() {
    for text in [
        "x=1\nx=2",
        "x=1\n\"\\u0078\"=2",
        "[x]\na=1\n[x]\nb=2",
        "x=1\n[x]\na=2",
        "x={}\n[x]\na=2",
        "x.a=1\nx.a=2",
        "x.a=1\n[x]\nb=2",
        "[x]\na.b=1\n[x.a]\nc=2",
        "x={a=1,a=2}",
        "x={a.b=1,a={c=2}}",
        "x.a=1\n\"x\".\"\\u0061\"=2",
        "x=[]\n[x]\na=1",
        "[[x]]\na=1\n[x]\nb=2",
        "x={a=1}\nx.b=2",
        "[x]\na=1\na=2",
        "x=[{a=1,a=2}]",
        "x=[",
        "x='unterminated",
        "\u{feff}x=1",
    ] {
        assert_eq!(
            settings(text).unwrap_err(),
            refusal(Provider::Codex, Refusal::Unsafe),
            "{text}"
        );
    }
    for text in [
        "[x.y]\na=1\n[x]\nb=2",
        "x.a=1\nx.b=2",
        "x={a.b=1,a.c=2}",
        "x=[{a=1},{a=2}]",
    ] {
        settings(text).unwrap();
    }
    for text in [
        "model_providers.openai.model_catalog_url='private'",
        "[model_providers.openai]\nmodel_catalog_url='private'",
        "\"\\u006dodel_provider\"='private'",
    ] {
        assert!(settings(text).is_err());
    }
    assert!(codex::settings(b"\xff", Source::User, Selection::default()).is_err());
}

#[test]
fn codex_bounds_cover_strings_comments_arrays_dotted_and_inline_tables() {
    settings("x='''[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[\n...'''\n# [[[[[[[").unwrap();
    settings("x=\"escaped \\\" quote\"").unwrap();
    settings(&format!("x={}0{}", "[".repeat(29), "]".repeat(29))).unwrap();
    for text in [
        format!("x={}0{}", "[".repeat(33), "]".repeat(33)),
        format!("{}x=1", "a.".repeat(33)),
        format!("[{}x]\ny=1", "a.".repeat(33)),
        format!("x={}0{}", "{a=".repeat(33), "}".repeat(33)),
        format!("x=[{}]", vec!["0"; 16_385].join(",")),
        (0..9000).map(|i| format!("x{i}=0\n")).collect(),
        " ".repeat(MAX_FILE + 1),
    ] {
        assert!(settings(&text).is_err());
    }
}

#[test]
fn codex_defaults_explicit_choices_profiles_and_redirections() {
    for text in [
        "",
        "model='synthetic'",
        "model_reasoning_effort='low'",
        "profile=''\nprofiles={}\nmodel_aliases={}",
        "[projects.synthetic]\ntrust_level='trusted'",
    ] {
        settings(text).unwrap();
    }
    let chosen = Selection {
        model: Some("synthetic"),
    };
    for (text, key) in [("model=1", "model")] {
        assert_eq!(
            codex::settings(text.as_bytes(), Source::User, chosen).unwrap_err(),
            risky(Provider::Codex, Source::User, key)
        );
    }
    codex::settings(
        b"model='synthetic'\nmodel_reasoning_effort='low'",
        Source::User,
        chosen,
    )
    .unwrap();
    for text in [
        "profile='named'",
        "[profiles.named]\nmodel='synthetic'",
        "include='private'",
        "config_file='named.config.toml'",
        "extends=[]",
    ] {
        assert_eq!(
            settings(text).unwrap_err(),
            refusal(Provider::Codex, Refusal::Federation)
        );
    }
}

#[tokio::test]
async fn codex_discovery_failures_and_drift_prevent_spawn() {
    for case in 0..7 {
        let mut f = Fixture::new();
        let system = f.home.join("system");
        let path = f.home.join(".codex/config.toml");
        let argv = f.fake();
        match case {
            0 => f.write(&path, "x=1\nx=2"),
            1 => f.write(&path, "profile='named'"),
            2 => {
                f.env.insert("CODEX_HOME".into(), "relative".into());
            }
            3 => {
                fs::create_dir_all(&path).unwrap();
            }
            4 => f.write(f.cwd.join(".git"), "gitdir: unknown"),
            5 => f.write(&path, vec![b' '; MAX_FILE + 1]),
            _ => f.write(&path, "model='synthetic'"),
        }
        if let Ok(screen) = discover(&f, &system) {
            assert_eq!(case, 6);
            f.write(f.cwd.join("config.toml"), "");
            assert!(f.run(&argv, &screen).await.is_err());
        }
        assert!(!f.temp.path().join("observations.jsonl").exists());
    }
}

#[test]
fn codex_store_environment_all_sources_and_absence_remain_bound() {
    let f = Fixture::new();
    let system = f.home.join("system");
    let screen = discover(&f, &system).unwrap();
    let mut changed = f.env.clone();
    changed.insert("CODEX_HOME".into(), f.cwd.clone().into_os_string());
    assert!(screen.recheck(&changed).is_err());
    assert!(screen.candidates.contains(&system.join("config.toml")));
    assert_eq!(
        screen
            .candidates
            .iter()
            .filter(|p| **p == f.cwd.join(".codex/config.toml"))
            .count(),
        1
    );
    f.write(system.join("config.toml"), "");
    assert!(screen.recheck(&f.env).is_err());
    assert_eq!(
        codex::system_root(Platform::Linux).unwrap(),
        Path::new("/etc/codex")
    );
    assert_eq!(
        codex::system_root(Platform::Darwin).unwrap(),
        Path::new("/private/etc/codex")
    );
    #[cfg(windows)]
    {
        assert!(codex::system_root(Platform::Win32).unwrap().is_absolute());
    }
    #[cfg(not(windows))]
    {
        assert!(codex::system_root(Platform::Win32).is_err());
    }
}

#[test]
fn codex_all_layer_replacements_and_deletions_invalidate_witnesses() {
    for layer in 0..4 {
        for change in 0..3 {
            let f = Fixture::new();
            let system = f.home.join("system");
            let paths = [
                system.join("config.toml"),
                f.home.join(".codex/config.toml"),
                f.cwd.join(".codex/config.toml"),
                f.cwd.join("config.toml"),
            ];
            let path = &paths[layer];
            f.write(path, "x=1");
            let screen = discover(&f, &system).unwrap();
            match change {
                0 => f.write(path, "x=2"),
                1 => {
                    fs::remove_file(path).unwrap();
                    f.write(path, "x=1");
                }
                _ => {
                    fs::remove_file(path).unwrap();
                }
            }
            assert_eq!(
                screen.recheck(&f.env).unwrap_err(),
                refusal(Provider::Codex, Refusal::Stability)
            );
        }
    }
}

/// Codex's Linux sandbox creates and removes empty folders in the workspace.
fn sandboxed(f: &Fixture) -> Screen {
    let mut screen = discover(f, &f.home.join("system")).unwrap();
    assert_eq!(screen.sandbox_mount_points, cfg!(target_os = "linux"));
    screen.sandbox_mount_points = true;
    screen
}

#[test]
fn codex_empty_mount_point_folders_come_and_go_without_drift() {
    let f = Fixture::new();
    let mut screen = sandboxed(&f);
    // A writable root above the workspace gets the same folders.
    let folders = [&f.cwd, f.cwd.parent().unwrap()]
        .map(|root| [".git", ".codex"].map(|name| root.join(name)))
        .concat();
    for folder in &folders {
        fs::create_dir(folder).unwrap();
        screen.recheck(&f.env).unwrap();
    }
    screen.sandbox_mount_points = false;
    assert_eq!(
        screen.recheck(&f.env).unwrap_err(),
        refusal(Provider::Codex, Refusal::Stability)
    );
    screen.sandbox_mount_points = true;
    for folder in &folders {
        fs::remove_dir(folder).unwrap();
        screen.recheck(&f.env).unwrap();
    }
}

#[test]
fn codex_mount_points_excuse_only_absent_paths_that_become_empty_folders() {
    type Change = fn(&Fixture);
    let changes: &[(&str, Change)] = &[
        ("config file", |f| {
            f.write(f.cwd.join(".codex/config.toml"), "")
        }),
        ("unscreened file", |f| {
            f.write(f.cwd.join(".codex/hooks.json"), "{}")
        }),
        ("repository", |f| {
            f.write(f.cwd.join(".git/HEAD"), "ref: refs/heads/main\n")
        }),
        ("folder as a file", |f| f.write(f.cwd.join(".codex"), "")),
        ("marker as a file", |f| f.write(f.cwd.join(".git"), "")),
        ("source file as a folder", |f| {
            fs::create_dir(f.cwd.join("config.toml")).unwrap()
        }),
        ("folder from before the run", |f| {
            fs::remove_dir(f.home.join(".codex")).unwrap()
        }),
        #[cfg(unix)]
        ("link to an empty folder", |f| {
            let target = f.home.join("empty");
            fs::create_dir(&target).unwrap();
            std::os::unix::fs::symlink(target, f.cwd.join(".codex")).unwrap();
        }),
    ];
    for (name, change) in changes {
        let f = Fixture::new();
        fs::create_dir(f.home.join(".codex")).unwrap();
        let screen = sandboxed(&f);
        change(&f);
        assert_eq!(
            screen.recheck(&f.env).unwrap_err(),
            refusal(Provider::Codex, Refusal::Stability),
            "{name}"
        );
    }
}

#[cfg(unix)]
#[test]
fn codex_ordinary_symlinks_are_refused() {
    let f = Fixture::new();
    let system = f.home.join("system");
    f.write(f.home.join("safe.toml"), "");
    fs::create_dir_all(&system).unwrap();
    std::os::unix::fs::symlink(f.home.join("safe.toml"), system.join("config.toml")).unwrap();
    assert!(discover(&f, &system).is_err());
}

#[test]
fn sibling_dotted_keys_do_not_accumulate_depth() {
    let siblings = (0..64)
        .map(|i| format!("s{i}.command='fixture'"))
        .collect::<Vec<_>>()
        .join(",");
    settings(&format!("mcp_servers={{{siblings}}}")).unwrap();
    let projects = (0..64)
        .map(|i| format!("'/workspace/p{i}'.trust_level='trusted'"))
        .collect::<Vec<_>>()
        .join(",");
    settings(&format!("projects={{{projects}}}")).unwrap();
    settings(&format!("x=[{{{siblings}}},{{{siblings}}}]")).unwrap();
    // Parent dotted paths still contribute when entering a nested value.
    assert!(
        settings(&format!(
            "{}x={}0{}",
            "a.".repeat(16),
            "[".repeat(17),
            "]".repeat(17)
        ))
        .is_err()
    );
}

#[test]
fn multiline_strings_allow_four_and_five_quote_endings() {
    for quote in ['"', '\''] {
        for count in [3, 4, 5] {
            let q = quote.to_string();
            settings(&format!(
                "command={}ends with quotes{}",
                q.repeat(3),
                q.repeat(count)
            ))
            .unwrap();
        }
        let q = quote.to_string();
        for count in [1, 2, 6, 7] {
            assert!(settings(&format!("command={}bad{}", q.repeat(3), q.repeat(count))).is_err());
        }
    }
}

fn settings_with_model(text: &str, model: Option<&str>) -> Result<()> {
    codex::settings(text.as_bytes(), Source::User, Selection { model })
}

#[test]
fn aliases_allow_unused_entries() {
    settings_with_model("model_aliases={unused='other'}", Some("synthetic")).unwrap();
    settings_with_model("model_alias={unused={model='other'}}", Some("synthetic")).unwrap();
}

#[test]
fn aliases_refuse_unresolved_selection() {
    for (text, model) in [
        ("model_aliases={synthetic={}}", Some("synthetic")),
        ("model_aliases={unused='other'}", None),
        ("model='synthetic'\nmodel_aliases={unused='other'}", None),
    ] {
        assert_eq!(
            settings_with_model(text, model).unwrap_err(),
            risky(Provider::Codex, Source::User, "model_aliases")
        );
    }
}

#[test]
fn aliases_refuse_conflicting_selection() {
    for (text, model) in [
        ("model_aliases={synthetic='other'}", Some("synthetic")),
        ("model='synthetic'\nmodel_aliases={synthetic='other'}", None),
    ] {
        assert_eq!(
            settings_with_model(text, model).unwrap_err(),
            risky(Provider::Codex, Source::User, "model_aliases")
        );
    }
}

async fn cross_source_alias_case(reverse: bool, explicit: bool) {
    let f = Fixture::new();
    let system = f.home.join("system");
    let paths = [
        system.join("config.toml"),
        f.home.join(".codex/config.toml"),
    ];
    let alias_layer = usize::from(reverse);
    f.write(
        &paths[alias_layer],
        "model='canonical'\nmodel_aliases={selected='other'}",
    );
    f.write(
        &paths[1 - alias_layer],
        if explicit {
            "model='canonical'"
        } else {
            "model='selected'"
        },
    );
    let argv = f.fake();
    let result = codex::discover(
        &f.cwd,
        &f.home,
        &system,
        f.env.clone(),
        Selection {
            model: explicit.then_some("canonical"),
        },
        deadline(),
    );
    if explicit {
        f.run(&argv, &result.unwrap()).await.unwrap();
        assert!(f.temp.path().join("observations.jsonl").exists());
    } else {
        let error = match result {
            Err(error) => error,
            Ok(screen) => {
                f.run(&argv, &screen).await.unwrap();
                panic!("cross-source alias admitted");
            }
        };
        let source = if reverse {
            Source::User
        } else {
            Source::System
        };
        assert_eq!(error, risky(Provider::Codex, source, "model_aliases"));
        assert!(!f.temp.path().join("observations.jsonl").exists());
    }
}

#[tokio::test]
async fn cross_source_alias_system_map_user_selection_refuses_before_child() {
    cross_source_alias_case(false, false).await;
}

#[tokio::test]
async fn cross_source_alias_user_map_system_selection_refuses_before_child() {
    cross_source_alias_case(true, false).await;
}

#[tokio::test]
async fn cross_source_alias_explicit_canonical_selection_passes() {
    for reverse in [false, true] {
        cross_source_alias_case(reverse, true).await;
    }
}

#[test]
fn macscreen_codex_preferences_and_explicit_overrides() {
    codex::settings(b"model='other'\nmodel_reasoning_effort='high'\nservice_tier='default'\n[features]\nfast_mode=true\nultrafast_mode=false", Source::User, Selection {model:Some("synthetic")}).unwrap();
    assert!(settings("service_tier=17").is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn macscreen_darwin_real_filesystem() {
    let root = codex::system_root(Platform::Darwin).unwrap();
    assert_eq!(root, Path::new("/private/etc/codex"));
    let f = Fixture::new();
    let mut screen = Screen::new(Provider::Codex, f.env.clone(), deadline());
    screen.read(&root.join("config.toml")).unwrap();
    screen.recheck(&f.env).unwrap();
    discover(&f, &root).unwrap();
}

#[test]
fn macscreen_darwin_mapping_negative_fixtures() {
    let parents = [(true, 0, 0o755), (true, 0, 0o755)];
    let target = Path::new("private/etc");
    assert!(codex::darwin_mapping_safe(target, true, 0, &parents));
    assert!(!codex::darwin_mapping_safe(
        Path::new("other/etc"),
        true,
        0,
        &parents
    ));
    assert!(!codex::darwin_mapping_safe(target, true, 501, &parents));
    assert!(!codex::darwin_mapping_safe(target, false, 0, &parents));
    for index in 0..2 {
        for replacement in [
            (true, 501, 0o755),
            (true, 0, 0o775),
            (true, 0, 0o757),
            (false, 0, 0o755),
        ] {
            let mut changed = parents;
            changed[index] = replacement;
            assert!(!codex::darwin_mapping_safe(target, true, 0, &changed));
        }
    }
}
