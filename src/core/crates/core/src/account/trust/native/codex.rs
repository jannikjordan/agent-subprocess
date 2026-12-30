use crate::system::process::StartGate;
use super::*;
use crate::{
    base::failure::Failure,
    system::process::ChildOutput,
    providers::codex_app_server::{rpc, trust},
};
use serde_json::Map;
use tokio::io::BufReader;

mod disk;
use disk::*;

const FIELD: &str = "trust_level";
const CROWDED_PARENT: Problem = Problem::new(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed(
        "The workspace parent exceeds the Codex trust verification limit. Use a parent with at most 128 entries and 31 sibling directories.",
    ),
    None,
);

pub(super) struct Codex<'a> {
    launch: Launch,
    stop: &'a Stop,
    policy: Value,
    settled: bool,
}

impl<'a> Codex<'a> {
    pub(super) fn new(launch: Launch, stop: &'a Stop) -> Self {
        Self {
            launch,
            stop,
            policy: Value::Null,
            settled: true,
        }
    }
}

struct Connection {
    reader: rpc::Reader<BufReader<ChildOutput>>,
    writer: rpc::Writer,
}

impl Connection {
    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let expected = self.writer.request(method, params).map_err(|_| VERIFY)?;
        loop {
            match rpc::receive_raw(&mut self.reader, &mut self.writer)
                .await
                .map_err(|_| VERIFY)?
            {
                Some(rpc::Message::Response { id, result }) if id == expected => return Ok(result),
                // Startup warnings and status updates are advisory. Each
                // config/read must attest the layers and effective trust.
                Some(rpc::Message::Notification { .. }) => {}
                _ => return Err(VERIFY),
            }
        }
    }

    async fn read(&mut self, cwd: &Path) -> Result<Value> {
        let (method, mut params) = trust::config_read(cwd).map_err(|_| UNSAFE)?;
        params["includeLayers"] = json!(true);
        self.call(method, params).await
    }
}

async fn exchange<T>(
    launch: &Launch,
    paths: &Paths,
    deadline: Instant,
    work: impl AsyncFnOnce(&mut Connection) -> Result<T>,
) -> (Result<T>, bool) {
    // The transaction's fence handles cancellation before dispatch. The
    // helper keeps its own bounded lifetime during write and readback.
    let (_handle, helper_stop) = process::stop_channel();
    let spec = process::Spec {
        argv: process::command(&launch.argv, ["app-server", "--listen", "stdio://"]),
        cwd: launch.neutral.path().into(),
        env: launch.env.clone(),
        label: "workspace-trust",
    };
    // A matched RPC reply is independent of the helper's exit status.
    // The session runner still closes and confirms the process tree before
    // a fresh helper can read back the write.
    let (operation, settled) =
        process::with_observed_child((spec, StartGate::never_in_local_only(launch.local_only, "A trust change")), &helper_stop, deadline, |stdin, stdout| async {
            let reader = rpc::Reader::new(BufReader::new(stdout));
            let writer = rpc::Writer::new(stdin);
            let mut unexpected = false;
            let (reader, writer, info) =
                rpc::initialize(reader, writer, deadline, false, |event| {
                    unexpected |= matches!(event, rpc::Received::UnsupportedRequest { .. });
                })
                .await
                .map_err(|_| Failure::protocol("Invalid configuration helper handshake."))?;
            let mut connection = Connection { reader, writer };
            let result = if unexpected || !same_path(&json!(info.codex_home), &paths.profile) {
                Err(VERIFY)
            } else {
                work(&mut connection).await
            };
            // The matching reply was already received. The runner confirms
            // settlement even if the helper stalls after closing its input.
            let _ = connection.writer.finish().await;
            Ok(result)
        })
        .await;
    (operation.unwrap_or(Err(VERIFY)), settled)
}

fn same_path(value: &Value, path: &Path) -> bool {
    value.as_str().is_some_and(|reported| {
        Path::new(reported).is_absolute()
            && (platform::resolve(Path::new(reported)).is_ok_and(|resolved| resolved == path)
                || (path.file_name().is_some()
                    && paths::resolve_store(Path::new(reported), true)
                        .is_ok_and(|target| target == path)))
    })
}

