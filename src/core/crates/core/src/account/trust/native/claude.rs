use super::*;
use serde::de::{Error, MapAccess, Visitor};
use serde_json::value::RawValue;
use std::collections::BTreeMap;
#[cfg(unix)]
mod replace;
#[cfg(windows)]
#[path = "claude/replace_windows.rs"]
pub(in crate::account::trust) mod replace;

mod policy;
pub(crate) use policy::{
    Budget, LocalSources, harmless_setting, local_sources, managed_documents,
    managed_fixture, managed_sources, registry_documents,
    read_document,
};
#[cfg(test)]
pub(crate) use policy::registry_text;

const FIELD: &str = "hasTrustDialogAccepted";
type Object<'a> = BTreeMap<String, &'a RawValue>;

struct UniqueObject<'a>(Object<'a>);

impl<'de> Deserialize<'de> for UniqueObject<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = UniqueObject<'de>;
            fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
                out.write_str("a JSON object with unique keys")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<UniqueObject<'de>, M::Error> {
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

fn object(value: &RawValue) -> Result<Object<'_>> {
    members(value.get())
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

// Paths has already qualified a canonical native spelling.
#[cfg(windows)]
fn project_key(native: &str) -> Result<String> {
    use windows_sys::Win32::Globalization::{IsNormalizedString, NormalizationC};

    // Claude composes Unicode before converting the separators. Rewriting
    // an existing directory's Unicode spelling can identify another path.
    let wide: Vec<u16> = native.encode_utf16().chain([0]).collect();
    // SAFETY: the UTF-16 input is live and NUL-terminated.
    if unsafe { IsNormalizedString(NormalizationC, wide.as_ptr(), -1) } == 0 {
        return Err(Problem::new(
            UNSAFE.0,
            UNSAFE.1,
            Cow::Borrowed("Use a Windows Claude workspace path whose Unicode spelling is in NFC."),
            None,
        ));
    }
    Ok(native.replace('\\', "/"))
}

struct Document<'a> {
    source: &'a str,
    root: &'a str,
    projects: Option<&'a RawValue>,
    exact: Object<'a>,
    key: String,
    legacy: Option<&'a str>,
}

impl<'a> Document<'a> {
    fn parse(source: &'a str, workspace: &'a Path) -> Result<Self> {
        if source.len() > crate::screening::user_cli::screen::MAX_FILE {
            return Err(SIZE);
        }
        let doc: &RawValue = serde_json::from_str(source).map_err(|_| CONFIG)?;
        validate(doc, 0, &mut 16_384)?;
        let root = object(doc)?;
        let projects = root.get("projects").copied();
        let names = projects.map(object).transpose()?.unwrap_or_default();
        let native = workspace.to_str().ok_or(UNSAFE)?;
        #[cfg(windows)]
        let key = project_key(native)?;
        #[cfg(unix)]
        let key = native.to_owned();
        let legacy = (key != native).then_some(native);
        reject_project_aliases(names.keys().map(String::as_str), workspace, |candidate| {
            candidate == key || legacy == Some(candidate)
        })?;
        for project in names.values() {
            stored(&object(project)?)?;
        }
        let exact = names
            .get(&key)
            .map(|v| object(v))
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            source,
            root: doc.get(),
            projects,
            exact,
            key,
            legacy,
        })
    }

    fn edit(&self, action: Action) -> Result<String> {
        let layout = Layout::from_root(self.root);
        let projects = self.projects.map_or("{}", RawValue::get);
        let amended = match (action, stored(&self.exact)?) {
            (Action::Grant, "denied") => return Err(DENIED),
            (Action::Grant, "absent") => {
                let names = members(projects)?;
                let target = names.get(&self.key).map_or("{}", |v| v.get());
                let target = edit_member(target, FIELD, Some("true"), 2, layout)?;
                edit_member(projects, &self.key, Some(&target), 1, layout)?
            }
            (Action::Revoke, _) => {
                let mut amended = projects.to_owned();
                for key in [Some(self.key.as_str()), self.legacy].into_iter().flatten() {
                    let names = members(&amended)?;
                    if let Some(target) = names.get(key)
                        && stored(&object(target)?)? == "trusted"
                    {
                        let target = edit_member(target.get(), FIELD, None, 2, layout)?;
                        amended = edit_member(&amended, key, Some(&target), 1, layout)?;
                    }
                }
                amended
            }
            _ => return Ok(self.source.to_owned()),
        };
        if amended == projects {
            return Ok(self.source.to_owned());
        }
        let root = edit_member(self.root, "projects", Some(&amended), 0, layout)?;
        let mut edited = self.source.to_owned();
        edited.replace_range(span(self.source, self.root), &root);
        Ok(edited)
    }
}

