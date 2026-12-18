use super::*;
use crate::user_cli::filesystem::{Identity, alias};
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    },
    ptr::null_mut,
    sync::atomic::{AtomicU64, Ordering},
};
use windows_sys::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, ERROR_HANDLE_EOF, GENERIC_WRITE, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{
        CREATE_NEW, CreateFileW, DELETE, FILE_ATTRIBUTE_NORMAL, FILE_DISPOSITION_INFO,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo, FileRenameInfo, FindClose,
        FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard, GetFinalPathNameByHandleW,
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, SetFileInformationByHandle,
        WIN32_FIND_STREAM_DATA,
    },
};

const READ_ONLY: Problem = Problem::new(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("The Claude trust store is read-only or cannot be replaced with current access."),
    None,
);
const STREAMS: Problem = Problem::new(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("The Claude trust store has alternate data streams."),
    None,
);
const STAGE_CLEANUP: Problem = Problem::new(
    VERIFY.0,
    VERIFY.1,
    Cow::Borrowed("The private workspace trust staging file could not be removed."),
    None,
);

#[derive(Debug)]
pub(in crate::trust) struct Replacement {
    id: Identity,
}

impl Replacement {
    pub(in crate::trust) fn verify(&self, paths: &Paths, current: &FileSnapshot) -> Result<()> {
        let file = open(&paths.store).map_err(|_| VERIFY)?;
        let meta = file.metadata().map_err(|_| VERIFY)?;
        if current.id.as_ref() != Some(&self.id)
            || !meta.is_file()
            || alias(&meta)
            || paths::link_count(&file).map_err(|_| VERIFY)? != 1
            || identity(&file).map_err(|_| VERIFY)? != self.id
        {
            return Err(VERIFY);
        }
        Ok(())
    }
}

pub(super) fn qualify(paths: &Paths) -> Result<()> {
    if let Some(source) = open_source(paths)? {
        qualify_file(&paths.store, &source)?;
        probe_delete_access(&paths.store, &source)?;
    }
    Ok(())
}

fn open_source(paths: &Paths) -> Result<Option<File>> {
    match open(&paths.store) {
        Ok(source) => Ok(Some(source)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(replacement_error(&error, CONFIG)),
    }
}

fn qualify_file(path: &Path, file: &File) -> Result<()> {
    let meta = file.metadata().map_err(|_| CONFIG)?;
    if !meta.is_file() || alias(&meta) {
        return Err(DRIFT);
    }
    if meta.permissions().readonly() {
        return Err(READ_ONLY);
    }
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
            Err(UNQUALIFIED)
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
        Err(UNQUALIFIED)
    }
}

fn probe_delete_access(path: &Path, source: &File) -> Result<()> {
    // Probe delete sharing without marking the destination for deletion.
    let probe = OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|error| replacement_error(&error, VERIFY))?;
    if identity(source).map_err(|_| DRIFT)? != identity(&probe).map_err(|_| DRIFT)? {
        return Err(DRIFT);
    }
    Ok(())
}

struct Staged {
    store: PathBuf,
    path: PathBuf,
    file: File,
    owned: bool,
    existing_store: bool,
}

impl Staged {
    fn new(store: &Path, existing_store: bool) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = store.parent().ok_or(CONFIG)?.join(format!(
            ".agent-subprocess-trust-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let wide = platform::wide_path(&path);
        // For first publication, exclude other delete handles and rename by handle.
        let share = FILE_SHARE_READ | if existing_store { FILE_SHARE_DELETE } else { 0 };
        // Claude Code lets Windows assign the new file's owner and DACL.
        // SAFETY: the path is terminated and valid through the call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE | FILE_READ_ATTRIBUTES | DELETE,
                share,
                std::ptr::null(),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let error = io::Error::last_os_error();
            let refusal = replacement_error(&error, VERIFY);
            return Err(with_windows_error(
                refusal,
                "CreateFileW (staging)",
                error.raw_os_error().unwrap_or_default(),
            ));
        }
        // SAFETY: CreateFileW returned a new owned handle.
        let file = unsafe { File::from_raw_handle(handle) };
        Ok(Self {
            store: store.into(),
            path,
            file,
            owned: true,
            existing_store,
        })
    }

