use super::*;
use serde::de::{Error, MapAccess, Visitor};
use serde_json::value::RawValue;
use std::collections::BTreeMap;
#[cfg(unix)]
mod replace;
#[cfg(windows)]
#[path = "claude/replace_windows.rs"]
pub(in crate::trust) mod replace;

mod policy;

const FIELD: &str = "hasTrustDialogAccepted";
type Object = BTreeMap<String, Box<RawValue>>;

struct UniqueObject(Object);

impl<'de> Deserialize<'de> for UniqueObject {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = UniqueObject;
            fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
                out.write_str("a JSON object with unique keys")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<UniqueObject, M::Error> {
                let mut fields = Object::new();
                while let Some((key, raw)) = map.next_entry()? {
                    if fields.insert(key, raw).is_some() {
                        return Err(M::Error::custom("duplicate JSON field"));
                    }
                }
                Ok(UniqueObject(fields))
            }
        }
        deserializer.deserialize_map(Fields)
    }
}

fn object(value: &RawValue) -> Result<Object> {
    serde_json::from_str::<UniqueObject>(value.get())
        .map(|doc| doc.0)
        .map_err(|_| CONFIG)
}

fn validate(raw: &RawValue, depth: u8, budget: &mut usize) -> Result<()> {
    if depth > 32 || *budget == 0 {
        return Err(CONFIG);
    }
    *budget -= 1;
    match raw.get().as_bytes().first() {
        Some(b'{') => {
            for field in object(raw)?.values() {
                validate(field, depth + 1, budget)?;
            }
        }
        Some(b'[') => {
            let array: Vec<&RawValue> = serde_json::from_str(raw.get()).map_err(|_| CONFIG)?;
            for item in array {
                validate(item, depth + 1, budget)?;
            }
        }
        Some(b'"') => {
            serde_json::from_str::<String>(raw.get()).map_err(|_| CONFIG)?;
        }
        _ => {}
    }
    Ok(())
}

fn raw(value: &impl serde::Serialize) -> Result<Box<RawValue>> {
    serde_json::value::to_raw_value(value).map_err(|_| CONFIG)
}

struct Document {
    root: Object,
    projects: Object,
    exact: Object,
    key: String,
}

impl Document {
    fn parse(bytes: &[u8], workspace: &Path) -> Result<Self> {
        if bytes.len() > crate::user_cli::screen::MAX_FILE {
            return Err(SIZE);
        }
        let doc: &RawValue = serde_json::from_slice(bytes).map_err(|_| CONFIG)?;
        validate(doc, 0, &mut 16_384)?;
        let root = object(doc)?;
        let projects = root
            .get("projects")
            .map(|v| object(v))
            .transpose()?
            .unwrap_or_default();
        let names = projects
            .keys()
            .map(|name| (name.clone(), Value::Null))
            .collect();
        let key = exact_project(&names, workspace)?;
        for project in projects.values() {
            stored(&object(project)?)?;
        }
        let exact = projects
            .get(&key)
            .map(|v| object(v))
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            root,
            projects,
            exact,
            key,
        })
    }

    fn encode(mut self) -> Result<String> {
        if self.projects.contains_key(&self.key) || !self.exact.is_empty() {
            self.projects.insert(self.key, raw(&self.exact)?);
        }
        if self.root.contains_key("projects") || !self.projects.is_empty() {
            self.root.insert("projects".into(), raw(&self.projects)?);
        }
        serde_json::to_string(&self.root).map_err(|_| CONFIG)
    }
}

fn stored(project: &Object) -> Result<&'static str> {
    match project.get(FIELD).map(|v| v.get()) {
        None => Ok("absent"),
        Some("true") => Ok("trusted"),
        Some("false") => Ok("denied"),
        _ => Err(CONFIG),
    }
}

pub(super) struct Claude<'a> {
    launch: Launch,
    fixture: Option<PathBuf>,
    stop: &'a Stop,
    #[cfg(windows)]
    replacement: Option<replace::Replacement>,
}

impl<'a> Claude<'a> {
    pub(super) fn new(launch: Launch, fixture: Option<PathBuf>, stop: &'a Stop) -> Self {
        Self {
            launch,
            fixture,
            stop,
            #[cfg(windows)]
            replacement: None,
        }
    }
}

impl Adapter for Claude<'_> {
    fn protect(&mut self, _: &Path, _: &Path) -> Result<()> {
        Ok(())
    }

    fn writer_detected(&self) -> bool {
        self.launch.argv.len() == 1
            && process::provider_writer_detected(Provider::Claude, Path::new(&self.launch.argv[0]))
    }

    fn inputs(&self, paths: &Paths) -> Result<Inputs> {
        Ok(Inputs {
            managed: policy::attest(paths, self.fixture.as_deref())?,
            installation: self.launch.installation()?,
        })
    }

    async fn read(&mut self, paths: &Paths, bytes: &[u8], deadline: Instant) -> Result<Snapshot> {
        let doc = Document::parse(bytes, &paths.workspace)?;
        let state = state(stored(&doc.exact)?);
        version(&mut self.launch, Provider::Claude, self.stop, deadline).await?;
        Ok(Snapshot {
            revision: sha256::hex(bytes.to_vec()),
            inputs: self.inputs(paths)?,
            semantic: json!(doc.encode()?),
            outside_scope: Value::Null,
            outside_scope_after_revoke: None,
            state,
        })
    }

    fn edit(&self, paths: &Paths, before: &Snapshot, _: &[u8], action: Action) -> Result<Edit> {
        let mut doc = Document::parse(
            before.semantic.as_str().ok_or(CONFIG)?.as_bytes(),
            &paths.workspace,
        )?;
        match (action, before.state.stored) {
            (Action::Grant, "denied") => return Err(DENIED),
            (Action::Grant, "absent") => {
                doc.exact.insert(FIELD.into(), raw(&true)?);
            }
            (Action::Revoke, "trusted") => {
                doc.exact.remove(FIELD);
                // Native trust entries carry no provenance for the project object.
            }
            _ => {}
        }
        let state = state(stored(&doc.exact)?);
        let encoded = doc.encode()?;
        if state != before.state {
            replace::qualify(paths)?;
        }
        Document::parse(encoded.as_bytes(), &paths.workspace)?;
        Ok(Edit {
            alternate_semantic: None,
            state,
            semantic: json!(encoded),
            future_linked_checkouts: (action == Action::Grant
                && paths.workspace.join(".git").is_dir())
            .then_some("may_inherit"),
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
        let bytes = edit.semantic.as_str().ok_or(CONFIG)?.as_bytes();
        #[cfg(unix)]
        return replace::commit(paths, bytes, || begin(self, &mut || Ok(())));
        #[cfg(windows)]
        {
            self.replacement = None;
            self.replacement = Some(replace::commit(paths, bytes, |check| begin(self, check))?);
            Ok(())
        }
    }

    #[cfg(windows)]
    fn verify_replacement(&self, paths: &Paths, current: &FileSnapshot) -> Result<()> {
        self.replacement
            .as_ref()
            .ok_or(VERIFY)?
            .verify(paths, current)
    }

    async fn cleanup(&mut self, deadline: Instant) -> bool {
        matches!(
            tokio::time::timeout_at(deadline, process::settle_orphans(deadline)).await,
            Ok(Ok(()))
        )
    }
}
