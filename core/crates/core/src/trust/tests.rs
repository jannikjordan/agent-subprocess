use super::*;
use crate::{
    platform::TemporaryDirectory,
    process::stop_channel,
    protocol::{Inbound, Writer},
};
use std::{cell::RefCell, fs};

tokio::task_local! {
    pub(super) static ROUTE: RefCell<Option<Fixture>>;
}

pub(super) struct Fixture {
    workspace: PathBuf,
    profile: PathBuf,
    home: PathBuf,
    adapter: Fake,
}

#[derive(Default)]
struct Fake {
    managed: Option<&'static str>,
    busy: bool,
    unavailable: bool,
    unexpected_scope: bool,
    unconfirmed: bool,
    wrote: bool,
    before_commit: Option<Box<dyn FnOnce()>>,
    during_commit: Option<Box<dyn FnOnce()>>,
    cleanup_check: Option<Box<dyn FnOnce()>>,
}

impl Fixture {
    pub(super) async fn transact(
        &mut self,
        request: &Request,
        provider: Provider,
        stop: &Stop,
        start: Instant,
        progress: &mut Progress,
    ) -> Result<Value> {
        let paths = Paths::new(
            Path::new(&request.folder),
            &self.home,
            self.profile.clone(),
            "config",
        )?;
        Transaction {
            request,
            provider,
            installation: &json!(["fake", "exact-build"]),
            deadline: deadline_after(request.deadline_seconds, start),
            stop,
        }
        .run(&mut self.adapter, paths, progress)
        .await
    }

    fn new(base: &Path) -> Self {
        let workspace = base.join("workspace");
        let profile = base.join("profile");
        fs::create_dir(&workspace).unwrap();
        platform::create_private_directory(&profile).unwrap();
        fs::write(profile.join("config"), "absent\nkeep").unwrap();
        reopen(base)
    }

    fn request(&self, provider: &str, action: &str) -> Value {
        json!({"type":"workspace_trust","provider":provider,"operation_id":"trust",
            "folder":self.workspace,"action":action,"maintenance_window":true,"deadline_seconds":10.0,
            "dry_run":action != "inspect"})
    }

    async fn framed(self, request: impl ToString) -> Value {
        let request = crate::protocol::parse_frame(request.to_string().as_bytes(), true);
        let result = RefCell::new(None);
        let code = ROUTE
            .scope(
                RefCell::new(Some(self)),
                crate::serve(|_, sender, _, _| {
                    assert!(matches!(request, Inbound::WorkspaceTrust(..)));
                    sender.try_send(request).unwrap();
                    let writer = Writer::new();
                    let output = writer.clone();
                    let capture = &result;
                    Ok((writer, move || {
                        capture.replace(output.take_finished_for_test());
                    }))
                }),
            )
            .await;
        assert_eq!(code, 0);
        result.into_inner().unwrap()["workspace_trust"].take()
    }
}

fn state(trusted: bool) -> State {
    if trusted {
        State {
            stored: "trusted",
            effective: "trusted",
            inherited_from: None,
        }
    } else {
        State {
            stored: "absent",
            effective: "undecided",
            inherited_from: None,
        }
    }
}

impl Adapter for Fake {
    fn protect(&mut self, _: &Path, _: &Path) -> Result<()> {
        Ok(())
    }
    fn writer_detected(&self) -> bool {
        self.busy
    }
    async fn read(&mut self, _: &Paths, raw: &[u8], _: Instant) -> Result<Snapshot> {
        if self.wrote && self.unavailable {
            return Err(VERIFY);
        }
        let text = std::str::from_utf8(raw).map_err(|_| VERIFY)?;
        Ok(Snapshot {
            revision: text.into(),
            managed: if self.managed == Some("clear") {
                json!([])
            } else {
                Value::Null
            },
            semantic: json!(text),
            outside_scope: json!(self.wrote && self.unexpected_scope),
            state: state(text.starts_with("trusted\n")),
        })
    }

    fn edit(&self, _: &Paths, before: &Snapshot, action: Action) -> Result<Edit> {
        let trust = action == Action::Grant;
        let (_, unrelated) = before.revision.split_once('\n').unwrap();
        let state = state(trust);
        let semantic = json!(format!("{}\n{unrelated}", state.stored));
        Ok(Edit {
            semantic,
            state,
            future_linked_checkouts: None,
        })
    }

