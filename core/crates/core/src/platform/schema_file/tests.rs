use super::*;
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

    fn schema(&self, base: &Path) -> SchemaFile {
        SchemaFile::new_in([base.to_owned()], &self.workspace, SCHEMA).unwrap()
    }

    fn refuse(&self, base: &Path) {
        let result = SchemaFile::new_in([base.to_owned()], &self.workspace, SCHEMA);
        let failure = result.err().unwrap();
        assert_eq!(failure.code, "provider_error");
        assert_eq!(
            failure.message,
            "The core could not prepare a private schema file."
        );
    }
}

#[test]
fn default_selection_prepares_a_file_outside_the_workspace() {
    let fixture = Fixture::new();
    let schema = SchemaFile::new(&fixture.workspace, SCHEMA).unwrap();
    let path = schema.path_for_launch().unwrap().to_owned();
    assert!(!path.starts_with(&fixture.workspace));
    assert_eq!(fs::read(&path).unwrap(), SCHEMA);
    drop(schema);
    assert!(!path.parent().unwrap().exists());
}

#[test]
fn private_unicode_path_is_readable_after_close_and_cleaned_up() {
    let fixture = Fixture::new();
    let base = fixture.base("schéma-測");
    let schema = fixture.schema(&base);
    let path = schema.path_for_launch().unwrap();
    let directory = path.parent().unwrap().to_owned();
    assert!(directory.starts_with(resolve(&base).unwrap()));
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
    let schema = SchemaFile::new_in([inside, base.clone()], &fixture.workspace, SCHEMA).unwrap();
    assert!(schema.path_for_launch().unwrap().starts_with(base));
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
    let proof = fixture.schema(&base);
    drop(proof);
    #[cfg(unix)]
    chmod(&ancestor, 0o777);
    #[cfg(windows)]
    change_dacl(&ancestor, &["/grant", "*S-1-1-0:F"]);
    let result = SchemaFile::write_in([base.clone()], &fixture.workspace, |_| {
        panic!("writing under an unsafe ancestor")
    });
    assert_eq!(
        result.err().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn posix_resolves_a_temp_alias_once_and_uses_the_verified_target() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let base = fixture.base("actual");
    let alias = fixture.root.path().join("alias");
    symlink(&base, &alias).unwrap();
    let schema = fixture.schema(&alias);
    let launched_path = schema.path_for_launch().unwrap().to_owned();
    fs::remove_file(&alias).unwrap();
    symlink(&fixture.workspace, &alias).unwrap();
    fixture.refuse(&alias);
    assert!(launched_path.starts_with(base));
    assert_eq!(schema.path_for_launch().unwrap(), launched_path);
}

#[cfg(windows)]
#[test]
fn windows_rejects_a_junction_even_when_its_target_is_private() {
    let fixture = Fixture::new();
    let base = fixture.base("actual");
    let alias = fixture.root.path().join("alias");
    fake_cli::executable::link_directory(&alias, &base);
    fixture.refuse(&alias);
    assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
    fs::remove_dir(&alias).unwrap();
}

#[cfg(unix)]
#[test]
fn posix_requires_a_private_or_system_sticky_base() {
    let fixture = Fixture::new();
    let base = fixture.base("shared");
    chmod(&base, 0o755);
    fixture.refuse(&base);
    // Verify the system base without creating any fixture there.
    let temp = resolve(Path::new("/tmp")).unwrap();
    let workspace = Identity::of(&fixture.workspace).unwrap();
    verified_base(&fixture.security, &temp, &workspace).unwrap();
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
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
    };
    set_access_acl(5);
    drop(fixture.schema(&base));
    set_access_acl(7);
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
fn windows_refuses_a_file_with_an_extra_dacl_grant() {
    let fixture = Fixture::new();
    let schema = fixture.schema(&fixture.base("sub"));
    let path = schema.path_for_launch().unwrap().to_owned();
    change_dacl(&path, &["/grant", "*S-1-1-0:R"]);
    assert_eq!(schema.path_for_launch().unwrap_err(), schema_file_error());
    drop(schema);
    assert_eq!(fs::read(path).unwrap(), SCHEMA);
}

#[cfg(windows)]
#[test]
fn windows_requires_a_protected_dacl() {
    let fixture = Fixture::new();
    let schema = fixture.schema(&fixture.base("sub"));
    let path = schema.path_for_launch().unwrap().to_owned();
    change_dacl(&path, &["/inheritance:e"]);
    assert_eq!(schema.path_for_launch().unwrap_err().code, "provider_error");
}

#[test]
fn schema_creation_is_exclusive() {
    let fixture = Fixture::new();
    let schema = fixture.schema(&fixture.base("sub"));
    let path = schema.path_for_launch().unwrap();
    let error = fixture.security.create_schema_file(path).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(path).unwrap(), SCHEMA);
}

#[test]
fn partial_write_removes_the_owned_file_before_reporting_failure() {
    let fixture = Fixture::new();
    let base = fixture.base("partial");
    let result = SchemaFile::write_in([base.clone()], &fixture.workspace, |file| {
        file.write_all(&SCHEMA[..5])?;
        Err(io::Error::other("injected partial write"))
    });
    assert_eq!(result.err().unwrap().to_string(), "injected partial write");
    assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
}

#[test]
fn replaced_file_blocks_launch_and_preserves_both_files() {
    let fixture = Fixture::new();
    let schema = fixture.schema(&fixture.base("sub"));
    let path = schema.path_for_launch().unwrap().to_owned();
    let moved = path.with_file_name("original.json");
    fs::rename(&path, &moved).unwrap();
    let mut replacement = fixture.security.create_schema_file(&path).unwrap();
    replacement.write_all(b"replacement").unwrap();
    drop(replacement);
    assert_eq!(schema.path_for_launch().unwrap_err(), schema_file_error());
    drop(schema);
    assert_eq!(fs::read(path).unwrap(), b"replacement");
    assert_eq!(fs::read(moved).unwrap(), SCHEMA);
}

#[test]
fn replaced_run_directory_blocks_launch_and_preserves_the_replacement() {
    let fixture = Fixture::new();
    let schema = fixture.schema(&fixture.base("sub"));
    let directory = schema
        .path_for_launch()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned();
    let moved = directory.with_file_name("original");
    fs::rename(&directory, &moved).unwrap();
    fixture.security.create_directory(&directory).unwrap();
    let keep = directory.join("unrelated");
    fs::write(&keep, b"keep").unwrap();
    assert_eq!(schema.path_for_launch().unwrap_err(), schema_file_error());
    drop(schema);
    assert_eq!(fs::read(keep).unwrap(), b"keep");
    assert_eq!(fs::read(moved.join(FILE_NAME)).unwrap(), SCHEMA);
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
    assert_eq!(schema.path_for_launch().unwrap_err(), schema_file_error());
    drop(schema);
    assert_eq!(fs::read(path).unwrap(), SCHEMA);
    assert_eq!(fs::read(link).unwrap(), SCHEMA);
}

#[cfg(unix)]
#[test]
fn refuses_a_final_symlink_and_leaves_its_target_untouched() {
    let fixture = Fixture::new();
    let schema = fixture.schema(&fixture.base("sub"));
    let path = schema.path_for_launch().unwrap().to_owned();
    let moved = path.with_file_name("original.json");
    fs::rename(&path, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &path).unwrap();
    assert_eq!(schema.path_for_launch().unwrap_err(), schema_file_error());
    drop(schema);
    assert!(path.is_symlink());
    assert_eq!(fs::read(moved).unwrap(), SCHEMA);
}
