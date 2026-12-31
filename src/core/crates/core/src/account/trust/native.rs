use crate::system::policy::LocalOnly;
use super::*;
use crate::{
    install::discovery,
    system::platform::TemporaryDirectory,
    system::process,
    screening::user_cli::filesystem::{identity, open},
};
use std::ffi::OsString;

pub(super) mod claude;
pub(crate) use claude::{
    Budget, LocalSources, harmless_setting, local_sources, managed_documents,
    managed_fixture, managed_sources, registry_documents,
    read_document,
};
#[cfg(test)]
pub(crate) use claude::registry_text;
mod codex;

struct Launch {
    argv: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    neutral: TemporaryDirectory,
    banner: Vec<u8>,
    local_only: LocalOnly,
}

impl Launch {
    fn installation(&self) -> Result<Value> {
        let executable = Path::new(&self.argv[0]);
        let file = open(executable).map_err(|_| DRIFT)?;
        let metadata = file.metadata().map_err(|_| DRIFT)?;
        if !metadata.is_file() || crate::screening::user_cli::filesystem::alias(&metadata) {
            return Err(DRIFT);
        }
        let modified = metadata.modified().map_err(|_| DRIFT)?;
        Ok(json!([
            self.argv
                .first()
                .and_then(|s| s.to_str())
                .ok_or(UNQUALIFIED)?,
            identity(&file).map_err(|_| DRIFT)?,
            metadata.len(),
            modified,
            self.banner
        ]))
    }
}

pub(super) async fn run(
    request: &Request,
    provider: Provider,
    platform: Platform,
    (stop, local_only): (&Stop, LocalOnly),
    start: Instant,
    progress: &mut Progress,
) -> Result<Value> {
    let deadline = deadline_after(request.deadline_seconds, start);
    stopped(stop, deadline)?;
    let active = ACTIVATED.contains(&(provider, platform));
    #[cfg(all(debug_assertions, feature = "schema-fixtures"))]
    let fixture = request
        .executable
        .as_ref()
        .and_then(|argv| argv.first())
        .and_then(|executable| fixture_root(request, Path::new(executable)));
    #[cfg(not(all(debug_assertions, feature = "schema-fixtures")))]
    let fixture: Option<PathBuf> = None;
    let executable = request
        .executable
        .as_ref()
        .map_or_else(
            || {
                discovery::host_candidates(provider, platform)
                    .into_iter()
                    .find(|p| p.is_file())
            },
            |argv| Some(PathBuf::from(&argv[0])).filter(|p| p.is_file()),
        )
        .ok_or(MISSING)?;
    if !active && fixture.is_none() {
        return Err(UNQUALIFIED);
    }
    let executable = platform::resolve(&executable).map_err(|_| UNQUALIFIED)?;
    if fixture.is_none()
        && request
            .executable
            .as_ref()
            .is_some_and(|argv| argv.len() != 1)
    {
        return Err(UNQUALIFIED);
    }
    let argv = if fixture.is_some() {
        let arguments = request.executable.as_ref().ok_or(UNQUALIFIED)?;
        process::command(&[executable.into_os_string()], arguments.iter().skip(1))
    } else {
        vec![executable.into_os_string()]
    };
    let env = crate::account::auth::configured_environment(&platform::environment())
        .map_err(|_| UNQUALIFIED)?
        .into_iter()
        .collect::<Vec<_>>();
    let paths = Paths::from_launch(provider, Path::new(&request.folder), &env)?;
    if let Some(root) = &fixture
        && (paths.workspace.parent() != Some(root)
            || !(paths.profile_input == root.join("profile")
                || (provider == Provider::Claude && paths.profile_input == root.join("elsewhere")))
            || [&paths.profile, &paths.store, &paths.settings]
                .iter()
                .any(|path| !path.starts_with(root)))
    {
        return Err(UNQUALIFIED);
    }
    let neutral = TemporaryDirectory::new_unicode().map_err(|_| {
        neutral_problem("Could not create a private temporary directory for the provider version check.")
    })?;
    check_neutral(provider, &paths, neutral.path())?;
    let launch = Launch {
        argv,
        env,
        neutral,
        banner: Vec::new(),
        local_only,
    };
    let tx = Transaction {
        request,
        provider,
        deadline,
        stop,
    };
    match provider {
        Provider::Codex => {
            tx.run(&mut codex::Codex::new(launch, stop), paths, progress)
                .await
        }
        Provider::Claude => {
            tx.run(
                &mut claude::Claude::new(launch, fixture, stop),
                paths,
                progress,
            )
            .await
        }
    }
}

