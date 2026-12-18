use crate::platform;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{size_of, size_of_val};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr::{addr_of, null_mut};
use windows_sys::Win32::Foundation::{
    GENERIC_EXECUTE, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetTokenInformation, INHERIT_ONLY_ACE, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSID, SID,
    SID_IDENTIFIER_AUTHORITY, TOKEN_QUERY, TOKEN_USER, TokenUser, WinAuthenticatedUserSid,
    WinBuiltinAdministratorsSid, WinBuiltinUsersSid, WinCreatorOwnerRightsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, FILE_ADD_SUBDIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_EXECUTE,
    FILE_GENERIC_READ, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW,
    GetVolumePathNameW, OPEN_ALWAYS, QueryDosDeviceW, READ_CONTROL,
};
use windows_sys::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;
use windows_sys::Win32::UI::Shell::{FOLDERID_LocalAppData, FOLDERID_Windows};

#[repr(C)]
struct ServiceSid {
    sid: SID,
    service: [u32; 5],
}

// The Windows Modules Installer service SID, not a local account name.
// https://learn.microsoft.com/en-us/archive/msdn-magazine/2008/november/access-control-understanding-windows-file-and-registry-permissions
static TRUSTED_INSTALLER: ServiceSid = ServiceSid {
    sid: SID {
        Revision: 1,
        SubAuthorityCount: 6,
        IdentifierAuthority: SID_IDENTIFIER_AUTHORITY {
            Value: [0, 0, 0, 0, 0, 5],
        },
        SubAuthority: [80],
    },
    service: [956008885, 3418522649, 1831038044, 1853292631, 2271478464],
};

pub(crate) fn drive_letter(path: &Path) -> Option<u8> {
    let Component::Prefix(prefix) = path.components().next()? else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) if path.is_absolute() => {
            Some(letter.to_ascii_uppercase())
        }
        _ => None,
    }
}

fn volume_root(path: &Path) -> Option<&Path> {
    drive_letter(path)?;
    path.ancestors().last()
}

fn is_substituted_target(target: &[u16]) -> bool {
    target.starts_with(&b"\\??\\".map(u16::from))
}

