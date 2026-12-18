use super::{
    ACCESS, DACL_MISMATCH, Descriptor, INHERITANCE_MISMATCH, OWNER_MISMATCH,
    OWNER_SECURITY_INFORMATION, Result, SECURITY,
};
use std::{collections::HashSet, mem::offset_of, ptr::null_mut, slice};
use windows_sys::Win32::{
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, DeleteAce, GetAce, GetLengthSid,
        GetSecurityDescriptorControl, GetSecurityDescriptorDacl, INHERIT_ONLY_ACE, INHERITED_ACE,
        IsValidAcl, IsValidSid, IsWellKnownSid, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
        WinCreatorOwnerRightsSid,
    },
    Storage::FileSystem::FILE_ALL_ACCESS,
    System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE},
};

#[derive(PartialEq, Eq)]
struct Ace<'a> {
    sid: &'a [u8],
    mask: u32,
    allow: bool,
    owner_rights: bool,
    flags: u8,
}

impl Ace<'_> {
    fn explicit(&self) -> bool {
        u32::from(self.flags) & INHERITED_ACE == 0
    }

    fn effective(&self) -> bool {
        u32::from(self.flags) & INHERIT_ONLY_ACE == 0
    }
}

enum Dacl<'a> {
    Unrestricted,
    Entries(Vec<Ace<'a>>),
}

impl<'a> Dacl<'a> {
    fn read(descriptor: &'a Descriptor) -> Option<Self> {
        let (mut present, mut acl, mut defaulted) = (0, null_mut(), 0);
        // SAFETY: the live descriptor owns the ACL returned through the out pointer.
        unsafe {
            if GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut acl, &mut defaulted) == 0
            {
                return None;
            }
            if present == 0 || acl.is_null() {
                return Some(Self::Unrestricted);
            }
            if IsValidAcl(acl) == 0 {
                return None;
            }
            let mut aces = Vec::new();
            for index in 0..u32::from((*acl).AceCount) {
                let mut raw = null_mut();
                if GetAce(acl, index, &mut raw) == 0 || raw.is_null() {
                    return None;
                }
                let header = &*raw.cast::<ACE_HEADER>();
                let allow = match u32::from(header.AceType) {
                    ACCESS_ALLOWED_ACE_TYPE => true,
                    ACCESS_DENIED_ACE_TYPE => false,
                    _ => return None,
                };
                // Basic allow and deny ACEs share the same mask and SID layout.
                let sid_offset = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
                let sid_space = usize::from(header.AceSize).checked_sub(sid_offset)?;
                let sid = raw.cast::<u8>().add(sid_offset);
                // A SID has an eight-byte header and four bytes per subauthority.
                if sid_space < 8
                    || 8 + 4 * usize::from(*sid.add(1)) > sid_space
                    || IsValidSid(sid.cast()) == 0
                {
                    return None;
                }
                let owner_rights = IsWellKnownSid(sid.cast(), WinCreatorOwnerRightsSid) != 0;
                let mask = (*raw.cast::<ACCESS_ALLOWED_ACE>()).Mask;
                // File ACEs normally contain mapped rights. Unmapped or special
                // bits cannot be evaluated with this comparison.
                if u32::from(header.AceFlags) & INHERIT_ONLY_ACE == 0
                    && mask & !FILE_ALL_ACCESS != 0
                {
                    return None;
                }
                aces.push(Ace {
                    sid: slice::from_raw_parts(sid, GetLengthSid(sid.cast()) as usize),
                    mask,
                    allow,
                    owner_rights,
                    flags: header.AceFlags,
                });
            }
            Some(Self::Entries(aces))
        }
    }
}