fn neutral_problem(message: &'static str) -> Problem {
    Problem::new(UNQUALIFIED.0, UNQUALIFIED.1, Cow::Borrowed(message), None)
}

fn check_neutral(provider: Provider, paths: &Paths, neutral: &Path) -> Result<()> {
    if contains(&paths.workspace, neutral) {
        return Err(neutral_problem(
            "The temporary directory for the provider version check is inside the requested workspace.",
        ));
    }
    let configuration = match provider {
        Provider::Codex => paths.profile.clone(),
        // The default Claude profile root is the home directory. The store
        // itself is a file, and Claude's settings are in a separate directory.
        Provider::Claude => platform::simplify(
            crate::screening::user_cli::filesystem::resolve_nearest(&paths.settings)
                .map_err(|_| {
                    neutral_problem(
                        "Could not resolve the Claude settings directory for the provider version check.",
                    )
                })?
                .target,
        ),
    };
    if contains(&paths.settings, neutral) || contains(&configuration, neutral) {
        return Err(neutral_problem(
            "The temporary directory for the provider version check is inside the provider settings directory.",
        ));
    }
    Ok(())
}

fn check_claude_probe_ancestors(paths: &Paths, neutral: &Path) -> Result<()> {
    let user_settings = paths.home.join(".claude");
    if contains(&user_settings, neutral) {
        return Err(neutral_problem(
            "The temporary directory for the provider version check is inside the provider settings directory.",
        ));
    }
    for (depth, ancestor) in neutral.ancestors().enumerate() {
        if depth >= 128 {
            return Err(neutral_problem(
                "The provider version check directory has too many ancestors.",
            ));
        }
        for marker in [".git", ".claude", "CLAUDE.md", "CLAUDE.local.md", ".mcp.json"] {
            let path = ancestor.join(marker);
            // The probe replaces the default user settings source. The other
            // markers still apply at the home boundary, including a Git root.
            if marker == ".claude" && contains(&user_settings, &path) && contains(&path, &user_settings) {
                continue;
            }
            match path.symlink_metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => return Err(neutral_problem(
                    "The provider version check directory has a checkout or Claude project configuration in its ancestry.",
                )),
                Err(_) => return Err(neutral_problem(
                    "Could not screen the provider version check directory for checkout configuration.",
                )),
            }
        }
    }
    Ok(())
}

fn contains(directory: &Path, path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt as _;

        // Windows keeps the extended prefix on long paths. Compare both
        // canonical paths in that namespace regardless of their length.
        let extended = |path: &Path| {
            let wide = platform::wide_path(path);
            PathBuf::from(OsString::from_wide(&wide[..wide.len() - 1]))
        };
        extended(path).starts_with(extended(directory))
    }
    #[cfg(unix)]
    path.starts_with(directory)
}

#[cfg(all(debug_assertions, feature = "schema-fixtures"))]
fn fixture_root(request: &Request, executable: &Path) -> Option<PathBuf> {
    use crate::base::hooks;
    let root = PathBuf::from(hooks::get(hooks::CONFINE)?);
    let allowed = hooks::get("AGENT_SUBPROCESS_CORE_TEST_FIXTURE_CLI")?;
    let [_, script] = request.executable.as_deref()? else {
        return None;
    };
    (executable.as_os_str() == allowed
        && Path::new(script).parent() == Some(&root)
        && Path::new(&request.folder).parent() == Some(&root))
    .then_some(root)
}

