//! Path forms that only a unit test can state on one OS. Whole turns are covered in
//! `session/one_turn/tests/codex/files.rs`.
use super::*;
use crate::{
    system::platform::TemporaryDirectory,
    providers::{Provider, codex_app_server::approvals::Kind},
    session::approval::{self, filesystem::PathEvidence},
    screening::user_cli::filesystem::work,
};
use serde_json::json;
use std::{fs, path::PathBuf};
use tokio::time::{Duration, Instant};

struct Fixture {
    _temp: TemporaryDirectory,
    root: PathBuf,
    scope: FileScope,
}

impl Fixture {
    /// The workspace, with `settings.json` as a screened source.
    fn new() -> Self {
        let temp = TemporaryDirectory::for_test();
        let root = crate::system::platform::resolve(temp.path()).unwrap();
        fs::write(root.join("settings.json"), "{}").unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut screen = Screen::new(Provider::Codex, Default::default(), deadline);
        screen.read(&root.join("settings.json")).unwrap();
        let scope = FileScope::retain(&root, Arc::new(screen)).unwrap();
        Self { _temp: temp, root, scope }
    }

    /// Whether the published card offers a grant for one change of this path.
    fn offers(&self, kind: &str, path: &str) -> bool {
        let patch = json!([{"path":path,"kind":kind,"diff":"new\n"}]);
        let params = json!({"threadId":"t","turnId":"u","itemId":"i","startedAtMs":1,
            "reason":null,"grantRoot":null});
        let key = approval::Key {
            instance: 1,
            generation: 1,
            turn: 1,
            request: "r".into(),
            item: Some("i".into()),
            owner: None,
            ticket: None,
        };
        let preview = Kind::File.preview(&params, Some(&patch), true);
        let mut evidence = approval::Evidence::decode("codex", &key, params.clone(), &preview);
        if let Some(proof) = self.scope.qualify(&params, &patch, 1, 1) {
            evidence = evidence.with_qualification(proof);
        }
        let mut request = approval::Request {
            evidence: Some(evidence),
            key,
            preview,
            credit: None,
        };
        request.restrict_policy("auto_approve");
        let decisions = request.preview["decisions"].as_array().unwrap();
        assert!(decisions.contains(&json!("decline")));
        decisions.contains(&json!("accept"))
    }

    fn native(&self, name: &str) -> String {
        self.root.join(name).to_str().unwrap().to_owned()
    }
}

#[test]
fn one_file_below_a_retained_workspace_is_granted_by_kind() {
    let f = Fixture::new();
    fs::write(f.root.join("file"), "old").unwrap();
    for (kind, name, granted) in [
        ("update", "file", true),
        ("add", "file", false),
        ("add", "new", true),
        ("add", "deep/er/new", true),
        ("update", "new", false),
        ("delete", "file", false),
        ("move", "file", false),
        ("update", "settings.json", false),
    ] {
        assert_eq!(f.offers(kind, &f.native(name)), granted, "{kind} {name}");
    }
    // Another name of the screened file has its identity.
    fs::hard_link(f.root.join("settings.json"), f.root.join("alias")).unwrap();
    assert!(!f.offers("update", &f.native("alias")));
}

/// The card already refuses most of these. The proof must not depend on that.
#[test]
fn a_request_for_more_than_the_patch_has_no_proof() {
    let f = Fixture::new();
    let patch = json!([{"path":f.native("new"),"kind":"add","diff":"new\n"}]);
    let request = json!({"threadId":"t","turnId":"u","itemId":"i","startedAtMs":1,
        "reason":null,"grantRoot":null});
    assert!(f.scope.qualify(&request, &patch, 1, 1).is_some());
    for (field, value) in [
        ("reason", json!("retry without sandbox")),
        ("grantRoot", json!(f.root)),
        ("environmentId", json!("remote")),
        ("unknown", json!(null)),
    ] {
        let mut wider = request.clone();
        wider[field] = value;
        assert!(f.scope.qualify(&wider, &patch, 1, 1).is_none(), "{field}");
    }
}

