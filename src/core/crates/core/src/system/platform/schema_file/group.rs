//! The one case in which a group may write a Codex chat folder or file: the
//! owner's private group, which a umask of 002 leaves write access. A lookup
//! that fails or finds nothing refuses; a static Linux build reads local files.

use std::ffi::{CStr, CString};
use std::mem::zeroed;
use std::ptr::null_mut;

/// Whether only the account of this process can be a member of group `gid`.
pub(super) fn is_private(gid: u32) -> bool {
    // SAFETY: getuid takes no arguments.
    let user = unsafe { libc::getuid() };
    let (Some((name, primary)), Some((group, members))) = (account(user), group(gid)) else {
        return false;
    };
    let others = std::fs::read_to_string("/etc/passwd");
    others.is_ok_and(|accounts| rule(&name, primary, gid, (&group, members), &accounts))
}

fn rule(name: &CStr, primary: u32, gid: u32, (group, members): (&CStr, usize), accounts: &str) -> bool {
    let shared = accounts.lines().any(|line| {
        let mut fields = line.split(':');
        let other = fields.next().is_some_and(|other| other.as_bytes() != name.to_bytes());
        other && fields.nth(2).and_then(|field| field.parse().ok()) == Some(gid)
    });
    gid == primary && group == name && members == 0 && !shared
}

/// The name and primary group of account `uid`.
fn account(uid: u32) -> Option<(CString, u32)> {
    let mut buffer = vec![0; 1 << 16];
    // SAFETY: every pointer is valid for the call, which fills `entry` with
    // strings inside `buffer`.
    unsafe {
        let mut entry: libc::passwd = zeroed();
        let mut found = null_mut();
        let code = libc::getpwuid_r(uid, &mut entry, buffer.as_mut_ptr(), buffer.len(), &mut found);
        (code == 0 && !found.is_null()).then(|| (CStr::from_ptr(entry.pw_name).to_owned(), entry.pw_gid))
    }
}

/// The name of group `gid` and how many members it lists.
fn group(gid: u32) -> Option<(CString, usize)> {
    let mut buffer = vec![0; 1 << 16];
    // SAFETY: as above; the member list ends with a null pointer.
    unsafe {
        let mut entry: libc::group = zeroed();
        let mut found = null_mut();
        let code = libc::getgrgid_r(gid, &mut entry, buffer.as_mut_ptr(), buffer.len(), &mut found);
        (code == 0 && !found.is_null()).then(|| {
            let members = (0..).take_while(|at| !(*entry.gr_mem.add(*at)).is_null()).count();
            (CStr::from_ptr(entry.gr_name).to_owned(), members)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::rule;

    #[test]
    fn only_the_private_group_of_the_owner_may_write() {
        let accounts = "root:x:0:0::/root:/bin/sh\nann:x:1000:1000::/home/ann:/bin/sh\n";
        assert!(rule(c"ann", 1000, 1000, (c"ann", 0), accounts));
        assert!(!rule(c"ann", 1000, 1000, (c"ann", 1), accounts), "a listed member");
        assert!(!rule(c"ann", 1000, 50, (c"ann", 0), accounts), "not the primary group");
        assert!(!rule(c"ann", 1000, 1000, (c"staff", 0), accounts), "another name");
        let shared = format!("{accounts}bob:x:1001:1000::/home/bob:/bin/sh\n");
        assert!(!rule(c"ann", 1000, 1000, (c"ann", 0), &shared), "another account's primary group");
    }
}
