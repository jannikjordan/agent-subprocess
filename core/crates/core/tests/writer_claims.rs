//! Exercise the writer claim across independent core processes.

#![cfg(debug_assertions)]

mod common;

use common::{
    Core, Launch, Line, TempDir, confined_env, eventually, fake_override, hooks, lock_held,
    observations, run_id,
};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(target_os = "linux")]
const CLAIM_ROOT: &str = ".agent-subprocess";
#[cfg(not(target_os = "linux"))]
const CLAIM_ROOT: &str = "agent-subprocess";

const ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
const PATIENCE: Duration = Duration::from_secs(30);

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        Self(TempDir::new("writer-claim"))
    }

    fn dir(&self, name: &str) -> PathBuf {
        let path = self.0.path.join(name);
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path).unwrap();
        path
    }

    fn core(&self, home: &str, extra: &[(&str, String)]) -> Core {
        let home_path = self.dir(home).to_string_lossy().into_owned();
        let mut env = confined_env(&self.0.path, None, &[]);
        env.extend([
            ("HOME".into(), home_path.clone()),
            ("USERPROFILE".into(), home_path),
            ("CLAUDE_CONFIG_DIR".into(), String::new()),
            (
                "XDG_STATE_HOME".into(),
                self.dir(&format!("{home}-state"))
                    .to_string_lossy()
                    .into_owned(),
            ),
        ]);
        env.extend(
            extra
                .iter()
                .map(|(key, value)| ((*key).into(), value.clone())),
        );
        let core = Core::start(Launch {
            env,
            ..Default::default()
        });
        core.hello();
        core
    }

    fn run(&self, label: &str, wait: bool, extra: &[(&str, String)]) -> Core {
        let mut steps = vec![json!({"read_stdin": {}})];
        if wait {
            steps.extend([
                json!({"hold_lock": "provider.lock"}),
                json!({"sleep_ms": 120000}),
            ]);
        }
        steps.extend([
            json!({"emit": {
                "type": "system", "subtype": "init", "session_id": ID,
                "model": "test-model", "tools": [], "mcp_servers": [],
            }}),
            json!({"emit": {
                "type": "result", "subtype": "success", "is_error": false,
                "result": "Ready.", "session_id": ID,
            }}),
        ]);
        let executable = fake_override(
            &self.dir(label),
            "claude",
            &json!({
                "version": "2.1.330 (Claude Code)",
                "account": {"result": {
                    "loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty",
                    "subscriptionType": "max",
                }},
                "run": {"steps": steps},
            }),
        );
        let mut core = self.core("default-home", extra);
        core.send(&json!({
            "type": "run", "run_id": run_id(), "provider": "claude", "cwd": self.0.path,
            "prompt": "Answer.", "permissions": "prompt_only", "session": "persistent",
            "resume_session_id": ID, "deadline_seconds": 60, "executable": executable,
        }));
        core
    }

    fn session(
        &self,
        label: &str,
        home: &str,
        resume: bool,
        steps: Value,
        extra: &[(&str, String)],
    ) -> Core {
        let directory = self.dir(label);
        let path = directory.join("adapter.json");
        fs::write(
            &path,
            json!({"case_dir": directory, "adapter": {"start": steps}}).to_string(),
        )
        .unwrap();
        let mut env = vec![(hooks::ADAPTER, path.to_string_lossy().into_owned())];
        env.extend_from_slice(extra);
        let mut core = self.core(home, &env);
        let mut request = json!({
            "type": "open_session", "session_ref": "s1", "provider": "claude", "cwd": self.0.path,
            "permissions": "user_cli", "workspace_trusted": true, "approval_mode": "ask",
        });
        if resume {
            request["resume_session_id"] = json!(ID);
        }
        core.send(&request);
        core
    }

    fn claim_file(&self) -> PathBuf {
        claim_in(&self.0.path.join(CLAIM_ROOT).join("claims"))
    }
}

fn next_frame(core: &Core, predicate: impl Fn(&Value) -> bool) -> Value {
    loop {
        match core.next_line(PATIENCE) {
            Some(Line::Frame(frame)) if predicate(&frame) => return frame,
            Some(Line::Frame(frame)) if frame["type"] != "finished" => {}
            other => panic!("unexpected frame {other:?}"),
        }
    }
}

