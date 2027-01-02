//! The folders of an account folder that hold saved chats. Each may itself be a
//! link, as shared accounts have them: it is resolved once and its identity is
//! bound. Below it nothing is followed.

use crate::system::platform::{self, Identity, schema_file};
use std::io;
use std::path::{Path, PathBuf};

/// One folder of chats as it was found.
#[derive(PartialEq)]
pub(crate) struct Root {
    /// Where the name points, where it is a link.
    pub(crate) link: Option<PathBuf>,
    pub(crate) resolved: PathBuf,
    pub(crate) identity: (u64, u64),
}

/// Why a folder of chats is not taken.
pub(crate) enum Unread {
    /// It could not be looked at.
    Unknown,
    /// It is not one the library can vouch for.
    Untrusted,
}

/// An account folder, by the rule of the chat files, and the folders above it
/// as for a private file.
pub(crate) fn own_folder(folder: &Path) -> io::Result<()> {
    schema_file::verify_owned(folder, Path::new(""), true)?;
    folder.parent().map_or(Ok(()), schema_file::verify_trusted_folder)
}

/// The folder `name` of `home`: none only where it verifiably does not exist.
pub(crate) fn look(home: &Path, name: &str) -> Result<Option<Root>, Unread> {
    let named = home.join(name);
    let info = match std::fs::symlink_metadata(&named) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        info => info.map_err(|_| Unread::Unknown)?,
    };
    let link = match info.is_symlink() {
        true => Some(std::fs::read_link(&named).map_err(|_| Unread::Unknown)?),
        false => None,
    };
    let checked = || -> io::Result<Root> {
        let resolved = platform::resolve(&named)?;
        if let Some(account) = resolved.parent() {
            own_folder(account)?;
        }
        schema_file::verify_owned(&resolved, Path::new(""), true)?;
        let identity = Identity::of(&resolved)?;
        Ok(Root { link, identity: (identity.0, identity.1), resolved })
    };
    checked().map(Some).map_err(|_| Unread::Untrusted)
}
