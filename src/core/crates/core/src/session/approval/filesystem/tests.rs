use super::*;
use crate::{system::platform::TemporaryDirectory, providers::Provider};
use tokio::time::{Duration, Instant};

fn fixture() -> (TemporaryDirectory, Workspace, PathBuf) {
    let tmp = TemporaryDirectory::for_test();
    // TemporaryDirectory retains the ordinary native spelling. Windows canonicalization
    // is reserved for resolved-path expectations because it adds a verbatim prefix.
    let root = tmp.path().to_path_buf();
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    (tmp, Workspace::retain(&workspace).unwrap(), workspace)
}

#[test]
fn ordinary_file_missing_suffix_and_component_boundary() {
    let (_tmp, ws, root) = fixture();
    let path = root.join("file");
    fs::write(&path, "data").unwrap();
    let file = ws.resolve(&path).unwrap();
    assert!(file.exists());
    assert_eq!(file.resolved(), fs::canonicalize(&path).unwrap());
    assert_eq!(file.link_count(), Some(1));
    assert!(file.identity().is_some());
    file.revalidate().unwrap();
    let new = ws.resolve(&root.join("missing/child")).unwrap();
    assert!(!new.exists());
    assert_eq!(new.link_count(), None);
    assert_eq!(new.identity(), None);
    assert_eq!(new.nearest_existing(), fs::canonicalize(&root).unwrap());
    new.revalidate().unwrap();
    let sibling = root.with_file_name("workspace-other");
    fs::create_dir(&sibling).unwrap();
    fs::write(sibling.join("file"), "data").unwrap();
    assert_eq!(
        ws.resolve(&sibling.join("file")),
        Err(Unsupported::OutsideWorkspace)
    );
    assert_eq!(ws.resolve(&root), Err(Unsupported::NonRegular));
    assert_eq!(
        ws.resolve(Path::new("relative")),
        Err(Unsupported::PathForm)
    );
    assert_eq!(
        ws.resolve(&root.join("../elsewhere")),
        Err(Unsupported::PathForm)
    );
}

#[test]
fn hardlinks_share_identity_and_screened_sources_are_protected() {
    let (_tmp, ws, root) = fixture();
    let source = root.join("settings.json");
    fs::write(&source, "{}").unwrap();
    let mut screen = Screen::new(
        Provider::Claude,
        Default::default(),
        Instant::now() + Duration::from_secs(30),
    );
    screen.read(&source).unwrap();
    let absent = root.join("absent.json");
    screen.read(&absent).unwrap();
    let sources = screen.sources();
    let link = root.join("alias");
    fs::hard_link(&source, &link).unwrap();
    let original = ws.resolve(&source).unwrap();
    let alias = ws.resolve(&link).unwrap();
    assert_eq!(original.identity(), alias.identity());
    assert_eq!(alias.link_count(), Some(2));
    assert!(alias.protected_by(&sources));
    assert_eq!(
        alias.clone().excluding_screened(&Arc::new(screen.clone()), &mut Pass::default()),
        Err(Unsupported::ProtectedSource)
    );
    assert!(original.protected_by(&sources));
    assert!(ws.resolve(&absent).unwrap().protected_by(&sources));
    fs::write(root.join("ordinary"), "data").unwrap();
    assert!(
        !ws.resolve(&root.join("ordinary"))
            .unwrap()
            .protected_by(&sources)
    );
}

#[test]
fn replacement_content_link_count_and_parent_creation_invalidate() {
    for mutation in ["target", "content", "links", "parent", "creation"] {
        let (_tmp, ws, root) = fixture();
        let parent = root.join("parent");
        fs::create_dir(&parent).unwrap();
        let path = parent.join("file");
        if mutation != "creation" {
            fs::write(&path, "old").unwrap();
        }
        let before = ws.resolve(&path).unwrap();
        match mutation {
            "target" => {
                fs::rename(&path, parent.join("saved")).unwrap();
                fs::write(&path, "new").unwrap();
            }
            "content" => fs::write(&path, "longer").unwrap(),
            "links" => fs::hard_link(&path, root.join("alias")).unwrap(),
            "parent" => {
                fs::rename(&parent, root.join("saved")).unwrap();
                fs::create_dir(&parent).unwrap();
                fs::write(&path, "old").unwrap();
            }
            "creation" => fs::write(&path, "created").unwrap(),
            _ => unreachable!(),
        }
        assert!(before.revalidate().is_err(), "{mutation}");
    }
}