    async fn commit(
        &mut self,
        paths: &Paths,
        _: &Snapshot,
        edit: &Edit,
        _: Instant,
        begin: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        if let Some(hook) = self.before_commit.take() {
            hook();
        }
        begin()?;
        if let Some(hook) = self.during_commit.take() {
            hook();
        }
        fs::write(&paths.store, edit.semantic.as_str().unwrap()).unwrap();
        self.wrote = true;
        Ok(())
    }

    async fn cleanup(&mut self, _: Instant) -> bool {
        if let Some(check) = self.cleanup_check.take() {
            check();
        }
        !self.unconfirmed
    }
}

fn reopen(base: &Path) -> Fixture {
    Fixture {
        workspace: base.join("workspace"),
        profile: base.join("profile"),
        home: base.into(),
        adapter: Fake {
            managed: Some("clear"),
            ..Fake::default()
        },
    }
}

fn confirm(mut preview: Value, result: &Value) -> Value {
    preview["dry_run"] = json!(false);
    preview["consent"] = json!(true);
    preview["preview_token"] = result["report"]["preview_token"].clone();
    assert!(preview["preview_token"].is_string(), "{result}");
    preview
}

fn reason(result: Value, expected: &str) {
    assert_eq!(result["error"]["reason"], expected, "{result}");
}

#[tokio::test]
async fn wire_refuses_forged_consent_and_action_or_scope_swaps() {
    let dir = TemporaryDirectory::new().unwrap();
    let base = dir.path();
    let f = Fixture::new(base);
    let request = f.request("codex", "grant");
    let result = f.framed(&request).await;
    assert_eq!(result["report"]["disposition"], "previewed");
    let apply = confirm(request, &result);
    for invalid in [
        apply
            .to_string()
            .replace("\"consent\":true", "\"consent\":true,\"consent\":true"),
        apply.to_string().replace("\"consent\":true,", ""),
        apply
            .to_string()
            .replace("\"consent\":true", "\"consent\":false"),
        apply
            .to_string()
            .replace("\"consent\":true", "\"consent\":true,\"receipt\":{}"),
        apply.to_string().replace("\"grant\"", "\"revoke\""),
    ] {
        let refusal = reopen(base).framed(invalid).await;
        assert_eq!(refusal["mutation_state"], "not_started", "{refusal}");
    }
    let other = base.join("other");
    fs::create_dir(&other).unwrap();
    let mut wrong = apply.clone();
    wrong["folder"] = json!(other);
    assert_eq!(reopen(base).framed(wrong).await["error"]["reason"], TOKEN.1);
    assert_eq!(
        fs::read_to_string(base.join("profile/config")).unwrap(),
        "absent\nkeep"
    );
    assert_eq!(
        reopen(base).framed(apply).await["mutation_state"],
        "verified_changed"
    );
}

#[tokio::test]
async fn scope_denies_subfolders_registrations_managed_and_last_boundary_drift() {
    for provider in ["codex", "claude"] {
        let dir = TemporaryDirectory::new().unwrap();
        let base = dir.path();
        let f = Fixture::new(base);
        let git = f.workspace.join(".git");
        fs::create_dir(&git).unwrap();
        let request = f.request(provider, "grant");
        let apply = confirm(request.clone(), &f.framed(&request).await);
        let mut f = reopen(base);
        f.adapter.before_commit = Some(Box::new(move || {
            fs::create_dir_all(git.join("worktrees/another")).unwrap()
        }));
        assert_eq!(f.framed(&apply).await["error"]["reason"], DRIFT.1);
        reason(reopen(base).framed(&request).await, "workspace_trust_scope");
        let sub = base.join("workspace/sub");
        fs::create_dir(&sub).unwrap();
        let mut child = request.clone();
        let linked = base.join("linked");
        fs::create_dir(&linked).unwrap();
        let admin = base.join("workspace/.git/worktrees/another");
        fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        fs::write(admin.join("commondir"), "../..\n").unwrap();
        fs::write(admin.join("gitdir"), linked.join(".git").to_str().unwrap()).unwrap();
        child["folder"] = json!(linked);
        assert_eq!(
            reopen(base).framed(&child).await["error"]["effective_root"],
            request["folder"]
        );
        child["folder"] = json!(sub);
        let result = reopen(base).framed(child).await;
        assert_eq!(result["error"]["effective_root"], request["folder"]);
        fs::remove_dir_all(base.join("workspace/.git/worktrees")).unwrap();
        for managed in [None, Some("unknown"), Some("conflict")] {
            let mut f = reopen(base);
            f.adapter.managed = managed;
            assert_eq!(f.framed(&request).await["error"]["reason"], MANAGED.1);
        }
        assert_eq!(
            fs::read_to_string(base.join("profile/config")).unwrap(),
            "absent\nkeep"
        );
    }
}