    fn protect_live_store(&self) -> Result<Option<File>> {
        let staged_id = identity(&self.file).map_err(|_| STAGE_CLEANUP_SKIPPED)?;
        // Pin the live entry against replacement while marking our handle for
        // removal. The stage's DACL or a swapped name may prevent reopening it.
        let store = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&self.store);
        if let Ok(store) = store {
            if identity(&store).map_err(|_| STAGE_CLEANUP_SKIPPED)? == staged_id {
                return Err(STAGE_CLEANUP_SKIPPED);
            }
            if !alias(&store.metadata().map_err(|_| STAGE_CLEANUP_SKIPPED)?) {
                return Ok(Some(store));
            }
        }
        // A missing or unreadable destination cannot prevent removal of a
        // stage that still has its original sibling name.
        let expected = platform::wide_path(&self.path);
        let mut current = vec![0; expected.len()];
        // SAFETY: the live handle and output buffer are valid. Zero requests
        // the normalized DOS path, the format used by wide_path.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                self.file.as_raw_handle(),
                current.as_mut_ptr(),
                current.len() as u32,
                0,
            )
        } as usize;
        if len != expected.len() - 1 || current != expected {
            return Err(STAGE_CLEANUP_SKIPPED);
        }
        Ok(None)
    }

    fn publish_new(&self, destination: &[u16]) -> io::Result<()> {
        let bytes = std::mem::size_of_val(destination);
        let size = std::mem::offset_of!(FILE_RENAME_INFO, FileName) + bytes;
        let mut buffer = vec![
            0usize;
            size.max(size_of::<FILE_RENAME_INFO>())
                .div_ceil(size_of::<usize>())
        ];
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: the aligned buffer holds the header and the full terminated path.
        // Zero initialization leaves ReplaceIfExists false and RootDirectory null.
        let renamed = unsafe {
            (*info).FileNameLength = (bytes - size_of::<u16>()) as u32;
            std::ptr::copy_nonoverlapping(
                destination.as_ptr(),
                std::ptr::addr_of_mut!((*info).FileName).cast(),
                destination.len(),
            );
            SetFileInformationByHandle(
                self.file.as_raw_handle(),
                FileRenameInfo,
                info.cast(),
                size as u32,
            )
        };
        if renamed == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn remove(&mut self) -> Result<()> {
        if self.owned {
            // A first-write stage excludes other rename handles until publication.
            let _store = if self.existing_store {
                self.protect_live_store()
                    .inspect_err(|_| self.owned = false)?
            } else {
                None
            };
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

fn with_windows_error(mut problem: Problem, call: &str, code: i32) -> Problem {
    problem.2 = Cow::Owned(format!(
        "{} {call} reported Windows error {code}.",
        problem.2
    ));
    problem
}

pub(in crate::trust) fn commit(
    paths: &Paths,
    bytes: &[u8],
    begin: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<()>,
) -> Result<Replacement> {
    replace(paths, begin, |file| {
        file.write_all(bytes)?;
        file.sync_all()
    })
}

fn replace(
    paths: &Paths,
    begin: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<()>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<Replacement> {
    let _parent = paths.open_parent()?;
    let source = open_source(paths)?;
    let original = paths.read_store()?;
    if let Some(source) = &source {
        qualify_file(&paths.store, source)?;
        probe_delete_access(&paths.store, source)?;
        if Some(identity(source).map_err(|_| DRIFT)?) != original.id {
            return Err(DRIFT);
        }
    } else if original.id.is_some() {
        return Err(DRIFT);
    }

    let mut staged = Staged::new(&paths.store, source.is_some())?;
    let outcome = (|| {
        write(&mut staged.file).map_err(|_| VERIFY)?;
        let staged_id = identity(&staged.file).map_err(|_| VERIFY)?;
        let from = platform::wide_path(&staged.path);
        let to = platform::wide_path(&paths.store);
        begin(&mut || {
            paths.recheck_selection()?;
            if let Some(source) = &source {
                qualify_file(&paths.store, source)?;
            }
            let entry = open_entry(&staged.path).map_err(|_| DRIFT)?;
            if paths::link_count(&entry).map_err(|_| DRIFT)? != 1
                || identity(&entry).map_err(|_| DRIFT)? != staged_id
            {
                return Err(DRIFT);
            }
            if paths.read_store()? != original {
                return Err(DRIFT);
            }
            Ok(())
        })?;
        if source.is_none() {
            staged
                .publish_new(&to)
                .map_err(|error| replacement_error(&error, VERIFY))?;
            staged.owned = false;
            return Ok(Replacement { id: staged_id });
        }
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
        Ok(Replacement { id: staged_id })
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
    fn windows_preview_leaves_store_and_directory_unchanged() {
        let (_dir, paths) = fixture();
        let original = paths.read_store().unwrap();
        qualify(&paths).unwrap();
        assert!(paths.read_store().unwrap() == original);
        assert_store(&paths, ORIGINAL);
        let replacement = commit(&paths, UPDATED, |check| check()).unwrap();
        let current = paths.read_store().unwrap();
        assert!(current.id != original.id);
        replacement.verify(&paths, &current).unwrap();
        assert_store(&paths, UPDATED);
    }

    #[test]
    fn windows_first_write_is_atomic_and_refusal_cleans_staging() {
        let (_dir, paths) = fixture();
        fs::remove_file(&paths.store).unwrap();
        qualify(&paths).unwrap();
        assert!(!paths.store.exists());
        let error = replace(
            &paths,
            |_| panic!("failed staging reached the fence"),
            |_| Err(io::Error::other("simulated write error")),
        )
        .unwrap_err();
        assert_eq!(error.1, VERIFY.1);
        assert_eq!(fs::read_dir(&paths.profile).unwrap().count(), 0);
        let replacement = commit(&paths, UPDATED, |check| check()).unwrap();
        replacement
            .verify(&paths, &paths.read_store().unwrap())
            .unwrap();
        assert_store(&paths, UPDATED);
    }

    #[test]
    fn windows_first_publication_keeps_a_competing_store() {
        let (_dir, paths) = fixture();
        fs::remove_file(&paths.store).unwrap();
        let mut stage = Staged::new(&paths.store, false).unwrap();
        stage.file.write_all(UPDATED).unwrap();
        fs::write(&paths.store, ORIGINAL).unwrap();
        assert!(
            stage
                .publish_new(&platform::wide_path(&paths.store))
                .is_err()
        );
        stage.remove().unwrap();
        drop(stage);
        assert_store(&paths, ORIGINAL);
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

    #[test]
    fn windows_preview_and_apply_refuse_alternate_streams() {
        let (_dir, paths) = fixture();
        let mut stream = paths.store.as_os_str().to_os_string();
        stream.push(":Zone.Identifier");
        fs::write(&stream, b"fixture").unwrap();
        assert_eq!(qualify(&paths).unwrap_err().2, STREAMS.2);
        let refusal = commit(&paths, UPDATED, |_| {
            panic!("stream reached the mutation fence")
        });
        assert_eq!(refusal.unwrap_err().2, STREAMS.2);
        assert_eq!(fs::read(&stream).unwrap(), b"fixture");
        assert_store(&paths, ORIGINAL);
    }

    #[test]
    fn windows_replacing_a_hard_linked_store_keeps_the_other_file() {
        let (_dir, paths) = fixture();
        let other_name = paths.profile.join("linked-store");
        fs::hard_link(&paths.store, &other_name).unwrap();
        qualify(&paths).unwrap();
        assert_eq!(paths.read_store().unwrap().links, 2);
        commit(&paths, UPDATED, |check| check()).unwrap();
        assert_eq!(fs::read(other_name).unwrap(), ORIGINAL);
        assert_eq!(fs::read(&paths.store).unwrap(), UPDATED);
        assert_eq!(fs::read_dir(&paths.profile).unwrap().count(), 2);
    }

    #[test]
    fn windows_empty_stage_cleanup_needs_no_path_lookup() {
        let (_dir, paths) = fixture();
        let mut staged = Staged::new(&paths.store, true).unwrap();
        let moved = paths.profile.join("moved");
        assert_eq!(staged.file.metadata().unwrap().len(), 0);
        fs::rename(&staged.path, &moved).unwrap();
        assert_eq!(
            open_entry(&staged.path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        fs::create_dir(&staged.path).unwrap();
        let substitute = staged.path.clone();
        staged.remove().unwrap();
        drop(staged);
        fs::remove_dir(substitute).unwrap();
        assert_store(&paths, ORIGINAL);
    }

    #[test]
    fn windows_readonly_or_locked_store_refuses_preview_and_apply() {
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
        assert_eq!(qualify(&paths).unwrap_err().2, READ_ONLY.2);
        assert_eq!(refused().unwrap_err().2, READ_ONLY.2);
        assert_store(&paths, ORIGINAL);
        fs::set_permissions(&paths.store, permissions).unwrap();

        let reader = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&paths.store)
            .unwrap();
        assert_eq!(refused().unwrap_err().1, LOCKED.1);
        assert_eq!(qualify(&paths).unwrap_err().1, LOCKED.1);
        drop(reader);
        assert_store(&paths, ORIGINAL);
    }

    #[test]
    fn windows_cleanup_removes_sibling_when_the_store_disappears_or_is_locked() {
        let (_dir, paths) = fixture();
        let mut staged = Staged::new(&paths.store, true).unwrap();
        fs::remove_file(&paths.store).unwrap();
        staged.remove().unwrap();
        drop(staged);
        assert_eq!(fs::read_dir(&paths.profile).unwrap().count(), 0);

        fs::write(&paths.store, ORIGINAL).unwrap();
        let mut staged = Staged::new(&paths.store, true).unwrap();
        let locked = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&paths.store)
            .unwrap();
        staged.remove().unwrap();
        drop(staged);
        drop(locked);
        assert_store(&paths, ORIGINAL);
    }
}
