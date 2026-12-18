use super::*;
use crate::{
    platform::TemporaryDirectory,
    process::stop_channel,
    protocol::{self, Writer},
};
use std::{
    cell::RefCell,
    fs,
    io::{self, BufReader, Read, Write},
};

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
    installation_changed: bool,
    mutate_inputs: Option<&'static str>,
    busy: bool,
    unavailable: bool,
    unexpected_scope: bool,
    unconfirmed: bool,
    wrote: bool,
    fail_durability: bool,
    reject_replacement_evidence: bool,
    #[cfg(windows)]
    windows_replace: bool,
    #[cfg(windows)]
    windows_before_fence: Option<Box<dyn FnOnce()>>,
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
        // Make a private synthetic profile before opening its sidecar.
        crate::claims::Namespace::new()
            .unwrap()
            .create_directory(&profile)
            .unwrap();
        fs::write(profile.join("config"), "absent\nkeep").unwrap();
        reopen(base)
    }

    fn request(&self, provider: &str, action: &str) -> Value {
        json!({"type":"workspace_trust","provider":provider,"operation_id":"trust",
            "folder":self.workspace,"action":action,"maintenance_window":true,"deadline_seconds":10.0,
            "dry_run":action != "inspect"})
    }

    async fn framed(self, request: impl ToString) -> Value {
        self.exchange(request, None).await
    }

    async fn exchange(mut self, request: impl ToString, cancel: Option<&Value>) -> Value {
        let (input, mut caller) = io::pipe().unwrap();
        let (mut output, reply) = io::pipe().unwrap();
        writeln!(caller, "{}", request.to_string()).unwrap();
        let (drained, received) = std::sync::mpsc::channel();
        if let Some(cancel) = cancel {
            let mut caller = caller.try_clone().unwrap();
            let cancel = cancel.to_string();
            self.adapter.during_commit = Some(Box::new(move || {
                writeln!(caller, "{cancel}").unwrap();
                received.recv_timeout(Duration::from_secs(5)).unwrap();
            }));
        }
        let code = ROUTE
            .scope(
                RefCell::new(Some(self)),
                crate::serve(|identity, sender, close, stop| {
                    let (writer, output_thread) = Writer::start_sink(identity, || reply)?;
                    let reader = writer.clone();
                    std::thread::spawn(move || {
                        protocol::read_frames(
                            &mut BufReader::new(input),
                            sender,
                            close,
                            stop,
                            reader,
                        );
                        let _ = drained.send(());
                    });
                    Ok((writer, move || output_thread.join().unwrap()))
                }),
            )
            .await;
        assert_eq!(code, 0);
        drop(caller);
        let mut frames = String::new();
        output.read_to_string(&mut frames).unwrap();
        let mut lines = frames.lines();
        assert_eq!(
            serde_json::from_str::<Value>(lines.next().unwrap()).unwrap()["type"],
            "hello"
        );
        let finished: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(finished["type"], "finished");
        assert!(lines.next().is_none());
        finished["workspace_trust"].clone()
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

const ORDINARY_CONFIG: &str = "[core]\nrepositoryformatversion = 0\nbare = false\n";

fn ordinary_checkout(workspace: &Path) -> PathBuf {
    let git = workspace.join(".git");
    fs::create_dir_all(git.join("objects")).unwrap();
    fs::create_dir_all(git.join("refs/heads")).unwrap();
    fs::write(git.join("config"), ORDINARY_CONFIG).unwrap();
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    git
}

impl Adapter for Fake {
    fn protect(&mut self, _: &Path, _: &Path) -> Result<()> {
        Ok(())
    }
    fn writer_detected(&self) -> bool {
        self.busy
    }
    fn inputs(&self, _: &Paths) -> Result<Inputs> {
        Ok(Inputs {
            managed: if self.managed == Some("clear") {
                json!([])
            } else {
                Value::Null
            },
            installation: json!(["fixture", self.installation_changed]),
        })
    }
    async fn read(&mut self, paths: &Paths, raw: &[u8], _: Instant) -> Result<Snapshot> {
        if self.wrote && self.unavailable {
            return Err(VERIFY);
        }
        let text = std::str::from_utf8(raw).map_err(|_| VERIFY)?;
        let external = text.lines().find_map(|line| {
            let (checkout, stored) = line.strip_prefix("external\t")?.split_once('\t')?;
            Some((Path::new(checkout), state(stored == "trusted")))
        });
        let effective = match &external {
            Some((checkout, trust)) if *checkout == paths.workspace => trust.clone(),
            _ => state(text.starts_with("trusted\n")),
        };
        Ok(Snapshot {
            revision: text.into(),
            inputs: self.inputs(paths)?,
            semantic: json!(text),
            outside_scope: json!([external, self.wrote && self.unexpected_scope]),
            outside_scope_after_revoke: None,
            state: effective,
        })
    }

    fn edit(&self, _: &Paths, before: &Snapshot, _: &[u8], action: Action) -> Result<Edit> {
        let trust = action == Action::Grant;
        let (_, unrelated) = before.revision.split_once('\n').unwrap();
        let state = state(trust);
        let semantic = json!(format!("{}\n{unrelated}", state.stored));
        Ok(Edit {
            alternate_semantic: None,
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
        begin: &mut Begin<'_, Self>,
    ) -> Result<()> {
        if let Some(hook) = self.before_commit.take() {
            hook();
        }
        match self.mutate_inputs.take() {
            Some("policy") => self.managed = Some("conflict"),
            Some("installation") => self.installation_changed = true,
            Some("writer") => self.busy = true,
            _ => {}
        }
        #[cfg(windows)]
        if self.windows_replace {
            let hook = self.during_commit.take();
            let mut before_fence = self.windows_before_fence.take();
            return native::claude::replace::commit(
                paths,
                edit.semantic.as_str().unwrap().as_bytes(),
                |check| {
                    begin(self, &mut || {
                        if let Some(hook) = before_fence.take() {
                            hook();
                        }
                        check()
                    })?;
                    if let Some(hook) = hook {
                        hook();
                    }
                    Ok(())
                },
            )
            .map(|_| ());
        }
        begin(self, &mut || Ok(()))?;
        if let Some(hook) = self.during_commit.take() {
            hook();
        }
        fs::write(&paths.store, edit.semantic.as_str().unwrap()).unwrap();
        self.wrote = true;
        if self.fail_durability {
            Err(DURABILITY)
        } else {
            Ok(())
        }
    }

    fn verify_replacement(&self, _: &Paths, _: &FileSnapshot) -> Result<()> {
        if self.reject_replacement_evidence {
            return Err(VERIFY);
        }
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
        let git = ordinary_checkout(&f.workspace);
        let registry = git.join("worktrees");
        let admin = registry.join("another");
        let head = git.join("HEAD");
        let store = f.profile.join("config");
        let external = base.join("external");
        ordinary_checkout(&external);
        let original = format!("absent\nkeep\nexternal\t{}\ttrusted", external.display());
        fs::write(&store, &original).unwrap();
        let mut external_request = f.request(provider, "inspect");
        external_request["folder"] = json!(external);
        let inspect_external = || reopen(base).framed(&external_request);
        let before = inspect_external().await;
        assert_eq!(before["report"]["current"]["effective"], "trusted");

        let request = f.request(provider, "grant");
        fs::remove_file(&head).unwrap();
        reason(f.framed(&request).await, UNSAFE.1);
        fs::write(&head, "invalid marker").unwrap();
        reason(reopen(base).framed(&request).await, UNSAFE.1);
        fs::write(&head, "ref: refs/heads/main\n").unwrap();
        let apply = confirm(request.clone(), &reopen(base).framed(&request).await);
        let mut f = reopen(base);
        f.adapter.before_commit = Some(Box::new(move || {
            // Keep the HEAD bytes the same so the witness must catch the replacement.
            fs::rename(&head, head.with_extension("before")).unwrap();
            fs::write(head, "ref: refs/heads/main\n").unwrap();
        }));
        let refused = f.framed(&apply).await;
        assert_eq!(refused["mutation_state"], "not_started");
        assert_eq!(refused["helper_state"], "stopped");
        reason(refused, DRIFT.1);
        assert_eq!(fs::read_to_string(&store).unwrap(), original);
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let apply = confirm(request.clone(), &reopen(base).framed(&request).await);
        let mut f = reopen(base);
        let registration = admin.clone();
        f.adapter.before_commit = Some(Box::new(move || {
            fs::create_dir_all(registration).unwrap();
        }));
        reason(f.framed(&apply).await, DRIFT.1);
        reason(reopen(base).framed(&request).await, SCOPE.1);
        // The trust request requires native separators even when the filesystem accepts both.
        let sub = base.join("workspace").join("sub");
        fs::create_dir(&sub).unwrap();
        let mut child = request.clone();
        let linked = base.join("linked");
        fs::create_dir(&linked).unwrap();
        let marker = linked.join(".git");
        fs::write(admin.join("commondir"), "../..\n").unwrap();
        child["folder"] = json!(linked);
        let separators = [
            std::path::MAIN_SEPARATOR,
            #[cfg(windows)]
            '/', // Git for Windows uses forward slashes in both pointer files.
        ];
        for separator in separators {
            let separator_text = separator.to_string();
            let git_path = |path: &Path| {
                path.to_str()
                    .unwrap()
                    .replace(std::path::MAIN_SEPARATOR, &separator_text)
            };
            fs::write(&marker, format!("gitdir: {}\n", git_path(&admin))).unwrap();
            fs::write(admin.join("gitdir"), format!("{}\n", git_path(&marker))).unwrap();
            let result = reopen(base).framed(&child).await;
            assert_eq!(result["error"]["reason"], SCOPE.1, "{separator:?} {result}");
            assert_eq!(
                result["error"]["effective_root"], request["folder"],
                "{separator:?}"
            );
        }
        #[cfg(windows)]
        {
            child["folder"] = json!(linked.to_str().unwrap().replace('\\', "/"));
            reason(reopen(base).framed(&child).await, UNSAFE.1);
        }
        child["folder"] = json!(sub);
        let result = reopen(base).framed(child).await;
        assert_eq!(result["error"]["reason"], SCOPE.1, "{result}");
        assert_eq!(result["error"]["effective_root"], request["folder"]);
        let mut aliased = reopen(base);
        let alias = base.join("profile-alias");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&aliased.profile, &alias).unwrap();
        #[cfg(windows)]
        fake_cli::executable::link_directory(&alias, &aliased.profile);
        aliased.profile = alias.clone();
        let inspection = aliased.framed(&external_request).await;
        assert_eq!(inspection["report"]["profile"], json!(base.join("profile")));
        assert_eq!(inspection["report"]["current"], before["report"]["current"]);
        #[cfg(windows)]
        fs::remove_dir(&alias).unwrap();
        fs::remove_dir_all(registry).unwrap();
        for managed in [None, Some("unknown"), Some("conflict")] {
            let mut f = reopen(base);
            f.adapter.managed = managed;
            assert_eq!(f.framed(&request).await["error"]["reason"], MANAGED.1);
        }
        assert_eq!(fs::read_to_string(&store).unwrap(), original);
        assert_eq!(
            inspect_external().await["report"]["current"],
            before["report"]["current"]
        );
        let preview = reopen(base).framed(&request).await;
        let granted = reopen(base).framed(confirm(request, &preview)).await;
        assert_eq!(granted["mutation_state"], "verified_changed");
        assert_eq!(
            fs::read_to_string(&store).unwrap(),
            original.replacen("absent", "trusted", 1)
        );
        assert_eq!(
            inspect_external().await["report"]["current"],
            before["report"]["current"]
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
                Err(Problem(_, "workspace_trust_lock_busy", ..))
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
        if !unconfirmed {
            drop(admission);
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

#[test]
fn trust_activates_the_live_verified_provider_platform_pairs() {
    for provider in [Provider::Codex, Provider::Claude] {
        let banner: &[u8] = match provider {
            Provider::Codex => b"codex-cli 0.179.0",
            Provider::Claude => b"2.1.352 (Claude Code)",
        };
        for platform in [Platform::Linux, Platform::Darwin, Platform::Win32] {
            let active = ACTIVATED.contains(&(provider, platform));
            let result = qualify(provider, active, Some(banner));
            if provider == Provider::Claude && platform == Platform::Win32 {
                assert_eq!(result.unwrap_err().1, UNQUALIFIED.1);
            } else {
                assert!(result.is_ok(), "{provider:?} on {platform:?}");
            }
        }
    }
}

#[tokio::test]
async fn dispatch_reattests_policy_installation_and_writer_before_writing() {
    let dir = TemporaryDirectory::new().unwrap();
    let base = dir.path();
    let f = Fixture::new(base);
    let request = f.request("codex", "grant");
    let apply = confirm(request.clone(), &f.framed(request).await);
    for (input, expected) in [
        ("policy", MANAGED.1),
        ("installation", DRIFT.1),
        ("writer", BUSY.1),
    ] {
        let mut f = reopen(base);
        f.adapter.mutate_inputs = Some(input);
        let result = f.framed(&apply).await;
        assert_eq!(result["mutation_state"], "not_started");
        reason(result, expected);
        assert_eq!(
            fs::read(base.join("profile/config")).unwrap(),
            b"absent\nkeep"
        );
    }
}

#[tokio::test]
async fn shutdown_drift_invalidates_preview_noop_and_stale_refusal() {
    for case in ["preview", "no_change", "stale", "namespace"] {
        let dir = TemporaryDirectory::new().unwrap();
        let base = dir.path();
        let mut f = Fixture::new(base);
        let store = f.profile.join("config");
        fs::write(&store, "trusted\nkeep").unwrap();
        let mut request = f.request("codex", "grant");
        if matches!(case, "no_change" | "stale") {
            let preview = reopen(base).framed(&request).await;
            request = confirm(request, &preview);
            if case == "stale" {
                request["preview_token"] = json!(format!("v1:{}", "0".repeat(64)));
            }
        }
        let git = f.workspace.join(".git");
        f.adapter.cleanup_check = Some(Box::new(move || {
            if case == "namespace" {
                fs::create_dir(git).unwrap();
            } else {
                fs::write(store, "trusted\nchanged").unwrap();
            }
        }));
        let result = f.framed(request).await;
        assert_eq!(result["mutation_state"], "unknown");
        assert_eq!(result["helper_state"], "stopped");
        reason(result, VERIFY.1);
        if case == "namespace" {
            assert_eq!(
                fs::read(base.join("profile/config")).unwrap(),
                b"trusted\nkeep"
            );
        }
    }
}

#[tokio::test]
async fn cleanup_cancellation_keeps_verified_write_and_teardown() {
    let dir = TemporaryDirectory::new().unwrap();
    let base = dir.path();
    let f = Fixture::new(base);
    let request = f.request("codex", "grant");
    let apply = confirm(request.clone(), &f.framed(request).await);
    let mut f = reopen(base);
    let (cancel, stop) = stop_channel();
    f.adapter.cleanup_check = Some(Box::new(move || cancel.request(StopReason::Cancel)));
    let mut progress = Progress::new();
    let result = f
        .transact(
            &serde_json::from_value(apply).unwrap(),
            Provider::Codex,
            &stop,
            Instant::now(),
            &mut progress,
        )
        .await;
    assert_eq!(result.unwrap_err().1, CANCELLED.1);
    assert_eq!(progress.mutation, "verified_changed");
    assert!(progress.helper_stopped);
    assert_eq!(
        fs::read(base.join("profile/config")).unwrap(),
        b"trusted\nkeep"
    );
}

#[tokio::test]
async fn shared_trust_frames_match_schema_and_keep_refused_store_intact() {
    let dir = TemporaryDirectory::new().unwrap();
    let base = dir.path();
    let case: Value = serde_json::from_str(include_str!(
        "../../../../../protocol/conformance/workspace-trust.json"
    ))
    .unwrap();
    let f = Fixture::new(base);
    let literal = base.join(case["workspace"].as_str().unwrap());
    fs::create_dir(&literal).unwrap();
    let mut request = f.request("codex", "grant");
    request["folder"] = json!(literal);
    let store = f.profile.join("config");

    let preview = f.framed(&request).await;
    assert_eq!(preview["report"]["workspace"], request["folder"]);
    assert_eq!(
        preview["report"]["disposition"],
        case["preview"]["disposition"]
    );
    for key in ["outcome", "mutation_state", "helper_state"] {
        assert_eq!(preview[key], case["preview"][key], "{preview}");
    }
    let apply = confirm(request.clone(), &preview);
    let mut stale = apply.clone();
    stale["preview_token"] = json!(format!("v1:{}", "0".repeat(64)));
    let refused = reopen(base).framed(stale).await;
    for key in ["outcome", "mutation_state", "helper_state", "error"] {
        assert_eq!(refused[key], case["refused"][key], "{refused}");
    }
    assert_eq!(fs::read_to_string(&store).unwrap(), case["store_before"]);

    let registry = fake_cli::schemas::registry().unwrap();
    let validator = fake_cli::schemas::validator(&registry, "message.schema.json").unwrap();
    let mut malformed = request;
    malformed
        .as_object_mut()
        .unwrap()
        .extend(case["invalid_request"].as_object().unwrap().clone());
    assert!(!validator.is_valid(&malformed));
    let refused = reopen(base).framed(malformed).await;
    assert_eq!(refused["mutation_state"], "not_started");
    reason(refused, INVALID.1);
    let mut frame = json!({"type": "finished", "workspace_trust": preview});
    assert!(validator.is_valid(&frame));
    frame["workspace_trust"]
        .as_object_mut()
        .unwrap()
        .extend(case["invalid_success"].as_object().unwrap().clone());
    assert!(!validator.is_valid(&frame));

    let cancelled = reopen(base).exchange(apply, Some(&case["cancel"])).await;
    for key in ["outcome", "mutation_state", "helper_state", "error"] {
        assert_eq!(cancelled[key], case["cancelled"][key], "{cancelled}");
    }
    assert_eq!(fs::read_to_string(&store).unwrap(), case["store_after"]);
}

#[test]
fn trust_error_preserves_the_protocol_one_message_limit() {
    let mut problem = UNQUALIFIED;
    problem.2 = Cow::Owned("é".repeat(300));
    let result = Progress::new().finish(
        RunIdentity {
            run_id: "message-limit".into(),
            provider: Provider::Claude,
        },
        Err(problem),
    );
    assert_eq!(result["error"]["message"], "é".repeat(256));
    let registry = fake_cli::schemas::registry().unwrap();
    let validator = fake_cli::schemas::validator(&registry, "message.schema.json").unwrap();
    assert!(validator.is_valid(&json!({"type": "finished", "workspace_trust": result})));
}

#[test]
fn trust_schema_allows_hard_link_splits_only_when_previewed_or_changed() {
    let registry = fake_cli::schemas::registry().unwrap();
    let validator = fake_cli::schemas::validator(&registry, "message.schema.json").unwrap();
    let state = json!({"stored": "absent", "effective": "undecided"});
    for (disposition, valid) in [
        ("inspected", false),
        ("no_change", false),
        ("previewed", true),
        ("changed", true),
    ] {
        let mut report = json!({
            "workspace": "fixture",
            "profile": "fixture",
            "disposition": disposition,
            "prior": state,
            "current": state,
            "splits_hard_links": true,
        });
        if disposition == "previewed" {
            report["preview_token"] = json!(format!("v1:{}", "a".repeat(64)));
        }
        let frame = json!({
            "type": "finished",
            "workspace_trust": {
                "operation_id": "hard-link", "provider": "claude", "outcome": "success",
                "helper_state": "stopped", "report": report,
                "mutation_state": if disposition == "changed" {
                    "verified_changed"
                } else {
                    "verified_unchanged"
                },
            },
        });
        assert_eq!(validator.is_valid(&frame), valid, "{disposition}");
    }
}

#[tokio::test]
async fn registry_rejects_populated_and_non_directory_paths_at_both_checks() {
    for directory in [true, false] {
        let temp = TemporaryDirectory::new().unwrap();
        let base = temp.path();
        let f = Fixture::new(base);
        let registry = ordinary_checkout(&f.workspace).join("worktrees");
        let identity = directory.then(|| {
            fs::create_dir(&registry).unwrap();
            paths::canonical_directory(&registry).unwrap()
        });
        let request = f.request("codex", "grant");
        let preview = f.framed(&request).await;
        let apply = confirm(request.clone(), &preview);
        let changed_registry = registry.clone();
        let mut f = reopen(base);
        f.adapter.before_commit = Some(Box::new(move || {
            if directory {
                fs::create_dir(changed_registry.join("other")).unwrap();
            } else {
                fs::write(changed_registry, b"not a directory").unwrap();
            }
        }));
        let refused = f.framed(apply).await;
        assert_eq!(refused["mutation_state"], "not_started");
        reason(refused, DRIFT.1);
        if let Some(identity) = identity {
            assert_eq!(paths::canonical_directory(&registry).unwrap(), identity);
        }
        let refused = reopen(base).framed(request).await;
        reason(refused, if directory { SCOPE.1 } else { UNSAFE.1 });
        assert_eq!(
            fs::read(base.join("profile/config")).unwrap(),
            b"absent\nkeep"
        );
    }
}

#[tokio::test]
async fn nonordinary_git_config_refuses_both_providers_without_touching_store() {
    for provider in ["codex", "claude"] {
        let temp = TemporaryDirectory::new().unwrap();
        let base = temp.path();
        let f = Fixture::new(base);
        let git = ordinary_checkout(&f.workspace);
        let request = f.request(provider, "grant");
        let store = f.profile.join("config");
        let original = fs::read(&store).unwrap();
        let preview = f.framed(&request).await;
        assert_eq!(preview["report"]["disposition"], "previewed");
        for config in [
            "[CoRe]\n WoRkTrEe = ../separate\n",
            "[core]\n bare = true\n",
            "[extensions]\n worktreeConfig = true\n",
            "[includeIf \"gitdir:~/checkout/\"]\n path = redirect.conf\n",
            "[core] worktree = ../separate\n",
        ] {
            fs::write(git.join("config"), config).unwrap();
            let refused = reopen(base).framed(&request).await;
            assert_eq!(refused["mutation_state"], "not_started");
            reason(refused, UNSAFE.1);
            assert_eq!(fs::read(&store).unwrap(), original);
        }
        fs::write(git.join("config"), ORDINARY_CONFIG).unwrap();
        fs::write(
            git.join("config.worktree"),
            "[core]\nworktree = ../separate\n",
        )
        .unwrap();
        reason(reopen(base).framed(request).await, UNSAFE.1);
        assert_eq!(fs::read(&store).unwrap(), original);
    }
}

#[cfg(windows)]
#[test]
fn the_sidecar_accepts_administrative_profile_acls() {
    let dir = TemporaryDirectory::new().unwrap();
    let fixture = Fixture::new(dir.path());
    let permitted = Paths::new(&fixture.workspace, dir.path(), fixture.profile, "config").unwrap();
    assert!(permitted.lock().is_ok());

    // This directory grants SYSTEM and Administrators access in addition to Owner Rights.
    let profile = dir.path().join("probe-private");
    platform::create_private_directory(&profile).unwrap();
    let paths = Paths::new(&fixture.workspace, dir.path(), profile.clone(), "config").unwrap();
    fs::write(&paths.store, b"absent\nkeep").unwrap();
    assert!(paths.lock().is_ok());
    assert!(profile.join(".agent-subprocess-config.lock").exists());
    assert_eq!(fs::read(paths.store).unwrap(), b"absent\nkeep");
}

#[tokio::test]
async fn changed_json_cannot_override_failed_replacement_verification() {
    let dir = TemporaryDirectory::new().unwrap();
    let base = dir.path();
    let f = Fixture::new(base);
    let request = f.request("claude", "grant");
    let preview = f.framed(&request).await;
    let mut f = reopen(base);
    f.adapter.reject_replacement_evidence = true;
    let result = f.framed(confirm(request, &preview)).await;
    assert_eq!(result["mutation_state"], "unknown", "{result}");
    reason(result, VERIFY.1);
}

#[cfg(windows)]
#[tokio::test]
async fn windows_exclusive_store_lock_remains_not_started_during_cleanup() {
    use std::{cell::RefCell, os::windows::fs::OpenOptionsExt as _, rc::Rc};

    let dir = TemporaryDirectory::new().unwrap();
    let base = dir.path();
    let f = Fixture::new(base);
    let request = f.request("claude", "grant");
    let preview = f.framed(&request).await;
    let mut f = reopen(base);
    let held = Rc::new(RefCell::new(None));
    let reader = held.clone();
    let store = f.profile.join("config");
    f.adapter.windows_replace = true;
    f.adapter.before_commit = Some(Box::new(move || {
        *reader.borrow_mut() = Some(
            fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(store)
                .unwrap(),
        );
    }));
    let result = f.framed(confirm(request, &preview)).await;
    assert!(held.borrow().is_some(), "{result}");
    assert_eq!(result["mutation_state"], "not_started", "{result}");
    reason(result, LOCKED.1);
}

#[cfg(windows)]
#[tokio::test]
async fn windows_reader_after_probe_refuses_rename_and_cleans_stage() {
    use std::{cell::RefCell, os::windows::fs::OpenOptionsExt as _, rc::Rc};
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let dir = TemporaryDirectory::new().unwrap();
    let base = dir.path();
    let f = Fixture::new(base);
    let request = f.request("claude", "grant");
    let preview = f.framed(&request).await;
    let mut f = reopen(base);
    let paths = Paths::new(&f.workspace, &f.home, f.profile.clone(), "config").unwrap();
    let before = paths.read_store().unwrap();
    let reader = Rc::new(RefCell::new(None));
    let held = reader.clone();
    let store = paths.store.clone();
    f.adapter.windows_replace = true;
    f.adapter.during_commit = Some(Box::new(move || {
        *held.borrow_mut() = Some(
            fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(store)
                .unwrap(),
        );
    }));
    let result = f.framed(confirm(request, &preview)).await;
    assert!(reader.borrow().is_some(), "{result}");
    assert_eq!(result["outcome"], "error", "{result}");
    assert_eq!(result["mutation_state"], "verified_unchanged", "{result}");
    assert!(paths.read_store().unwrap() == before);
    assert!(fs::read_dir(&paths.profile).unwrap().all(|entry| {
        entry
            .unwrap()
            .path()
            .extension()
            .is_none_or(|extension| extension != "tmp")
    }));
}

#[cfg(windows)]
#[tokio::test]
async fn windows_stage_moved_into_live_store_survives_fence_refusal() {
    let dir = TemporaryDirectory::new().unwrap();
    let base = dir.path();
    let f = Fixture::new(base);
    let request = f.request("claude", "grant");
    let preview = f.framed(&request).await;
    let mut f = reopen(base);
    let profile = f.profile.clone();
    let store = profile.join("config");
    f.adapter.windows_replace = true;
    f.adapter.windows_before_fence = Some(Box::new(move || {
        let staged = fs::read_dir(&profile)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "tmp"))
            .unwrap();
        fs::rename(&store, profile.join("original")).unwrap();
        fs::rename(staged, store).unwrap();
    }));
    let result = f.framed(confirm(request, &preview)).await;
    assert_eq!(result["outcome"], "error", "{result}");
    assert_eq!(result["mutation_state"], "unknown", "{result}");
    assert!(
        result["error"]["message"]
            .as_str()
            .unwrap()
            .contains(STAGE_CLEANUP_SKIPPED.2.as_ref()),
        "{result}"
    );
    assert_eq!(
        fs::read(base.join("profile/config")).unwrap(),
        b"trusted\nkeep"
    );
    assert_eq!(
        fs::read(base.join("profile/original")).unwrap(),
        b"absent\nkeep"
    );
}

#[tokio::test]
async fn durability_error_reports_independently_verified_commit() {
    let dir = TemporaryDirectory::new().unwrap();
    let base = dir.path();
    let f = Fixture::new(base);
    let request = f.request("claude", "grant");
    let preview = f.framed(&request).await;
    let mut f = reopen(base);
    f.adapter.fail_durability = true;
    let result = f.framed(confirm(request, &preview)).await;
    assert_eq!(result["mutation_state"], "verified_changed");
    assert_eq!(result["helper_state"], "stopped");
    assert_eq!(result["error"]["message"], DURABILITY.2.as_ref());
    assert_eq!(
        fs::read(base.join("profile/config")).unwrap(),
        b"trusted\nkeep"
    );
}