fn attempt_host_writer(profile: PathBuf) {
    std::thread::spawn(move || {
        let permit = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(profile.join("host-admission"))
            .unwrap();
        if permit.try_lock().is_ok() {
            fs::write(profile.join("config"), "absent\nlost competing edit").unwrap();
            panic!("profile admitted an external config writer");
        }
    })
    .join()
    .unwrap();
}

#[tokio::test]
async fn cancellation_separates_readback_from_cleanup() {
    for (cancelling, unavailable, unconfirmed, expected) in [
        (false, false, false, "verified_changed"),
        (true, false, false, "verified_changed"),
        (true, true, false, "unknown"),
        (true, true, true, "unknown"),
    ] {
        let dir = TemporaryDirectory::new().unwrap();
        let base = dir.path();
        let f = Fixture::new(base);
        let request = f.request("claude", "grant");
        let apply = confirm(request.clone(), &f.framed(request).await);
        let mut f = reopen(base);
        let paths = Paths::new(&f.workspace, base, f.profile.clone(), "config").unwrap();
        let (cancel, stop) = stop_channel();
        f.adapter.unavailable = unavailable;
        f.adapter.unconfirmed = unconfirmed;
        let profile = f.profile.clone();
        let admission = fs::File::create(profile.join("host-admission")).unwrap();
        admission.try_lock().unwrap();
        f.adapter.during_commit = Some(Box::new(move || {
            if cancelling {
                cancel.request(StopReason::Cancel);
            }
            attempt_host_writer(profile);
        }));
        f.adapter.cleanup_check = Some(Box::new(move || {
            attempt_host_writer(paths.profile.clone());
            assert!(matches!(
                paths.lock(),
                Err(Problem(_, "workspace_trust_lock_busy", _, _))
            ));
        }));
        let mut progress = Progress::new();
        let request = serde_json::from_value(apply).unwrap();
        let result = f
            .transact(
                &request,
                Provider::Claude,
                &stop,
                Instant::now(),
                &mut progress,
            )
            .await;
        assert_eq!(result.is_err(), cancelling);
        if unavailable {
            assert_eq!(result.unwrap_err().1, VERIFY.1);
        }
        assert_eq!(progress.mutation, expected);
        assert_eq!(progress.helper_stopped, !unconfirmed);
        if unconfirmed {
            attempt_host_writer(f.profile.clone());
        }
        assert_eq!(
            fs::read_to_string(f.profile.join("config")).unwrap(),
            "trusted\nkeep"
        );
        drop(admission);
        if !unconfirmed {
            let f = reopen(base);
            let inspect = f.request("claude", "inspect");
            assert_eq!(
                f.framed(inspect).await["report"]["current"]["stored"],
                "trusted"
            );
        }
    }
}

#[test]
fn sidecar_serializes_processes_even_after_config_replacement() {
    const CHILD: &str = "AGENT_SUBPROCESS_TEST_TRUST_LOCK_CHILD";
    if let Some(base) = std::env::var_os(CHILD).map(PathBuf::from) {
        let f = reopen(&base);
        let paths = Paths::new(&f.workspace, &base, f.profile, "config").unwrap();
        assert_eq!(paths.lock().unwrap_err().1, LOCKED.1);
        return;
    }
    let dir = TemporaryDirectory::new().unwrap();
    let f = Fixture::new(dir.path());
    let paths = Paths::new(&f.workspace, dir.path(), f.profile, "config").unwrap();
    let lock = paths.lock().unwrap();
    fs::rename(&paths.store, paths.profile.join("before")).unwrap();
    fs::write(&paths.store, "absent\nkeep").unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "trust::tests::sidecar_serializes_processes_even_after_config_replacement",
        ])
        .env(CHILD, dir.path())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
    drop(lock);
    assert!(paths.lock().is_ok());
}

