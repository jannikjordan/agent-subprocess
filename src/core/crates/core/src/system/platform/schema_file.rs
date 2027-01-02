//! A private file for one native file argument: a schema or a system prompt.
//!
//! The caller holds this owner through process settlement. A forced core exit
//! or refused cleanup can leave private residue. Cleanup diagnostics contain
//! fixed text. The process account and host administrators are trusted.

#[cfg(target_os = "linux")]
mod group;
#[cfg(unix)]
#[path = "schema_file/unix.rs"]
mod os;
#[cfg(windows)]
#[path = "schema_file/windows.rs"]
mod os;

use super::{DirectoryBinding, create_unique_directory};
use crate::system::claims::Namespace;
use crate::base::failure::Failure;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

pub(crate) mod profile_directory;

/// Open the start of a walk that follows no link.
#[cfg(unix)]
pub(crate) fn open_search_root(path: &Path) -> io::Result<File> {
    os::open_root(path)
}

/// Open one component below a held directory, without following a link.
#[cfg(unix)]
pub(crate) fn open_entry(parent: &File, name: &OsStr, directory: bool) -> io::Result<File> {
    let kind = if directory { Kind::Directory } else { Kind::File };
    os::open_child(parent, name, kind)
}

/// The type, owner and link count of an entry, which is not opened and whose
/// link is not followed.
#[cfg(unix)]
pub(crate) fn look_entry(parent: &File, name: &OsStr) -> io::Result<libc::stat> {
    os::look_child(parent, name)
}

/// Whether private files would trust the filesystem of `file` too. An overlay
/// is accepted, as for the folders above a private file.
#[cfg(unix)]
pub(crate) fn policy_mount_accepted(file: &File) -> io::Result<bool> {
    match os::verify_mount(file, Access::Ancestor) {
        Ok(()) => Ok(true),
        // A refusal of the rule carries no code of the system.
        Err(error) if error.raw_os_error().is_none() => Ok(false),
        Err(error) => Err(error),
    }
}

/// Check that `path`, resolved once, is a folder that nobody but this account
/// and the administrator can write, as are all folders above it.
pub(crate) fn verify_trusted_folder(path: &Path) -> io::Result<()> {
    let namespace = Namespace::new()?;
    let location = os::location(path)?;
    let trusted = |file: &File, _, profile_container| {
        os::verify(&namespace, file, Kind::Directory, Access::Ancestor, profile_container)
    };
    Base::walk_checked(&location, |_, _| Ok(()), trusted).map(drop)
}

/// Check `relative` below the resolved folder `root`, each part opened without
/// following a link: plain folders and one plain file of this account that no
/// other account can write, all on the filesystem of `root`. An empty
/// `relative` checks `root` itself. `private_group` lets the owner's private
/// group write, as Codex leaves its chats under a umask of 002.
pub(crate) fn verify_owned(root: &Path, relative: &Path, private_group: bool) -> io::Result<()> {
    let namespace = Namespace::new()?;
    let mut parts = relative.components().peekable();
    let mut handle = os::open_pinned_root(root)?;
    // The folder lies on a local filesystem that keeps owners and modes.
    os::verify_mount(&handle, Access::Ancestor)?;
    let filesystem = os::verify_owned(&namespace, &handle, Kind::Directory, private_group)?;
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(refused());
        };
        let kind = if parts.peek().is_none() { Kind::File } else { Kind::Directory };
        handle = match kind {
            Kind::Directory => os::open_pinned_child(&handle, name)?,
            Kind::File => os::open_read_file(&handle, name)?,
        };
        if os::verify_owned(&namespace, &handle, kind, private_group)? != filesystem {
            return Err(refused());
        }
    }
    Ok(())
}

/// What a private file holds. The messages name neither its content nor its path.
pub(crate) struct Purpose {
    directory_prefix: &'static str,
    file_name: &'static str,
    failure: &'static str,
    overlay_failure: &'static str,
    cleanup_failure: &'static str,
}

pub(crate) static SCHEMA_FILE: Purpose = Purpose {
    directory_prefix: "provider-cli-schema",
    file_name: "schema.json",
    failure: "The core could not prepare a private schema file.",
    overlay_failure: "The core could not prepare a private schema file: an OverlayFS temporary base was refused because stable file identity is not verified. For Codex structured output, mount a tmpfs for TMPDIR or set TMPDIR to a native ext4, btrfs or xfs volume outside the workspace.",
    cleanup_failure: "The core could not clean up a private schema file.",
};

pub(crate) static SYSTEM_PROMPT_FILE: Purpose = Purpose {
    directory_prefix: "provider-cli-prompt",
    file_name: "system-prompt.txt",
    failure: "The core could not prepare a private system prompt file.",
    overlay_failure: "The core could not prepare a private system prompt file: an OverlayFS temporary base was refused because stable file identity is not verified. Mount a tmpfs for TMPDIR or set TMPDIR to a native ext4, btrfs or xfs volume outside the workspace.",
    cleanup_failure: "The core could not clean up a private system prompt file.",
};

