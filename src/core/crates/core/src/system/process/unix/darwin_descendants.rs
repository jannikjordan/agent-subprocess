use super::{io, last_error};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Eq, PartialEq)]
struct Birth(u64, u64);

fn info(pid: i32) -> io::Result<Option<(Birth, i32, i32)>> {
    let mut data = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: proc_pidinfo writes at most size bytes to the supplied buffer.
    let filled = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            data.as_mut_ptr().cast(),
            size,
        )
    };
    if filled == size {
        // SAFETY: libproc returned one complete proc_bsdinfo record.
        let data = unsafe { data.assume_init() };
        return Ok(Some((
            Birth(data.pbi_start_tvsec, data.pbi_start_tvusec),
            data.pbi_ppid as i32,
            data.pbi_pgid as i32,
        )));
    }
    let error = last_error();
    if filled == 0 && error.raw_os_error() == Some(libc::ESRCH) {
        Ok(None)
    } else {
        Err(error)
    }
}

fn children(pid: i32) -> io::Result<Vec<i32>> {
    let mut pids = vec![0i32; 32];
    loop {
        let capacity = i32::try_from(pids.len() * size_of::<i32>())
            .map_err(|_| io::Error::other("too many descendants"))?;
        // SAFETY: the PID buffer covers capacity bytes. Reset this thread's
        // errno because libproc also returns zero for an empty list.
        let filled = unsafe {
            *libc::__error() = 0;
            libc::proc_listchildpids(pid, pids.as_mut_ptr().cast(), capacity)
        };
        if filled <= 0 {
            let error = last_error();
            return match error.raw_os_error() {
                Some(0 | libc::ESRCH) if filled == 0 => Ok(Vec::new()),
                _ => Err(error),
            };
        }
        // Unlike proc_listpids, proc_listchildpids returns a PID count.
        if filled as usize >= pids.len() {
            pids.resize(pids.len() * 2, 0);
            continue;
        }
        pids.truncate(filled as usize);
        return Ok(pids);
    }
}

fn require_group(required: Option<i32>, actual: i32) -> io::Result<()> {
    if required.is_some_and(|group| group != actual) {
        return Err(io::Error::other(
            "a provider descendant left its process group",
        ));
    }
    Ok(())
}

/// Retain the birth identity after a known child changes group or is reparented.
#[derive(Default)]
pub(super) struct Descendants(BTreeMap<i32, Birth>);

impl Descendants {
    #[cfg(test)]
    pub(super) fn observe(&mut self, leader: Option<i32>) -> io::Result<()> {
        self.observe_until(leader, None, None)
    }

    pub(super) fn observe_until(
        &mut self,
        leader: Option<i32>,
        deadline: Option<tokio::time::Instant>,
        required_group: Option<i32>,
    ) -> io::Result<()> {
        let mut work: Vec<_> = leader.into_iter().map(|pid| (pid, None)).collect();
        work.extend(self.0.iter().map(|(&pid, &birth)| (pid, Some(birth))));
        let mut walked = BTreeSet::new();
        while let Some((parent, expected)) = work.pop() {
            if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if let Some(birth) = expected {
                match info(parent)? {
                    Some((current, _, group)) if current == birth => {
                        require_group(required_group, group)?;
                    }
                    _ => {
                        if self.0.get(&parent) == Some(&birth) {
                            self.0.remove(&parent);
                        }
                        continue;
                    }
                }
            }
            if !walked.insert(parent) {
                continue;
            }
            for pid in children(parent)? {
                if pid <= 1 || Some(pid) == leader {
                    continue;
                }
                if let Some((birth, ppid, group)) = info(pid)?
                    && ppid == parent
                    && (expected.is_none()
                        || info(parent)?.map(|(birth, _, _)| birth) == expected)
                {
                    require_group(required_group, group)?;
                    self.0.insert(pid, birth);
                    work.push((pid, Some(birth)));
                }
            }
        }
        Ok(())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
#[test]
fn observes_and_settles_a_live_darwin_descendant() {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    struct Leader(Child);
    impl Drop for Leader {
        fn drop(&mut self) {
            if self.0.try_wait().is_ok_and(|status| status.is_none()) {
                let _ = super::signal_group(self.0.id() as i32, libc::SIGKILL);
                let _ = self.0.wait();
            }
        }
    }

    let mut leader = Leader(
        Command::new("/bin/sh")
            .args(["-c", "/bin/cat >/dev/null; wait"])
            .stdin(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let pid = leader.0.id() as i32;
    let mut descendants = Descendants::default();
    let limit = Instant::now() + Duration::from_secs(3);
    loop {
        descendants.observe(Some(pid)).unwrap();
        if !descendants.is_empty() {
            break;
        }
        assert!(
            Instant::now() < limit,
            "the running helper was not observed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Let the helper exit once the observer has recorded it.
    drop(leader.0.stdin.take());
    let limit = Instant::now() + Duration::from_secs(3);
    loop {
        descendants.observe(Some(pid)).unwrap();
        if descendants.is_empty() {
            break;
        }
        assert!(
            Instant::now() < limit,
            "the observed helper survived cleanup"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = leader.0.wait().unwrap();
}

#[cfg(test)]
#[test]
fn a_reused_descendant_pid_is_removed_without_signalling_the_stand_in() {
    use std::process::Command;

    let mut stand_in = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let pid = stand_in.id() as i32;
    let (birth, _, _) = info(pid).unwrap().unwrap();
    let previous_birth = Birth(birth.0, birth.1 ^ 1);
    let mut descendants = Descendants(BTreeMap::from([(pid, previous_birth)]));
    let observed = descendants.observe(None);
    let alive = stand_in.try_wait().is_ok_and(|status| status.is_none());
    let _ = stand_in.kill();
    let _ = stand_in.wait();
    observed.unwrap();
    assert!(descendants.is_empty());
    assert!(alive);
}