fn projects(value: &Value) -> Result<Option<&Map<String, Value>>> {
    if !value.is_object() {
        return Err(CONFIG);
    }
    match value.get("projects") {
        None | Some(Value::Null) => Ok(None),
        Some(projects) => projects.as_object().map(Some).ok_or(CONFIG),
    }
}

fn stored(project: Option<&Value>) -> Result<&'static str> {
    let Some(project) = project else {
        return Ok("absent");
    };
    match project.as_object().ok_or(CONFIG)?.get(FIELD) {
        None => Ok("absent"),
        Some(value) => match value.as_str() {
            Some("trusted") => Ok("trusted"),
            Some("untrusted") => Ok("denied"),
            _ => Err(CONFIG),
        },
    }
}

fn user_and_policy(read: &Value, paths: &Paths) -> Result<(Value, String, Value)> {
    let layers = read["layers"].as_array().ok_or(MANAGED)?;
    let mut managed = Map::new();
    let mut user = None;
    for layer in layers {
        let config = &layer["config"];
        let name = &layer["name"];
        let kind = name["type"].as_str().ok_or(MANAGED)?;
        let version = layer["version"]
            .as_str()
            .filter(|v| !v.is_empty())
            .ok_or(MANAGED)?;
        if !config.is_object()
            || (!layer["disabledReason"].is_null()
                && (kind != "project" || !layer["disabledReason"].is_string()))
        {
            return Err(MANAGED);
        }
        match kind {
            "user" if user.is_none() && same_path(&name["file"], &paths.store) => {
                if config.get("project_root_markers").is_some() {
                    return Err(SCOPE);
                }
                user = Some((config.clone(), version.to_owned()));
            }
            "project"
                if projects(config)?.is_none()
                    && config.get("project_root_markers").is_none()
                    && name["dotCodexFolder"]
                        .as_str()
                        .is_some_and(|path| Path::new(path).is_absolute()) => {}
            "system"
            | "packagedDefaults"
            | "mdm"
            | "enterpriseManaged"
            | "legacyManagedConfigTomlFromFile"
            | "legacyManagedConfigTomlFromMdm" => {
                if projects(config)?.is_some()
                    || config.get("project_root_markers").is_some()
                    || managed.insert(kind.into(), layer.clone()).is_some()
                {
                    return Err(MANAGED);
                }
            }
            _ => return Err(MANAGED),
        }
    }
    let (config, revision) = user.ok_or(MANAGED)?;
    Ok((config, revision, Value::Object(managed)))
}

fn decision(read: &Value, cwd: &Path, env: &[(OsString, OsString)]) -> Result<&'static str> {
    if !read["origins"].is_object() {
        return Err(VERIFY);
    }
    match trust::resolve(read, cwd, env).map_err(|_| VERIFY)? {
        trust::WorkspaceTrust::Trusted => Ok("trusted"),
        trust::WorkspaceTrust::Untrusted => Ok("denied"),
        trust::WorkspaceTrust::Undecided => Ok("undecided"),
    }
}

fn attest_origin(
    read: &Value,
    key: &str,
    paths: &Paths,
    version: &str,
    state: &State,
) -> Result<()> {
    // The server flattens TOML keys when it records layer origins.
    let origin = read["origins"].get(format!("projects.{key}.{FIELD}"));
    if state.stored == "absent" {
        return if origin.is_none() {
            Ok(())
        } else {
            Err(VERIFY)
        };
    }
    let origin = origin.ok_or(VERIFY)?;
    if origin["name"]["type"] == "user"
        && same_path(&origin["name"]["file"], &paths.store)
        && origin["version"] == version
    {
        Ok(())
    } else {
        Err(VERIFY)
    }
}

struct Attestation {
    semantic: Value,
    revision: String,
    managed: Value,
    state: State,
}

async fn attest(
    connection: &mut Connection,
    paths: &Paths,
    env: &[(OsString, OsString)],
) -> Result<Attestation> {
    let read = connection.read(&paths.workspace).await?;
    let (semantic, revision, managed) = user_and_policy(&read, paths)?;
    let empty = Map::new();
    let entries = projects(&semantic)?.unwrap_or(&empty);
    let key = exact_project(entries, &paths.workspace)?;
    let state = state(stored(entries.get(&key))?);
    if decision(&read, &paths.workspace, env)? != state.effective {
        return Err(MANAGED);
    }
    attest_origin(&read, &key, paths, &revision, &state)?;
    Ok(Attestation {
        semantic,
        revision,
        managed,
        state,
    })
}

