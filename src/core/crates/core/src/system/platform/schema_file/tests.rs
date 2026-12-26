use super::super::TemporaryDirectory;
use super::*;
use std::cell::RefCell;
use std::fs;
use std::io::Read;

const SCHEMA: &[u8] = br#"{"type":"object"}"#;

struct Fixture {
    root: TemporaryDirectory,
    security: Namespace,
    workspace: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = TemporaryDirectory::new().unwrap();
        let security = Namespace::new().unwrap();
        let workspace = root.path().join("workspace");
        security.create_directory(&workspace).unwrap();
        Self {
            root,
            security,
            workspace,
        }
    }

    fn private(&self, parent: &Path, name: &str) -> PathBuf {
        let path = parent.join(name);
        self.security.create_directory(&path).unwrap();
        path
    }

    fn base(&self, name: &str) -> PathBuf {
        self.private(self.root.path(), name)
    }

    fn schema(&self, base: &Path) -> PrivateFile {
        PrivateFile::new_in(&SCHEMA_FILE, [base.to_owned()], &self.workspace, SCHEMA).unwrap()
    }

    fn refuse(&self, base: &Path) {
        let result = PrivateFile::new_in(&SCHEMA_FILE, [base.to_owned()], &self.workspace, SCHEMA);
        let failure = result.err().unwrap();
        assert_eq!(failure.code, "provider_error");
        assert_eq!(
            failure.message,
            "The core could not prepare a private schema file."
        );
    }
}

#[test]
fn private_unicode_path_is_readable_after_close_and_cleaned_up() {
    let fixture = Fixture::new();
    drop(PrivateFile::new(&SCHEMA_FILE, &fixture.workspace, SCHEMA).unwrap());
    let base = fixture.base("schéma-測");
    let schema = fixture.schema(&base);
    let path = schema.path_for_launch().unwrap();
    let directory = path.parent().unwrap().to_owned();
    assert_base(&directory, &base);
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
    let mut contents = Vec::new();
    options
        .open(path)
        .unwrap()
        .read_to_end(&mut contents)
        .unwrap();
    assert_eq!(contents, SCHEMA);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(directory.as_path()), 0o700);
        assert_eq!(mode(path), 0o600);
    }
    drop(schema);
    assert!(!directory.exists());
    assert!(base.is_dir());
}

#[test]
fn refuses_workspace_ancestors_of_the_destination() {
    let fixture = Fixture::new();
    let inside = fixture.private(&fixture.workspace, "private");
    fixture.refuse(&inside);
    assert_eq!(fs::read_dir(&inside).unwrap().count(), 0);
    let base = fixture.base("outside");
    let schema = PrivateFile::new_in(&SCHEMA_FILE, [inside, base.clone()], &fixture.workspace, SCHEMA).unwrap();
    assert_base(schema.path_for_launch().unwrap().parent().unwrap(), &base);
}

