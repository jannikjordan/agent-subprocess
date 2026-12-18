use super::{DACL_MISMATCH, Descriptor, OWNER_SECURITY_INFORMATION, Result, SECURITY};
use std::{collections::HashSet, mem::offset_of, ptr::null_mut, slice};
use windows_sys::Win32::{
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, GetAce, GetLengthSid, GetSecurityDescriptorDacl,
        INHERIT_ONLY_ACE, IsValidAcl, IsValidSid, IsWellKnownSid, WinCreatorOwnerRightsSid,
    },
    Storage::FileSystem::FILE_ALL_ACCESS,
    System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE},
};

struct Ace<'a> {
    sid: &'a [u8],
    mask: u32,
    allow: bool,
}

enum Dacl<'a> {
    Unrestricted,
    Entries {
        aces: Vec<Ace<'a>>,
        owner_rights: bool,
    },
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
            let mut owner_rights = false;
            for index in 0..u32::from((*acl).AceCount) {
                let mut raw = null_mut();
                if GetAce(acl, index, &mut raw) == 0 || raw.is_null() {
                    return None;
                }
                let header = &*raw.cast::<ACE_HEADER>();
                if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 {
                    continue;
                }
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
                owner_rights |= IsWellKnownSid(sid.cast(), WinCreatorOwnerRightsSid) != 0;
                let mask = (*raw.cast::<ACCESS_ALLOWED_ACE>()).Mask;
                // File ACEs normally contain mapped rights. Unmapped or special
                // bits cannot be evaluated with this comparison.
                if mask & !FILE_ALL_ACCESS != 0 {
                    return None;
                }
                aces.push(Ace {
                    sid: slice::from_raw_parts(sid, GetLengthSid(sid.cast()) as usize),
                    mask,
                    allow,
                });
            }
            Some(Self::Entries { aces, owner_rights })
        }
    }
}

/// Qualify the access descriptor for an inherited or explicitly copied stage.
pub(super) fn replacement_access(
    original: &Descriptor,
    original_access: &[u16],
    candidate: &Descriptor,
    inherited: bool,
) -> Result<Vec<u16>> {
    let access = candidate.access(SECURITY)?;
    if access == original_access || inherited && no_broader(original, candidate) {
        Ok(access)
    } else {
        Err(DACL_MISMATCH)
    }
}

fn no_broader(original: &Descriptor, inherited: &Descriptor) -> bool {
    let owner = |descriptor: &Descriptor| descriptor.access(OWNER_SECURITY_INFORMATION);
    if !matches!((owner(original), owner(inherited)), (Ok(a), Ok(b)) if a == b) {
        return false;
    }
    match (Dacl::read(original), Dacl::read(inherited)) {
        (Some(Dacl::Unrestricted), Some(_)) => true,
        (
            Some(Dacl::Entries {
                aces: original,
                owner_rights: original_owner_rights,
            }),
            Some(Dacl::Entries {
                aces: inherited,
                owner_rights: inherited_owner_rights,
            }),
        ) => {
            // OWNER RIGHTS changes implicit READ_CONTROL and WRITE_DAC. The same
            // owner and matching presence make implicit rights and SID matching stable.
            if original_owner_rights != inherited_owner_rights {
                return false;
            }
            (0..u32::BITS).all(|bit| {
                let right = 1 << bit;
                grants_subset(&original, &inherited, right, false)
                    && grants_subset(&original, &inherited, right, true)
            })
        }
        _ => false,
    }
}

fn grants_subset(original: &[Ace<'_>], inherited: &[Ace<'_>], right: u32, maximum: bool) -> bool {
    let mut denies = HashSet::new();
    if maximum {
        // MAXIMUM_ALLOWED accumulates denials across the entire DACL.
        denies.extend(
            inherited
                .iter()
                .filter(|ace| !ace.allow && ace.mask & right != 0)
                .map(|ace| ace.sid),
        );
    }
    let relevant = |ace: &&Ace<'_>| ace.mask & right != 0;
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
    use windows_sys::Win32::Storage::FileSystem::{FILE_READ_DATA, FILE_WRITE_DATA};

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

    #[test]
    fn native_inherit_only_aces_do_not_grant_or_deny_file_access() {
        let original = "O:SYD:(A;;FR;;;SY)";
        assert!(with_descriptors(
            original,
            "O:SYD:(D;OIIO;FA;;;WD)(A;;FR;;;SY)(A;OIIO;FA;;;WD)",
            no_broader,
        ));
        assert!(!with_descriptors(
            original,
            "O:SYD:(A;;FR;;;SY)(A;OI;FA;;;WD)",
            no_broader
        ));
        assert!(!with_descriptors(
            "O:SYD:(D;OIIO;FA;;;WD)(A;OIIO;FR;;;SY)",
            original,
            no_broader,
        ));
    }

    #[test]
    fn unmapped_generic_masks_cannot_qualify_for_the_inherited_dacl_fallback() {
        let mapped = "O:SYD:(A;;FR;;;SY)";
        let generic = "O:SYD:(A;;GR;;;SY)";
        with_descriptors(generic, mapped, |original, candidate| {
            let access = original.access(SECURITY).unwrap();
            assert!(!no_broader(original, candidate));
            assert_eq!(
                replacement_access(original, &access, candidate, true)
                    .unwrap_err()
                    .2,
                DACL_MISMATCH.2
            );
            assert_eq!(
                replacement_access(original, &access, original, false).unwrap(),
                access
            );
        });
        assert!(!with_descriptors(mapped, generic, no_broader));
    }

    fn allow(sid: &[u8], mask: u32) -> Ace<'_> {
        Ace {
            sid,
            mask,
            allow: true,
        }
    }

    fn deny(sid: &[u8], mask: u32) -> Ace<'_> {
        Ace {
            sid,
            mask,
            allow: false,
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
