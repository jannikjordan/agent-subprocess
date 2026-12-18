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

const ACCESS: Problem = Problem::new(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("Could not read the Claude trust store's Windows access settings."),
    None,
);
const DACL_MISMATCH: Problem = Problem::new(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed(
        "The Windows replacement DACL could not be verified to preserve or narrow store access.",
    ),
    None,
);
const INHERITANCE_MISMATCH: Problem = Problem::new(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("Explicit Windows ACEs or DACL inheritance protection changed."),
    None,
);
const OWNER_MISMATCH: Problem = Problem::new(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed(
        "Windows assigned the replacement a different owner. Its DACL could not be verified to prevent new access.",
    ),
    None,
);
const READ_ONLY: Problem = Problem::new(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("The Claude trust store is read-only or cannot be replaced with current access."),
    None,
);
const ENCRYPTED: Problem = Problem::new(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("The Claude trust store is encrypted and cannot be safely replaced."),
    None,
);
const STREAMS: Problem = Problem::new(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("The Claude trust store has alternate data streams."),
    None,
);
const LABEL: Problem = Problem::new(
    UNQUALIFIED.0,
    UNQUALIFIED.1,
    Cow::Borrowed("The Claude trust store has an explicit Windows integrity label."),
    None,
);
const STAGE_CLEANUP: Problem = Problem::new(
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
            return Err(with_windows_error(ACCESS, "GetSecurityInfo", status as i32));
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
            return Err(with_windows_error(
                ACCESS,
                "ConvertSecurityDescriptorToStringSecurityDescriptorW",
                io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or_default(),
            ));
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
    let mut prepared = prepare(paths, Staged::new)?;
    prepared.staged.remove()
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
                GENERIC_WRITE | READ_CONTROL | FILE_READ_ATTRIBUTES | DELETE,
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
            let error = io::Error::last_os_error();
            let refusal = replacement_error(&error, ACCESS);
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
    let Prepared {
        _parent,
        source,
        original,
        original_access,
        mut staged,
        staged_access,
    } = prepare(paths, create)?;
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

struct Prepared {
    _parent: File,
    source: File,
    original: FileSnapshot,
    original_access: Vec<u16>,
    staged: Staged,
    staged_access: Vec<u16>,
}

fn prepare(
    paths: &Paths,
    create: impl Fn(&Path, Option<&platform::SecurityDescriptor>) -> Result<Staged>,
) -> Result<Prepared> {
    let parent = paths.open_parent()?;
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
    let copied = sddl(&original_access)?;
    let mut restricted = sddl(&original_descriptor.access(DACL_SECURITY_INFORMATION)?)?;
    // Let Windows assign the owner. An OW deny suppresses implicit owner
    // rights without denying the rights the writer needs. Check the applied
    // ACL because the filesystem may merge inherited ACEs into the copy.
    if !restricted.ends_with("NO_ACCESS_CONTROL") {
        let first_ace = restricted.find('(').unwrap_or(restricted.len());
        restricted.insert_str(first_ace, "(D;;WO;;;OW)");
    }
    let protected = dacl::protected(&original_descriptor)?;
    let candidates = [
        ("Inherited", None),
        ("Copied owner and DACL", Some(copied.as_str())),
        (
            "Default owner with restricted DACL",
            Some(restricted.as_str()),
        ),
    ];
    let mut diagnostics = Vec::new();
    let mut refusal = DACL_MISMATCH;
    for (name, sddl) in candidates {
        let stage = (|| {
            let descriptor = sddl
                .map(platform::SecurityDescriptor::new)
                .transpose()
                .map_err(|error| {
                    with_windows_error(
                        ACCESS,
                        "ConvertStringSecurityDescriptorToSecurityDescriptorW",
                        error.raw_os_error().unwrap_or_default(),
                    )
                })?;
            if let Some(descriptor) = &descriptor
                && !protected
            {
                // SAFETY: this candidate descriptor is owned here and is not shared.
                unsafe { dacl::remove_inherited(descriptor.attributes().lpSecurityDescriptor) }?;
            }
            create(&paths.store, descriptor.as_ref())
        })();
        let mut staged = match stage {
            Ok(staged) => staged,
            Err(error) => {
                diagnostics.push(format!("{name}: {}", error.2));
                refusal = error;
                continue;
            }
        };
        match stage_security(&original_descriptor, &original_access, &staged) {
            Ok(staged_access) => {
                return Ok(Prepared {
                    _parent: parent,
                    source,
                    original,
                    original_access,
                    staged,
                    staged_access,
                });
            }
            Err(problem) => {
                diagnostics.push(format!("{name}: {}", problem.2));
                if let Err(cleanup) = staged.remove() {
                    return Err(with_cleanup(problem, cleanup).with_staging_attempts(diagnostics));
                }
                refusal = problem;
            }
        }
    }
    Err(refusal.with_staging_attempts(diagnostics))
}

fn sddl(access: &[u16]) -> Result<String> {
    String::from_utf16(access.strip_suffix(&[0]).unwrap_or(access)).map_err(|_| DACL_MISMATCH)
}

fn stage_security(original: &Descriptor, access: &[u16], stage: &Staged) -> Result<Vec<u16>> {
    let candidate = Descriptor::read(&stage.file, SECURITY)?;
    let security = dacl::replacement_access(original, access, &candidate)?;
    require_unlabeled(&stage.file)?;
    let reopened = open(&stage.path).map_err(|error| {
        with_windows_error(
            ACCESS,
            "CreateFileW (staging readback)",
            error.raw_os_error().unwrap_or_default(),
        )
    })?;
    if identity(&reopened).map_err(|_| DRIFT)? != identity(&stage.file).map_err(|_| DRIFT)? {
        return Err(DRIFT);
    }
    Ok(security)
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
    use std::{fs, os::windows::io::OwnedHandle};
    use windows_sys::Win32::{
        Security::{
            Authorization::SetNamedSecurityInfoW, CheckTokenMembership, CreateRestrictedToken,
            CreateWellKnownSid, DISABLE_MAX_PRIVILEGE, GetSecurityDescriptorDacl,
            GetTokenInformation, ImpersonateLoggedOnUser, RevertToSelf, SID_AND_ATTRIBUTES,
            SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_DUPLICATE, TOKEN_OWNER, TOKEN_QUERY,
            TOKEN_USER, TokenOwner, TokenUser, WinBuiltinAdministratorsSid,
        },
        Storage::FileSystem::{CreateDirectoryW, FILE_EXECUTE, WRITE_DAC},
    };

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
    fn windows_replacement_with_administrators_deny_only() {
        let mut sid = [0u32; 17];
        let mut sid_size = size_of_val(&sid) as u32;
        let sid_pointer = sid.as_mut_ptr().cast();
        let admin_enabled = || {
            let mut member = 0;
            // SAFETY: the SID is initialized below and the out parameter is live.
            assert_ne!(
                unsafe { CheckTokenMembership(null_mut(), sid_pointer, &mut member) },
                0
            );
            member != 0
        };
        // SAFETY: the output buffer is aligned and can hold a maximum-length SID.
        assert_ne!(
            unsafe {
                CreateWellKnownSid(
                    WinBuiltinAdministratorsSid,
                    null_mut(),
                    sid_pointer,
                    &mut sid_size,
                )
            },
            0
        );
        if !admin_enabled() {
            let reason = "The filtered-token test requires an enabled Administrators SID before restriction.";
            assert_ne!(
                std::env::var("AGENT_SUBPROCESS_REQUIRE_FILTERED_TOKEN_TEST")
                    .as_deref()
                    .ok(),
                Some("1"),
                "{reason}",
            );
            eprintln!("Skipping the filtered-token test because Administrators is disabled.");
            return;
        }

        let dir = TemporaryDirectory::for_test();
        let workspace = dir.path().join("workspace");
        let profile = dir.path().join("profile");
        fs::create_dir(&workspace).unwrap();
        // The account can manage the directory. Its inherited file grant is
        // FR | FW | FX | DELETE, which omits WRITE_DAC.
        const PARENT_ALLOWS: &str =
            "(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;FA;;;AU)(A;OIIO;FRFWFXSD;;;AU)";
        let security =
            platform::SecurityDescriptor::new(&format!("D:P(D;OIIO;0x20;;;AU){PARENT_ALLOWS}"))
                .unwrap();
        let wide = platform::wide_path(&profile);
        // SAFETY: the path and security attributes live through creation.
        assert_ne!(
            unsafe { CreateDirectoryW(wide.as_ptr(), &security.attributes()) },
            0
        );
        let paths = Paths::new(&workspace, dir.path(), profile, ".claude.json").unwrap();
        fs::write(&paths.store, ORIGINAL).unwrap();
        create_store(&paths, "O:BAD:(D;;0x20;;;AU)");
        let original = Descriptor::read(&open(&paths.store).unwrap(), SECURITY).unwrap();
        let original_access = original.access(SECURITY).unwrap();

        let process =
            platform::process_token(TOKEN_ADJUST_DEFAULT | TOKEN_DUPLICATE | TOKEN_QUERY).unwrap();
        let disable = SID_AND_ATTRIBUTES {
            Sid: sid_pointer,
            Attributes: 0,
        };
        let mut restricted = null_mut();
        // SAFETY: the token, SID array and out pointer are valid through the call.
        assert_ne!(
            unsafe {
                CreateRestrictedToken(
                    process.as_raw_handle(),
                    DISABLE_MAX_PRIVILEGE,
                    1,
                    &disable,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    &mut restricted,
                )
            },
            0
        );
        // SAFETY: the API returned an independent owned token handle.
        let restricted = unsafe { OwnedHandle::from_raw_handle(restricted) };
        let mut user_info = [0usize; 32];
        let mut needed = 0;
        // SAFETY: the aligned buffer holds TOKEN_USER and the copied SID.
        assert_ne!(
            unsafe {
                GetTokenInformation(
                    process.as_raw_handle(),
                    TokenUser,
                    user_info.as_mut_ptr().cast(),
                    size_of_val(&user_info) as u32,
                    &mut needed,
                )
            },
            0
        );
        // SAFETY: GetTokenInformation initialized TOKEN_USER and its SID pointer.
        let owner = TOKEN_OWNER {
            Owner: unsafe { (*user_info.as_ptr().cast::<TOKEN_USER>()).User.Sid },
        };
        // SAFETY: the token and owner SID are live. Match a UAC limited token's default owner.
        assert_ne!(
            unsafe {
                SetTokenInformation(
                    restricted.as_raw_handle(),
                    TokenOwner,
                    std::ptr::from_ref(&owner).cast(),
                    size_of::<TOKEN_OWNER>() as u32,
                )
            },
            0
        );
        struct Revert;
        impl Drop for Revert {
            fn drop(&mut self) {
                // SAFETY: restore this test thread's original security context.
                assert_ne!(unsafe { RevertToSelf() }, 0);
            }
        }
        // SAFETY: the handle is valid and the guard rolls back thread impersonation.
        assert_ne!(
            unsafe { ImpersonateLoggedOnUser(restricted.as_raw_handle()) },
            0
        );
        let _revert = Revert;
        assert!(!admin_enabled());

        let mut inherited = Staged::new(&paths.store, None).unwrap();
        let open_with = |path: &Path, rights| {
            OpenOptions::new()
                .access_mode(rights)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
        };
        // Windows grants WRITE_DAC to the new owner even with no allow ACE for it.
        drop(open_with(&inherited.path, WRITE_DAC).unwrap());
        assert_eq!(
            stage_security(&original, &original_access, &inherited)
                .unwrap_err()
                .2,
            OWNER_MISMATCH.2
        );
        inherited.remove().unwrap();
        drop(inherited);
        qualify(&paths).unwrap();
        assert_store(&paths, ORIGINAL);
        assert_eq!(store_access(&paths).unwrap(), original_access);
        commit(&paths, UPDATED, |check| check()).unwrap();
        assert_store(&paths, UPDATED);
        let narrowed = Descriptor::read(&open(&paths.store).unwrap(), SECURITY).unwrap();
        assert_ne!(
            original.access(OWNER_SECURITY_INFORMATION).unwrap(),
            narrowed.access(OWNER_SECURITY_INFORMATION).unwrap()
        );
        dacl::replacement_access(&original, &original_access, &narrowed).unwrap();
        assert_eq!(
            open_with(&paths.store, WRITE_DAC)
                .unwrap_err()
                .raw_os_error(),
            Some(ERROR_ACCESS_DENIED as i32),
        );

        commit(&paths, ORIGINAL, |check| check()).unwrap();
        assert_store(&paths, ORIGINAL);
        assert_eq!(
            store_access(&paths).unwrap(),
            narrowed.access(SECURITY).unwrap()
        );

        let control = paths.profile.join("inheritance-control");
        fs::write(&control, b"").unwrap();
        for path in [&control, &paths.store] {
            assert_eq!(
                open_with(path, FILE_EXECUTE).unwrap_err().raw_os_error(),
                Some(ERROR_ACCESS_DENIED as i32)
            );
        }
        let parent_dacl =
            platform::SecurityDescriptor::new(&format!("D:P{PARENT_ALLOWS}")).unwrap();
        let (mut present, mut acl, mut defaulted) = (0, null_mut(), 0);
        // SAFETY: the live descriptor owns the DACL returned through the out pointer.
        assert_ne!(
            unsafe {
                GetSecurityDescriptorDacl(
                    parent_dacl.attributes().lpSecurityDescriptor,
                    &mut present,
                    &mut acl,
                    &mut defaulted,
                )
            },
            0
        );
        assert_ne!(present, 0);
        assert!(!acl.is_null());
        // SAFETY: the path and ACL remain live through the call and propagation.
        assert_eq!(
            unsafe {
                SetNamedSecurityInfoW(
                    wide.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    acl,
                    null_mut(),
                )
            },
            0
        );
        drop(open_with(&control, FILE_EXECUTE).unwrap());
        assert_eq!(
            open_with(&paths.store, FILE_EXECUTE)
                .unwrap_err()
                .raw_os_error(),
            Some(ERROR_ACCESS_DENIED as i32)
        );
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

    fn create_store(paths: &Paths, sddl: &str) {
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
        create_store(&paths, "D:P(A;;FA;;;OW)(A;;FR;;;SY)");
        let before = access(&open(&paths.store).unwrap(), SECURITY).unwrap();
        commit(&paths, UPDATED, |check| check()).unwrap();
        assert_store(&paths, UPDATED);
        let after = access(&open(&paths.store).unwrap(), SECURITY).unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn windows_unreproducible_protected_dacl_refuses_before_writing() {
        let (_dir, paths) = fixture();
        create_store(&paths, "D:P(A;;FA;;;OW)(A;;FR;;;SY)");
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
        assert_eq!(error.2, INHERITANCE_MISMATCH.2);
        assert_eq!(
            error.4.unwrap(),
            [
                format!("Inherited: {}", INHERITANCE_MISMATCH.2),
                format!("Copied owner and DACL: {}", INHERITANCE_MISMATCH.2),
                format!(
                    "Default owner with restricted DACL: {}",
                    INHERITANCE_MISMATCH.2
                ),
            ]
        );
        assert!(paths.read_store().unwrap() == before);
        assert_eq!(store_access(&paths).unwrap(), original_access);
        assert_store(&paths, ORIGINAL);
    }

    #[test]
    fn windows_replacement_keeps_explicit_aces_alongside_inheritance() {
        let (_dir, paths) = fixture();
        let inherited = store_access(&paths).unwrap();
        create_store(&paths, "D:(A;;FR;;;AN)");
        let before = store_access(&paths).unwrap();
        assert_ne!(before, inherited);
        commit(&paths, UPDATED, |check| check()).unwrap();
        assert_eq!(store_access(&paths).unwrap(), before);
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
        assert_eq!(qualify(&paths).unwrap_err().2, error.2);
        fs::set_permissions(&paths.store, permissions).unwrap();
        assert_eq!(error.2, READ_ONLY.2);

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
}