async fn version(
    launch: &mut Launch,
    provider: Provider,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    if !launch.banner.is_empty() {
        return Ok(());
    }
    let before = launch.installation()?;
    let installation = crate::install::compat::Installation::new(
        provider,
        launch.argv.clone(),
        launch.neutral.path(),
        stop,
        deadline,
        Default::default(),
    );
    let mut env = launch.env.clone();
    for name in ["HOME", "USERPROFILE", "CODEX_HOME", "CLAUDE_CONFIG_DIR"] {
        env.retain(|(key, _)| {
            if cfg!(windows) {
                !key.eq_ignore_ascii_case(name)
            } else {
                key != name
            }
        });
        env.push((name.into(), launch.neutral.path().as_os_str().to_owned()));
    }
    let banner = process::CHILD_ENVIRONMENT
        .scope(env, installation.version_facts())
        .await
        .map_err(|_| UNQUALIFIED)?
        .output;
    qualify(provider, true, Some(&banner))?;
    if before != launch.installation()? {
        return Err(DRIFT);
    }
    launch.banner = banner;
    Ok(())
}

fn state(stored: &'static str) -> State {
    State {
        stored,
        effective: if stored == "absent" {
            "undecided"
        } else {
            stored
        },
        inherited_from: None,
    }
}

/// Refuse alternate provider spellings and paths resolving to the same directory.
fn exact_project(projects: &serde_json::Map<String, Value>, workspace: &Path) -> Result<String> {
    let key = workspace.to_str().ok_or(UNSAFE)?;
    reject_project_aliases(
        projects.keys().map(String::as_str),
        workspace,
        |candidate| candidate == key,
    )?;
    Ok(key.to_owned())
}

fn reject_project_aliases<'a>(
    projects: impl Iterator<Item = &'a str>,
    workspace: &Path,
    exact: impl Fn(&str) -> bool,
) -> Result<()> {
    let workspace_id = paths::canonical_directory(workspace)?;
    for candidate in projects.filter(|candidate| !exact(candidate)) {
        if platform::resolve(Path::new(candidate))
            .ok()
            .and_then(|path| paths::canonical_directory(&path).ok())
            .is_some_and(|id| id == workspace_id)
        {
            return Err(CONFIG);
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn case_distinct_project_paths_are_only_aliases_if_their_identities_match() {
    let temp = TemporaryDirectory::for_test();
    let workspace = temp.path().join("workspace");
    let distinct = temp.path().join("Workspace");
    std::fs::create_dir(&workspace).unwrap();
    let distinct_identity = match std::fs::create_dir(&distinct) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(error) => panic!("could not create the distinct casing fixture: {error}"),
    };
    let suffix = format!("{}/", workspace.display());
    assert_eq!(
        reject_project_aliases([distinct.to_str().unwrap()].into_iter(), &workspace, |_| {
            false
        })
        .is_ok(),
        distinct_identity
    );
    assert_eq!(
        reject_project_aliases([suffix.as_str()].into_iter(), &workspace, |_| false)
            .unwrap_err()
            .1,
        CONFIG.1
    );
}

#[cfg(test)]
#[tokio::test]
async fn windows_claude_apply_requires_executable_before_filesystem_setup() {
    let dir = TemporaryDirectory::for_test();
    let workspace = dir.path().join("workspace");
    let profile = dir.path().join("profile");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&profile).unwrap();
    let store = profile.join(".claude.json");
    std::fs::write(&store, b"{}").unwrap();
    let (_handle, stop) = process::stop_channel();
    for action in ["grant", "revoke"] {
        let request = serde_json::from_value(json!({
            "type": "workspace_trust", "provider": "claude",
            "operation_id": "trust", "folder": workspace, "action": action,
            "deadline_seconds": 10.0, "maintenance_window": true, "consent": true,
            "preview_token": format!("v1:{}", "a".repeat(64)),
            "executable": [dir.path().join("nonexistent")],
        }))
        .unwrap();
        let mut progress = Progress::new();
        let failure = run(
            &request,
            Provider::Claude,
            Platform::Win32,
            (&stop, crate::system::policy::LocalOnly::Off),
            Instant::now(),
            &mut progress,
        )
        .await
        .unwrap_err();
        assert_eq!((failure.0, failure.1), (MISSING.0, MISSING.1));
        assert_eq!(progress.mutation, "not_started");
        assert_eq!(std::fs::read_dir(&profile).unwrap().count(), 1);
        assert_eq!(std::fs::read(&store).unwrap(), b"{}");
    }
}