#[tokio::test]
async fn stale_revision_detected_writer_and_namespace_replacement_refuse() {
    let dir = TemporaryDirectory::new().unwrap();
    let base = dir.path();
    let f = Fixture::new(base);
    let request = f.request("codex", "grant");
    let apply = confirm(request.clone(), &f.framed(request.clone()).await);
    let mut f = reopen(base);
    f.adapter.busy = true;
    assert_eq!(f.framed(&apply).await["error"]["reason"], BUSY.1);
    let mut f = reopen(base);
    let workspace = f.workspace.clone();
    f.adapter.before_commit = Some(Box::new(move || {
        let old = workspace.with_extension("before");
        fs::rename(&workspace, &old).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(old, workspace).unwrap();
        #[cfg(windows)]
        fake_cli::executable::link_directory(&workspace, &old);
    }));
    reason(f.framed(&apply).await, DRIFT.1);
    let alias = base.join("workspace");
    #[cfg(unix)]
    fs::remove_file(&alias).unwrap();
    #[cfg(windows)]
    fs::remove_dir(&alias).unwrap();
    fs::rename(alias.with_extension("before"), &alias).unwrap();
    let profile = base.join("profile");
    for invalid in [
        base.join("workspace/../workspace"),
        base.join("name\u{202e}"),
    ] {
        assert!(paths::spelling(&invalid).is_err());
    }
    #[cfg(windows)]
    assert!(paths::spelling(&base.join("WORKSP~1")).is_err());
    let alternate = base.join("WORKSPACE");
    if alternate.is_dir() {
        assert!(paths::canonical_directory(&alternate).is_err());
    }
    let (key, home) = if cfg!(windows) {
        ("CODEX_HOME", "USERPROFILE")
    } else {
        ("CODEX_HOME", "HOME")
    };
    let env = vec![
        (key.into(), profile.as_os_str().into()),
        (home.into(), base.as_os_str().into()),
    ];
    assert_eq!(
        Paths::from_launch(Provider::Codex, &alias, &env)
            .unwrap()
            .store,
        profile.join("config.toml")
    );
    let mut invalid = env;
    invalid[0].1 = "relative".into();
    assert!(matches!(
        Paths::from_launch(Provider::Codex, &alias, &invalid),
        Err(error) if error.1 == UNQUALIFIED.1
    ));
    let store = profile.join("config");
    fs::write(&store, "absent\ncompeting edit").unwrap();
    assert_eq!(
        reopen(base).framed(&apply).await["error"]["reason"],
        TOKEN.1
    );
    assert_eq!(fs::read_to_string(store).unwrap(), "absent\ncompeting edit");
}

#[tokio::test]
async fn readback_rejects_an_unexpected_adjacent_trust_change() {
    let dir = TemporaryDirectory::new().unwrap();
    let fixture = Fixture::new(dir.path());
    let request = fixture.request("codex", "grant");
    let apply = confirm(request.clone(), &fixture.framed(request).await);
    let mut fixture = reopen(dir.path());
    fixture.adapter.unexpected_scope = true;
    let result = fixture.framed(apply).await;
    assert_eq!(result["mutation_state"], "unknown");
    reason(result, "workspace_trust_verification_failed");
}

#[test]
fn trust_uses_the_stable_version_floor_independently_of_activation() {
    for (provider, below, minimum, newer) in [
        (
            Provider::Codex,
            "codex-cli 0.177.9",
            "codex-cli 0.178.0",
            "codex-cli 0.179.0",
        ),
        (
            Provider::Claude,
            "2.1.350 (Claude Code)",
            "2.1.351 (Claude Code)",
            "2.2.0 (Claude Code)",
        ),
    ] {
        for platform in [Platform::Darwin, Platform::Linux, Platform::Win32] {
            let active = ACTIVATED.contains(&(provider, platform));
            assert_eq!(
                qualify(provider, active, Some(newer.as_bytes()))
                    .unwrap_err()
                    .1,
                UNQUALIFIED.1
            );
        }
        for banner in [minimum, newer] {
            assert!(qualify(provider, true, Some(banner.as_bytes())).is_ok());
        }
        for banner in [below, "unexpected version output"] {
            assert_eq!(
                qualify(provider, true, Some(banner.as_bytes()))
                    .unwrap_err()
                    .1,
                UNQUALIFIED.1
            );
        }
    }
}