impl Purpose {
    fn preparation_failure(&self, error: &io::Error) -> Failure {
        let message = if is_overlay_refusal(error) {
            self.overlay_failure
        } else {
            self.failure
        };
        Failure::new("provider_error", message)
    }

    fn cleanup_diagnostic(&self) {
        let _ = writeln!(io::stderr(), "{}", self.cleanup_failure);
    }
}

#[derive(Debug)]
struct OverlayStorageRefused;

impl std::fmt::Display for OverlayStorageRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("An OverlayFS temporary base was refused.")
    }
}

impl std::error::Error for OverlayStorageRefused {}

fn is_overlay_refusal(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<OverlayStorageRefused>())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Directory,
    File,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Ancestor,
    Base,
    Private,
}

struct Location {
    root: PathBuf,
    relative: PathBuf,
    profile_drive: bool,
}

struct Node {
    handle: File,
    id: os::Id,
}

impl Node {
    fn bind(handle: File, kind: Kind) -> io::Result<Self> {
        let id = os::identity(&handle, kind)?;
        Ok(Self { handle, id })
    }

    fn verify_live(&self, kind: Kind) -> io::Result<()> {
        (os::identity(&self.handle, kind)? == self.id)
            .then_some(())
            .ok_or_else(refused)
    }

    fn require(&self, candidate: &Self, kind: Kind) -> io::Result<()> {
        if self != candidate {
            return Err(refused());
        }
        self.verify_live(kind)
    }
}

impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

struct Base {
    location: Location,
    nodes: Vec<Node>,
}

impl Base {
    fn walk(
        namespace: &Namespace,
        location: &Location,
        check_mount: impl Fn(&File, Access) -> io::Result<()>,
    ) -> io::Result<Vec<Node>> {
        Self::walk_checked(location, check_mount, |file, access, profile_container| {
            os::verify(namespace, file, Kind::Directory, access, profile_container)
        })
    }

    fn walk_checked(
        location: &Location,
        check_mount: impl Fn(&File, Access) -> io::Result<()>,
        check_permissions: impl Fn(&File, Access, bool) -> io::Result<()>,
    ) -> io::Result<Vec<Node>> {
        let mut nodes = Vec::new();
        let mut relative = PathBuf::new();
        let mut components = location.relative.components().peekable();
        let mut handle = os::open_pinned_root(&location.root)?;
        loop {
            let at_base = components.peek().is_none();
            let profile_container = location.profile_drive
                && (relative.as_os_str().is_empty()
                    || relative.as_os_str().eq_ignore_ascii_case("Users"));
            let access = if at_base {
                Access::Base
            } else {
                Access::Ancestor
            };
            check_mount(&handle, access)?;
            check_permissions(&handle, access, profile_container)?;
            nodes.push(Node::bind(handle, Kind::Directory)?);
            let Some(Component::Normal(name)) = components.next() else {
                return if at_base { Ok(nodes) } else { Err(refused()) };
            };
            relative.push(name);
            handle = os::open_pinned_child(&nodes.last().expect("root checked").handle, name)?;
        }
    }

    fn verify(&self, namespace: &Namespace) -> io::Result<()> {
        let current = Self::walk(namespace, &self.location, os::verify_mount)?;
        (current == self.nodes).then_some(()).ok_or_else(refused)
    }

    fn handle(&self) -> &File {
        &self.nodes.last().expect("verified temporary base").handle
    }
}

struct Hooks<'a> {
    mount: &'a dyn Fn(&File, Access) -> io::Result<()>,
    before_directory: &'a dyn Fn(&Path),
    sync: fn(&File) -> io::Result<()>,
}

impl Default for Hooks<'_> {
    fn default() -> Self {
        Self {
            mount: &os::verify_mount,
            before_directory: &|_| {},
            sync: File::sync_all,
        }
    }
}

/// Keeps permission-checked directory and file handles alive through settlement.
pub(crate) struct PrivateFile {
    purpose: &'static Purpose,
    namespace: Namespace,
    base: Base,
    directory: DirectoryBinding<Node>,
    path: PathBuf,
    file: Option<Node>,
}

impl PrivateFile {
    /// Writes and closes the writer before the path can be handed to the CLI.
    pub(crate) fn new(
        purpose: &'static Purpose,
        workspace: &Path,
        content: &[u8],
    ) -> Result<Self, Failure> {
        #[cfg(unix)]
        let bases = super::temp_bases();
        #[cfg(windows)]
        let bases = super::raw_temp_bases_from(
            &|name| std::env::var_os(name),
            std::env::current_dir().ok(),
        );
        Self::new_in(purpose, bases, workspace, content)
    }

    fn new_in(
        purpose: &'static Purpose,
        bases: impl IntoIterator<Item = PathBuf>,
        workspace: &Path,
        content: &[u8],
    ) -> Result<Self, Failure> {
        Self::prepare(
            purpose,
            bases,
            workspace,
            |file| file.write_all(content),
            Hooks::default(),
        )
        .map_err(|error| purpose.preparation_failure(&error))
    }

