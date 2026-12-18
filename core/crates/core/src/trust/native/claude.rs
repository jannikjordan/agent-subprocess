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
// Alternate JSON spellings let revoke restore an existing empty project and
// distinguish an added projects object without adding provider-visible fields.
const EXISTING_EMPTY_FIELD: &str = r#""\u0068asTrustDialogAccepted""#;
const ADDED_PROJECTS_FIELD: &str = r#""has\u0054rustDialogAccepted""#;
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
        return Err(Problem(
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
        if source.len() > crate::user_cli::screen::MAX_FILE {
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
        let mut added_projects = false;
        let amended = match (action, stored(&self.exact)?) {
            (Action::Grant, "denied") => return Err(DENIED),
            (Action::Grant, "absent") => {
                let names = members(projects)?;
                let existing = names.get(&self.key);
                let target = existing.map_or("{}", |v| v.get());
                let spelling = if self.projects.is_none() {
                    Some(ADDED_PROJECTS_FIELD)
                } else if existing.is_some() && self.exact.is_empty() {
                    Some(EXISTING_EMPTY_FIELD)
                } else {
                    None
                };
                let target =
                    edit_member_spelled(target, FIELD, Some("true"), 2, layout, spelling)?;
                edit_member(projects, &self.key, Some(&target), 1, layout)?
            }
            (Action::Revoke, _) => {
                let mut amended = projects.to_owned();
                for key in [Some(self.key.as_str()), self.legacy].into_iter().flatten() {
                    let names = members(&amended)?;
                    if let Some(target) = names.get(key) {
                        let fields = object(target)?;
                        if let Some(trust) = fields.get(FIELD).filter(|v| v.get() == "true") {
                            added_projects |=
                                member_spelling(target.get(), trust, ADDED_PROJECTS_FIELD);
                            let keep = fields.len() > 1
                                || member_spelling(target.get(), trust, EXISTING_EMPTY_FIELD);
                            let target = keep
                                .then(|| edit_member(target.get(), FIELD, None, 2, layout))
                                .transpose()?;
                            amended = edit_member(&amended, key, target.as_deref(), 1, layout)?;
                        }
                    }
                }
                amended
            }
            _ => return Ok(self.source.to_owned()),
        };
        if amended == projects {
            return Ok(self.source.to_owned());
        }
        let prune_projects = added_projects && members(&amended)?.is_empty();
        let root = edit_member(
            self.root,
            "projects",
            (!prune_projects).then_some(amended.as_str()),
            0,
            layout,
        )?;
        let mut edited = self.source.to_owned();
        edited.replace_range(span(self.source, self.root), &root);
        Ok(edited)
    }
}

fn member_spelling(source: &str, value: &RawValue, spelling: &str) -> bool {
    source[..span(source, value.get()).start]
        .trim_end()
        .strip_suffix(':')
        .is_some_and(|prefix| prefix.trim_end().ends_with(spelling))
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
    edit_member_spelled(source, key, value, depth, layout, None)
}

fn edit_member_spelled(
    source: &str,
    key: &str,
    value: Option<&str>,
    depth: usize,
    layout: Layout<'_>,
    spelling: Option<&str>,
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
        let key = match spelling {
            Some(spelling) => Cow::Borrowed(spelling),
            None => Cow::Owned(serde_json::to_string(key).map_err(|_| CONFIG)?),
        };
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
        let source = std::str::from_utf8(bytes).map_err(|_| CONFIG)?;
        let doc = Document::parse(source, &paths.workspace)?;
        let state = state(stored(&doc.exact)?);
        version(&mut self.launch, Provider::Claude, self.stop, deadline).await?;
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

    fn qualify_preview(&self, paths: &Paths) -> Result<()> {
        replace::qualify(paths)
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
    }
}