fn finish(core: &Core) -> Value {
    next_frame(core, |frame| frame["type"] == "finished")
}

fn exit_after_ready(fixture: &Fixture, label: &str, core: &Core) {
    next_frame(core, |frame| frame["kind"] == "session");
    fs::write(fixture.dir(label).join("exit"), []).unwrap();
}

fn override_store(store: &Path) -> (&'static str, String) {
    ("CLAUDE_CONFIG_DIR", store.to_string_lossy().into_owned())
}

#[test]
fn simultaneous_persistent_resumes_admit_one_writer() {
    let fixture = Fixture::new();
    fixture.dir("default-home/.claude");
    let marker = fixture.0.path.join("settling");
    let mut winner = fixture.run(
        "winner",
        true,
        &[(hooks::SETTLE_HOLD, format!("3000:{}", marker.display()))],
    );
    let provider_lock = fixture.dir("winner").join("provider.lock");
    assert!(eventually(PATIENCE, || lock_held(&provider_lock)));
    let claim = fixture.claim_file();
    assert!(lock_held(&claim));

    let loser = fixture.run("loser", false, &[]);
    assert_eq!(finish(&loser)["result"]["error"]["code"], "session_busy");
    let observed = observations(&fixture.dir("loser").join("claude.observations.jsonl")).unwrap();
    assert!(observed.iter().all(|frame| frame["kind"] != "run"));

    let interactive = fixture.session(
        "blocked-session",
        "default-home",
        true,
        json!([{"touch": "started"}, {"report": {}}]),
        &[],
    );
    assert_eq!(
        finish(&interactive)["session"]["error"]["code"],
        "session_busy"
    );
    assert!(!fixture.dir("blocked-session").join("started").exists());
    assert!(lock_held(&provider_lock));

    winner.close_stdin();
    assert!(eventually(PATIENCE, || marker.exists()));
    assert!(lock_held(&claim));
    assert_eq!(finish(&winner)["result"]["status"], "cancelled");
    assert!(!lock_held(&provider_lock));
    assert!(!lock_held(&claim));
    let retry = fixture.run("retry", false, &[]);
    assert_eq!(finish(&retry)["result"]["status"], "succeeded");
    assert!(!lock_held(&claim));
}

#[test]
fn fresh_interactive_claim_matches_restricted_default_store_through_alias() {
    let fixture = Fixture::new();
    let default_store = fixture.dir("default-home/.claude");
    let alias = fixture.0.path.join("store-alias");
    fake_cli::executable::link_directory(&alias, &default_store);
    let mut interactive = fixture.session(
        "interactive",
        "different-home",
        false,
        json!([{"report": {"native_session_id": ID}}]),
        &[override_store(&alias)],
    );
    next_frame(&interactive, |frame| frame["kind"] == "session");
    let claim = fixture.claim_file();
    assert!(lock_held(&claim));

    // Both HOME and XDG_STATE_HOME differ. The restricted launch omits its
    // override and writes to the default store that the alias points to.
    let restricted = fixture.run(
        "restricted",
        false,
        &[override_store(&fixture.dir("other-store"))],
    );
    assert_eq!(
        finish(&restricted)["result"]["error"]["code"],
        "session_busy"
    );

    #[cfg(target_os = "macos")]
    {
        let volume_alias =
            Path::new("/System/Volumes/Data").join(default_store.strip_prefix("/").unwrap());
        if volume_alias.exists() {
            assert_ne!(common::canonical(&volume_alias), default_store);
            let via_volume = fixture.session(
                "volume-alias",
                "different-home",
                true,
                json!([{"exit": {}}]),
                &[override_store(&volume_alias)],
            );
            assert_eq!(
                finish(&via_volume)["session"]["error"]["code"],
                "session_busy"
            );
        }
    }

    let separate = fixture.session(
        "independent",
        "different-home",
        true,
        json!([{"report": {}}, {"wait_for_file": {"path": "exit"}}, {"exit": {}}]),
        &[override_store(&fixture.dir("other-store"))],
    );
    exit_after_ready(&fixture, "independent", &separate);
    assert_eq!(
        finish(&separate)["session"]["error"]["code"],
        "provider_error"
    );
    interactive.send(&json!({"type": "close", "command_id": "done"}));
    assert_eq!(finish(&interactive)["session"]["status"], "closed");
    assert!(!lock_held(&claim));
    assert_eq!(
        finish(&fixture.run("after-close", false, &[]))["result"]["status"],
        "succeeded"
    );
}