    fn prepare(
        purpose: &'static Purpose,
        bases: impl IntoIterator<Item = PathBuf>,
        workspace: &Path,
        write: impl FnOnce(&mut File) -> io::Result<()>,
        hooks: Hooks<'_>,
    ) -> io::Result<Self> {
        let mut owner = Self::reserve(purpose, bases, workspace, &hooks)?;
        owner.verify_directory()?;
        let parent = &owner.directory.identity.handle;
        let name = OsStr::new(purpose.file_name);
        let mut writer = os::create(&owner.namespace, parent, name, Kind::File)?;
        let writer_id = os::identity(&writer, Kind::File)?;
        let file = Node::bind(os::open_child(parent, name, Kind::File)?, Kind::File)?;
        if file.id != writer_id {
            return Err(refused());
        }
        owner.file = Some(file);
        os::verify(
            &owner.namespace,
            &writer,
            Kind::File,
            Access::Private,
            false,
        )?;
        write(&mut writer)?;
        (hooks.sync)(&writer)?;
        drop(writer);
        owner.verify()?;
        Ok(owner)
    }

    fn reserve(
        purpose: &'static Purpose,
        bases: impl IntoIterator<Item = PathBuf>,
        workspace: &Path,
        hooks: &Hooks<'_>,
    ) -> io::Result<Self> {
        let namespace = Namespace::new()?;
        let workspace = Node::bind(os::open_workspace(workspace)?, Kind::Directory)?;
        let mut rejection = refused();
        for candidate in bases {
            let Ok(location) = os::location(&candidate) else {
                continue;
            };
            let nodes = match Base::walk(&namespace, &location, hooks.mount) {
                Ok(nodes) => nodes,
                Err(error) => {
                    // Retain the actionable cause only if every candidate fails.
                    if is_overlay_refusal(&error) {
                        rejection = error;
                    }
                    continue;
                }
            };
            if nodes.contains(&workspace) {
                continue;
            }
            let base_path = location.root.join(&location.relative);
            let base = Base { location, nodes };
            let directory = create_unique_directory(purpose.directory_prefix, |name| {
                // Verification and binding failures stop selection. Only a
                // creation failure can trigger a retry or the next candidate.
                if let Err(error) = base.verify(&namespace) {
                    return Ok(Err(error));
                }
                let path = base_path.join(name);
                (hooks.before_directory)(&path);
                let handle =
                    os::create(&namespace, base.handle(), OsStr::new(name), Kind::Directory)?;
                Ok(Node::bind(handle, Kind::Directory)
                    .inspect_err(|_| purpose.cleanup_diagnostic())
                    .map(|identity| DirectoryBinding { path, identity }))
            });
            if let Ok(directory) = directory {
                let directory = directory?;
                return Ok(Self {
                    purpose,
                    namespace,
                    base,
                    path: directory.path.join(purpose.file_name),
                    directory,
                    file: None,
                });
            }
        }
        Err(rejection)
    }

    /// Rechecks the protected namespace before passing the exact path to the CLI.
    pub(crate) fn path_for_launch(&self) -> Result<&Path, Failure> {
        self.verify().map_err(|_| Failure::new("provider_error", self.purpose.failure))?;
        Ok(&self.path)
    }

    fn verify_directory(&self) -> io::Result<()> {
        self.base.verify(&self.namespace)?;
        let name = self.directory.path.file_name().ok_or_else(refused)?;
        let child = os::open_child(self.base.handle(), name, Kind::Directory)?;
        os::verify_mount(&child, Access::Private)?;
        os::verify(
            &self.namespace,
            &child,
            Kind::Directory,
            Access::Private,
            false,
        )?;
        if !self.directory.matches(&Node::bind(child, Kind::Directory)?) {
            return Err(refused());
        }
        self.directory.identity.verify_live(Kind::Directory)
    }

    fn verify(&self) -> io::Result<()> {
        self.verify_directory()?;
        if let Some(expected) = &self.file {
            let child = os::open_child(
                &self.directory.identity.handle,
                OsStr::new(self.purpose.file_name),
                Kind::File,
            )?;
            os::verify(&self.namespace, &child, Kind::File, Access::Private, false)?;
            expected.require(&Node::bind(child, Kind::File)?, Kind::File)?;
        }
        Ok(())
    }

    fn cleanup(&mut self) -> io::Result<()> {
        self.verify()?;
        if let Some(file) = self.file.take() {
            os::remove(
                &self.directory.identity.handle,
                OsStr::new(self.purpose.file_name),
                &file,
                Kind::File,
            )?;
            drop(file);
            self.verify_directory()?;
        }
        let name = self.directory.path.file_name().ok_or_else(refused)?;
        os::remove(
            self.base.handle(),
            name,
            &self.directory.identity,
            Kind::Directory,
        )
    }
}

impl Drop for PrivateFile {
    fn drop(&mut self) {
        if self.cleanup().is_err() {
            self.purpose.cleanup_diagnostic();
        }
    }
}

fn refused() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

#[cfg(unix)]
fn cleanup_diagnostic() {
    let _ = writeln!(
        io::stderr(),
        "The core could not clean up a private temporary directory."
    );
}

#[cfg(test)]
mod tests;