#[test]
fn unrelated_directory_membership_is_stable_but_ancestor_replacement_is_not() {
    let (_tmp, ws, root) = fixture();
    let parent = root.join("parent");
    fs::create_dir(&parent).unwrap();
    let path = parent.join("file");
    fs::write(&path, "data").unwrap();
    let before = ws.resolve(&path).unwrap();
    fs::create_dir(root.join("unrelated")).unwrap();
    before.revalidate().unwrap();
    let saved = root.join("saved");
    fs::rename(&parent, &saved).unwrap();
    fs::create_dir(&parent).unwrap();
    fs::hard_link(saved.join("file"), &path).unwrap();
    fs::remove_file(saved.join("file")).unwrap();
    assert_eq!(before.identity(), ws.resolve(&path).unwrap().identity());
    assert_eq!(before.link_count(), ws.resolve(&path).unwrap().link_count());
    assert!(before.revalidate().is_err());
}

#[test]
fn retained_screen_revalidates_source_content_for_an_ordinary_target() {
    let (_tmp, ws, root) = fixture();
    let source = root.join("settings.json");
    fs::write(&source, "{}").unwrap();
    let mut screen = Screen::new(
        Provider::Claude,
        Default::default(),
        Instant::now() + Duration::from_secs(30),
    );
    screen.read(&source).unwrap();
    let path = root.join("file");
    fs::write(&path, "data").unwrap();
    let before = ws
        .resolve(&path)
        .unwrap()
        .excluding_screened(&Arc::new(screen), &mut Pass::default())
        .unwrap();
    let before = [before.clone(), before];
    PathEvidence::revalidate_all(&before).unwrap();
    fs::write(&source, "changed").unwrap();
    assert_eq!(
        PathEvidence::revalidate_all(&before),
        Err(Unsupported::Changed)
    );
}

#[cfg(unix)]
#[test]
fn symlinks_follow_only_inside_regular_targets_and_recheck_retargeting() {
    use std::os::unix::fs::symlink;
    let (_tmp, ws, root) = fixture();
    let path = root.join("file");
    fs::write(&path, "data").unwrap();
    let link = root.join("link");
    symlink(&path, &link).unwrap();
    let before = ws.resolve(&link).unwrap();
    assert_eq!(before.resolved(), path);
    before.revalidate().unwrap();
    let outside = root.with_file_name("outside");
    fs::write(&outside, "data").unwrap();
    fs::remove_file(&link).unwrap();
    symlink(&outside, &link).unwrap();
    assert!(before.revalidate().is_err());
    assert_eq!(ws.resolve(&link), Err(Unsupported::OutsideWorkspace));
    let directory_link = root.join("dir-link");
    symlink(&root, &directory_link).unwrap();
    assert_eq!(
        ws.resolve(&directory_link.join("new")).unwrap().resolved(),
        root.join("new")
    );
    let dangling = root.join("dangling");
    symlink(root.join("absent"), &dangling).unwrap();
    assert!(ws.resolve(&dangling).is_err());
}

#[cfg(unix)]
#[test]
fn fifo_socket_and_device_are_refused_without_opening() {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, net::UnixListener},
    };
    let (_tmp, ws, root) = fixture();
    let fifo = root.join("fifo");
    let cpath = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: NUL-terminated test path is valid for this call.
    assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
    assert_eq!(ws.resolve(&fifo), Err(Unsupported::NonRegular));
    let socket = PathBuf::from(format!("/tmp/aas2-socket-{}", std::process::id()));
    let socket_workspace = Workspace::retain(socket.parent().unwrap()).unwrap();
    let _listener = UnixListener::bind(&socket).unwrap();
    assert_eq!(
        socket_workspace.resolve(&socket),
        Err(Unsupported::NonRegular)
    );
    fs::remove_file(&socket).unwrap();
    assert_eq!(
        Workspace::retain(Path::new("/dev"))
            .unwrap()
            .resolve(Path::new("/dev/null")),
        Err(Unsupported::NonRegular)
    );
}