impl Adapter for Codex<'_> {
    fn protect(&mut self, workspace: &Path, _: &Path) -> Result<()> {
        paths::canonical_directory(workspace)?;
        Ok(())
    }

    fn writer_detected(&self) -> bool {
        self.launch.argv.len() == 1
            && process::provider_writer_detected(Provider::Codex, Path::new(&self.launch.argv[0]))
    }

    fn inputs(&self, _: &Paths) -> Result<Inputs> {
        Ok(Inputs {
            managed: self.policy.clone(),
            installation: self.launch.installation()?,
        })
    }

    async fn read(&mut self, paths: &Paths, bytes: &[u8], deadline: Instant) -> Result<Snapshot> {
        if !self.settled {
            return Err(TEARDOWN);
        }
        let text = crate::screening::user_cli::screen::codex::bounded_toml(bytes).map_err(|_| CONFIG)?;
        let disk: toml::Table = toml::from_str(text).map_err(|_| CONFIG)?;
        if disk.get("project_root_markers").is_some() {
            return Err(SCOPE);
        }
        let disk_trust = disk_projects(&disk)?;
        let disk = disk_semantic(&disk)?;
        version(&mut self.launch, Provider::Codex, self.stop, deadline).await?;
        let (result, settled) = exchange(&self.launch, paths, deadline, async |connection| {
            let Attestation {
                semantic,
                revision,
                managed,
                state,
            } = attest(connection, paths, &self.launch.env).await?;
            // The public API can redact or normalize unrelated settings.
            // Compare those settings disk-to-disk after the native write.
            if disk_trust != project_trust(&semantic)? {
                return Err(VERIFY);
            }
            let parent = paths.workspace.parent().ok_or(UNSAFE)?;
            let mut adjacent = vec![parent.to_path_buf()];
            for (index, entry) in std::fs::read_dir(parent).map_err(|_| UNSAFE)?.enumerate() {
                if index == 128 {
                    return Err(CROWDED_PARENT);
                }
                let entry = entry.map_err(|_| UNSAFE)?;
                let candidate = entry.path();
                if candidate != paths.workspace && entry.file_type().map_err(|_| UNSAFE)?.is_dir() {
                    adjacent.push(candidate);
                }
            }
            if adjacent.len() > 32 {
                return Err(CROWDED_PARENT);
            }
            adjacent.sort();
            let mut observations = Vec::new();
            let mut after_revoke = Vec::new();
            let key = paths.workspace.to_str().ok_or(UNSAFE)?;
            for cwd in adjacent {
                let mut read = connection.read(&cwd).await?;
                let (user, same_revision, policy) = user_and_policy(&read, paths)?;
                if project_trust(&user)? != disk_trust
                    || same_revision != revision
                    || policy != managed
                {
                    return Err(MANAGED);
                }
                observations.push(json!([cwd, decision(&read, &cwd, &self.launch.env)?]));
                if state.stored == "trusted" {
                    // Resolve the same effective config without the exact grant.
                    // A registered linked checkout can fall back to this key.
                    if let Some(projects) = read
                        .get_mut("config")
                        .and_then(|config| config.get_mut("projects"))
                        .and_then(Value::as_object_mut)
                    {
                        projects.retain(|candidate, _| !trust::project_key_matches(candidate, key));
                    }
                    after_revoke.push(json!([cwd, decision(&read, &cwd, &self.launch.env)?]));
                }
            }
            Ok(Snapshot {
                inputs: Inputs {
                    managed,
                    installation: self.launch.installation()?,
                },
                semantic: disk,
                revision,
                outside_scope: json!(observations),
                outside_scope_after_revoke: (state.stored == "trusted")
                    .then(|| json!(after_revoke)),
                state,
            })
        })
        .await;
        self.settled = settled;
        let snapshot = result?;
        if !settled {
            return Err(TEARDOWN);
        }
        self.policy = snapshot.inputs.managed.clone();
        Ok(snapshot)
    }

    fn edit(&self, paths: &Paths, before: &Snapshot, raw: &[u8], action: Action) -> Result<Edit> {
        let text = crate::screening::user_cli::screen::codex::bounded_toml(raw).map_err(|_| CONFIG)?;
        let mut disk: toml::Table = toml::from_str(text).map_err(|_| CONFIG)?;
        let key = paths.workspace.to_str().ok_or(UNSAFE)?;
        let mut alternate_semantic = None;
        match (action, before.state.stored) {
            (Action::Grant, "denied") => return Err(DENIED),
            (Action::Grant, "absent") => {
                let projects = disk
                    .entry("projects")
                    .or_insert_with(|| toml::Table::new().into())
                    .as_table_mut()
                    .ok_or(CONFIG)?;
                let project = projects
                    .entry(key)
                    .or_insert_with(|| toml::Table::new().into())
                    .as_table_mut()
                    .ok_or(CONFIG)?;
                project.insert(FIELD.into(), "trusted".into());
            }
            (Action::Revoke, "trusted") => {
                let projects = disk
                    .get_mut("projects")
                    .and_then(toml::Value::as_table_mut)
                    .ok_or(CONFIG)?;
                let project = projects
                    .get_mut(key)
                    .and_then(toml::Value::as_table_mut)
                    .ok_or(CONFIG)?;
                let remove_table = project.len() == 1;
                let may_prune_parent = check_removal(raw, key, remove_table)?;
                project.remove(FIELD);
                if remove_table {
                    projects.remove(key);
                }
                if may_prune_parent {
                    let mut pruned = disk.clone();
                    pruned.remove("projects");
                    alternate_semantic = Some(disk_semantic(&pruned)?);
                }
            }
            _ => {}
        }
        let stored = match (action, before.state.stored) {
            (Action::Grant, _) => "trusted",
            (Action::Revoke, "trusted") => "absent",
            (_, stored) => stored,
        };
        Ok(Edit {
            state: state(stored),
            semantic: disk_semantic(&disk)?,
            alternate_semantic,
            future_linked_checkouts: (action == Action::Grant
                && paths.workspace.join(".git").is_dir())
            .then_some("may_inherit"),
        })
    }

    async fn commit(
        &mut self,
        paths: &Paths,
        before: &Snapshot,
        edit: &Edit,
        deadline: Instant,
        begin: &mut Begin<'_, Self>,
    ) -> Result<()> {
        let key = paths.workspace.to_str().ok_or(UNSAFE)?;
        let proposed = disk_from_semantic(&edit.semantic)?;
        let prior = disk_from_semantic(&before.semantic)?;
        let project = proposed
            .get("projects")
            .and_then(|projects| projects.get(key));
        let mut key_path = format!("projects.{}", json!(key));
        if project.is_some() {
            key_path.push('.');
            key_path.push_str(FIELD);
        }
        let (result, settled) = exchange(&self.launch, paths, deadline, async |connection| {
            let current = attest(connection, paths, &self.launch.env).await?;
            if current.managed != before.inputs.managed || current.state != before.state {
                return Err(MANAGED);
            }
            if current.revision != before.revision
                || project_trust(&current.semantic)? != disk_projects(&prior)?
            {
                return Err(DRIFT);
            }
            begin(self, &mut || Ok(()))?;
            let result = connection
                .call(
                    "config/value/write",
                    json!({
                        "keyPath": key_path, "value": project.and_then(|p| p.get(FIELD)),
                        "mergeStrategy": "replace", "expectedVersion": before.revision,
                    }),
                )
                .await?;
            if result["status"] != "ok"
                || !same_path(&result["filePath"], &paths.store)
                || !result["overriddenMetadata"].is_null()
                || !result["version"]
                    .as_str()
                    .is_some_and(|version| !version.is_empty())
            {
                return Err(VERIFY);
            }
            Ok(())
        })
        .await;
        self.settled = settled;
        if !settled {
            return Err(TEARDOWN);
        }
        result
    }

    fn preserves_bytes(&self, prior: &[u8], current: &[u8]) -> bool {
        use crate::screening::user_cli::screen::codex::comments;
        comments(prior)
            .ok()
            .zip(comments(current).ok())
            .is_some_and(|(prior, current)| prior == current)
    }

    async fn cleanup(&mut self, _: Instant) -> bool {
        self.settled
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn unrelated_nested_float_values_have_distinct_trust_snapshots() {
        let semantics = ["inf", "-inf", "nan", "-nan", "0.0", "-0.0"].map(|value| {
            let table = toml::from_str(&format!("other = [{{ sample = {value} }}]")).unwrap();
            disk_semantic(&table).unwrap()
        });
        for (index, semantic) in semantics.iter().enumerate() {
            assert!(!semantics[..index].contains(semantic));
        }
    }

    #[tokio::test]
    async fn the_trust_helper_starts_nothing_in_the_mode() {
        use crate::system::policy::{LocalOnly, Source};
        crate::system::process::start_test_spawner();
        for (local_only, ran) in [(LocalOnly::On(Source::Client), false), (LocalOnly::Off, true)] {
            let temp = TemporaryDirectory::new_unicode().unwrap();
            let profile = temp.path().join("profile");
            platform::create_private_directory(&profile).unwrap();
            let workspace = temp.path().join("workspace");
            std::fs::create_dir(&workspace).unwrap();
            let paths = Paths::new(&workspace, temp.path(), profile, "config.toml").unwrap();
            let (argv, mark) = crate::system::process::marker_program(temp.path());
            let launch = Launch {
                argv,
                env: Vec::new(),
                neutral: TemporaryDirectory::new_unicode().unwrap(),
                banner: Vec::new(),
                local_only,
            };
            let deadline = Instant::now() + std::time::Duration::from_secs(8);
            let (result, _) = exchange(&launch, &paths, deadline, async |_| Ok(())).await;
            assert!(result.is_err());
            assert_eq!(mark.exists(), ran, "{local_only:?}");
        }
    }

    #[tokio::test]
    async fn trust_helper_failure_before_spawn_keeps_mutation_not_started_and_helper_stopped() {
        let temp = TemporaryDirectory::new_unicode().unwrap();
        let profile = temp.path().join("profile");
        platform::create_private_directory(&profile).unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let paths = Paths::new(&workspace, temp.path(), profile, "config.toml").unwrap();
        std::fs::write(&paths.store, "").unwrap();
        let launch = Launch {
            argv: vec!["/usr/bin/env".into(), "fixture".into()],
            neutral: TemporaryDirectory::new_unicode().unwrap(),
            env: Vec::new(),
            banner: b"codex-cli 0.178.0".to_vec(),
            local_only: crate::system::policy::LocalOnly::Off,
        };
        let request = serde_json::from_value(json!({
            "type": "workspace_trust", "operation_id": "pre-spawn", "provider": "codex",
            "folder": workspace, "action": "inspect", "deadline_seconds": 20,
            "maintenance_window": true,
        }))
        .unwrap();
        let (_handle, stop) = process::stop_channel();
        let tx = Transaction {
            request: &request,
            provider: Provider::Codex,
            deadline: Instant::now() + Duration::from_secs(20),
            stop: &stop,
        };
        let mut progress = Progress::new();
        let result = crate::run_test_hooks::BEFORE_SPAWN
            .scope(
                Box::new(|spec| {
                    assert_eq!(spec.label, "workspace-trust");
                    Err(std::io::ErrorKind::PermissionDenied.into())
                }),
                tx.run(&mut Codex::new(launch, &stop), paths, &mut progress),
            )
            .await;
        assert_eq!(result.unwrap_err().1, VERIFY.1);
        assert_eq!(progress.mutation, "not_started");
        assert!(progress.helper_stopped);
    }

    #[tokio::test]
    async fn real_codex_trust_round_trip_without_sign_in() {
        let Some(executable) = platform::environment()
            .get(std::ffi::OsStr::new("PATH"))
            .into_iter()
            .flat_map(std::env::split_paths)
            .map(|dir| dir.join("codex"))
            .find(|path| path.is_absolute() && path.is_file())
        else {
            eprintln!("Skipping real trust probe: codex is absent from PATH.");
            return;
        };
        process::start_test_spawner();
        let temp = TemporaryDirectory::new_unicode().unwrap();
        let profile = temp.path().join("profile");
        platform::create_private_directory(&profile).unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let store = profile.join("config.toml");
        let (_handle, stop) = process::stop_channel();
        let env = vec![
            ("HOME".into(), temp.path().as_os_str().to_owned()),
            ("CODEX_HOME".into(), profile.as_os_str().to_owned()),
            ("DO_NOT_TRACK".into(), "1".into()),
            ("PATH".into(), std::env::var_os("PATH").unwrap()),
        ];
        use std::os::unix::fs::PermissionsExt as _;
        for (config, link_after_grant, mode) in [
            (None, false, 0o755),
            (Some("notify = [\"true\"]\n"), false, 0o775),
            (Some("approval_policy = \"on-request\"\n"), false, 0o777),
            (Some("service_tier = \"fast\"\n"), false, 0o700),
            (Some("# keep the parent table\n[projects]\n"), false, 0o700),
            (Some(""), true, 0o700),
        ] {
            std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(mode)).unwrap();
            if let Some(config) = config {
                std::fs::write(&store, config).unwrap();
            }
            let git = workspace.join(".git");
            if link_after_grant {
                std::fs::create_dir_all(git.join("objects")).unwrap();
                std::fs::create_dir(git.join("refs")).unwrap();
                std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            }
            let mut request: Request = serde_json::from_value(json!({
                "type": "workspace_trust", "operation_id": "real-probe", "provider": "codex",
                "folder": workspace, "action": "inspect", "deadline_seconds": 20,
                "maintenance_window": true,
            }))
            .unwrap();
            let execute = async |request: &Request| {
                let paths =
                    Paths::new(&workspace, temp.path(), profile.clone(), "config.toml").unwrap();
                // This profile is isolated even if the same executable serves another
                // profile on the host. Exercise the full transaction on that profile.
                let launch = Launch {
                    argv: vec!["/usr/bin/env".into(), executable.as_os_str().to_owned()],
                    neutral: TemporaryDirectory::new_unicode().unwrap(),
                    env: env.clone(),
                    banner: Vec::new(),
                    local_only: crate::system::policy::LocalOnly::Off,
                };
                let tx = Transaction {
                    request,
                    provider: Provider::Codex,
                    deadline: Instant::now() + Duration::from_secs(20),
                    stop: &stop,
                };
                let mut progress = Progress::new();
                let result = tx
                    .run(&mut Codex::new(launch, &stop), paths, &mut progress)
                    .await;
                (
                    result.unwrap_or_else(|problem| {
                        panic!(
                            "{config:?} {} {}: {problem:?}",
                            json!(request.action),
                            progress.mutation
                        )
                    }),
                    progress.mutation,
                )
            };
            assert_eq!(execute(&request).await.0["current"]["stored"], "absent");
            for (action, expected) in [(Action::Grant, "trusted"), (Action::Revoke, "absent")] {
                request.action = action;
                request.dry_run = true;
                request.consent = false;
                request.preview_token = None;
                let (preview, _) = execute(&request).await;
                assert_eq!(preview["current"]["stored"], expected);
                if config.is_none() && action == Action::Grant {
                    assert!(!store.exists());
                }
                request.dry_run = false;
                request.consent = true;
                request.preview_token = Some(preview["preview_token"].as_str().unwrap().into());
                let (applied, mutation) = execute(&request).await;
                assert_eq!(applied["current"]["stored"], expected);
                assert_eq!(mutation, "verified_changed");
                if link_after_grant && action == Action::Grant {
                    let linked = temp.path().join("linked");
                    std::fs::create_dir(&linked).unwrap();
                    let registration = git.join("worktrees/linked");
                    std::fs::create_dir_all(&registration).unwrap();
                    let marker = linked.join(".git");
                    std::fs::write(&marker, format!("gitdir: {}\n", registration.display()))
                        .unwrap();
                    std::fs::write(
                        registration.join("gitdir"),
                        format!("{}\n", marker.display()),
                    )
                    .unwrap();
                    std::fs::write(registration.join("commondir"), "../..\n").unwrap();
                }
            }
            assert_eq!(
                std::fs::read_to_string(&store).unwrap(),
                config.unwrap_or_default()
            );
        }
    }
}
