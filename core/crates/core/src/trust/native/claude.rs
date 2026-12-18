use super::*;
use serde::de::{Error, MapAccess, Visitor};
use serde_json::value::RawValue;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Write},
    sync::atomic::{AtomicU64, Ordering},
};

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
}

impl<'a> Claude<'a> {
    pub(super) fn new(launch: Launch, fixture: Option<PathBuf>, stop: &'a Stop) -> Self {
        Self {
            launch,
            fixture,
            stop,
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
        let managed = policy::attest(paths, self.fixture.as_deref())?;
        version(&mut self.launch, Provider::Claude, self.stop, deadline).await?;
        Ok(Snapshot {
            revision: sha256::hex(bytes.to_vec()),
            inputs: Inputs {
                managed,
                installation: self.launch.installation()?,
            },
            semantic: json!(doc.encode()?),
            outside_scope: Value::Null,
            state,
        })
    }

    fn edit(&self, paths: &Paths, before: &Snapshot, action: Action) -> Result<Edit> {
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
            }
            _ => {}
        }
        Ok(Edit {
            state: state(stored(&doc.exact)?),
            semantic: json!(doc.encode()?),
            future_linked_checkouts: None,
        })
    }

    async fn commit(
        &mut self,
        paths: &Paths,
        _: &Snapshot,
        edit: &Edit,
        _: Instant,
        begin: &mut dyn FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        replace(
            paths,
            edit.semantic.as_str().ok_or(CONFIG)?.as_bytes(),
            || begin(self),
            replace_native,
        )
    }

    async fn cleanup(&mut self, deadline: Instant) -> bool {
        tokio::time::timeout_at(deadline, process::settle_orphans())
            .await
            .is_ok()
    }
}

fn replace(
    paths: &Paths,
    bytes: &[u8],
    begin: impl FnOnce() -> Result<()>,
    commit: impl FnOnce(&Paths, &File, &Path) -> io::Result<()>,
) -> Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        ".agent-subprocess-trust-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let path = paths.profile.join(&name);
    let parent = open(&paths.profile).map_err(|_| CONFIG)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let original = open(&paths.store).map_err(|_| CONFIG)?;
        let metadata = original.metadata().map_err(|_| CONFIG)?;
        let namespace = crate::claims::Namespace::new().map_err(|_| UNQUALIFIED)?;
        if metadata.uid() != namespace.0 || metadata.mode() & 0o7777 != 0o600 {
            return Err(UNQUALIFIED);
        }
        #[cfg(target_os = "macos")]
        crate::claims::check_schema_acl(&original).map_err(|_| UNQUALIFIED)?;
    }
    let mut file = open_temp(&parent, &path).map_err(|_| VERIFY)?;
    let temp_id = identity(&file).map_err(|_| VERIFY)?;
    let result = (|| {
        file.write_all(bytes).map_err(|_| VERIFY)?;
        file.sync_all().map_err(|_| VERIFY)?;
        drop(file);
        begin()?;
        commit(paths, &parent, &path).map_err(|_| VERIFY)
    })();
    if result.is_err()
        && open(&path)
            .and_then(|file| identity(&file))
            .is_ok_and(|id| id == temp_id)
    {
        let _ = fs::remove_file(path);
    }
    result
}

#[cfg(unix)]
fn open_temp(parent: &File, path: &Path) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let name = relative_name(path)?;
    // SAFETY: the parent handle and name are live, and a successful descriptor is ours.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn relative_name(path: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::ffi::CString::new(
        path.file_name().unwrap().as_bytes(),
    )?)
}

#[cfg(windows)]
fn open_temp(_: &File, path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(unix)]
fn replace_native(paths: &Paths, parent: &File, temp: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let from = relative_name(temp)?;
    let to = relative_name(&paths.store)?;
    let fd = parent.as_raw_fd();
    // SAFETY: the parent directory and both names are live through renameat.
    if unsafe { libc::renameat(fd, from.as_ptr(), fd, to.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    parent.sync_all()
}

#[cfg(windows)]
fn replace_native(paths: &Paths, _: &File, temp: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
    let target = platform::wide_path(&paths.store);
    let temp = platform::wide_path(temp);
    // SAFETY: both UTF-16 paths are terminated and live. No backup is requested.
    if unsafe {
        ReplaceFileW(
            target.as_ptr(),
            temp.as_ptr(),
            std::ptr::null(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn failed_atomic_replace_preserves_original_and_cleans_owned_temp() {
    let dir = TemporaryDirectory::for_test();
    let profile = dir.path().join("profile");
    let workspace = dir.path().join("workspace");
    fs::create_dir(&profile).unwrap();
    fs::create_dir(&workspace).unwrap();
    let paths = Paths::new(&workspace, dir.path(), profile.clone(), ".claude.json").unwrap();
    fs::write(&paths.store, b"{}").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&paths.store, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let failure = replace(
        &paths,
        b"{\"fixture\":true}",
        || Ok(()),
        |paths, _, staged| {
            assert_eq!(fs::read(&paths.store).unwrap(), b"{}");
            assert_eq!(fs::read(staged).unwrap(), b"{\"fixture\":true}");
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        },
    )
    .unwrap_err();
    assert_eq!(failure.1, VERIFY.1);
    assert_eq!(fs::read(&paths.store).unwrap(), b"{}");
    assert_eq!(fs::read_dir(&profile).unwrap().count(), 1);
}
