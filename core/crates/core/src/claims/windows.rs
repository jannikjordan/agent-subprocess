use crate::platform;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{size_of, size_of_val};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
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
    FILE_GENERIC_READ, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_ALWAYS,
    READ_CONTROL,
};
use windows_sys::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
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

fn volume_root(path: &Path) -> Option<&Path> {
    use std::path::{Component, Prefix};
    match path.components().next()? {
        Component::Prefix(prefix)
            if path.is_absolute()
                && matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) =>
        {
            path.ancestors().last()
        }
        _ => None,
    }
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

pub(super) struct Namespace(Vec<usize>);

impl Namespace {
    pub(super) fn account_paths() -> Option<(PathBuf, PathBuf)> {
        let base = platform::known_folder(&FOLDERID_LocalAppData)?;
        Some((volume_root(&base)?.to_path_buf(), base))
    }

    pub(super) fn new() -> io::Result<Self> {
        let mut token = null_mut();
        // SAFETY: the out pointer is valid and success returns an owned token.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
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

    fn descriptor(&self, flags: &str) -> io::Result<platform::SecurityDescriptor> {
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

    pub(super) fn create_directory(&self, path: &Path) -> io::Result<()> {
        let descriptor = self.descriptor("OICI")?;
        let path = platform::wide_path(path);
        // SAFETY: the path and security attributes remain alive through this call.
        if unsafe { CreateDirectoryW(path.as_ptr(), &descriptor.attributes()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn verify_directory(&self, path: &Path, private: bool) -> io::Result<()> {
        let file = OpenOptions::new()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        self.verify(&file, true, private, default_profile_container(path))
    }

    pub(super) fn open_file(&self, path: &Path) -> io::Result<File> {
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
        // SAFETY: the returned owner and ACL are valid until descriptor is freed.
        let allowed = unsafe {
            self.trusted(owner, private) && self.safe_acl(acl, private, default_container)
        };
        unsafe { LocalFree(descriptor) };
        if !allowed {
            return Err(io::ErrorKind::PermissionDenied.into());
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
    fn default_system_ancestors_are_usable() {
        let windows = platform::known_folder(&FOLDERID_Windows).unwrap();
        let root = volume_root(&windows).unwrap();
        let security = Namespace::new().unwrap();
        for path in [root.to_path_buf(), root.join("Users")] {
            assert!(default_profile_container(&path));
            security.verify_directory(&path, false).unwrap();
        }
        let (anchor, base) = Namespace::account_paths().unwrap();
        assert_eq!(Some(anchor.as_path()), volume_root(&base));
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
