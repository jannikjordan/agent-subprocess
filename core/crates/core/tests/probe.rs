//! The core's command line: the release argument gate and the debug-only
//! discovery probe the SDK runners use as their confinement canary.

mod common;

use common::TempDir;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CORE: &str = env!("CARGO_BIN_EXE_agent-subprocess-core");
const CONFINE: &str = "AGENT_SUBPROCESS_CORE_TEST_CONFINE";

/// An inert discovery candidate: a regular executable file that is no program.
fn candidate(directory: &Path) -> PathBuf {
    fs::create_dir_all(directory).unwrap();
    let path = directory.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    fs::write(&path, b"not a program\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

/// The core with every discovery root pointed at `elsewhere` and `path` as PATH.
fn confined(root: &Path, path: &[&Path]) -> Command {
    let elsewhere = root.join("elsewhere");
    let mut command = Command::new(CORE);
    command.env_clear();
    for key in [
        "HOME",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "PROGRAMFILES",
        "PROGRAMW6432",
        "NPM_CONFIG_PREFIX",
        "HOMEBREW_PREFIX",
        "CODEX_INSTALL_DIR",
    ] {
        command.env(key, &elsewhere);
    }
    if let Some(root) = std::env::var_os("SYSTEMROOT") {
        command.env("SYSTEMROOT", root);
    }
    command
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("AGENT_SUBPROCESS_CORE_TEST_SYSTEM_BIN_DIRS", "")
        .env(
            "AGENT_SUBPROCESS_CORE_TEST_APPLICATIONS",
            root.join("Applications"),
        )
        .env(CONFINE, root);
    command
}

#[cfg(debug_assertions)]
#[test]
fn probe_keeps_the_candidate_inside_the_confinement_and_drops_the_other() {
    let root = TempDir::new("probe-root");
    let outside = TempDir::new("probe-outside");
    let kept = candidate(&root.path.join("path-in"));
    let dropped = candidate(&outside.path);
    let output = confined(&root.path, &[kept.parent().unwrap(), &outside.path])
        .args(["--test-discover", "codex"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let paths = |key: &str| -> Vec<PathBuf> {
        report[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| PathBuf::from(path.as_str().unwrap()))
            .collect()
    };
    assert_eq!(report["provider"], "codex");
    assert_eq!(paths("kept"), [kept]);
    assert_eq!(paths("dropped"), [dropped]);
}

/// The line a refused command line writes on stderr.
const REFUSAL: &str = "agent-subprocess-core takes no arguments; the SDK starts it.\n";

#[test]
fn codex_close_diagnostic_uses_unix_debug_stdio_only() {
    let root = TempDir::new("probe-close-diagnostic");
    for mode in ["--observe-codex-close=native", "--observe-codex-close=wrapped"] {
        let output = confined(&root.path, &[&root.path])
            .arg(mode)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        if cfg!(all(debug_assertions, unix)) {
            let first = output.stdout.split(|&byte| byte == b'\n').next().unwrap();
            let hello: serde_json::Value = serde_json::from_slice(first).unwrap();
            assert_eq!(hello["type"], "hello");
        } else {
            assert_eq!(output.status.code(), Some(2));
            assert!(output.stdout.is_empty());
            assert_eq!(String::from_utf8_lossy(&output.stderr), REFUSAL);
        }
    }
}

/// An argument that is not Unicode on this platform.
fn non_unicode() -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(vec![b'-', 0xff])
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        OsString::from_wide(&[0x2d, 0xd800])
    }
}

/// Any other command line ends the core with status 2 and one fixed line on
/// stderr before it says hello or reads stdin, which stays open here.
#[test]
fn other_arguments_exit_before_hello() {
    let root = TempDir::new("probe-arguments");
    let commands: [Vec<OsString>; 5] = [
        vec!["--test-discover".into()],
        vec!["--test-discover".into(), "nobody".into()],
        vec!["--test-discover".into(), non_unicode()],
        vec!["--version".into()],
        vec![non_unicode()],
    ];
    for arguments in commands {
        let mut child = confined(&root.path, &[&root.path])
            .args(&arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < end, "{arguments:?}: the core did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };
        let output = child.wait_with_output().unwrap();
        assert_eq!(status.code(), Some(2), "{arguments:?}");
        assert!(
            output.stdout.is_empty(),
            "{arguments:?}: {:?}",
            output.stdout
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            REFUSAL,
            "{arguments:?}"
        );
    }
}
