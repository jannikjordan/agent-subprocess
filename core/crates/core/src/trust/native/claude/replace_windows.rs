use super::*;
use crate::user_cli::filesystem::alias;
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle},
    },
    ptr::null_mut,
    sync::atomic::{AtomicU64, Ordering},
};
use windows_sys::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        CREATE_NEW, CreateFileW, DELETE, FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_NORMAL,
        FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo,
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, READ_CONTROL,
        SetFileInformationByHandle,
    },
};

const ACCESS: Problem = Problem(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("Could not preserve the Claude trust store's Windows owner and DACL."),
    None,
);
const READ_ONLY: Problem = Problem(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("The Claude trust store is read-only or cannot be replaced with current access."),
    None,
);
const ENCRYPTED: Problem = Problem(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("The Claude trust store is encrypted and cannot be safely replaced."),
    None,
);
const STAGE_CLEANUP: Problem = Problem(
    VERIFY.0,
    VERIFY.1,
    Cow::Borrowed("The private workspace trust staging file could not be removed."),
    None,
);

const SECURITY: u32 = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn read(file: &File) -> Result<Self> {
        let mut descriptor = null_mut();
        // SAFETY: the live file handle and out pointer are valid through the call.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                SECURITY,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 || descriptor.is_null() {
            return Err(ACCESS);
        }
        Ok(Self(descriptor))
    }

    fn access(&self) -> Result<Vec<u16>> {
        let mut text = null_mut();
        let mut size = 0;
        // SAFETY: the descriptor and both out pointers are live.
        if unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                self.0,
                SDDL_REVISION_1,
                SECURITY,
                &mut text,
                &mut size,
            )
        } == 0
        {
            return Err(ACCESS);
        }
        // SAFETY: conversion allocated size UTF-16 units, including the terminator.
        let access = unsafe { std::slice::from_raw_parts(text, size as usize).to_vec() };
        // SAFETY: the conversion allocated this string with LocalAlloc.
        unsafe { LocalFree(text.cast()) };
        Ok(access)
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: GetSecurityInfo allocated this descriptor with LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

struct Staged {
    path: PathBuf,
    file: File,
    owned: bool,
}