fn members(source: &str) -> Result<Object<'_>> {
    serde_json::from_str::<UniqueObject>(source)
        .map(|doc| doc.0)
        .map_err(|_| CONFIG)
}

fn span(source: &str, value: &str) -> std::ops::Range<usize> {
    // RawValue borrows its complete value from the input string.
    let start = value.as_ptr().addr() - source.as_ptr().addr();
    start..start + value.len()
}

#[derive(Clone, Copy)]
struct Layout<'a> {
    newline: &'static str,
    indent: &'a str,
}

impl<'a> Layout<'a> {
    fn from_root(root: &'a str) -> Self {
        let leading = &root[1..root.find('"').unwrap_or(root.len() - 1)];
        if let Some((before, indent)) = leading.rsplit_once('\n') {
            let newline = if before.ends_with('\r') { "\r\n" } else { "\n" };
            Self { newline, indent }
        } else if root == "{}" {
            Self {
                newline: "\n",
                indent: "  ",
            }
        } else {
            Self {
                newline: "",
                indent: "",
            }
        }
    }

    fn line(self, depth: usize) -> String {
        format!("{}{}", self.newline, self.indent.repeat(depth))
    }
}

/// Change one member without reserializing the remaining values or keys.
fn edit_member(
    source: &str,
    key: &str,
    value: Option<&str>,
    depth: usize,
    layout: Layout<'_>,
) -> Result<String> {
    let entries = members(source)?;
    let mut edited = source.to_owned();
    let ranges = || entries.values().map(|value| span(source, value.get()));
    let previous_end = |start| {
        ranges()
            .filter(|range| range.end < start)
            .map(|range| range.end)
            .max()
    };
    let after_comma = |from: usize| source[from..].find(',').map(|i| from + i + 1).ok_or(CONFIG);
    if let Some(current) = entries.get(key) {
        let current = span(source, current.get());
        if let Some(value) = value {
            edited.replace_range(current, value);
        } else {
            let previous = previous_end(current.start);
            let next = ranges().any(|range| range.start > current.end);
            let removal = match (previous, next) {
                (Some(previous), true) => after_comma(previous)?..after_comma(current.end)?,
                (None, true) => 1..after_comma(current.end)?,
                (Some(previous), false) => previous..current.end,
                (None, false) => {
                    let leading = &source[1..source.find('"').ok_or(CONFIG)?];
                    let trailing = &source[current.end..source.len() - 1];
                    if leading == trailing {
                        1..current.end
                    } else {
                        1..source.len() - 1
                    }
                }
            };
            edited.replace_range(removal, "");
        }
    } else if let Some(value) = value {
        let key = serde_json::to_string(key).map_err(|_| CONFIG)?;
        if let Some(last) = ranges().max_by_key(|range| range.end) {
            let leading_start = match previous_end(last.start) {
                Some(previous) => after_comma(previous)?,
                None => 1,
            };
            let existing = &source[leading_start..last.start];
            let (leading, name) = existing.split_once('"').ok_or(CONFIG)?;
            let (_, colon) = name.rsplit_once('"').ok_or(CONFIG)?;
            edited.insert_str(last.end, &format!(",{leading}{key}{colon}{value}"));
        } else {
            let padding = &source[1..source.len() - 1];
            let colon = if layout.newline.is_empty() { ":" } else { ": " };
            let member = if padding.is_empty() && layout.indent.is_empty() {
                format!("{key}{colon}{value}")
            } else if padding.is_empty() {
                format!(
                    "{}{key}{colon}{value}{}",
                    layout.line(depth + 1),
                    layout.line(depth)
                )
            } else {
                // Symmetric padding lets a subsequent revoke restore the empty object.
                format!("{padding}{key}{colon}{value}{padding}")
            };
            edited.replace_range(1..source.len() - 1, &member);
        }
    }
    Ok(edited)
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
    preferences: policy::Converted,
    #[cfg(windows)]
    replacement: Option<replace::Replacement>,
}