fn mapped_drive(path: &Path, buffer: &mut [u16]) -> Option<u8> {
    let drive = drive_letter(path)?;
    let device = [u16::from(drive), u16::from(b':'), 0];
    // SAFETY: device is NUL-terminated and the output buffer has the given length.
    let count =
        unsafe { QueryDosDeviceW(device.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
    // QueryDosDeviceW lists the active mapping first, before any old mappings.
    if count == 0 || buffer[0] == 0 || is_substituted_target(&buffer[..count as usize]) {
        return None;
    }

    Some(drive)
}

pub(crate) fn verified_drive(path: &Path) -> Option<u8> {
    mapped_drive(path, &mut vec![0; 32_768])
}

pub(crate) fn verified_volume_root(path: &Path) -> Option<&Path> {
    let mut buffer = vec![0u16; 32_768];
    let drive = mapped_drive(path, &mut buffer)?;
    let wide_path = platform::wide_path(path);
    // SAFETY: the path is NUL-terminated and the output buffer has the given length.
    if unsafe { GetVolumePathNameW(wide_path.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) }
        == 0
    {
        return None;
    }
    // SAFETY: a successful volume lookup writes a NUL-terminated root path.
    let mount = unsafe { platform::wide_string(buffer.as_ptr()) };
    let mount = Path::new(&mount);
    if drive_letter(mount) != Some(drive) || mount.parent().is_some() {
        return None;
    }
    // SAFETY: the buffer still contains the NUL-terminated volume root.
    if unsafe { GetDriveTypeW(buffer.as_ptr()) } != DRIVE_FIXED {
        return None;
    }
    // Walk the original path so even same-volume reparse points are checked.
    volume_root(path)
}

fn default_profile_container(path: &Path) -> bool {
    if path.ancestors().nth(2).is_some() {
        return false;
    }
    platform::known_folder(&FOLDERID_Windows)
        .as_deref()
        .and_then(volume_root)
        .is_some_and(|root| {
            [root.to_path_buf(), root.join("Users")]
                .iter()
                .any(|container| path.as_os_str().eq_ignore_ascii_case(container.as_os_str()))
        })
}

/// Resolve the sandbox alias in this machine's account database only.
fn codex_sandbox_sid() -> io::Result<Vec<usize>> {
    use windows_sys::Win32::Security::{LookupAccountNameW, SidTypeAlias};
    use windows_sys::Win32::System::WindowsProgramming::GetComputerNameW;

    let mut machine = [0u16; 256];
    let mut machine_len = machine.len() as u32;
    // SAFETY: the name buffer is writable and its length is supplied in UTF-16 units.
    if unsafe { GetComputerNameW(machine.as_mut_ptr(), &mut machine_len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let machine = &machine[..machine_len as usize];
    let name = machine
        .iter()
        .copied()
        .chain(r"\CodexSandboxUsers".encode_utf16())
        .chain([0])
        .collect::<Vec<_>>();
    let mut sid = vec![0usize; 18];
    let mut sid_len = size_of_val(sid.as_slice()) as u32;
    let mut domain = [0u16; 256];
    let mut domain_len = domain.len() as u32;
    let mut use_kind = 0;
    // SAFETY: the account name is NUL terminated and both output buffers have the given sizes.
    if unsafe {
        LookupAccountNameW(
            std::ptr::null(),
            name.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut sid_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut use_kind,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let domain = domain.split(|unit| *unit == 0).next().unwrap_or_default();
    if use_kind != SidTypeAlias
        || !String::from_utf16_lossy(machine)
            .eq_ignore_ascii_case(&String::from_utf16_lossy(domain))
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(sid)
}

pub(crate) struct Namespace(Vec<usize>);

impl Namespace {
    pub(super) fn account_paths() -> Option<(PathBuf, PathBuf)> {
        let base = platform::account_known_folder(&FOLDERID_LocalAppData)?;
        let relative = super::CLAIM_DIRECTORY_COMPONENTS
            .into_iter()
            .collect::<PathBuf>();
        let claim_path = base.join(relative);
        Some((verified_volume_root(&claim_path)?.to_path_buf(), base))
    }

    pub(crate) fn new() -> io::Result<Self> {
        let token = platform::process_token(TOKEN_QUERY)?;
        // Aligned storage for TOKEN_USER and the SID it points into.
        let mut data = vec![0usize; 32];
        let mut needed = 0;
        // SAFETY: the token and buffer remain valid throughout the call.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                data.as_mut_ptr().cast(),
                size_of_val(data.as_slice()) as u32,
                &mut needed,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(data))
    }

    fn user(&self) -> PSID {
        // SAFETY: TokenUser initialized the structure and the SID in this allocation.
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    pub(crate) fn descriptor(&self, flags: &str) -> io::Result<platform::SecurityDescriptor> {
        let mut sid = null_mut();
        // SAFETY: the token SID and out pointer are valid.
        if unsafe { ConvertSidToStringSidW(self.user(), &mut sid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: success returned a NUL-terminated string owned by LocalFree.
        let name = unsafe { platform::wide_string(sid) }
            .to_string_lossy()
            .into_owned();
        unsafe { LocalFree(sid.cast()) };
        platform::SecurityDescriptor::new(&format!("O:{name}D:P(A;{flags};FA;;;{name})"))
    }

    pub(crate) fn create_directory(&self, path: &Path) -> io::Result<()> {
        let descriptor = self.descriptor("OICI")?;
        let path = platform::wide_path(path);
        // SAFETY: the path and security attributes remain alive through this call.
        if unsafe { CreateDirectoryW(path.as_ptr(), &descriptor.attributes()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(crate) fn verify_directory(&self, path: &Path, private: bool) -> io::Result<()> {
        let file = OpenOptions::new()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        self.verify(&file, true, private, default_profile_container(path))
    }

    pub(crate) fn open_file(&self, path: &Path) -> io::Result<File> {
        let descriptor = self.descriptor("")?;
        let path = platform::wide_path(path);
        // SAFETY: the path and descriptor stay alive and a successful handle is ours.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                &descriptor.attributes(),
                OPEN_ALWAYS,
                FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_handle(handle) };
        self.verify(&file, false, true, false)?;
        Ok(file)
    }

    fn verify(
        &self,
        file: &File,
        directory: bool,
        private: bool,
        default_container: bool,
    ) -> io::Result<()> {
        let info = file.metadata()?;
        if info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || if directory {
                !info.is_dir()
            } else {
                !info.is_file() || info.len() != 0
            }
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.verify_acl(file, private, default_container, |_| true)
    }

    pub(crate) fn verify_acl(
        &self,
        file: &File,
        private: bool,
        default_container: bool,
        descriptor_check: impl FnOnce(windows_sys::Win32::Security::PSECURITY_DESCRIPTOR) -> bool,
    ) -> io::Result<()> {
        Self::inspect_acl(
            file,
            |owner, acl| {
                // SAFETY: both pointers are valid for the duration of this callback.
                unsafe {
                    self.trusted(owner, private) && self.safe_acl(acl, private, default_container)
                }
            },
            descriptor_check,
        )
    }

    fn inspect_acl(
        file: &File,
        allowed: impl FnOnce(PSID, *const ACL) -> bool,
        descriptor_check: impl FnOnce(windows_sys::Win32::Security::PSECURITY_DESCRIPTOR) -> bool,
    ) -> io::Result<()> {
        let (mut owner, mut acl, mut descriptor) = (null_mut(), null_mut(), null_mut());
        // SAFETY: the handle and out pointers are valid. Both outputs point into descriptor.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let allowed = allowed(owner, acl) && descriptor_check(descriptor);
        unsafe { LocalFree(descriptor) };
        if !allowed {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    pub(crate) fn verify_codex_profile_readers(
        &self,
        profile: &Path,
        store: &Path,
    ) -> io::Result<()> {
        let sid = codex_sandbox_sid()?;
        self.verify_codex_reader_acl(profile, store, sid.as_ptr().cast_mut().cast())
    }

    fn verify_codex_reader_acl(
        &self,
        profile: &Path,
        store: &Path,
        sandbox: PSID,
    ) -> io::Result<()> {
        use windows_sys::Win32::Security::{
            CONTAINER_INHERIT_ACE, INHERITED_ACE, OBJECT_INHERIT_ACE,
        };
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
        for (path, directory) in [(profile, true), (store, false)] {
            let file = OpenOptions::new()
                .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)?;
            let info = file.metadata()?;
            if info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || if directory {
                    !info.is_dir()
                } else {
                    !info.is_file()
                }
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Self::inspect_acl(
                &file,
                |owner, acl| {
                    // SAFETY: the callback borrows the security descriptor that owns these records.
                    unsafe {
                        if !self.trusted(owner, true)
                            || acl.is_null()
                            || EqualSid(owner, sandbox) != 0
                        {
                            return false;
                        }
                        let mut group_seen = false;
                        for index in 0..u32::from((*acl).AceCount) {
                            let mut raw = null_mut::<c_void>();
                            if GetAce(acl, index, &mut raw) == 0 {
                                return false;
                            }
                            let header = &*raw.cast::<ACE_HEADER>();
                            let offset = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
                            if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
                                || usize::from(header.AceSize) < offset + 8
                            {
                                return false;
                            }
                            let ace = &*raw.cast::<ACCESS_ALLOWED_ACE>();
                            let sid = addr_of!(ace.SidStart).cast::<u8>();
                            if usize::from(header.AceSize)
                                < offset + 8 + usize::from(*sid.add(1)) * 4
                            {
                                return false;
                            }
                            let sid = sid.cast_mut().cast();
                            if self.trusted(sid, true) {
                                continue;
                            }
                            let flags = u32::from(header.AceFlags);
                            let expected = if directory {
                                CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE
                            } else {
                                0
                            };
                            if group_seen
                                || EqualSid(sid, sandbox) == 0
                                || ace.Mask != FILE_GENERIC_READ | FILE_GENERIC_EXECUTE
                                || flags & !INHERITED_ACE != expected
                            {
                                return false;
                            }
                            group_seen = true;
                        }
                        group_seen
                    }
                },
                |_| true,
            )?;
        }
        Ok(())
    }

    unsafe fn trusted(&self, sid: PSID, private: bool) -> bool {
        !sid.is_null()
            && unsafe {
                EqualSid(sid, self.user()) != 0
                    || !private
                        && (IsWellKnownSid(sid, WinLocalSystemSid) != 0
                            || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
                            || EqualSid(sid, addr_of!(TRUSTED_INSTALLER).cast_mut().cast()) != 0)
            }
    }

    unsafe fn safe_acl(&self, acl: *const ACL, private: bool, default_container: bool) -> bool {
        if acl.is_null() {
            return false;
        }
        const READ_ONLY: u32 =
            GENERIC_READ | GENERIC_EXECUTE | FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
        // SAFETY: GetSecurityInfo returned a valid ACL. GetAce locates each record in it.
        unsafe {
            (0..u32::from((*acl).AceCount)).all(|index| {
                let mut raw = null_mut::<c_void>();
                if GetAce(acl, index, &mut raw) == 0 {
                    return false;
                }
                let header = &*raw.cast::<ACE_HEADER>();
                if !private && header.AceFlags & INHERIT_ONLY_ACE as u8 != 0 {
                    return true;
                }
                match u32::from(header.AceType) {
                    ACCESS_DENIED_ACE_TYPE => true,
                    ACCESS_ALLOWED_ACE_TYPE
                        if usize::from(header.AceSize) >= size_of::<ACCESS_ALLOWED_ACE>() =>
                    {
                        let ace = raw.cast::<ACCESS_ALLOWED_ACE>();
                        let sid = addr_of!((*ace).SidStart).cast::<u8>();
                        let size = usize::from(header.AceSize)
                            - std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
                        if size < 8 || size < 8 + usize::from(*sid.add(1)) * 4 {
                            return false;
                        }
                        let sid = sid.cast_mut().cast();
                        let mask = (*ace).Mask & !READ_ONLY;
                        // Default system containers can allow creating a new directory.
                        // That grant cannot remove or replace an existing, verified child.
                        self.trusted(sid, private)
                            || !private
                                && (mask == 0
                                    || IsWellKnownSid(sid, WinCreatorOwnerRightsSid) != 0
                                    || default_container
                                        && mask == FILE_ADD_SUBDIRECTORY
                                        && (IsWellKnownSid(sid, WinAuthenticatedUserSid) != 0
                                            || IsWellKnownSid(sid, WinBuiltinUsersSid) != 0))
                    }
                    _ => false,
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_read_acl_checks_existing_store_and_rejects_extra_rights() {
        use windows_sys::Win32::Security::CreateWellKnownSid;
        use windows_sys::Win32::Storage::FileSystem::CREATE_NEW;

        let temp = platform::TemporaryDirectory::new_unicode().unwrap();
        let security = Namespace::new().unwrap();
        let mut owner_text = null_mut();
        // SAFETY: the owner SID and output pointer are valid.
        assert_ne!(
            unsafe { ConvertSidToStringSidW(security.user(), &mut owner_text) },
            0
        );
        // SAFETY: the output is a NUL-terminated string allocated by Windows.
        let owner = unsafe { platform::wide_string(owner_text) };
        let owner = owner.to_str().unwrap();
        unsafe { LocalFree(owner_text.cast()) };

        // Inject a built-in SID to exercise the exact ACL checker without
        // creating local groups or adding a production SID lookup override.
        let mut sid = [0usize; 18];
        let mut length = size_of_val(&sid) as u32;
        // SAFETY: the aligned output SID buffer is writable.
        assert_ne!(
            unsafe {
                CreateWellKnownSid(
                    WinBuiltinUsersSid,
                    null_mut(),
                    sid.as_mut_ptr().cast(),
                    &mut length,
                )
            },
            0
        );
        let sid = sid.as_mut_ptr().cast();
        for (index, rights, protected_store) in
            [(0, "FRFX", false), (1, "FRFX", true), (2, "FRFXFW", false)]
        {
            let profile = temp.path().join(index.to_string());
            let descriptor = platform::SecurityDescriptor::new(&format!(
                "O:{owner}D:P(A;OICI;FA;;;{owner})(A;OICI;{rights};;;BU)"
            ))
            .unwrap();
            let wide = platform::wide_path(&profile);
            // SAFETY: the path and security attributes remain alive through this call.
            assert_ne!(
                unsafe { CreateDirectoryW(wide.as_ptr(), &descriptor.attributes()) },
                0
            );
            let store = profile.join("config.toml");
            if protected_store {
                drop(security.open_file(&store).unwrap());
            } else {
                // Keep the inherited DACL while fixing ownership to the user SID.
                // The runner's token default owner may be Administrators.
                let owner_descriptor =
                    platform::SecurityDescriptor::new(&format!("O:{owner}")).unwrap();
                let wide_store = platform::wide_path(&store);
                // SAFETY: the path and security attributes are valid for the call.
                let handle = unsafe {
                    CreateFileW(
                        wide_store.as_ptr(),
                        GENERIC_WRITE,
                        FILE_SHARE_READ,
                        &owner_descriptor.attributes(),
                        CREATE_NEW,
                        FILE_FLAG_OPEN_REPARSE_POINT,
                        null_mut(),
                    )
                };
                assert_ne!(
                    handle,
                    INVALID_HANDLE_VALUE,
                    "{}",
                    io::Error::last_os_error()
                );
                // SAFETY: the successful call returned a new owned file handle.
                drop(unsafe { File::from_raw_handle(handle) });
            }

            let result = security.verify_codex_reader_acl(&profile, &store, sid);
            assert_eq!(result.is_ok(), index == 0, "case {index}: {result:?}");
            assert!(
                security
                    .verify_codex_profile_readers(&profile, &store)
                    .is_err()
            );
            let lock = profile.join(".agent-subprocess-config.toml.lock");
            assert!(security.open_file(&lock).is_ok());
        }
    }

    #[test]
    fn detects_a_substituted_drive_from_the_active_target() {
        let substituted =
            |mapping: &str| is_substituted_target(&mapping.encode_utf16().collect::<Vec<_>>());
        assert!(substituted(r"\??\C:\profile"));
        assert!(!substituted(r"\Device\HarddiskVolume3"));
        assert!(!substituted(
            "\\Device\\HarddiskVolume3\0\\??\\C:\\profile\0"
        ));
    }

    #[test]
    fn default_system_ancestors_are_usable() {
        let windows = platform::known_folder(&FOLDERID_Windows).unwrap();
        let root = volume_root(&windows).unwrap();
        let security = Namespace::new().unwrap();
        for path in [root.to_path_buf(), root.join("Users")] {
            assert!(default_profile_container(&path));
            let verbatim = PathBuf::from(format!(r"\\?\{}", path.display()));
            assert!(!default_profile_container(&verbatim));
            security.verify_directory(&path, false).unwrap();
        }
        let (anchor, base) = Namespace::account_paths().unwrap();
        assert_eq!(Some(anchor.as_path()), volume_root(&base));
    }

    #[test]
    fn existing_nonempty_claim_is_rejected_without_truncating_it() {
        use std::io::Write;
        let directory = platform::TemporaryDirectory::new().unwrap();
        let security = Namespace::new().unwrap();
        let path = directory.path().join("nonempty.lock");
        let mut file = security.open_file(&path).unwrap();
        file.write_all(b"owned").unwrap();
        drop(file);
        assert_eq!(
            security.open_file(&path).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(std::fs::read(path).unwrap(), b"owned");
    }

    #[test]
    fn a_relocated_profile_cannot_hide_a_reparse_point() {
        let directory = platform::TemporaryDirectory::new().unwrap();
        let root = directory.path();
        let target = root.join("actual");
        let profile = target.join("profile");
        let security = Namespace::new().unwrap();
        security.create_directory(&target).unwrap();
        security.create_directory(&profile).unwrap();
        security.verify_directory(&profile, false).unwrap();
        let redirected = root.join("redirected");
        fake_cli::executable::link_directory(&redirected, &target);
        let result = super::super::open_claim_in(
            root.to_path_buf(),
            &redirected.join("profile"),
            "claim.lock",
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(!profile.join("agent-subprocess").exists());
    }
}
