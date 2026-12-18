use super::*;
use crate::user_cli::filesystem::{Identity, alias};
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
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_HANDLE_EOF, GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree,
    },
    Security::{
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorSacl, LABEL_SECURITY_INFORMATION,
        OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    },
    Storage::FileSystem::{
        CREATE_NEW, CreateFileW, DELETE, FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_NORMAL,
        FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo, FindClose,
        FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH, MoveFileExW, READ_CONTROL, SetFileInformationByHandle,
        WIN32_FIND_STREAM_DATA,
    },
};

#[path = "windows_dacl.rs"]
mod dacl;

const ACCESS: Problem = Problem(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("Could not read the Claude trust store's Windows access settings."),
    None,
);
const DACL_MISMATCH: Problem = Problem(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("Could not reproduce the Claude trust store's Windows DACL on the replacement."),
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
const STREAMS: Problem = Problem(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("The Claude trust store has alternate data streams."),
    None,
);
const LABEL: Problem = Problem(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("The Claude trust store has an explicit Windows integrity label."),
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
    fn read(file: &File, information: u32) -> Result<Self> {
        let mut descriptor = null_mut();
        // SAFETY: the live file handle and out pointer are valid through the call.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                information,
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

    fn access(&self, information: u32) -> Result<Vec<u16>> {
        let mut text = null_mut();
        let mut size = 0;
        // SAFETY: the descriptor and both out pointers are live.
        if unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                self.0,
                SDDL_REVISION_1,
                information,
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

fn access(file: &File, information: u32) -> Result<Vec<u16>> {
    Descriptor::read(file, information)?.access(information)
}

#[derive(Debug)]
pub(in crate::trust) struct Replacement {
    id: Identity,
    access: Vec<u16>,
}

impl Replacement {
    pub(in crate::trust) fn verify(&self, paths: &Paths, current: &FileSnapshot) -> Result<()> {
        let file = open(&paths.store).map_err(|_| VERIFY)?;
        let meta = file.metadata().map_err(|_| VERIFY)?;
        if current.id != self.id
            || !meta.is_file()
            || alias(&meta)
            || !paths::single_link(&file)
            || identity(&file).map_err(|_| VERIFY)? != self.id
            || access(&file, SECURITY).map_err(|_| VERIFY)? != self.access
        {
            return Err(VERIFY);
        }
        Ok(())
    }
}

pub(super) fn qualify(paths: &Paths) -> Result<()> {
    let source = open(&paths.store).map_err(|e| replacement_error(&e, CONFIG))?;
    qualify_file(&paths.store, &source)
}

fn qualify_file(path: &Path, file: &File) -> Result<()> {
    let meta = file.metadata().map_err(|_| CONFIG)?;
    if !meta.is_file() || alias(&meta) || !paths::single_link(file) {
        return Err(DRIFT);
    }
    if meta.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0 {
        return Err(ENCRYPTED);
    }
    require_unlabeled(file)?;

    let path = platform::wide_path(path);
    let mut stream = WIN32_FIND_STREAM_DATA::default();
    // SAFETY: the path is terminated and the output buffer has the required layout.
    let search = unsafe {
        FindFirstStreamW(
            path.as_ptr(),
            FindStreamInfoStandard,
            std::ptr::from_mut(&mut stream).cast(),
            0,
        )
    };
    if search == INVALID_HANDLE_VALUE {
        return if io::Error::last_os_error().raw_os_error() == Some(ERROR_HANDLE_EOF as i32) {
            Ok(())
        } else {
            Err(ACCESS)
        };
    }
    let unnamed = "::$DATA".encode_utf16().chain([0]).collect::<Vec<_>>();
    let named = !stream.cStreamName.starts_with(&unnamed);
    // SAFETY: the search handle and stream buffer are live.
    let next = unsafe { FindNextStreamW(search, std::ptr::from_mut(&mut stream).cast()) };
    let end = io::Error::last_os_error().raw_os_error() == Some(ERROR_HANDLE_EOF as i32);
    // SAFETY: FindFirstStreamW returned this search handle.
    unsafe { FindClose(search) };
    if named || next != 0 {
        Err(STREAMS)
    } else if end {
        Ok(())
    } else {
        Err(ACCESS)
    }
}

fn require_unlabeled(file: &File) -> Result<()> {
    let label = Descriptor::read(file, LABEL_SECURITY_INFORMATION)?;
    let (mut present, mut acl, mut defaulted) = (0, null_mut(), 0);
    // SAFETY: the ACL, if present, belongs to the live descriptor.
    if unsafe { GetSecurityDescriptorSacl(label.0, &mut present, &mut acl, &mut defaulted) } == 0 {
        return Err(ACCESS);
    }
    if present != 0 && !acl.is_null() && unsafe { (*acl).AceCount } != 0 {
        return Err(LABEL);
    }
    Ok(())
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: GetSecurityInfo allocated this descriptor with LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

struct Staged {
    store: PathBuf,
    path: PathBuf,
    file: File,
    owned: bool,
}

impl Staged {
    fn new(store: &Path, descriptor: Option<&platform::SecurityDescriptor>) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = store.parent().ok_or(CONFIG)?.join(format!(
            ".agent-subprocess-trust-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let wide = platform::wide_path(&path);
        let security = descriptor.map(platform::SecurityDescriptor::attributes);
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
        // SAFETY: CreateFileW returned a new owned handle.
        let file = unsafe { File::from_raw_handle(handle) };
        Ok(Self {
            store: store.into(),
            path,
            file,
            owned: true,
        })
    }

    fn protect_live_store(&self) -> Result<File> {
        let staged_id = identity(&self.file).map_err(|_| STAGE_CLEANUP_SKIPPED)?;
        let entry_id = match open_entry(&self.path) {
            Ok(file) => Some(identity(&file).map_err(|_| STAGE_CLEANUP_SKIPPED)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return Err(STAGE_CLEANUP_SKIPPED),
        };
        let live = open_entry(&self.store).map_err(|_| STAGE_CLEANUP_SKIPPED)?;
        let store_id = identity(&live).map_err(|_| STAGE_CLEANUP_SKIPPED)?;
        if staged_id == store_id || entry_id.as_ref() == Some(&store_id) {
            return Err(STAGE_CLEANUP_SKIPPED);
        }

        // Pin the verified live entry against replacement while marking the stage for removal.
        let store = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&self.store)
            .map_err(|_| STAGE_CLEANUP_SKIPPED)?;
        if identity(&store).map_err(|_| STAGE_CLEANUP_SKIPPED)? != store_id
            || alias(&store.metadata().map_err(|_| STAGE_CLEANUP_SKIPPED)?)
        {
            return Err(STAGE_CLEANUP_SKIPPED);
        }
        Ok(store)
    }

    fn remove(&mut self) -> Result<()> {
        if self.owned {
            let _store = self
                .protect_live_store()
                .inspect_err(|_| self.owned = false)?;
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

pub(in crate::trust) fn commit(
    paths: &Paths,
    bytes: &[u8],
    begin: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<()>,
) -> Result<Replacement> {
    replace(paths, begin, Staged::new, |file| {
        file.write_all(bytes)?;
        file.sync_all()
    })
}

fn replace(
    paths: &Paths,
    begin: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<()>,
    create: impl Fn(&Path, Option<&platform::SecurityDescriptor>) -> Result<Staged>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<Replacement> {
    let _parent = paths.open_parent()?;
    let source = open(&paths.store).map_err(|e| replacement_error(&e, CONFIG))?;
    qualify_file(&paths.store, &source)?;
    if source
        .metadata()
        .map_err(|_| CONFIG)?
        .permissions()
        .readonly()
    {
        return Err(READ_ONLY);
    }
    let original = paths.read_store()?;
    if identity(&source).map_err(|_| DRIFT)? != original.id {
        return Err(DRIFT);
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

    let original_descriptor = Descriptor::read(&source, SECURITY)?;
    let original_access = original_descriptor.access(SECURITY)?;
    let original_dacl = original_descriptor.access(DACL_SECURITY_INFORMATION)?;
    let mut staged = create(&paths.store, None)?;
    let stage_security = |stage: &Staged, inherited: bool| {
        let candidate = Descriptor::read(&stage.file, SECURITY)?;
        let security = candidate.access(SECURITY)?;
        let exact = security == original_access;
        if !(exact || inherited && dacl::no_broader(&original_descriptor, &candidate))
            || require_unlabeled(&stage.file).is_err()
            || open(&stage.path).is_err()
        {
            return Err(DACL_MISMATCH);
        }
        Ok(security)
    };
    let staged_access = match stage_security(&staged, true) {
        Ok(security) => security,
        Err(_) => {
            // Dispose of the empty inherited file before trying the original DACL.
            staged
                .remove()
                .map_err(|cleanup| with_cleanup(DACL_MISMATCH, cleanup))?;
            drop(staged);
            let sddl =
                String::from_utf16(original_dacl.strip_suffix(&[0]).unwrap_or(&original_dacl))
                    .map_err(|_| DACL_MISMATCH)?;
            let descriptor = platform::SecurityDescriptor::new(&sddl).map_err(|_| DACL_MISMATCH)?;
            staged = create(&paths.store, Some(&descriptor)).map_err(|_| DACL_MISMATCH)?;
            match stage_security(&staged, false) {
                Ok(security) => security,
                Err(problem) => {
                    staged
                        .remove()
                        .map_err(|cleanup| with_cleanup(problem, cleanup))?;
                    return Err(DACL_MISMATCH);
                }
            }
        }
    };
    let outcome = (|| {
        write(&mut staged.file).map_err(|_| VERIFY)?;
        let staged_id = identity(&staged.file).map_err(|_| VERIFY)?;
        let from = platform::wide_path(&staged.path);
        let to = platform::wide_path(&paths.store);
        begin(&mut || {
            qualify_file(&paths.store, &source)?;
            require_unlabeled(&staged.file).map_err(|_| DRIFT)?;
            if access(&source, SECURITY)? != original_access
                || access(&staged.file, SECURITY)? != staged_access
            {
                return Err(DRIFT);
            }
            let entry = open_entry(&staged.path).map_err(|_| DRIFT)?;
            if !paths::single_link(&entry) || identity(&entry).map_err(|_| DRIFT)? != staged_id {
                return Err(DRIFT);
            }
            if paths.read_store()? != original {
                return Err(DRIFT);
            }
            Ok(())
        })?;
        // Traditional Windows rename can refuse when the destination is open.
        drop(source);
        // SAFETY: both absolute paths are NUL-terminated. No cross-volume copy is allowed.
        if unsafe {
            MoveFileExW(
                from.as_ptr(),
                to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(replacement_error(&io::Error::last_os_error(), VERIFY));
        }
        staged.owned = false;
        Ok(Replacement {
            id: staged_id,
            access: staged_access,
        })
    })();
    match (outcome, staged.remove()) {
        (Err(problem), Err(cleanup)) => Err(with_cleanup(problem, cleanup)),
        (outcome, Ok(())) => outcome,
        (Ok(_), Err(cleanup)) => Err(cleanup),
    }
}

fn with_cleanup(mut problem: Problem, cleanup: Problem) -> Problem {
    problem.2 = Cow::Owned(format!("{} {}", problem.2, cleanup.2));
    problem
}

#[cfg(test)]
pub(in crate::trust) fn store_access(paths: &Paths) -> Result<Vec<u16>> {
    access(&open(&paths.store).map_err(|_| ACCESS)?, SECURITY)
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
        let original_access = access(&open(&paths.store).unwrap(), SECURITY).unwrap();
        commit(&paths, UPDATED, |check| check()).unwrap();
        assert_store(&paths, UPDATED);
        assert!(paths.read_store().unwrap().id != before.id);
        let after = access(&open(&paths.store).unwrap(), SECURITY).unwrap();
        assert_eq!(after, original_access);
    }

    #[test]
    fn windows_staging_failure_leaves_original() {
        let (_dir, paths) = fixture();
        let error = replace(
            &paths,
            |_| panic!("staging failure reached the mutation fence"),
            Staged::new,
            |file| {
                file.write_all(UPDATED)?;
                Err(io::Error::other("simulated flush error"))
            },
        )
        .unwrap_err();
        assert_eq!(error.1, VERIFY.1);
        assert_store(&paths, ORIGINAL);
    }

    #[test]
    fn windows_commit_fence_detects_concurrent_changes() {
        let (_dir, paths) = fixture();
        let concurrent = br#"{"concurrent":true}"#;
        let error = commit(&paths, UPDATED, |check| {
            fs::write(&paths.store, concurrent).unwrap();
            check()
        })
        .unwrap_err();
        assert_eq!(error.1, DRIFT.1);
        assert_store(&paths, concurrent);
    }

    #[test]
    fn windows_final_fence_refuses_a_replacement_with_identical_bytes() {
        let (_dir, paths) = fixture();
        let displaced = paths.profile.join("displaced");
        let before = paths.read_store().unwrap();
        let error = commit(&paths, UPDATED, |check| {
            fs::rename(&paths.store, &displaced).unwrap();
            fs::write(&paths.store, ORIGINAL).unwrap();
            check()
        })
        .unwrap_err();
        assert_eq!(error.1, DRIFT.1);
        assert!(paths.read_store().unwrap().id != before.id);
        assert_eq!(fs::read(&paths.store).unwrap(), ORIGINAL);
        assert_eq!(fs::read(&displaced).unwrap(), ORIGINAL);
        assert_eq!(fs::read_dir(&paths.profile).unwrap().count(), 2);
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
        assert!(!moved.exists());
    }

    fn protected_store(paths: &Paths, sddl: &str) {
        let acl = platform::SecurityDescriptor::new(sddl).unwrap();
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
    }

    #[test]
    fn windows_replacement_preserves_explicit_protected_dacl() {
        let (_dir, paths) = fixture();
        protected_store(&paths, "D:P(A;;FA;;;OW)(A;;FR;;;SY)");
        let before = access(&open(&paths.store).unwrap(), SECURITY).unwrap();
        commit(&paths, UPDATED, |check| check()).unwrap();
        assert_store(&paths, UPDATED);
        let after = access(&open(&paths.store).unwrap(), SECURITY).unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn windows_unreproducible_protected_dacl_refuses_before_writing() {
        let (_dir, paths) = fixture();
        protected_store(&paths, "D:P(A;;FA;;;OW)(A;;FR;;;SY)");
        let before = paths.read_store().unwrap();
        let original_access = store_access(&paths).unwrap();
        let copy_attempted = std::cell::Cell::new(false);
        let error = replace(
            &paths,
            |_| panic!("a mismatched DACL reached the mutation fence"),
            |store, descriptor| {
                copy_attempted.set(copy_attempted.get() || descriptor.is_some());
                // Simulate Windows accepting creation but returning its default inherited ACL.
                Staged::new(store, None)
            },
            |_| panic!("trust data reached a file with a mismatched DACL"),
        )
        .unwrap_err();
        assert!(copy_attempted.get());
        assert_eq!(error.1, DACL_MISMATCH.1);
        assert_eq!(error.2, DACL_MISMATCH.2);
        assert!(paths.read_store().unwrap() == before);
        assert_eq!(store_access(&paths).unwrap(), original_access);
        assert_store(&paths, ORIGINAL);
    }

    #[test]
    fn windows_replacement_accepts_narrower_inherited_dacl() {
        let (_dir, paths) = fixture();
        let inherited = store_access(&paths).unwrap();
        protected_store(
            &paths,
            "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)(A;;FR;;;AN)",
        );
        assert_ne!(store_access(&paths).unwrap(), inherited);
        replace(
            &paths,
            |check| check(),
            |store, descriptor| {
                assert!(descriptor.is_none(), "the inherited DACL should qualify");
                Staged::new(store, None)
            },
            |file| file.write_all(UPDATED),
        )
        .unwrap();
        assert_eq!(store_access(&paths).unwrap(), inherited);
        assert_store(&paths, UPDATED);
    }

    #[test]
    fn windows_preview_refuses_alternate_streams_and_integrity_labels() {
        let (_dir, paths) = fixture();
        let mut stream = paths.store.as_os_str().to_os_string();
        stream.push(":Zone.Identifier");
        fs::write(&stream, b"fixture").unwrap();
        assert_eq!(qualify(&paths).unwrap_err().2, STREAMS.2);
        fs::remove_file(&paths.store).unwrap();

        let descriptor = platform::SecurityDescriptor::new("S:(ML;;NW;;;LW)").unwrap();
        let wide = platform::wide_path(&paths.store);
        // SAFETY: the live descriptor and pathname remain valid through CreateFileW.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                0,
                &descriptor.attributes(),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        assert_ne!(handle, INVALID_HANDLE_VALUE);
        // SAFETY: a successful CreateFileW transferred ownership of the handle.
        drop(unsafe { File::from_raw_handle(handle) });
        assert_eq!(qualify(&paths).unwrap_err().2, LABEL.2);
    }

    #[test]
    fn windows_empty_stage_cleanup_needs_no_path_lookup() {
        let (_dir, paths) = fixture();
        let mut staged = Staged::new(&paths.store, None).unwrap();
        let moved = paths.profile.join("moved");
        assert_eq!(staged.file.metadata().unwrap().len(), 0);
        fs::rename(&staged.path, &moved).unwrap();
        assert_eq!(
            open_entry(&staged.path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        staged.remove().unwrap();
        drop(staged);
        assert_store(&paths, ORIGINAL);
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