/// Each evaluation stands between the provider and its answer, up to six times per card.
/// Counted, because file system calls cost far more on Windows than here.
#[test]
fn more_changes_repeat_no_work_on_sources_and_folders() {
    const SOURCES: usize = 3;
    // Windows also looks at the last component of each path.
    let prefix = usize::from(cfg!(windows));
    for (kind, observed) in [("add", 0), ("update", 1)] {
        let mut f = Fixture::new();
        let screen = Arc::get_mut(&mut f.scope.screen).unwrap();
        for absent in ["absent.json", "other/absent.json"] {
            screen.read(&f.root.join(absent)).unwrap();
        }
        fs::create_dir(f.root.join("folder")).unwrap();
        let request = json!({"threadId":"t","turnId":"u","itemId":"i","startedAtMs":1,
            "reason":null,"grantRoot":null});
        let mut proof = None;
        let mut evaluate = |count: usize| {
            let changes: Vec<_> = (0..count)
                .map(|n| {
                    let path = f.root.join("folder").join(format!("file-{n}"));
                    if kind == "update" {
                        fs::write(&path, "old").unwrap();
                    }
                    json!({"path":path,"kind":kind,"diff":"new\n"})
                })
                .collect();
            work::take();
            let paths = f.scope.qualify(&request, &json!(changes), 1, 1).unwrap().paths;
            let qualified = work::take();
            PathEvidence::revalidate_all(&paths).unwrap();
            let evaluated = work::take();
            proof = Some(paths);
            assert_eq!(qualified[0], count + SOURCES, "{kind} {count}");
            assert_eq!(evaluated, qualified, "{kind} {count}");
            qualified
        };
        let (few, many) = (evaluate(2), evaluate(66));
        assert_eq!(many[1] - few[1], 64 * observed, "{kind}");
        assert_eq!(many[2] - few[2], 64 * prefix, "{kind}");
        // The next evaluation looks at the shared folder again.
        fs::rename(f.root.join("folder"), f.root.join("moved")).unwrap();
        fs::create_dir(f.root.join("folder")).unwrap();
        assert!(PathEvidence::revalidate_all(&proof.unwrap()).is_err());
    }
}

#[test]
fn a_removed_workspace_has_no_scope() {
    let f = Fixture::new();
    fs::remove_dir_all(&f.root).unwrap();
    // The screened source is gone too, so ask the path rule on its own first.
    let target = f.scope.workspace.file_target(
        &f.native("new"),
        FileUse::Create,
        &f.scope.screen,
        &mut Pass::default(),
    );
    assert!(target.is_none());
    assert!(!f.offers("add", &f.native("new")));
}

#[cfg(windows)]
#[test]
fn windows_path_forms_are_refused() {
    let f = Fixture::new();
    fs::write(f.root.join("long file name.txt"), "old").unwrap();
    let plain = f.native("new.txt");
    assert!(f.offers("add", &plain));
    assert!(f.offers("update", &f.native("long file name.txt")));
    let (drive, below) = plain.split_once(':').unwrap();
    for path in [
        format!("{drive}:new.txt"),
        below.to_owned(),
        format!(r"\\localhost\{drive}${below}"),
        format!(r"\\?\{plain}"),
        format!(r"\\.\{plain}"),
        format!("{plain}:stream"),
        format!("{plain}."),
        format!("{plain} "),
        f.native("NUL"),
        f.native("COM1.txt"),
        f.native(r"folder.\new.txt"),
        f.native(r"folder\..\new.txt"),
    ] {
        assert!(!f.offers("add", &path), "{path}");
    }
    // Absent on a volume without short names, which refuses an update as well.
    for name in ["LONGFI~1.TXT", "LONG FILE NAME.TXT"] {
        assert!(!f.offers("update", &f.native(name)), "{name}");
    }
}