/// Leave inherited ACEs to the parent when Windows creates an unprotected stage.
pub(super) unsafe fn remove_inherited(descriptor: PSECURITY_DESCRIPTOR) -> Result<()> {
    let (mut present, mut acl, mut defaulted) = (0, null_mut(), 0);
    // SAFETY: the caller passes a live, exclusively owned descriptor.
    unsafe {
        if GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted) == 0 {
            return Err(ACCESS);
        }
        if present == 0 || acl.is_null() {
            return Ok(());
        }
        if IsValidAcl(acl) == 0 {
            return Err(ACCESS);
        }
        for index in (0..u32::from((*acl).AceCount)).rev() {
            let mut raw = null_mut();
            if GetAce(acl, index, &mut raw) == 0 || raw.is_null() {
                return Err(ACCESS);
            }
            if u32::from((*raw.cast::<ACE_HEADER>()).AceFlags) & INHERITED_ACE != 0
                && DeleteAce(acl, index) == 0
            {
                return Err(ACCESS);
            }
        }
    }
    Ok(())
}

pub(super) fn protected(descriptor: &Descriptor) -> Result<bool> {
    let (mut control, mut revision) = (0, 0);
    // SAFETY: the live descriptor and output buffers are valid for the call.
    if unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) } == 0 {
        return Err(ACCESS);
    }
    Ok(control & SE_DACL_PROTECTED != 0)
}

/// Keep the store's access descriptor or prove that the stage grants no new rights.
pub(super) fn replacement_access(
    original: &Descriptor,
    original_access: &[u16],
    candidate: &Descriptor,
) -> Result<Vec<u16>> {
    let access = candidate.access(SECURITY)?;
    if access == original_access {
        return Ok(access);
    }
    let same_owner = original.access(OWNER_SECURITY_INFORMATION)?
        == candidate.access(OWNER_SECURITY_INFORMATION)?;
    if no_broader(original, candidate, same_owner)? {
        Ok(access)
    } else if !same_owner {
        Err(OWNER_MISMATCH)
    } else {
        Err(DACL_MISMATCH)
    }
}

fn no_broader(original: &Descriptor, candidate: &Descriptor, same_owner: bool) -> Result<bool> {
    if protected(original)? != protected(candidate)? {
        return Err(INHERITANCE_MISMATCH);
    }
    Ok(match (Dacl::read(original), Dacl::read(candidate)) {
        (Some(Dacl::Unrestricted), Some(_)) => true,
        (Some(Dacl::Entries(original)), Some(Dacl::Entries(mut candidate))) => {
            let owner_rights = |ace: &Ace<'_>| ace.owner_rights && ace.effective();
            let original_owner_rights = original.iter().any(owner_rights);
            let candidate_owner_rights = candidate.iter().any(owner_rights);
            if !same_owner || original_owner_rights != candidate_owner_rights {
                // A deny-only OWNER RIGHTS ACE suppresses the new owner's implicit
                // READ_CONTROL and WRITE_DAC. Ignoring its denials for the subset proof
                // is conservative and avoids treating the abstract SID as the old owner.
                if original_owner_rights
                    || !candidate
                        .iter()
                        .any(|ace| owner_rights(ace) && ace.explicit())
                    || candidate.iter().any(|ace| owner_rights(ace) && ace.allow)
                {
                    return Ok(false);
                }
                candidate.retain(|ace| !owner_rights(ace));
            }
            // Parent ACL propagation can remove inherited ACEs. Preserve
            // the entire explicit sequence so current inherited permissions
            // cannot stand in for a durable file-level restriction.
            if original
                .iter()
                .filter(|ace| ace.explicit())
                .ne(candidate.iter().filter(|ace| ace.explicit()))
            {
                return Err(INHERITANCE_MISMATCH);
            }
            (0..u32::BITS).all(|bit| {
                let right = 1 << bit;
                grants_subset(&original, &candidate, right, false)
                    && grants_subset(&original, &candidate, right, true)
            })
        }
        _ => false,
    })
}

