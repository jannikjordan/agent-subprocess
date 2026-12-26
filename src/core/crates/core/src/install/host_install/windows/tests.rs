use super::*;
use crate::install::host_install::recipe;
use fake_cli::executable::link_directory;

fn arguments(provider: Provider) -> (String, Vec<String>) {
    let command = command(&recipe(provider));
    let program = Path::new(&command[0]).file_name().unwrap();
    (
        program.to_string_lossy().into_owned(),
        command[1..]
            .iter()
            .map(|argument| argument.to_str().unwrap().to_owned())
            .collect(),
    )
}

#[test]
fn each_recipe_runs_one_constant_command() {
    let (program, rest) = arguments(Provider::Claude);
    assert_eq!(program, "cmd.exe");
    assert_eq!(rest, ["/d", "/c", r".\install.cmd"]);
    let (program, rest) = arguments(Provider::Codex);
    assert_eq!(program, "powershell.exe");
    assert_eq!(
        rest,
        [
            "-NoProfile",
            "-ExecutionPolicy",
            "ByPass",
            "-c",
            "irm https://chatgpt.com/codex/install.ps1 | iex",
        ]
    );
}

#[test]
fn the_installer_environment_is_closed() {
    let account = Account {
        home: r"C:\home".into(),
        local: r"C:\local".into(),
    };
    for provider in [Provider::Claude, Provider::Codex] {
        let env = installer_environment(provider, &account);
        let get = |name: &str| {
            env.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(get("NoDefaultCurrentDirectoryInExePath"), Some("1".into()));
        assert_eq!(get("LOCALAPPDATA"), Some(r"C:\local".into()));
        assert_eq!(get("PATH"), Some(system_tool("").into()));
        let non_interactive = (provider == Provider::Codex).then(|| OsString::from("1"));
        assert_eq!(get("CODEX_NON_INTERACTIVE"), non_interactive);
        for name in ["CODEX_HOME", "CODEX_INSTALL_DIR"] {
            assert_eq!(get(name), None, "{name}");
        }
        let modules = (provider == Provider::Codex)
            .then(|| system_tool(r"WindowsPowerShell\v1.0\Modules").into_os_string());
        assert_eq!(get("PSModulePath"), modules);
    }
}

/// A private account with both official layouts and nothing installed yet.
struct Installed {
    _root: TemporaryDirectory,
    account: Account,
}

impl Installed {
    fn new() -> Self {
        let root = TemporaryDirectory::new().unwrap();
        let home = platform::resolve(root.path()).unwrap();
        let local = home.join(r"AppData\Local");
        fs::create_dir_all(home.join(r".local\bin")).unwrap();
        fs::create_dir_all(home.join(r".codex\packages\standalone\releases")).unwrap();
        fs::create_dir_all(local.join(r"Programs\OpenAI\Codex")).unwrap();
        Self {
            _root: root,
            account: Account { home, local },
        }
    }

    fn standalone(&self) -> PathBuf {
        self.account.home.join(r".codex\packages\standalone")
    }

    fn bin(&self) -> PathBuf {
        self.account.local.join(r"Programs\OpenAI\Codex\bin")
    }

    /// A release with `contents`, reached through both of Codex's junctions.
    fn release(&self, contents: &[u8]) -> PathBuf {
        let release = self.standalone().join(r"releases\1.0.0");
        fs::create_dir_all(release.join("bin")).unwrap();
        fs::write(release.join(r"bin\codex.exe"), contents).unwrap();
        let current = self.standalone().join("current");
        link_directory(&current, &release);
        link_directory(&self.bin(), &current.join("bin"));
        release
    }
}

#[test]
fn only_codex_junctions_into_its_releases_are_accepted() {
    let installed = Installed::new();
    let codex = destination(Provider::Codex, &installed.account);
    let outside = installed.account.home.join("outside");
    fs::create_dir_all(outside.join("bin")).unwrap();
    for link in [installed.bin(), installed.standalone().join("current")] {
        link_directory(&link, &outside);
        assert!(codex.check_roots(Provider::Codex, &installed.account).is_err(), "{link:?}");
        fs::remove_dir(&link).unwrap();
    }
    let release = installed.release(b"MZ");
    codex.check_roots(Provider::Codex, &installed.account).unwrap();
    // A junction whose release is gone is what an interrupted switch leaves.
    fs::remove_dir_all(&release).unwrap();
    codex.check_roots(Provider::Codex, &installed.account).unwrap();
    let current = installed.standalone().join("current");
    fs::remove_dir(&current).unwrap();
    codex.check_roots(Provider::Codex, &installed.account).unwrap();
    // A dangling junction that names a folder elsewhere stays foreign.
    for link in [installed.bin(), current] {
        let gone = outside.join("gone");
        fs::create_dir_all(&gone).unwrap();
        let _ = fs::remove_dir(&link);
        link_directory(&link, &gone);
        fs::remove_dir(&gone).unwrap();
        assert!(codex.check_roots(Provider::Codex, &installed.account).is_err(), "{link:?}");
        fs::remove_dir(&link).unwrap();
    }
    // Nor does a junction inside the releases that leads elsewhere.
    let (current, inner) = (
        installed.standalone().join("current"),
        installed.standalone().join(r"releases\inner"),
    );
    fs::create_dir_all(&inner).unwrap();
    link_directory(&current, &inner);
    fs::remove_dir(&inner).unwrap();
    let gone = outside.join("gone");
    fs::create_dir_all(&gone).unwrap();
    link_directory(&inner, &gone);
    fs::remove_dir(&gone).unwrap();
    assert!(codex.check_roots(Provider::Codex, &installed.account).is_err());
    fs::remove_dir(&current).unwrap();
    fs::remove_dir(&inner).unwrap();
    // No other folder on the way may be a junction.
    let programs = installed.account.local.join("Programs");
    fs::remove_dir_all(&programs).unwrap();
    link_directory(&programs, &outside);
    assert!(codex.check_roots(Provider::Codex, &installed.account).is_err());
}

#[test]
fn a_releases_junction_named_like_the_launcher_keeps_codex_checks() {
    let installed = Installed::new();
    let foreign = installed.account.home.join(r"outside\codex.exe");
    fs::create_dir_all(&foreign).unwrap();
    let releases = installed.standalone().join("releases");
    fs::remove_dir(&releases).unwrap();
    link_directory(&releases, &foreign);
    let codex = destination(Provider::Codex, &installed.account);
    assert!(codex.check_roots(Provider::Codex, &installed.account).is_err());
}

#[test]
fn a_linked_folder_or_launcher_disqualifies_claude() {
    let installed = Installed::new();
    let claude = destination(Provider::Claude, &installed.account);
    let outside = installed.account.home.join("outside");
    fs::create_dir_all(&outside).unwrap();
    link_directory(&claude.launcher, &outside);
    assert!(claude.check_roots(Provider::Claude, &installed.account).is_err());
    let bin = claude.launcher.parent().unwrap().to_path_buf();
    fs::remove_dir(&claude.launcher).unwrap();
    fs::remove_dir(&bin).unwrap();
    link_directory(&bin, &outside);
    assert!(claude.check_roots(Provider::Claude, &installed.account).is_err());
}

#[test]
fn every_form_of_a_link_target_is_resolved_or_refused() {
    let installed = Installed::new();
    let standalone = installed.standalone();
    let releases = fs::canonicalize(standalone.join("releases")).unwrap();
    let plain = standalone.join(r"releases\gone");
    let plain = plain.to_str().unwrap();
    let link = standalone.join("current");
    let end = |target: &str| leads_to(&target_path(&link, Path::new(target)), 8);
    for target in [
        format!(r"\??\{plain}"),
        format!(r"\\?\{plain}"),
        r"releases\gone".to_owned(),
    ] {
        assert_eq!(end(&target), Some(releases.join("gone")), "{target}");
    }
    for target in [
        r"\??\Volume{00000000-0000-0000-0000-000000000000}\releases".to_owned(),
        format!(r"\\?\{plain}\..\..\outside"),
    ] {
        assert_eq!(end(&target), None, "{target}");
    }
}

#[test]
fn a_remote_temporary_folder_moves_to_local_application_data() {
    for path in [r"\\server\share\temp", r"\\?\UNC\server\share\temp"] {
        assert!(is_unc(Path::new(path)), "{path}");
    }
    for path in [r"C:\temp", r"\\?\C:\temp"] {
        assert!(!is_unc(Path::new(path)), "{path}");
    }
    let local = TemporaryDirectory::new().unwrap();
    let local = platform::resolve(local.path()).unwrap();
    let temporary = TemporaryDirectory::new().unwrap();
    let remote = temporary.path().to_path_buf();
    let chosen = scratch_in(Ok(temporary), &local, |path| path == remote).unwrap();
    assert!(chosen.path().starts_with(local.join("Temp")));
    // The folder below local application data may itself lead to a share.
    let share = TemporaryDirectory::new().unwrap();
    let share = platform::resolve(share.path()).unwrap();
    let linked = share.join("local");
    fs::create_dir(&linked).unwrap();
    link_directory(&linked.join("Temp"), &share);
    let temporary = TemporaryDirectory::new().unwrap();
    let first = temporary.path().to_path_buf();
    let refused = scratch_in(Ok(temporary), &linked, |path| {
        path == first || path.parent() == Some(share.as_path())
    });
    assert_eq!(refused.err().unwrap().code, "installer_download_failed");
}