fn assert_base(run: &Path, base: &Path) {
    let actual = os::open_root(run.parent().unwrap()).unwrap();
    let expected = os::open_workspace(base).unwrap();
    assert_eq!(
        os::identity(&actual, Kind::Directory).unwrap(),
        os::identity(&expected, Kind::Directory).unwrap()
    );
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn unsafe_grants_above_a_private_base_refuse_before_writing() {
    let fixture = Fixture::new();
    let ancestor = fixture.base("ancestor");
    let base = fixture.private(&ancestor, "private");
    drop(fixture.schema(&base));
    #[cfg(unix)]
    chmod(&ancestor, 0o777);
    #[cfg(windows)]
    change_dacl(&ancestor, &["/grant", "*S-1-1-0:F"]);
    let result = PrivateFile::prepare(
        &SCHEMA_FILE,
        [base.clone()],
        &fixture.workspace,
        |_| panic!("writing under an unsafe ancestor"),
        Hooks::default(),
    );
    assert_eq!(
        result.err().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
}

#[cfg(windows)]
#[test]
fn windows_rejects_a_junction_even_when_its_target_is_private() {
    let fixture = Fixture::new();
    let base = fixture.base("actual");
    let child = fixture.private(&base, "child");
    let alias = fixture.root.path().join("alias");
    fake_cli::executable::link_directory(&alias, &base);
    fixture.refuse(&alias.join("child"));
    assert_eq!(fs::read_dir(&child).unwrap().count(), 0);
    fs::remove_dir(&alias).unwrap();
}

#[cfg(unix)]
#[test]
fn posix_requires_a_private_or_trusted_sticky_base() {
    let fixture = Fixture::new();
    let base = fixture.base("shared");
    chmod(&base, 0o755);
    fixture.refuse(&base);
    let child = fixture.private(&base, "private");
    chmod(&base, 0o777);
    fixture.refuse(&child);
    chmod(&base, 0o1777);
    drop(fixture.schema(&base));
    drop(fixture.schema(&child));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_rejects_acl_write_grants_even_with_private_modes() {
    let fixture = Fixture::new();
    let ancestor = fixture.base("ancestor");
    let base = fixture.private(&ancestor, "private");
    let result = std::process::Command::new("/bin/chmod")
        .args(["+a", "everyone allow delete_child"])
        .arg(&ancestor)
        .status()
        .unwrap();
    assert!(result.success());
    fixture.refuse(&base);
    assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_acl_mask_bounds_named_user_writes() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let fixture = Fixture::new();
    let ancestor = fixture.base("ancestor");
    let base = fixture.private(&ancestor, "private");
    let native = CString::new(ancestor.as_os_str().as_bytes()).unwrap();
    // Linux's access ACL xattr layout, used here to avoid a setfacl dependency.
    let set_access_acl = |perms: u16| {
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, mode, id) in [
            (1u16, 7u16, u32::MAX),
            (2, perms, 12345),
            (4, 0, u32::MAX),
            (16, perms, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(mode.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        // SAFETY: the two C strings and ACL bytes remain live through the call.
        let result = unsafe {
            libc::setxattr(
                native.as_ptr(),
                c"system.posix_acl_access".as_ptr(),
                acl.as_ptr().cast(),
                acl.len(),
                0,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    if let Err(error) = set_access_acl(5) {
        if error.raw_os_error() == Some(libc::EOPNOTSUPP) {
            let _ = writeln!(
                io::stderr(),
                "Skipping the named-user ACL test because the filesystem lacks POSIX ACL support."
            );
            return;
        }
        panic!("setting the initial POSIX ACL failed: {error}");
    }
    drop(fixture.schema(&base));
    set_access_acl(7).unwrap();
    fixture.refuse(&base);
    assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
}

#[cfg(windows)]
fn change_dacl(path: &Path, args: &[&str]) {
    assert!(
        std::process::Command::new("icacls.exe")
            .arg(path)
            .args(args)
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[cfg(windows)]
#[test]
fn windows_requires_protected_user_only_file_and_directory_dacls() {
    let fixture = Fixture::new();
    let base = fixture.base("sub");
    for (directory, args) in [
        (false, &["/grant", "*S-1-1-0:R"][..]),
        (false, &["/inheritance:e"][..]),
        (true, &["/inheritance:e"][..]),
    ] {
        let schema = fixture.schema(&base);
        let path = if directory {
            &schema.directory.path
        } else {
            &schema.path
        };
        change_dacl(path, args);
        assert!(schema.path_for_launch().is_err());
    }
}

#[test]
fn replaced_file_blocks_launch_and_preserves_both_files() {
    let fixture = Fixture::new();
    let schema = fixture.schema(&fixture.base("sub"));
    let path = schema.path_for_launch().unwrap().to_owned();
    let moved = path.with_file_name("original.json");
    fs::rename(&path, &moved).unwrap();
    let mut replacement = os::create(
        &fixture.security,
        &schema.directory.identity.handle,
        OsStr::new(SCHEMA_FILE.file_name),
        Kind::File,
    )
    .unwrap();
    replacement.write_all(b"replacement").unwrap();
    drop(replacement);
    assert!(
        os::remove(
            &schema.directory.identity.handle,
            OsStr::new(SCHEMA_FILE.file_name),
            schema.file.as_ref().unwrap(),
            Kind::File,
        )
        .is_err()
    );
    assert_eq!(
        schema.path_for_launch().unwrap_err().message,
        "The core could not prepare a private schema file."
    );
    drop(schema);
    assert_eq!(fs::read(path).unwrap(), b"replacement");
    assert_eq!(fs::read(moved).unwrap(), SCHEMA);
}

#[test]
fn replaced_run_directory_blocks_launch_and_preserves_the_replacement() {
    let fixture = Fixture::new();
    // NTFS can refuse a directory rename while a descendant handle is open.
    let schema =
        PrivateFile::reserve(&SCHEMA_FILE, [fixture.base("sub")], &fixture.workspace, &Hooks::default()).unwrap();
    schema.verify_directory().unwrap();
    let directory = schema.directory.path.clone();
    let moved = directory.with_file_name("original");
    fs::rename(&directory, &moved).unwrap();
    fixture.security.create_directory(&directory).unwrap();
    assert!(schema.verify_directory().is_err());
    drop(schema);
    assert!(directory.is_dir() && moved.is_dir());
}

#[test]
fn cleanup_never_removes_an_unrelated_entry() {
    let fixture = Fixture::new();
    let schema = fixture.schema(&fixture.base("sub"));
    let path = schema.path_for_launch().unwrap().to_owned();
    let keep = path.with_file_name("unrelated");
    fs::write(&keep, b"keep").unwrap();
    drop(schema);
    assert!(!path.exists());
    assert_eq!(fs::read(keep).unwrap(), b"keep");
}

#[test]
fn refuses_a_final_hard_link_and_leaves_both_names() {
    let fixture = Fixture::new();
    let schema = fixture.schema(&fixture.base("sub"));
    let path = schema.path_for_launch().unwrap().to_owned();
    let link = path.with_file_name("hard-link");
    fs::hard_link(&path, &link).unwrap();
    assert_eq!(
        schema.path_for_launch().unwrap_err().message,
        "The core could not prepare a private schema file."
    );
    drop(schema);
    assert_eq!(fs::read(path).unwrap(), SCHEMA);
    assert_eq!(fs::read(link).unwrap(), SCHEMA);
}

// NTFS pins the verified base: a rename between verification and creation fails.
#[cfg(windows)]
#[test]
fn a_verified_base_cannot_be_renamed_before_creation() {
    let fixture = Fixture::new();
    let base = fixture.base("sub");
    let moved = base.with_file_name("original");
    let renamed = RefCell::new(None);
    let schema = PrivateFile::prepare(
        &SCHEMA_FILE,
        [base.clone()],
        &fixture.workspace,
        |file| file.write_all(SCHEMA),
        Hooks {
            before_directory: &|_| {
                renamed.replace(Some(fs::rename(&base, &moved).is_err()));
            },
            ..Hooks::default()
        },
    )
    .unwrap();
    assert_eq!(renamed.into_inner(), Some(true));
    assert!(base.is_dir() && !moved.exists());
    drop(schema);
}

#[cfg(unix)]
#[test]
fn mkdir_after_base_replacement_targets_the_held_parent_and_refuses_handoff() {
    let fixture = Fixture::new();
    let base = fixture.base("sub");
    let moved = base.with_file_name("original");
    let result = PrivateFile::prepare(
        &SCHEMA_FILE,
        [base.clone()],
        &fixture.workspace,
        |_| panic!("detached base reached the writer"),
        Hooks {
            before_directory: &|_| {
                fs::rename(&base, &moved).unwrap();
                fixture.security.create_directory(&base).unwrap();
            },
            ..Hooks::default()
        },
    );
    assert!(result.is_err());
    assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
    let residue = fs::read_dir(moved).unwrap().next().unwrap().unwrap().path();
    assert_eq!(fs::read_dir(residue).unwrap().count(), 0);
}

#[test]
fn directory_and_file_creation_are_exclusive() {
    let fixture = Fixture::new();
    let base = fixture.base("sub");
    let collision = RefCell::new(None);
    let schema = PrivateFile::prepare(
        &SCHEMA_FILE,
        [base],
        &fixture.workspace,
        |file| file.write_all(SCHEMA),
        Hooks {
            before_directory: &|path| {
                if collision.borrow().is_none() {
                    fixture.security.create_directory(path).unwrap();
                    fs::write(path.join("keep"), b"existing").unwrap();
                    collision.replace(Some(path.to_owned()));
                }
            },
            ..Hooks::default()
        },
    )
    .unwrap();
    let existing = collision.into_inner().unwrap();
    let path = schema.path_for_launch().unwrap();
    assert_ne!(path.parent().unwrap(), existing);
    let error = os::create(
        &fixture.security,
        &schema.directory.identity.handle,
        OsStr::new(SCHEMA_FILE.file_name),
        Kind::File,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(path).unwrap(), SCHEMA);
    drop(schema);
    assert_eq!(fs::read(existing.join("keep")).unwrap(), b"existing");
}

#[test]
fn partial_write_and_sync_failures_remove_the_owned_entries() {
    let fixture = Fixture::new();
    let base = fixture.base("sub");
    for fail_write in [true, false] {
        let result = PrivateFile::prepare(
        &SCHEMA_FILE,
            [base.clone()],
            &fixture.workspace,
            |file| {
                file.write_all(&SCHEMA[..5])?;
                if fail_write {
                    Err(io::Error::other("injected partial write"))
                } else {
                    Ok(())
                }
            },
            Hooks {
                sync: |_| Err(io::Error::other("injected sync failure")),
                ..Hooks::default()
            },
        );
        let expected = if fail_write {
            "injected partial write"
        } else {
            "injected sync failure"
        };
        assert_eq!(result.err().unwrap().to_string(), expected);
        assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
    }
}

#[test]
fn unknown_acl_model_refuses_before_creating_a_directory() {
    let fixture = Fixture::new();
    let base = fixture.base("sub");
    let handle = os::open_root(&base).unwrap();
    let base_id = os::identity(&handle, Kind::Directory).unwrap();
    let result = PrivateFile::prepare(
        &SCHEMA_FILE,
        [base.clone()],
        &fixture.workspace,
        |_| panic!("wrote on an unverified filesystem"),
        Hooks {
            mount: &|directory, access| {
                if os::identity(directory, Kind::Directory)? != base_id {
                    return os::verify_mount(directory, access);
                }
                #[cfg(target_os = "linux")]
                return os::verify_linux_filesystem(libc::NFS_SUPER_MAGIC, access);
                #[cfg(not(target_os = "linux"))]
                Err(refused())
            },
            before_directory: &|_| panic!("created on an unverified filesystem"),
            ..Hooks::default()
        },
    );
    assert!(result.is_err());
    assert_eq!(fs::read_dir(base).unwrap().count(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_accepts_overlay_ancestors_only() {
    use libc::{FUSE_SUPER_MAGIC, NFS_SUPER_MAGIC, OVERLAYFS_SUPER_MAGIC, TMPFS_MAGIC};
    assert!(os::verify_linux_filesystem(OVERLAYFS_SUPER_MAGIC as u64, Access::Ancestor).is_ok());
    os::verify_linux_filesystem(TMPFS_MAGIC, Access::Base).unwrap();
    assert!(os::verify_linux_filesystem(OVERLAYFS_SUPER_MAGIC, Access::Base).is_err());
    for magic in [FUSE_SUPER_MAGIC, NFS_SUPER_MAGIC] {
        assert!(os::verify_linux_filesystem(magic, Access::Ancestor).is_err());
    }
}

#[cfg(unix)]
#[test]
fn injected_linux_storage_facts_preserve_the_boundary() {
    for access in [Access::Ancestor, Access::Base, Access::Private] {
        os::verify_linux_storage(true, false, access).unwrap();
        assert!(os::verify_linux_storage(false, false, access).is_err());
        let overlay = os::verify_linux_storage(false, true, access);
        if access == Access::Ancestor {
            overlay.unwrap();
        } else {
            let error = overlay.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            let failure = SCHEMA_FILE.preparation_failure(&error);
            assert_eq!(failure.code, "provider_error");
            assert_eq!(failure.message, SCHEMA_FILE.overlay_failure);
            assert!(failure.message.contains("mount a tmpfs for TMPDIR"));
            assert!(failure.message.contains("set TMPDIR to a native"));
        }
    }
}

#[cfg(unix)]
#[test]
fn root_owned_sticky_tmp_on_overlay_reports_the_remedy() {
    let fixture = Fixture::new();
    fixture.base("tmp");
    // Inject the container's / (0755) and /tmp (1777), both owned by root.
    let location = Location {
        root: fixture.root.path().to_owned(),
        relative: "tmp".into(),
        profile_drive: false,
    };
    let permissions = |_: &File, access, _: bool| {
        let mode = if access == Access::Base {
            0o1777
        } else {
            0o755
        };
        os::verify_permissions(1000, 0, mode, Kind::Directory, access)
    };
    let handle = os::open_root(&location.root).unwrap();
    permissions(&handle, Access::Base, false).unwrap();
    let visited = RefCell::new(Vec::new());
    let error = Base::walk_checked(
        &location,
        |_, access| {
            visited.borrow_mut().push(access);
            os::verify_linux_storage(false, true, access)
        },
        permissions,
    )
    .err()
    .unwrap();
    assert!(*visited.borrow() == [Access::Ancestor, Access::Base]);
    let failure = SCHEMA_FILE.preparation_failure(&error);
    assert_eq!(failure.code, "provider_error");
    assert_eq!(failure.message, SCHEMA_FILE.overlay_failure);
    assert!(failure.message.contains("mount a tmpfs for TMPDIR"));
    assert!(failure.message.contains("set TMPDIR to a native"));
    assert_eq!(
        fs::read_dir(fixture.root.path().join("tmp"))
            .unwrap()
            .count(),
        0
    );
}

#[cfg(unix)]
#[test]
fn overlay_refusal_survives_failed_candidates_but_allows_native_fallback() {
    let fixture = Fixture::new();
    let overlay = fixture.base("overlay");
    let native = fixture.base("native");
    let overlay_id = os::identity(&os::open_root(&overlay).unwrap(), Kind::Directory).unwrap();
    let mount = |directory: &File, access| {
        if os::identity(directory, Kind::Directory)? == overlay_id {
            os::verify_linux_storage(false, true, access)
        } else {
            os::verify_mount(directory, access)
        }
    };
    let missing = fixture.root.path().join("missing");
    let error = PrivateFile::prepare(
        &SCHEMA_FILE,
        [overlay.clone(), missing],
        &fixture.workspace,
        |_| panic!("wrote on OverlayFS"),
        Hooks {
            mount: &mount,
            before_directory: &|_| panic!("created on OverlayFS"),
            ..Hooks::default()
        },
    )
    .err()
    .unwrap();
    assert_eq!(SCHEMA_FILE.preparation_failure(&error).message, SCHEMA_FILE.overlay_failure);
    assert_eq!(fs::read_dir(&overlay).unwrap().count(), 0);

    let schema = PrivateFile::prepare(
        &SCHEMA_FILE,
        [overlay.clone(), native.clone()],
        &fixture.workspace,
        |file| file.write_all(SCHEMA),
        Hooks {
            mount: &mount,
            ..Hooks::default()
        },
    )
    .unwrap();
    assert_base(schema.path_for_launch().unwrap().parent().unwrap(), &native);
    drop(schema);
    assert_eq!(fs::read_dir(overlay).unwrap().count(), 0);
    assert_eq!(fs::read_dir(native).unwrap().count(), 0);
}

#[test]
fn linux_real_overlay_base_refuses_without_residue() {
    #[cfg(not(target_os = "linux"))]
    eprintln!("Skipping real OverlayFS storage test: requires Linux.");
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;
        let base = std::env::var_os("AGENT_SUBPROCESS_OVERLAY_TEST_BASE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let handle = os::open_root(&base).unwrap();
        // SAFETY: the live descriptor and initialized output buffer are valid.
        let mut info: libc::statfs = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::fstatfs(handle.as_raw_fd(), &mut info) }, 0);
        if info.f_type != libc::OVERLAYFS_SUPER_MAGIC {
            assert!(
                std::env::var_os("AGENT_SUBPROCESS_OVERLAY_TEST_BASE").is_none(),
                "explicit test base must be on OverlayFS"
            );
            eprintln!(
                "Skipping real OverlayFS storage test: /tmp is not OverlayFS; set AGENT_SUBPROCESS_OVERLAY_TEST_BASE to an OverlayFS directory."
            );
            return;
        }
        let precondition = "real OverlayFS test requires a private base owned by the process user with mode 0700, and trusted ancestors without group/other write (or trusted sticky directories); fix the test base and its ancestors";
        let root = TemporaryDirectory::new_in([base], false).expect(precondition);
        let metadata = fs::metadata(root.path()).expect(precondition);
        // SAFETY: geteuid has no preconditions.
        assert!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o7777 == 0o700,
            "{precondition}"
        );
        // Check traversal separately so an unsafe ancestor is not mistaken for
        // a failure to recognize OverlayFS. This check creates no schema files.
        Base::walk(
            &Namespace::new().unwrap(),
            &os::location(root.path()).expect(precondition),
            |_, _| Ok(()),
        )
        .unwrap_or_else(|_| panic!("{precondition}"));
        let workspace = root.path().join("workspace");
        Namespace::new()
            .unwrap()
            .create_directory(&workspace)
            .unwrap();
        let failure = PrivateFile::new_in(&SCHEMA_FILE, [root.path().to_owned()], &workspace, SCHEMA)
            .err()
            .unwrap();
        assert_eq!(failure.code, "provider_error");
        assert_eq!(failure.message, SCHEMA_FILE.overlay_failure);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}

#[cfg(unix)]
#[test]
fn search_only_ancestor_allows_preparation_and_cleanup() {
    // SAFETY: geteuid has no preconditions. Root can list directories without read bits.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let ancestor = fixture.base("search-only");
    let base = fixture.private(&ancestor, "private");
    chmod(&ancestor, 0o111);
    let listing = fs::read_dir(&ancestor);
    let prepared = PrivateFile::new_in(&SCHEMA_FILE, [base.clone()], &fixture.workspace, SCHEMA).map(drop);
    let remaining = fs::read_dir(&base);
    chmod(&ancestor, 0o700);
    assert_eq!(
        listing.err().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
    prepared.unwrap();
    assert_eq!(remaining.unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn retained_handle_rejects_a_simulated_reused_id() {
    let fixture = Fixture::new();
    let schema = fixture.schema(&fixture.base("sub"));
    let expected = schema.file.as_ref().unwrap();
    let path = schema.path_for_launch().unwrap().to_owned();
    fs::remove_file(&path).unwrap();
    let current = Node {
        handle: os::create(
            &fixture.security,
            &schema.directory.identity.handle,
            OsStr::new(SCHEMA_FILE.file_name),
            Kind::File,
        )
        .unwrap(),
        id: expected.id,
    };
    assert!(expected.require(&current, Kind::File).is_err());
}

#[cfg(windows)]
#[test]
fn windows_requires_a_fixed_drive_and_preserves_ordinary_and_verbatim_names() {
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;
    let fixture = Fixture::new();
    let base = fixture.base("sub");
    assert!(os::location_with(&base, |_| DRIVE_REMOTE).is_err());
    let exact = std::fs::canonicalize(&base).unwrap();
    let first = fixture.schema(&base);
    let second = fixture.schema(&exact);
    let expected = first
        .path_for_launch()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let actual = second
        .path_for_launch()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    assert_eq!(expected, actual);
    assert_base(second.path_for_launch().unwrap().parent().unwrap(), &base);
}

#[cfg(windows)]
#[test]
fn windows_compares_both_halves_of_file_ids() {
    let fixture = Fixture::new();
    let schema = fixture.schema(&fixture.base("sub"));
    let expected = schema.file.as_ref().unwrap();
    let mut id = expected.id;
    id.1[15] ^= 1;
    let current = Node {
        handle: expected.handle.try_clone().unwrap(),
        id,
    };
    assert!(expected.require(&current, Kind::File).is_err());
}

#[cfg(windows)]
#[test]
fn windows_rejects_an_actual_substituted_drive() {
    use std::process::Command;
    use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;

    struct Substitution(String);
    impl Drop for Substitution {
        fn drop(&mut self) {
            let _ = Command::new("subst.exe").args([&self.0, "/d"]).status();
        }
    }

    let fixture = Fixture::new();
    let base = fixture.base("sub");
    // SAFETY: this call reads the current logical drive bitmap.
    let used = unsafe { GetLogicalDrives() };
    let letter = (3..26)
        .rev()
        .find(|index| used & (1 << index) == 0)
        .unwrap();
    let drive = format!("{}:", char::from(b'A' + letter));
    assert!(
        Command::new("subst.exe")
            .arg(&drive)
            .arg(&base)
            .status()
            .unwrap()
            .success()
    );
    let substitution = Substitution(drive);
    fixture.refuse(Path::new(&format!("{}\\", substitution.0)));
    assert_eq!(fs::read_dir(base).unwrap().count(), 0);
}