impl Staged {
    fn new(profile: &Path, descriptor: Option<&Descriptor>) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = profile.join(format!(
            ".agent-subprocess-trust-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let wide = platform::wide_path(&path);
        let security = descriptor.map(|descriptor| SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        });
        // SAFETY: the path and security descriptor are valid through the call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE | READ_CONTROL | DELETE,
                FILE_SHARE_READ | FILE_SHARE_DELETE,
                security
                    .as_ref()
                    .map_or(std::ptr::null(), std::ptr::from_ref),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(replacement_error(&io::Error::last_os_error(), ACCESS));
        }
        Ok(Self {
            path,
            // SAFETY: CreateFileW returned a new owned handle.
            file: unsafe { File::from_raw_handle(handle) },
            owned: true,
        })
    }

    fn remove(&mut self) -> Result<()> {
        if self.owned {
            let entry = match open_entry(&self.path) {
                Ok(entry) => entry,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    self.owned = false;
                    return Ok(());
                }
                Err(_) => return Err(STAGE_CLEANUP),
            };
            if identity(&entry).map_err(|_| STAGE_CLEANUP)?
                != identity(&self.file).map_err(|_| STAGE_CLEANUP)?
            {
                self.owned = false;
                return Ok(());
            }
            drop(entry);
            let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
            // SAFETY: the live handle names our file even if its pathname was swapped.
            if unsafe {
                SetFileInformationByHandle(
                    self.file.as_raw_handle(),
                    FileDispositionInfo,
                    (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            } == 0
            {
                return Err(STAGE_CLEANUP);
            }
            self.owned = false;
        }
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

fn open_entry(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn replacement_error(error: &io::Error, otherwise: Problem) -> Problem {
    if let Some(problem) = paths::store_lock_error(error) {
        return problem;
    }
    if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
        return READ_ONLY;
    }
    otherwise
}

pub(super) fn commit(
    paths: &Paths,
    bytes: &[u8],
    begin: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<()>,
) -> Result<()> {
    replace(
        paths,
        begin,
        |file| {
            file.write_all(bytes)?;
            file.sync_all()
        },
        bytes,
    )
}

fn replace(
    paths: &Paths,
    begin: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<()>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    bytes: &[u8],
) -> Result<()> {
    let _parent = paths.open_parent()?;
    let source = open(&paths.store).map_err(|e| replacement_error(&e, CONFIG))?;
    let meta = source.metadata().map_err(|_| CONFIG)?;
    if !meta.is_file() || alias(&meta) || !paths::single_link(&source) {
        return Err(DRIFT);
    }
    if meta.permissions().readonly() {
        return Err(READ_ONLY);
    }
    if meta.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0 {
        return Err(ENCRYPTED);
    }

    // Probe delete sharing without marking the destination for deletion.
    let probe = OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&paths.store)
        .map_err(|e| replacement_error(&e, VERIFY))?;
    if identity(&probe).map_err(|_| DRIFT)? != identity(&source).map_err(|_| DRIFT)? {
        return Err(DRIFT);
    }
    drop(probe);

    let descriptor = Descriptor::read(&source)?;
    let access = descriptor.access()?;
    // Let Windows apply inheritance normally when that reproduces the original ACL.
    let mut staged = Staged::new(&paths.profile, None)?;
    if Descriptor::read(&staged.file)?.access()? != access {
        staged.remove()?;
        drop(staged);
        staged = Staged::new(&paths.profile, Some(&descriptor))?;
    }
    let outcome = (|| {
        if Descriptor::read(&staged.file)?.access()? != access {
            return Err(ACCESS);
        }
        write(&mut staged.file).map_err(|_| VERIFY)?;
        let staged_id = identity(&staged.file).map_err(|_| VERIFY)?;
        let from = platform::wide_path(&staged.path);
        let to = platform::wide_path(&paths.store);
        begin(&mut || {
            if Descriptor::read(&source)?.access()? != access
                || Descriptor::read(&staged.file)?.access()? != access
            {
                return Err(DRIFT);
            }
            let entry = open_entry(&staged.path).map_err(|_| DRIFT)?;
            if !paths::single_link(&entry) || identity(&entry).map_err(|_| DRIFT)? != staged_id {
                return Err(DRIFT);
            }
            Ok(())
        })?;
        // Traditional Windows rename can refuse when the destination is open.
        drop(source);
        // An ambiguous result must never delete the file if it now names the store.
        staged.owned = false;
        // SAFETY: both absolute paths are NUL-terminated. No cross-volume copy is allowed.
        if unsafe {
            MoveFileExW(
                from.as_ptr(),
                to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            staged.owned = match open_entry(&staged.path).and_then(|entry| identity(&entry)) {
                Ok(id) => id == staged_id,
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(_) => return Err(STAGE_CLEANUP),
            };
            return Err(replacement_error(&error, VERIFY));
        }
        let after = paths.read_store()?;
        if after.id != staged_id
            || after.bytes != bytes
            || Descriptor::read(&staged.file)?.access()? != access
        {
            return Err(VERIFY);
        }
        Ok(())
    })();
    staged.remove()?;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const ORIGINAL: &[u8] = b"{}";
    const UPDATED: &[u8] = br#"{"fixture":true}"#;

    fn fixture() -> (TemporaryDirectory, Paths) {
        let dir = TemporaryDirectory::for_test();
        let profile = dir.path().join("profile");
        let workspace = dir.path().join("workspace");
        platform::create_private_directory(&profile).unwrap();
        fs::create_dir(&workspace).unwrap();
        let paths = Paths::new(&workspace, dir.path(), profile, ".claude.json").unwrap();
        fs::write(&paths.store, ORIGINAL).unwrap();
        (dir, paths)
    }

    fn assert_store(paths: &Paths, expected: &[u8]) {
        assert_eq!(fs::read(&paths.store).unwrap(), expected);
        assert_eq!(fs::read_dir(&paths.profile).unwrap().count(), 1);
    }

    #[test]
    fn windows_replacement_preserves_owner_and_dacl() {
        let (_dir, paths) = fixture();
        let before = paths.read_store().unwrap();
        let access = Descriptor::read(&open(&paths.store).unwrap())
            .unwrap()
            .access()
            .unwrap();
        commit(&paths, UPDATED, |check| check()).unwrap();
        assert_store(&paths, UPDATED);
        assert!(paths.read_store().unwrap().id != before.id);
        let after = Descriptor::read(&open(&paths.store).unwrap())
            .unwrap()
            .access()
            .unwrap();
        assert_eq!(after, access);
    }

    #[test]
    fn windows_staging_failure_leaves_original() {
        let (_dir, paths) = fixture();
        let error = replace(
            &paths,
            |_| panic!("staging failure reached the mutation fence"),
            |file| {
                file.write_all(UPDATED)?;
                Err(io::Error::other("simulated flush error"))
            },
            UPDATED,
        )
        .unwrap_err();
        assert_eq!(error.1, VERIFY.1);
        assert_store(&paths, ORIGINAL);
    }

    #[test]
    fn windows_commit_fence_detects_concurrent_changes() {
        let (_dir, paths) = fixture();
        let before = paths.read_store().unwrap();
        let concurrent = br#"{"concurrent":true}"#;
        let error = commit(&paths, UPDATED, |check| {
            fs::write(&paths.store, concurrent).unwrap();
            paths.recheck_store(&before, Instant::now() + Duration::from_secs(5))?;
            check()
        })
        .unwrap_err();
        assert_eq!(error.1, DRIFT.1);
        assert_store(&paths, concurrent);
    }

    #[test]
    fn windows_stage_substitution_during_fence_refuses_rename() {
        let (_dir, paths) = fixture();
        let moved = paths.profile.join("moved");
        let mut substitute = None;
        let error = commit(&paths, UPDATED, |check| {
            let name = fs::read_dir(&paths.profile)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.extension().is_some_and(|ext| ext == "tmp"))
                .unwrap();
            fs::rename(&name, &moved).unwrap();
            fs::write(&name, b"foreign").unwrap();
            substitute = Some(name);
            check()
        })
        .unwrap_err();
        assert_eq!(error.1, DRIFT.1);
        assert_eq!(fs::read(&paths.store).unwrap(), ORIGINAL);
        assert_eq!(fs::read(substitute.unwrap()).unwrap(), b"foreign");
        assert_eq!(fs::read(moved).unwrap(), UPDATED);
    }

    #[test]
    fn windows_replacement_preserves_explicit_protected_dacl() {
        let (_dir, paths) = fixture();
        let acl = platform::SecurityDescriptor::new("D:P(A;;FA;;;OW)(A;;FR;;;SY)").unwrap();
        let path = platform::wide_path(&paths.store);
        fs::remove_file(&paths.store).unwrap();
        // SAFETY: the live descriptor and pathname remain valid through CreateFileW.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_WRITE,
                0,
                &acl.attributes(),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        assert_ne!(handle, INVALID_HANDLE_VALUE);
        // SAFETY: a successful CreateFileW transferred ownership of the handle.
        let mut file = unsafe { File::from_raw_handle(handle) };
        file.write_all(ORIGINAL).unwrap();
        drop(file);
        let before = Descriptor::read(&open(&paths.store).unwrap())
            .unwrap()
            .access()
            .unwrap();
        commit(&paths, UPDATED, |check| check()).unwrap();
        assert_store(&paths, UPDATED);
        let after = Descriptor::read(&open(&paths.store).unwrap())
            .unwrap()
            .access()
            .unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn windows_readonly_or_locked_store_refuses_before_mutation() {
        let (_dir, paths) = fixture();
        let permissions = fs::metadata(&paths.store).unwrap().permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&paths.store, readonly).unwrap();
        let refused = || {
            commit(&paths, UPDATED, |_| {
                panic!("refusal reached the mutation fence")
            })
        };
        let error = refused().unwrap_err();
        fs::set_permissions(&paths.store, permissions).unwrap();
        assert_eq!(error.2, READ_ONLY.2);

        let reader = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&paths.store)
            .unwrap();
        assert_eq!(refused().unwrap_err().1, LOCKED.1);
        drop(reader);
        assert_store(&paths, ORIGINAL);
    }
}
