use super::*;
use crate::{
    failure::Failure,
    process::ChildOutput,
    providers::codex_app_server::{rpc, trust},
};
use serde_json::Map;
use tokio::io::BufReader;

const FIELD: &str = "trust_level";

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
                Some(rpc::Message::Notification { method, .. }) if method == "configWarning" => {
                    return Err(VERIFY);
                }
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
    let operation =
        process::with_one_turn_child(spec, &helper_stop, deadline, |stdin, stdout| async {
            let reader = rpc::Reader::new(BufReader::new(stdout));
            let writer = rpc::Writer::new(stdin);
            let mut unexpected = false;
            let (reader, writer, info) =
                rpc::initialize(reader, writer, deadline, false, |event| {
                    unexpected |= matches!(
                        event,
                        rpc::Received::UnsupportedRequest { .. }
                            | rpc::Received::Message(rpc::Message::Notification { .. })
                    );
                })
                .await
                .map_err(|_| Failure::protocol("Invalid configuration helper handshake."))?;
            let mut connection = Connection { reader, writer };
            let result = if unexpected || !same_path(&json!(info.codex_home), &paths.profile) {
                Err(VERIFY)
            } else {
                work(&mut connection).await
            };
            connection
                .writer
                .finish()
                .await
                .map_err(|_| Failure::protocol("Configuration helper input did not close."))?;
            Ok(result)
        })
        .await;
    let settled = matches!(
        tokio::time::timeout_at(deadline, process::settle_orphans(deadline)).await,
        Ok(Ok(()))
    );
    (operation.unwrap_or(Err(VERIFY)), settled)
}

fn same_path(value: &Value, path: &Path) -> bool {
    value.as_str().is_some_and(|reported| {
        Path::new(reported).is_absolute()
            && platform::resolve(Path::new(reported)).is_ok_and(|resolved| resolved == path)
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

fn origin_key(key: &str) -> String {
    format!("projects.{}.{FIELD}", json!(key))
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
        let text = crate::user_cli::screen::codex::bounded_toml(bytes).map_err(|_| CONFIG)?;
        let disk: toml::Table = toml::from_str(text).map_err(|_| CONFIG)?;
        let disk = serde_json::to_value(disk).map_err(|_| CONFIG)?;
        version(&mut self.launch, Provider::Codex, self.stop, deadline).await?;
        let (result, settled) = exchange(&self.launch, paths, deadline, async |connection| {
            let Attestation {
                semantic,
                revision,
                managed,
                state,
            } = attest(connection, paths, &self.launch.env).await?;
            if disk != semantic {
                return Err(VERIFY);
            }
            let parent = paths.workspace.parent().ok_or(UNSAFE)?;
            let mut adjacent = vec![parent.to_path_buf()];
            for (index, entry) in std::fs::read_dir(parent).map_err(|_| UNSAFE)?.enumerate() {
                if index == 128 {
                    return Err(UNQUALIFIED);
                }
                let entry = entry.map_err(|_| UNSAFE)?;
                let candidate = entry.path();
                if candidate != paths.workspace && entry.file_type().map_err(|_| UNSAFE)?.is_dir() {
                    adjacent.push(candidate);
                }
            }
            if adjacent.len() > 32 {
                return Err(UNQUALIFIED);
            }
            adjacent.sort();
            let mut observations = Vec::new();
            for cwd in adjacent {
                let read = connection.read(&cwd).await?;
                let (user, same_revision, policy) = user_and_policy(&read, paths)?;
                if user != semantic || same_revision != revision || policy != managed {
                    return Err(MANAGED);
                }
                observations.push(json!([cwd, decision(&read, &cwd, &self.launch.env)?]));
            }
            Ok(Snapshot {
                inputs: Inputs {
                    managed,
                    installation: self.launch.installation()?,
                },
                semantic,
                revision,
                outside_scope: json!(observations),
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

    fn edit(&self, paths: &Paths, before: &Snapshot, action: Action) -> Result<Edit> {
        let mut semantic = before.semantic.clone();
        let key = paths.workspace.to_str().ok_or(UNSAFE)?;
        match (action, before.state.stored) {
            (Action::Grant, "denied") => return Err(DENIED),
            (Action::Grant, "absent") => semantic["projects"][key][FIELD] = json!("trusted"),
            (Action::Revoke, "trusted") => {
                let projects = semantic["projects"].as_object_mut().ok_or(CONFIG)?;
                let project = projects
                    .get_mut(key)
                    .and_then(Value::as_object_mut)
                    .ok_or(CONFIG)?;
                project.remove(FIELD);
                // T1 admits exact standalone or main roots. Keeping the exact entry
                // undecided avoids exposing fallback and preserves implicit parent tables.
            }
            _ => {}
        }
        Ok(Edit {
            state: state(stored(semantic["projects"].get(key))?),
            semantic,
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
        begin: &mut dyn FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        let key = paths.workspace.to_str().ok_or(UNSAFE)?;
        let project = edit.semantic["projects"].get(key);
        let key_path = origin_key(key);
        let (result, settled) = exchange(&self.launch, paths, deadline, async |connection| {
            let current = attest(connection, paths, &self.launch.env).await?;
            if current.managed != before.inputs.managed || current.state != before.state {
                return Err(MANAGED);
            }
            if current.revision != before.revision || current.semantic != before.semantic {
                return Err(DRIFT);
            }
            begin(self)?;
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
        result
    }

    fn preserves_bytes(&self, prior: &[u8], current: &[u8]) -> bool {
        use crate::user_cli::screen::codex::comments;
        comments(prior)
            .ok()
            .zip(comments(current).ok())
            .is_some_and(|(prior, current)| prior == current)
    }

    async fn cleanup(&mut self, deadline: Instant) -> bool {
        self.settled
            || matches!(
                tokio::time::timeout_at(deadline, process::settle_orphans(deadline)).await,
                Ok(Ok(()))
            )
    }
}
