use super::*;
use crate::system::platform::TemporaryDirectory;
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

const PATH: &[&str] = &["etc", "agent-subprocess", "policy.toml"];

/// A temporary root that this user owns, standing in for `/` and root.
struct Root {
    /// Removes the tree when the test ends.
    _directory: TemporaryDirectory,
    base: PathBuf,
}

impl Root {
    fn new() -> Self {
        let directory = TemporaryDirectory::new().unwrap();
        // The alias `/var` of macOS is a link, which the walk refuses.
        let base = fs::canonicalize(directory.path()).unwrap();
        let root = Self { _directory: directory, base };
        root.chmod("", 0o755);
        root
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.base.join(relative)
    }

    fn folder(&self, relative: &str) {
        let mut built = PathBuf::new();
        for part in relative.split('/') {
            built.push(part);
            let path = self.base.join(&built);
            if !path.exists() {
                fs::create_dir(&path).unwrap();
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn write(&self, text: &str) {
        self.folder("etc/agent-subprocess");
        let path = self.path("etc/agent-subprocess/policy.toml");
        fs::write(&path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    fn chmod(&self, relative: &str, mode: u32) {
        fs::set_permissions(self.path(relative), fs::Permissions::from_mode(mode)).unwrap();
    }

    fn read_as(&self, owner: u32) -> Result<Option<bool>, io::ErrorKind> {
        let root = open_search_root(&self.base).unwrap();
        read_at(root, PATH, Walk::new(owner, false)).map_err(|error| error.kind())
    }

    fn read(&self) -> Result<Option<bool>, io::ErrorKind> {
        // SAFETY: getuid takes no arguments.
        self.read_as(unsafe { libc::getuid() })
    }
}

#[test]
fn the_file_turns_the_mode_on_or_off() {
    for (text, expected) in [("local_only = true\n", true), ("# note\nlocal_only = false\n", false)] {
        let root = Root::new();
        root.write(text);
        assert_eq!(root.read(), Ok(Some(expected)), "{text}");
    }
}

#[test]
fn absent_only_below_verified_folders() {
    for folders in ["", "etc", "etc/agent-subprocess"] {
        let root = Root::new();
        if !folders.is_empty() {
            root.folder(folders);
        }
        assert_eq!(root.read(), Ok(None), "{folders}");
    }
    // The same missing file in a folder others may write is not "no policy".
    let root = Root::new();
    root.folder("etc/agent-subprocess");
    root.chmod("etc/agent-subprocess", 0o775);
    assert!(root.read().is_err());
}

#[test]
fn a_damaged_file_is_refused() {
    let long = format!("local_only = true\n#{}", "x".repeat(5000));
    for text in [
        "",
        "local_only = \"true\"\n",
        "local_only = 1\n",
        "local_only = true\nother = false\n",
        "local_only = true\nlocal_only = false\n",
        "[table]\nlocal_only = true\n",
        long.as_str(),
    ] {
        let root = Root::new();
        root.write(text);
        assert!(root.read().is_err(), "{text:?}");
    }
}

#[test]
fn a_foreign_owner_or_write_of_others_is_refused() {
    for relative in ["", "etc", "etc/agent-subprocess", "etc/agent-subprocess/policy.toml"] {
        for mode in [0o775, 0o757] {
            let root = Root::new();
            root.write("local_only = false\n");
            root.chmod(relative, mode);
            assert!(root.read().is_err(), "{relative} {mode:o}");
        }
    }
    let root = Root::new();
    root.write("local_only = false\n");
    // SAFETY: getuid takes no arguments.
    assert!(root.read_as(unsafe { libc::getuid() }.wrapping_add(1)).is_err());
}

#[test]
fn an_unreadable_file_or_folder_is_refused() {
    // SAFETY: getuid takes no arguments. Root reads regardless of the mode.
    if unsafe { libc::getuid() } == 0 {
        return;
    }
    for relative in ["etc/agent-subprocess/policy.toml", "etc/agent-subprocess"] {
        let root = Root::new();
        root.write("local_only = false\n");
        root.chmod(relative, 0o000);
        assert!(root.read().is_err(), "{relative}");
        root.chmod(relative, 0o755);
    }
}

#[test]
fn a_link_or_a_non_file_is_refused() {
    let root = Root::new();
    root.write("local_only = false\n");
    let file = root.path("etc/agent-subprocess/policy.toml");
    let target = root.path("etc/target.toml");
    fs::rename(&file, &target).unwrap();
    symlink(&target, &file).unwrap();
    assert!(root.read().is_err(), "linked file");
    fs::remove_file(&target).unwrap();
    assert!(root.read().is_err(), "dangling link");
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    assert!(root.read().is_err(), "a folder in its place");

    let root = Root::new();
    root.folder("real/agent-subprocess");
    symlink(root.path("real"), root.path("etc")).unwrap();
    assert!(root.read().is_err(), "linked folder");
}

#[cfg(target_os = "macos")]
#[test]
fn an_acl_that_grants_anything_is_refused() {
    for relative in ["etc/agent-subprocess", "etc/agent-subprocess/policy.toml"] {
        let root = Root::new();
        root.write("local_only = false\n");
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow write"])
            .arg(root.path(relative))
            .status()
            .unwrap();
        assert!(status.success());
        assert!(root.read().is_err(), "{relative}");
    }
}


#[test]
fn a_special_file_or_a_second_name_is_refused() {
    let root = Root::new();
    root.folder("etc/agent-subprocess");
    let file = root.path("etc/agent-subprocess/policy.toml");
    let name = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: the path is terminated. A pipe would block a reading open.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
    assert!(root.read().is_err(), "pipe");
    fs::remove_file(&file).unwrap();
    let socket = std::os::unix::net::UnixListener::bind(&file);
    // A long temporary path does not fit a socket address.
    if socket.is_ok() {
        assert!(root.read().is_err(), "socket");
        fs::remove_file(&file).unwrap();
    }

    root.write("local_only = false\n");
    fs::hard_link(&file, root.path("etc/other-name.toml")).unwrap();
    assert!(root.read().is_err(), "hard link");
}

/// Read, with `change` made between the look at the file and its opening.
fn read_changed(root: &Root, change: impl FnOnce()) -> Result<Option<bool>, io::ErrorKind> {
    let held = open_search_root(&root.base).unwrap();
    // SAFETY: getuid takes no arguments.
    let owner = unsafe { libc::getuid() };
    read_looked(held, PATH, Walk::new(owner, false), change).map_err(|error| error.kind())
}

#[test]
fn a_file_replaced_after_the_look_is_refused() {
    let root = Root::new();
    root.write("local_only = false\n");
    let file = root.path("etc/agent-subprocess/policy.toml");
    let replaced = read_changed(&root, || {
        let other = root.path("etc/agent-subprocess/other.toml");
        fs::write(&other, "local_only = false\n").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o644)).unwrap();
        fs::rename(&other, &file).unwrap();
    });
    assert!(replaced.is_err());
    let removed = read_changed(&root, || fs::remove_file(&file).unwrap());
    assert!(removed.is_err());
}

#[test]
fn a_replaced_folder_does_not_replace_the_verified_one() {
    let root = Root::new();
    root.write("local_only = true\n");
    let read = read_changed(&root, || {
        fs::rename(root.path("etc"), root.path("moved")).unwrap();
        root.write("local_only = false\n");
    });
    assert_eq!(read, Ok(Some(true)));
}

/// Read below a filesystem that is not accepted, with or without a wish.
fn read_rejected(root: &Root, wished: bool) -> Result<Option<bool>, bool> {
    let held = open_search_root(&root.base).unwrap();
    // SAFETY: getuid takes no arguments.
    let mut walk = Walk::new(unsafe { libc::getuid() }, wished);
    walk.filesystem = |_| Ok(false);
    read_at(held, PATH, walk).map_err(|error| filesystem_rejected(&error))
}

#[test]
fn a_rejected_filesystem_without_a_file_is_off_until_the_mode_is_asked_for() {
    for folders in ["", "etc", "etc/agent-subprocess"] {
        let root = Root::new();
        if !folders.is_empty() {
            root.folder(folders);
        }
        assert_eq!(read_rejected(&root, false), Ok(None), "{folders}");
        assert_eq!(read_rejected(&root, true), Err(true), "{folders}");
    }
}

#[test]
fn a_rejected_filesystem_with_a_file_refuses_and_is_named() {
    for wished in [false, true] {
        let root = Root::new();
        root.write("local_only = false\n");
        assert_eq!(read_rejected(&root, wished), Err(true), "{wished}");
    }
    // Another fault on such a filesystem keeps its own reason.
    let root = Root::new();
    root.folder("etc");
    root.chmod("etc", 0o777);
    assert_eq!(read_rejected(&root, false), Err(false));
}

/// A pseudo filesystem passes the owner and mode checks and still is not one
/// that private files accept.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn an_unknown_filesystem_is_recognised() {
    let pseudo = if cfg!(target_os = "linux") { "/proc" } else { "/dev" };
    let read = |wished| {
        let root = open_search_root(std::path::Path::new(pseudo)).unwrap();
        read_at(root, PATH, Walk::new(0, wished))
    };
    assert_eq!(read(false).unwrap(), None, "{pseudo}");
    assert!(filesystem_rejected(&read(true).unwrap_err()), "{pseudo}");
}

/// What a host reads that looks as `prepare` made it, without a policy folder,
/// with one, and with the application asking for the mode.
fn broken_above(prepare: impl Fn(&Root) -> u32) {
    for (folder, wished) in [(false, false), (true, false), (false, true)] {
        let root = Root::new();
        if folder {
            root.folder("etc/agent-subprocess");
        } else {
            root.folder("etc");
        }
        let owner = prepare(&root);
        let read = read_host(&root.base, PATH, Walk::new(owner, wished));
        if folder || wished {
            assert!(read.is_err(), "folder {folder}, wished {wished}");
        } else {
            assert_eq!(read.unwrap(), None);
        }
    }
}

fn me() -> u32 {
    // SAFETY: getuid takes no arguments.
    unsafe { libc::getuid() }
}

#[test]
fn folders_above_that_fail_the_walk_count_only_with_a_policy_folder_or_an_option() {
    // A foreign owner.
    broken_above(|_| me() + 1);
    // A parent that the group may write.
    broken_above(|root| {
        root.chmod("etc", 0o775);
        me()
    });
    // `etc` as a link.
    broken_above(|root| {
        fs::rename(root.path("etc"), root.path("real")).unwrap();
        symlink(root.path("real"), root.path("etc")).unwrap();
        me()
    });
}

#[cfg(target_os = "macos")]
#[test]
fn an_acl_above_counts_only_with_a_policy_folder_or_an_option() {
    broken_above(|root| {
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow write"])
            .arg(root.path("etc"))
            .status()
            .unwrap();
        assert!(status.success());
        me()
    });
}

#[test]
fn a_policy_folder_that_cannot_be_looked_at_is_not_missing() {
    let root = Root::new();
    // A file where `etc` belongs: the look fails, but not with "not found".
    fs::write(root.path("etc"), "").unwrap();
    assert!(read_host(&root.base, PATH, Walk::new(me(), false)).is_err());
}
