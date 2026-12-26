//! Native filesystem observations shared by screening and approval evidence.

use std::{
    fs::{File, Metadata, OpenOptions},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Identity(Vec<u8>);
impl Identity {
    #[cfg(unix)]
    /// Obtain Unix device and inode without opening the observed target.
    pub(crate) fn from_metadata(meta: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self([meta.dev().to_le_bytes(), meta.ino().to_le_bytes()].concat())
    }
}
/// Obtain the same native identity for a screened handle and an approval target.
pub(crate) fn identity(file: &File) -> std::io::Result<Identity> {
    #[cfg(unix)]
    {
        Ok(Identity::from_metadata(&file.metadata()?))
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{FILE_ID_INFO, FileIdInfo};
        // SAFETY: FileIdInfo fills a FILE_ID_INFO.
        let info: FILE_ID_INFO =
            unsafe { crate::system::platform::handle_class(file, FileIdInfo)? };
        Ok(Identity(
            [
                info.VolumeSerialNumber.to_le_bytes().as_slice(),
                &info.FileId.Identifier,
            ]
            .concat(),
        ))
    }
}

/// Recognize a symlink or Windows reparse point without following it.
pub(crate) fn alias(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}
/// Open a screened source without following links or blocking on Unix special files.
pub(crate) fn open(path: &Path) -> std::io::Result<File> {
    open_no_follow(path, true)
}

/// Open for reading what the path itself names. `directories` also opens a
/// directory on Windows, which otherwise fails at the open; Unix opens one either way.
pub(crate) fn open_no_follow(
    path: &Path,
    #[cfg_attr(not(windows), allow(unused_variables))] directories: bool,
) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        // Open the reparse point itself.
        let directory = if directories { FILE_FLAG_BACKUP_SEMANTICS } else { 0 };
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | directory);
    }
    options.open(path)
}

/// Resolution preserves the nearest existing spelling for ancestor observations.
pub(crate) struct Resolution {
    pub target: PathBuf,
    pub existing: PathBuf,
    pub canonical_existing: PathBuf,
    pub exists: bool,
}

/// One form for all names that some file system opens as the same file. Linux keeps the
/// given spelling on case-insensitive volumes, so this does not depend on the OS.
pub(crate) fn folded_name(name: &str) -> String {
    // HFS+ ignores these characters in names.
    let ignored = |c: char| {
        matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}')
    };
    // Not ASCII only: APFS opens U+017F as `s` and U+212A as `k`. Only the upper case
    // unites the first pair, only the lower case the second.
    let name = name.replace(ignored, "").to_lowercase().to_uppercase();
    // FAT and NTFS drop trailing dots and spaces.
    name.trim_end_matches(['.', ' ']).to_owned()
}

/// Resolve an absolute target, including an absent suffix, without opening it.
/// Callers qualify native path syntax before using this filesystem observation.
pub(crate) fn resolve_nearest(path: &Path) -> std::io::Result<Resolution> {
    use std::{
        fs,
        io::{Error, ErrorKind},
    };
    #[cfg(test)]
    work::note(work::Step::Resolve);
    if !path.is_absolute() {
        return Err(Error::from(ErrorKind::InvalidInput));
    }
    let mut existing = path.to_path_buf();
    let mut missing = Vec::new();
    loop {
        match fs::symlink_metadata(&existing) {
            Ok(_) => break,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                missing.push(
                    existing
                        .file_name()
                        .ok_or(Error::from(ErrorKind::InvalidInput))?
                        .to_owned(),
                );
                if !existing.pop() {
                    return Err(Error::from(ErrorKind::InvalidInput));
                }
            }
            Err(e) => return Err(e),
        }
    }
    let canonical_existing = fs::canonicalize(&existing)?;
    let mut target = canonical_existing.clone();
    for component in missing.iter().rev() {
        target.push(component);
    }
    Ok(Resolution {
        target,
        existing,
        canonical_existing,
        exists: missing.is_empty(),
    })
}

/// Counts the file system work of this thread, so a test can bound it without a clock.
#[cfg(test)]
pub(crate) mod work {
    use std::cell::Cell;

    #[derive(Clone, Copy)]
    pub(crate) enum Step {
        Resolve,
        Observe,
        #[cfg_attr(not(windows), allow(dead_code))]
        Prefix,
    }
    thread_local! {
        static DONE: Cell<[usize; 3]> = const { Cell::new([0; 3]) };
    }
    pub(crate) fn note(step: Step) {
        let mut done = DONE.get();
        done[step as usize] += 1;
        DONE.set(done);
    }
    /// The number of resolutions, observations and prefix checks since the last call.
    pub(crate) fn take() -> [usize; 3] {
        DONE.replace([0; 3])
    }
}