#[test]
fn provider_error_keeps_claim_through_cleanup() {
    let fixture = Fixture::new();
    fixture.dir("default-home/.claude");
    let marker = fixture.0.path.join("settling");
    let interactive = fixture.session(
        "error",
        "default-home",
        true,
        json!([{"report": {}}, {"wait_for_file": {"path": "exit"}}, {"exit": {}}]),
        &[(hooks::SETTLE_HOLD, format!("3000:{}", marker.display()))],
    );
    exit_after_ready(&fixture, "error", &interactive);
    assert!(eventually(PATIENCE, || marker.exists()));
    let claim = fixture.claim_file();
    assert!(lock_held(&claim));
    assert_eq!(
        finish(&interactive)["session"]["error"]["code"],
        "provider_error"
    );
    assert!(!lock_held(&claim));
    let retry = fixture.run("after-error", false, &[]);
    assert_eq!(finish(&retry)["result"]["status"], "succeeded");
}

fn permit_other_writers(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o777)).unwrap();
    }
    #[cfg(windows)]
    grant_everyone(path, "F");
}

#[cfg(windows)]
fn grant_everyone(path: &Path, rights: &str) {
    let output = std::process::Command::new("icacls")
        .arg(path)
        .args(["/grant", &format!("*S-1-1-0:{rights}")])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "icacls failed for {} ({}):\n{}{}",
        path.display(),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[cfg(target_os = "macos")]
fn chmod_acl(arguments: &[&str], path: &Path) {
    assert!(
        std::process::Command::new("/bin/chmod")
            .args(arguments)
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn macos_acl_grants_fail_before_locking_and_denies_are_allowed() {
    for entry in ["ancestor", "directory", "file"] {
        let fixture = Fixture::new();
        fixture.dir("default-home/.claude");
        let setup = fixture.run("setup", false, &[]);
        assert_eq!(finish(&setup)["result"]["status"], "succeeded");
        let lock = fixture.claim_file();
        let path = match entry {
            "ancestor" => &fixture.0.path,
            "directory" => lock.parent().unwrap(),
            _ => lock.as_path(),
        };
        let perm = if entry == "file" {
            "delete"
        } else {
            "delete_child"
        };
        chmod_acl(&["+a", &format!("everyone allow {perm}")], path);
        let run = fixture.run("with-grant", false, &[]);
        let code = finish(&run)["result"]["error"]["code"].clone();
        chmod_acl(&["-a#", "0"], path);
        assert_eq!(code, "core_error", "{entry}");

        chmod_acl(&["+a", &format!("everyone deny {perm}")], path);
        let run = fixture.run("with-deny", false, &[]);
        let status = finish(&run)["result"]["status"].clone();
        chmod_acl(&["-a#", "0"], path);
        assert_eq!(status, "succeeded", "{entry}");
    }
}

#[cfg(windows)]
#[test]
fn windows_lock_file_refuses_a_read_grant_to_everyone() {
    let fixture = Fixture::new();
    fixture.dir("default-home/.claude");
    let setup = fixture.run("setup", false, &[]);
    assert_eq!(finish(&setup)["result"]["status"], "succeeded");
    grant_everyone(&fixture.claim_file(), "(GR)");
    let run = fixture.run("with-read-grant", false, &[]);
    assert_eq!(finish(&run)["result"]["error"]["code"], "core_error");
}

#[test]
fn unsafe_namespace_entries_refuse_before_taking_a_claim() {
    for unsafe_entry in ["ancestor", "redirected", "file"] {
        let fixture = Fixture::new();
        fixture.dir("default-home/.claude");
        let parent = fixture.0.path.join(CLAIM_ROOT);
        match unsafe_entry {
            "ancestor" => permit_other_writers(&fixture.dir(CLAIM_ROOT)),
            "redirected" => fake_cli::executable::link_directory(&parent, &fixture.dir("target")),
            _ => {
                let setup = fixture.run("setup", false, &[]);
                assert_eq!(finish(&setup)["result"]["status"], "succeeded");
                permit_other_writers(&fixture.claim_file());
            }
        }
        let run = fixture.run("unsafe", false, &[]);
        assert_eq!(
            finish(&run)["result"]["error"]["code"],
            "core_error",
            "{unsafe_entry}"
        );
        if unsafe_entry != "file" {
            assert!(!parent.join("claims").exists());
        }
    }
}

#[test]
fn a_missing_store_never_creates_a_claim_or_store() {
    let fixture = Fixture::new();
    let run = fixture.run("missing", false, &[]);
    assert_eq!(finish(&run)["result"]["error"]["code"], "session_not_found");
    assert!(!fixture.0.path.join("default-home/.claude").exists());
    assert!(!fixture.0.path.join(CLAIM_ROOT).exists());
}

// A subprocess keeps umask changes out of the parallel test runner.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "requires Linux account layout and umask"
)]
fn linux_production_layout_resumes_with_shared_legacy_state() {
    #[cfg(target_os = "linux")]
    {
        if !production_layout_child("linux_production_layout_resumes_with_shared_legacy_state") {
            return;
        }
        let fixture = production_fixture();
        let home = fixture.dir("account");
        let local = fixture.dir("account/.local");
        let state = fixture.dir("account/.local/state");
        for path in [&local, &state] {
            chmod(path, 0o775);
        }
        let store = fixture.dir("default-home/.claude");
        let alternate = fixture.dir("alternate-home");
        fake_cli::executable::link_directory(&alternate.join(".claude"), &store);
        let mut env = vec![(
            hooks::CLAIM_ACCOUNT_HOME,
            home.to_string_lossy().into_owned(),
        )];
        let mut writer = fixture.run("winner", true, &env);
        assert!(eventually(PATIENCE, || lock_held(
            &fixture.dir("winner").join("provider.lock")
        )));
        let claim = claim_in(&home.join(CLAIM_ROOT).join("claims"));
        for path in [home.join(CLAIM_ROOT), home.join(CLAIM_ROOT).join("claims")] {
            assert_eq!(mode(&path), 0o700);
        }
        assert_eq!(mode(&claim), 0o600);
        env.extend([
            ("HOME", alternate.to_string_lossy().into_owned()),
            ("XDG_STATE_HOME", state.to_string_lossy().into_owned()),
            ("XDG_RUNTIME_DIR", alternate.to_string_lossy().into_owned()),
            ("XDG_DATA_HOME", alternate.to_string_lossy().into_owned()),
        ]);
        let loser = fixture.run("loser", false, &env);
        assert_eq!(finish(&loser)["result"]["error"]["code"], "session_busy");
        assert_no_provider_run(&fixture, "loser");
        writer.close_stdin();
        assert_eq!(finish(&writer)["result"]["status"], "cancelled");
        assert!(!lock_held(&claim));
        assert_eq!(
            finish(&fixture.run("retry", false, &env))["result"]["status"],
            "succeeded"
        );

        let mut crashed = fixture.session(
            "crashed",
            "default-home",
            true,
            json!([{"report": {}}]),
            &env,
        );
        next_frame(&crashed, |frame| frame["kind"] == "session");
        assert!(lock_held(&claim));
        crashed.child.kill().unwrap();
        assert!(crashed.wait_exit(PATIENCE).is_some());
        assert!(!lock_held(&claim));
        assert_eq!(
            finish(&fixture.run("after-crash", false, &env))["result"]["status"],
            "succeeded"
        );
        for path in [&local, &state] {
            assert_eq!(mode(path), 0o775);
        }
        assert_eq!(mode(&home), 0o755);
        assert!(!state.join("agent-subprocess").exists());
        assert!(!alternate.join(CLAIM_ROOT).exists());
        assert!(
            !fixture.0.path.join(CLAIM_ROOT).exists(),
            "confinement bypassed production layout"
        );
    }
}

#[cfg(target_os = "linux")]
fn production_layout_child(test_name: &str) -> bool {
    if std::env::var("CLAIM_LAYOUT_CHILD").as_deref() == Ok(test_name) {
        // SAFETY: --exact selects only this test in its subprocess.
        unsafe { libc::umask(0o002) };
        assert_eq!(mode(&std::env::current_dir().unwrap()), 0o775);
        assert!(std::env::var_os("HOME").is_none());
        return true;
    }
    let checkout = TempDir::new("writable-checkout");
    chmod(&checkout.path, 0o775);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .env("CLAIM_LAYOUT_CHILD", test_name)
        .env("AGENT_SUBPROCESS_FAKE_CLI", common::fake_cli())
        // Reuse the production account-home lookup without a HOME override.
        .env_remove("HOME")
        .current_dir(&checkout.path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

#[cfg(target_os = "linux")]
fn production_fixture() -> Fixture {
    use std::os::unix::fs::DirBuilderExt;
    assert!(std::env::var_os("HOME").is_none());
    let temporary = TempDir::new("production-claim");
    // Shared temporary directories and checkouts need not have safe ancestry.
    let home = agent_subprocess_core::platform::home_directory().unwrap();
    let path = home.join(temporary.path.file_name().unwrap());
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    let fixture = Fixture(TempDir { path });
    chmod(&fixture.0.path, 0o700);
    chmod(&fixture.dir("account"), 0o755);
    assert!(!fixture.0.path.starts_with(std::env::current_dir().unwrap()));
    fixture
}

#[cfg(target_os = "linux")]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::MetadataExt;
    path.metadata().unwrap().mode() & 0o777
}

#[cfg(target_os = "linux")]
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn claim_in(directory: &Path) -> PathBuf {
    let entries = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    let [path] = entries.as_slice() else {
        panic!("expected exactly one claim, got {}", entries.len());
    };
    let hash = path.file_stem().unwrap().to_str().unwrap();
    assert_eq!(hash.len(), 64);
    assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(path.extension().unwrap(), "lock");
    assert_eq!(path.metadata().unwrap().len(), 0);
    path.clone()
}

#[cfg(target_os = "linux")]
fn assert_no_provider_run(fixture: &Fixture, label: &str) {
    let observed = observations(&fixture.dir(label).join("claude.observations.jsonl")).unwrap();
    assert!(observed.iter().all(|frame| frame["kind"] != "run"));
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "requires Linux account layout and ownership"
)]
fn linux_production_layout_refuses_unsafe_entries_before_launch() {
    #[cfg(target_os = "linux")]
    if !production_layout_child("linux_production_layout_refuses_unsafe_entries_before_launch") {
        return;
    }

    #[cfg(target_os = "linux")]
    for entry in [
        "home",
        "ancestor",
        "home-symlink",
        "private-symlink",
        "directory-mode",
        "file-mode",
        "file-symlink",
    ] {
        let fixture = production_fixture();
        fixture.dir("default-home/.claude");
        let home = fixture.dir("account");
        let root = home.join(CLAIM_ROOT);
        let env = [(
            hooks::CLAIM_ACCOUNT_HOME,
            home.to_string_lossy().into_owned(),
        )];
        match entry {
            "home" => chmod(&home, 0o775),
            "ancestor" => chmod(&fixture.0.path, 0o775),
            "home-symlink" => {
                fs::remove_dir(&home).unwrap();
                fake_cli::executable::link_directory(&home, &fixture.dir("target"));
            }
            "private-symlink" => {
                fake_cli::executable::link_directory(&root, &fixture.dir("target"))
            }
            _ => {
                assert_eq!(
                    finish(&fixture.run("setup", false, &env))["result"]["status"],
                    "succeeded"
                );
                let file = claim_in(&root.join("claims"));
                match entry {
                    "directory-mode" => chmod(&root, 0o750),
                    "file-mode" => chmod(&file, 0o640),
                    _ => {
                        fs::remove_file(&file).unwrap();
                        std::os::unix::fs::symlink(fixture.dir("target").join("lock"), file)
                            .unwrap();
                    }
                }
            }
        }
        let result = finish(&fixture.run("unsafe", false, &env));
        assert_eq!(result["result"]["error"]["code"], "core_error", "{entry}");
        assert!(
            result["result"]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("0700")
        );
        assert_no_provider_run(&fixture, "unsafe");
    }
}