#[cfg(windows)]
#[test]
fn windows_unqualified_spellings_are_refused_before_access() {
    for path in [
        r"C:relative",
        r"\rooted",
        r"\\server\share\file",
        r"\\?\C:\file",
        r"\\.\NUL",
        r"C:\file:stream",
        r"C:\NUL.txt",
        r"C:\COM1",
        "C:\\file.",
        "C:\\file ",
        r"C:\LPT¹.txt",
        r"C:\..\file",
    ] {
        assert_eq!(
            validate_native_path(Path::new(path)),
            Err(Unsupported::PathForm),
            "{path}"
        );
    }
    for path in [r"C:\ordinary\file", "C:/ordinary/file", r"c:\ORDINARY\file"] {
        assert!(validate_native_path(Path::new(path)).is_ok(), "{path}");
    }
}

#[cfg(windows)]
#[test]
fn windows_extended_length_native_inputs_remain_refused() {
    use std::path::Prefix;
    let (_tmp, ws, root) = fixture();
    let native = root.join("file");
    fs::write(&native, "data").unwrap();
    assert!(
        matches!(native.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
    );
    let ordinary = ws.resolve(&native).unwrap();
    let extended = fs::canonicalize(&native).unwrap();
    assert!(
        matches!(extended.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::VerbatimDisk(_)))
    );
    assert_eq!(ordinary.resolved(), extended);
    assert_eq!(ws.resolve(&extended), Err(Unsupported::PathForm));
}

#[cfg(windows)]
#[test]
fn windows_file_ids_link_counts_and_other_drive_boundary() {
    let (_tmp, ws, root) = fixture();
    let file = root.join("file");
    fs::write(&file, "data").unwrap();
    let before = ws.resolve(&file).unwrap();
    assert!(before.identity().is_some());
    assert_eq!(before.link_count(), Some(1));
    fs::hard_link(&file, root.join("link")).unwrap();
    assert_eq!(ws.resolve(&file).unwrap().link_count(), Some(2));
    assert!(before.revalidate().is_err());
    let drive = root.to_string_lossy().chars().next().unwrap();
    let other = if drive.eq_ignore_ascii_case(&'Z') {
        "Y:\\file"
    } else {
        "Z:\\file"
    };
    assert!(ws.resolve(Path::new(other)).is_err());
}

#[test]
fn metadata_components_match_below_the_root_in_any_unicode_case() {
    // Nothing is created, so every target is a missing suffix.
    let (_tmp, ws, root) = fixture();
    for (path, expected) in [
        (".git", true),
        (".agents", true),
        (".codex", true),
        (".aws", true),
        (".claude", true),
        (".git/hooks/pre-commit", true),
        ("vendor/library/.git/config", true),
        ("vendor/.CLAUDE/settings.json", true),
        (".Git/config", true),
        (".agent\u{17f}/skills/x/SKILL.md", true),
        ("git", false),
        (".gitignore", false),
        (".gitattributes", false),
        (".github/workflows/ci.yml", false),
        (".claude-plugin/plugin.json", false),
        (".agent/x", false),
        ("AGENTS.md", false),
    ] {
        let target = ws.resolve(&root.join(path)).unwrap();
        assert!(!target.exists(), "{path}");
        assert_eq!(target.in_metadata(), expected, "{path}");
    }
    let nested = root.join(".claude").join("worktrees").join("x");
    fs::create_dir_all(&nested).unwrap();
    let ws = Workspace::retain(&nested).unwrap();
    for (path, expected) in [("file", false), (".claude/settings.json", true)] {
        assert_eq!(ws.resolve(&nested.join(path)).unwrap().in_metadata(), expected, "{path}");
    }
}

#[test]
fn metadata_aliases_match_by_name_on_every_os() {
    for name in [
        ".git", ".git.", ".git ", ".git. .", "GIT~1", "agents~2", "CODEX~1", "AWS~1", "CLAUDE~1",
        ".g\u{200c}it", "\u{feff}.claude", ".agent\u{17f}",
    ] {
        assert!(names_metadata(name), "{name:?}");
    }
    for name in [
        "GIT", "git~", "git~x", "git~1x", "GITIGN~1", ".gitignore", ".github", "a.git", "g\u{200c}it", "", "..",
    ] {
        assert!(!names_metadata(name), "{name:?}");
    }
}
