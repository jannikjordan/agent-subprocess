use super::*;
use crate::host_install::{install::changed, recipe};
use crate::process;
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
fn an_sdk_that_did_not_ask_keeps_unqualified_platform() {
    for provider in [Provider::Claude, Provider::Codex] {
        assert_eq!(
            crate::host_install::unavailable(provider, false, false),
            Some("unqualified_platform")
        );
        assert_ne!(
            crate::host_install::unavailable(provider, false, true),
            Some("unqualified_platform")
        );
    }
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
        for name in ["CODEX_HOME", "CODEX_INSTALL_DIR", "PSModulePath"] {
            assert_eq!(get(name), None, "{name}");
        }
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

#[tokio::test]
async fn an_existing_install_must_change_and_stay_in_place() {
    process::start_test_spawner();
    let installed = Installed::new();
    let (handle, stop) = process::stop_channel();
    let ctx = Context {
        cwd: &installed.account.home,
        env: verify::environment(&installed.account.home),
        stop: &stop,
        deadline: Instant::now() + Duration::from_secs(30),
    };
    for provider in [Provider::Claude, Provider::Codex] {
        let destination = destination(provider, &installed.account);
        destination.check_roots(&installed.account).unwrap();
        let empty = destination
            .fingerprint("destination-inspect", &ctx)
            .await
            .unwrap();
        assert_eq!(empty, None);
        let binary = match provider {
            Provider::Claude => {
                fs::write(&destination.launcher, b"MZ before").unwrap();
                destination.launcher.clone()
            }
            Provider::Codex => installed.release(b"MZ before").join(r"bin\codex.exe"),
        };
        destination.check_roots(&installed.account).unwrap();
        let before = destination
            .fingerprint("destination-inspect", &ctx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.binary, binary);
        let same = destination
            .fingerprint("destination-inspect", &ctx)
            .await
            .unwrap();
        assert_eq!(
            changed(Some(&before), same).unwrap_err().code,
            "installer_no_change"
        );
        fs::write(&binary, b"MZ after").unwrap();
        let replaced = destination
            .fingerprint("destination-inspect", &ctx)
            .await
            .unwrap();
        assert!(changed(Some(&before), replaced).is_ok());
        fs::write(&binary, b"#!script").unwrap();
        assert!(
            destination
                .fingerprint("destination-inspect", &ctx)
                .await
                .is_err()
        );
    }
    drop(handle);
}

#[test]
fn only_codex_junctions_into_its_releases_are_accepted() {
    let installed = Installed::new();
    let codex = destination(Provider::Codex, &installed.account);
    let outside = installed.account.home.join("outside");
    fs::create_dir_all(outside.join("bin")).unwrap();
    for link in [installed.bin(), installed.standalone().join("current")] {
        link_directory(&link, &outside);
        assert!(codex.check_roots(&installed.account).is_err(), "{link:?}");
        fs::remove_dir(&link).unwrap();
    }
    let release = installed.release(b"MZ");
    codex.check_roots(&installed.account).unwrap();
    // A junction whose release is gone is what an interrupted switch leaves.
    fs::remove_dir_all(&release).unwrap();
    codex.check_roots(&installed.account).unwrap();
    // No other folder on the way may be a junction.
    let programs = installed.account.local.join("Programs");
    fs::remove_dir_all(&programs).unwrap();
    link_directory(&programs, &outside);
    assert!(codex.check_roots(&installed.account).is_err());
}

#[test]
fn a_linked_folder_or_launcher_disqualifies_claude() {
    let installed = Installed::new();
    let claude = destination(Provider::Claude, &installed.account);
    let outside = installed.account.home.join("outside");
    fs::create_dir_all(&outside).unwrap();
    link_directory(&claude.launcher, &outside);
    assert!(claude.check_roots(&installed.account).is_err());
    let bin = claude.launcher.parent().unwrap().to_path_buf();
    fs::remove_dir(&claude.launcher).unwrap();
    fs::remove_dir(&bin).unwrap();
    link_directory(&bin, &outside);
    assert!(claude.check_roots(&installed.account).is_err());
}
