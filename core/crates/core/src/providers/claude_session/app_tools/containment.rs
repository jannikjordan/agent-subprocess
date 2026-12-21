//! Validate the supervisor's operation cgroup and inherited child membership.

use crate::failure::Failure;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

const ROOT: &str = "/sys/fs/cgroup";

#[derive(Clone)]
pub(super) struct Containment {
    membership: PathBuf,
    directory: PathBuf,
    identity: (u64, u64),
}

fn unavailable() -> Failure {
    super::unsupported("App tools requires a supervisor-owned cgroup v2 for this operation.")
}

fn relative_group(name: &str) -> Option<&Path> {
    let relative = Path::new(name.strip_prefix('/')?);
    (!relative.as_os_str().is_empty()
        && relative
            .components()
            .all(|part| matches!(part, Component::Normal(_))))
    .then_some(relative)
}

fn member_group(record: &str) -> Option<&Path> {
    let mut groups = record.lines().filter_map(|line| line.strip_prefix("0::"));
    let group = relative_group(groups.next()?)?;
    groups.next().is_none().then_some(group)
}

fn cannot_gain_privilege(status: &str) -> bool {
    let field = |key| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key).map(str::trim))
    };
    field("NoNewPrivs:") == Some("1")
        && ["CapPrm:", "CapEff:", "CapAmb:"]
            .into_iter()
            .all(|key| field(key).and_then(|mask| u64::from_str_radix(mask, 16).ok()) == Some(0))
}

fn root_identity(path: &Path) -> Result<(u64, u64), Failure> {
    let meta = fs::symlink_metadata(path).map_err(|_| unavailable())?;
    if meta.uid() != 0 || meta.mode() & 0o022 != 0 || meta.file_type().is_symlink() {
        return Err(unavailable());
    }
    Ok((meta.dev(), meta.ino()))
}

impl Containment {
    pub(super) fn open(name: &str) -> Result<Self, Failure> {
        let membership = relative_group(name).ok_or_else(unavailable)?.to_owned();
        let root = Path::new(ROOT);
        let directory = root.join(&membership);
        if fs::canonicalize(&directory).ok().as_deref() != Some(&directory) {
            return Err(unavailable());
        }
        for parent in directory.ancestors().take_while(|path| *path != root) {
            root_identity(parent)?;
            root_identity(&parent.join("cgroup.procs"))?;
        }
        root_identity(&directory.join("cgroup.kill"))?;
        let members =
            fs::read_to_string(directory.join("cgroup.procs")).map_err(|_| unavailable())?;
        let mut members = members.lines();
        if members.next().and_then(|pid| pid.parse().ok()) != Some(std::process::id())
            || members.next().is_some()
            || fs::read_dir(&directory)
                .map_err(|_| unavailable())?
                .any(|entry| {
                    entry
                        .and_then(|entry| entry.file_type())
                        .map_or(true, |kind| kind.is_dir())
                })
        {
            return Err(unavailable());
        }
        let identity = root_identity(&directory)?;
        let contained = Self {
            membership,
            directory,
            identity,
        };
        contained.check(std::process::id())?;
        Ok(contained)
    }

    pub(super) fn check(&self, pid: u32) -> Result<(), Failure> {
        let record =
            fs::read_to_string(format!("/proc/{pid}/cgroup")).map_err(|_| unavailable())?;
        let status =
            fs::read_to_string(format!("/proc/{pid}/status")).map_err(|_| unavailable())?;
        if root_identity(&self.directory)? != self.identity
            || member_group(&record) != Some(self.membership.as_path())
            || !cannot_gain_privilege(&status)
        {
            return Err(unavailable());
        }
        Ok(())
    }
}

#[test]
fn cgroup_members_must_inherit_a_nonprivileged_launch() {
    assert!(cannot_gain_privilege(
        "NoNewPrivs:\t1\nCapPrm:\t0\nCapEff:\t0\nCapAmb:\t0\n"
    ));
    for bad in [
        "NoNewPrivs:\t0\nCapPrm:\t0\nCapEff:\t0\nCapAmb:\t0\n",
        "NoNewPrivs:\t1\nCapPrm:\t0\nCapEff:\t1\nCapAmb:\t0\n",
        "NoNewPrivs:\t1\nCapPrm:\t0\nCapEff:\t0\n",
    ] {
        assert!(!cannot_gain_privilege(bad));
    }
}

#[test]
fn requires_one_nonroot_unified_group() {
    assert_eq!(
        member_group("0::/agent-spike/op\n"),
        Some(Path::new("agent-spike/op"))
    );
    for bad in [
        "0::/\n",
        "3:cpuset:/agent\n",
        "0::/a\n0::/b",
        "0::/a/../b",
        "0:://a",
        "0::relative",
    ] {
        assert_eq!(member_group(bad), None, "{bad}");
    }
}