impl<'a> Claude<'a> {
    pub(super) fn new(launch: Launch, fixture: Option<PathBuf>, stop: &'a Stop) -> Self {
        Self {
            launch,
            fixture,
            stop,
            preferences: Default::default(),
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
            managed: policy::attest(paths, self.fixture.as_deref(), &self.preferences)?,
            installation: self.launch.installation()?,
        })
    }

    async fn read(&mut self, paths: &Paths, bytes: &[u8], deadline: Instant) -> Result<Snapshot> {
        let source = std::str::from_utf8(bytes).map_err(|_| CONFIG)?;
        let doc = Document::parse(source, &paths.workspace)?;
        let state = state(stored(&doc.exact)?);
        if self.launch.banner.is_empty() {
            check_claude_probe_ancestors(paths, self.launch.neutral.path())?;
        }
        version(&mut self.launch, Provider::Claude, self.stop, deadline).await?;
        #[cfg(target_os = "macos")]
        {
            let fixture = self.fixture.as_deref();
            self.preferences = policy::convert_preferences(fixture, deadline).await?;
        }
        Ok(Snapshot {
            revision: sha256::hex(bytes.to_vec()),
            inputs: self.inputs(paths)?,
            semantic: json!(source),
            outside_scope: Value::Null,
            outside_scope_after_revoke: None,
            state,
        })
    }

    fn edit(&self, paths: &Paths, before: &Snapshot, _: &[u8], action: Action) -> Result<Edit> {
        let source = before.semantic.as_str().ok_or(CONFIG)?;
        let encoded = Document::parse(source, &paths.workspace)?.edit(action)?;
        let state = state(stored(&Document::parse(&encoded, &paths.workspace)?.exact)?);
        Ok(Edit {
            alternate_semantic: None,
            state,
            semantic: json!(encoded),
            future_linked_checkouts: (action == Action::Grant
                && paths.workspace.join(".git").is_dir())
            .then_some("may_inherit"),
        })
    }

    fn qualify_preview(&self, _paths: &Paths) -> Result<Option<&'static str>> {
        #[cfg(windows)]
        {
            replace::qualify(_paths)?;
            return Ok(Some(
                "Apply writes and flushes a temporary file beside the store, then renames it into place. Windows checks permission to create and rename that file during apply.",
            ));
        }
        #[cfg(unix)]
        Ok(None)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_cancel_after_dispatch_leaves_the_readback_its_managed_preferences() {
        use std::fs;

        process::start_test_spawner();
        let root = crate::system::platform::TemporaryDirectory::new().unwrap();
        let base = crate::system::platform::resolve(root.path()).unwrap();
        let (workspace, profile) = (base.join("workspace"), base.join("profile"));
        for directory in [&workspace, &profile, &base.join("managed-preferences")] {
            fs::create_dir(directory).unwrap();
        }
        fs::write(profile.join(".claude.json"), "{}").unwrap();
        fs::write(
            base.join("managed-preferences/com.anthropic.claudecode.plist"),
            r#"<plist version="1.0"><dict><key>showTurnDuration</key><true/></dict></plist>"#,
        )
        .unwrap();
        let launch = Launch {
            // Any ordinary file stands for the installed CLI, which is not run.
            argv: vec![base.join("managed-preferences/com.anthropic.claudecode.plist").into()],
            env: Vec::new(),
            neutral: crate::system::platform::TemporaryDirectory::new().unwrap(),
            banner: b"probed".to_vec(),
            local_only: crate::system::policy::LocalOnly::Off,
        };
        let paths = Paths::new(&workspace, &base, profile.clone(), ".claude.json").unwrap();
        let (cancel, stop) = process::stop_channel();
        let mut adapter = Claude::new(launch, Some(base.clone()), &stop);
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        let bytes = fs::read(&paths.store).unwrap();
        let before = adapter.read(&paths, &bytes, deadline).await.ok().unwrap();
        let edit = adapter.edit(&paths, &before, &bytes, Action::Grant).ok().unwrap();
        adapter
            .commit(&paths, &before, &edit, deadline, &mut |_, check| {
                cancel.request(process::StopReason::Cancel);
                check()
            })
            .await
            .ok()
            .unwrap();
        let bytes = fs::read(&paths.store).unwrap();
        let after = adapter.read(&paths, &bytes, deadline).await.ok().unwrap();
        assert!(after.state == edit.state);
    }

    #[cfg(windows)]
    #[test]
    fn neutral_containment_matches_plain_and_extended_windows_paths() {
        let workspace = Path::new(r"C:\workspace");
        assert!(super::super::contains(
            workspace,
            Path::new(r"\\?\C:\workspace\temp"),
        ));
        assert!(!super::super::contains(
            workspace,
            Path::new(r"\\?\C:\workspace-other\temp"),
        ));
    }

    #[cfg(windows)]
    #[test]
    fn windows_project_keys_use_forward_slashes_and_refuse_decomposed_unicode() {
        assert_eq!(project_key(r"C:\Users\Name").unwrap(), "C:/Users/Name");
        assert_eq!(project_key("C:\\Café").unwrap(), "C:/Café");
        assert_eq!(project_key("C:\\Cafe\u{301}").unwrap_err().1, UNSAFE.1);
    }

    #[test]
    fn removing_any_member_keeps_other_members_verbatim() {
        let input = r#"{"first": true, "second": {"x": "]"}, "last": 1.2300}"#;
        for (remove, expected) in [
            ("first", r#"{ "second": {"x": "]"}, "last": 1.2300}"#),
            ("second", r#"{"first": true, "last": 1.2300}"#),
            ("last", r#"{"first": true, "second": {"x": "]"}}"#),
            ("missing", input),
        ] {
            assert_eq!(
                edit_member(input, remove, None, 2, Layout::from_root(input)).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn removing_first_or_middle_members_keeps_following_crlf_indentation() {
        let input = "{\r\n\t\"a\": 0 ,\r\n \t  \"b\": 1 ,\r\n    \"c\": 2\r\n}";
        let layout = Layout::from_root(input);
        assert_eq!(
            edit_member(input, "a", None, 0, layout).unwrap(),
            "{\r\n \t  \"b\": 1 ,\r\n    \"c\": 2\r\n}"
        );
        assert_eq!(
            edit_member(input, "b", None, 0, layout).unwrap(),
            "{\r\n\t\"a\": 0 ,\r\n    \"c\": 2\r\n}"
        );
        let empty = "{ \t }";
        let granted = edit_member(empty, FIELD, Some("true"), 0, layout).unwrap();
        assert_eq!(
            edit_member(&granted, FIELD, None, 0, layout).unwrap(),
            empty
        );
        let layout = Layout::from_root("{\n\"projects\": {}\n}");
        let granted = edit_member("{}", FIELD, Some("true"), 2, layout).unwrap();
        assert_eq!(edit_member(&granted, FIELD, None, 2, layout).unwrap(), "{}");
    }
}