fn grants_subset(original: &[Ace<'_>], inherited: &[Ace<'_>], right: u32, maximum: bool) -> bool {
    let mut denies = HashSet::new();
    if maximum {
        // MAXIMUM_ALLOWED accumulates denials across the entire DACL.
        denies.extend(
            inherited
                .iter()
                .filter(|ace| ace.effective() && !ace.allow && ace.mask & right != 0)
                .map(|ace| ace.sid),
        );
    }
    let relevant = |ace: &&Ace<'_>| ace.effective() && ace.mask & right != 0;
    for ace in inherited.iter().filter(relevant) {
        if !ace.allow {
            denies.insert(ace.sid);
            continue;
        }
        if denies.contains(ace.sid) {
            continue;
        }
        // This allow can grant the right only when its SID is enabled and
        // every applicable inherited deny SID is absent. Any other SID
        // could still match an original deny, including as deny-only.
        let mut granted = false;
        for prior in original.iter().filter(relevant) {
            if !prior.allow && !denies.contains(prior.sid) {
                return false;
            }
            if prior.allow && prior.sid == ace.sid {
                granted = true;
                if !maximum {
                    break;
                }
            }
        }
        if !granted {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::ManuallyDrop;
    use windows_sys::Win32::{
        Security::{SE_DACL_PRESENT, SECURITY_DESCRIPTOR},
        Storage::FileSystem::{FILE_READ_DATA, FILE_WRITE_DATA},
        System::SystemServices::SECURITY_DESCRIPTOR_REVISION,
    };

    const USER: &[u8] = b"user";
    const GROUP: &[u8] = b"group";

    fn with_descriptors<T>(
        original: &str,
        inherited: &str,
        check: impl FnOnce(&Descriptor, &Descriptor) -> T,
    ) -> T {
        let original = crate::platform::SecurityDescriptor::new(original).unwrap();
        let inherited = crate::platform::SecurityDescriptor::new(inherited).unwrap();
        // The platform descriptors own the allocations for this comparison.
        let original_view =
            ManuallyDrop::new(Descriptor(original.attributes().lpSecurityDescriptor));
        let inherited_view =
            ManuallyDrop::new(Descriptor(inherited.attributes().lpSecurityDescriptor));
        check(&original_view, &inherited_view)
    }

    fn no_broader_same_owner(original: &Descriptor, candidate: &Descriptor) -> bool {
        no_broader(original, candidate, true).unwrap_or(false)
    }

    #[test]
    fn null_dacl_allows_narrowing_with_unchanged_protection_and_another_owner() {
        let mut null_dacl = SECURITY_DESCRIPTOR {
            Revision: SECURITY_DESCRIPTOR_REVISION as u8,
            Control: SE_DACL_PRESENT,
            ..Default::default()
        };
        let original = ManuallyDrop::new(Descriptor(std::ptr::from_mut(&mut null_dacl).cast()));
        with_descriptors(
            "O:SYD:(A;;FR;;;SY)",
            "O:SYD:P(A;;FR;;;SY)",
            |inherited, protected| {
                assert!(no_broader(&original, inherited, false).unwrap());
                assert_eq!(
                    no_broader(&original, protected, false).unwrap_err().2,
                    INHERITANCE_MISMATCH.2,
                );
            },
        );
    }

    #[test]
    fn native_inherit_only_aces_do_not_grant_or_deny_file_access() {
        let original = "O:SYD:(A;;FR;;;SY)";
        assert!(with_descriptors(
            original,
            "O:SYD:(D;OIIOID;FA;;;WD)(A;;FR;;;SY)(A;OIIOID;FA;;;WD)",
            no_broader_same_owner,
        ));
        assert!(!with_descriptors(
            original,
            "O:SYD:(A;;FR;;;SY)(A;OI;FA;;;WD)",
            no_broader_same_owner
        ));
        assert!(!with_descriptors(
            "O:SYD:(D;OIIO;FA;;;WD)(A;OIIO;FR;;;SY)",
            original,
            no_broader_same_owner,
        ));
    }

    #[test]
    fn unmapped_generic_masks_cannot_qualify_for_the_inherited_dacl_fallback() {
        let mapped = "O:SYD:(A;;FR;;;SY)";
        let generic = "O:SYD:(A;;GR;;;SY)";
        with_descriptors(generic, mapped, |original, candidate| {
            let access = original.access(SECURITY).unwrap();
            assert!(!no_broader_same_owner(original, candidate));
            assert_eq!(
                replacement_access(original, &access, candidate)
                    .unwrap_err()
                    .2,
                DACL_MISMATCH.2
            );
            assert_eq!(
                replacement_access(original, &access, original).unwrap(),
                access
            );
        });
        assert!(!with_descriptors(mapped, generic, no_broader_same_owner));
    }

    #[test]
    fn administrators_owned_store_can_use_a_narrower_user_owned_dacl() {
        let original = "O:BAD:AI(A;ID;FA;;;SY)(A;ID;FA;;;BA)(A;ID;FA;;;S-1-5-21-1-2-3-1001)";
        let aces = "(A;ID;FA;;;SY)(A;ID;FA;;;BA)(A;ID;FA;;;S-1-5-21-1-2-3-1001)";
        let user_owned = format!("O:S-1-5-21-1-2-3-1001D:AI{aces}");
        let restricted = format!("O:S-1-5-21-1-2-3-1001D:AI(D;;WO;;;OW){aces}");
        let extra_trustee = format!("{restricted}(A;;FR;;;WD)");
        let owner_allow = format!("{restricted}(A;;WD;;;OW)");
        let protected_source = original.replace("D:AI", "D:PAI");
        let original_owner_rights = format!("{original}(D;;WO;;;OW)");
        for (source, candidate, allowed) in [
            (original, user_owned.as_str(), false),
            (original, restricted.as_str(), true),
            (original, extra_trustee.as_str(), false),
            (original, owner_allow.as_str(), false),
            (protected_source.as_str(), restricted.as_str(), false),
            (original_owner_rights.as_str(), restricted.as_str(), false),
        ] {
            with_descriptors(source, candidate, |source, candidate| {
                let access = source.access(SECURITY).unwrap();
                assert_eq!(
                    replacement_access(source, &access, candidate).is_ok(),
                    allowed,
                );
            });
        }
    }

    #[test]
    fn inherited_deny_cannot_replace_the_same_explicit_deny() {
        let source = "O:BAD:AI(D;;0x20;;;AU)(A;ID;FA;;;AU)";
        let candidate = "O:SYD:AI(D;;WO;;;OW)(D;ID;0x20;;;AU)(A;ID;FA;;;AU)";
        with_descriptors(source, candidate, |source, candidate| {
            let access = source.access(SECURITY).unwrap();
            assert_eq!(
                replacement_access(source, &access, candidate)
                    .unwrap_err()
                    .2,
                INHERITANCE_MISMATCH.2,
            );
        });
    }

    fn allow(sid: &[u8], mask: u32) -> Ace<'_> {
        Ace {
            sid,
            mask,
            allow: true,
            owner_rights: false,
            flags: 0,
        }
    }

    fn deny(sid: &[u8], mask: u32) -> Ace<'_> {
        Ace {
            sid,
            mask,
            allow: false,
            owner_rights: false,
            flags: 0,
        }
    }

    #[test]
    fn rights_can_narrow_but_cannot_move_to_another_trustee() {
        let original = [allow(USER, FILE_READ_DATA | FILE_WRITE_DATA)];
        let narrower = [allow(USER, FILE_READ_DATA)];
        let other_trustee = [allow(GROUP, FILE_READ_DATA)];
        for maximum in [false, true] {
            assert!(grants_subset(&original, &narrower, FILE_READ_DATA, maximum));
            assert!(!grants_subset(
                &original,
                &other_trustee,
                FILE_READ_DATA,
                maximum
            ));
            assert!(!grants_subset(
                &narrower,
                &original,
                FILE_WRITE_DATA,
                maximum
            ));
        }
    }

    #[test]
    fn a_deny_only_group_can_block_a_different_trustees_allow() {
        let right = FILE_WRITE_DATA;
        let original = [deny(GROUP, right), allow(USER, right)];
        let weakened = [allow(GROUP, right), allow(USER, right)];
        let reordered = [allow(USER, right), deny(GROUP, right)];
        assert!(!grants_subset(&original, &weakened, right, false));
        assert!(!grants_subset(&original, &reordered, right, false));
        assert!(grants_subset(&reordered, &original, right, false));
        assert!(grants_subset(&original, &reordered, right, true));
        assert!(!grants_subset(
            &reordered,
            &[allow(USER, right)],
            right,
            true
        ));
    }
}
