//! Exclusive writer claims shared by persistent runs and interactive sessions.

mod sha256;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(crate) use unix::Namespace;
#[cfg(windows)]
pub(crate) use windows::Namespace;

use crate::failure::Failure;
use crate::platform::{self, Identity};
use crate::process::{self, Stop};
use crate::providers::{Provider, is_session_id};
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::time::Instant;

const CLAIM_DIRECTORY_COMPONENTS: [&str; 2] = ["agent-subprocess", "claims"];

/// Keep the file open until the provider and its children have been cleaned up.
pub(crate) struct Claim {
    file: File,
    id: String,
}

impl Claim {
    pub(crate) fn release(claim: Option<Self>) -> Result<(), Failure> {
        if let Some(claim) = claim {
            claim.unlock()?;
        }
        Ok(())
    }

    pub(crate) fn verify_id(&self, id: Option<&str>) -> Result<(), Failure> {
        if id == Some(self.id.as_str()) {
            Ok(())
        } else {
            Err(Failure::protocol(
                "The provider reported a different session ID.",
            ))
        }
    }

    fn unlock(&self) -> Result<(), Failure> {
        // Windows can defer releasing a lock when its handle closes.
        self.file.unlock().map_err(|_| claim_error())
    }
}

/// The store used by an adapter, before the native session ID is known.
#[derive(Clone)]
pub(crate) struct Store {
    provider: Provider,
    path: Option<PathBuf>,
    binding: Arc<OnceLock<Binding>>,
}

struct Binding {
    path: PathBuf,
    identity: Identity,
}

impl Store {
    pub(crate) fn new(provider: Provider, path: Option<PathBuf>) -> Self {
        Self {
            provider,
            path,
            binding: Arc::new(OnceLock::new()),
        }
    }

    /// Pin the launch path and the identity used to take every claim.
    pub(crate) fn bind(&self, resume: bool, allow_missing: bool) -> Result<(), Failure> {
        if self.binding.get().is_none() {
            let path = self.path.as_deref().ok_or_else(store_error)?;
            match resolve_path(path) {
                Ok(binding) => {
                    self.binding.get_or_init(|| binding);
                }
                Err(error) if allow_missing && error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(resolve_error(error, resume)),
            }
        }
        Ok(())
    }

    pub(crate) fn bound_path(&self) -> Option<&Path> {
        self.binding.get().map(|binding| binding.path.as_path())
    }

    pub(crate) fn verify(&self) -> Result<(), Failure> {
        if let Some(binding) = self.binding.get()
            && Identity::of(&binding.path).ok().as_ref() != Some(&binding.identity)
        {
            return Err(Failure::new(
                "core_error",
                "The provider's session store changed.",
            ));
        }
        Ok(())
    }

    /// Recheck the path the child will resolve, including any directory alias.
    pub(crate) fn verify_launch_path(&self) -> Result<(), Failure> {
        self.verify()?;
        if let Some(binding) = self.binding.get()
            && self
                .resolve(false)
                .ok()
                .is_none_or(|current| current.identity != binding.identity)
        {
            return Err(Failure::new(
                "core_error",
                "The provider's session store changed.",
            ));
        }
        Ok(())
    }

    /// Compare the child's resolved home to the same identity used by the claim.
    pub(crate) fn verify_reported(&self, reported: &Path) -> Result<(), Failure> {
        self.bind(false, false)?;
        self.verify()?;
        let binding = self.binding.get().expect("the store is bound");
        if !reported.is_absolute()
            || resolve_path(reported)
                .ok()
                .is_none_or(|home| home.identity != binding.identity)
        {
            return Err(Failure::new(
                "core_error",
                "The Codex App Server reported a different session store.",
            ));
        }
        Ok(())
    }

    fn resolve(&self, resume: bool) -> Result<Binding, Failure> {
        let path = self.path.as_deref().ok_or_else(store_error)?;
        resolve_path(path).map_err(|error| resolve_error(error, resume))
    }

    /// Acquire a writer claim off the runtime, within the caller's budget.
    pub(crate) async fn claim(
        &self,
        id: &str,
        resume: bool,
        stop: &Stop,
        deadline: Instant,
    ) -> crate::failure::Result<Claim> {
        let store = self.clone();
        let id = id.to_owned();
        let worker_stop = stop.clone();
        let (worker, waiting) = tokio::sync::oneshot::channel::<()>();
        let stage = hook_label!(if resume {
            "session-resume-claim"
        } else {
            "session-writer-claim"
        });
        let task = process::bounded_fs(
            stage,
            deadline,
            "The session writer claim lookup could not finish.",
            move || {
                let check = || check_claim(&worker_stop, worker.is_closed(), deadline);
                check()?;
                store.acquire(&id, resume, check)
            },
        );
        let claim = process::before_stop(task, stop, deadline).await??;
        drop(waiting);
        if let Err(failure) = check_claim(stop, false, deadline) {
            Claim::release(Some(claim))?;
            return Err(failure.into());
        }
        Ok(claim)
    }

    fn acquire(
        &self,
        id: &str,
        resume: bool,
        check: impl Fn() -> Result<(), Failure>,
    ) -> Result<Claim, Failure> {
        if !is_session_id(id) {
            return Err(Failure::protocol(
                "The provider reported an invalid session ID.",
            ));
        }
        let resolved;
        let binding = match self.binding.get() {
            Some(binding) => {
                self.verify()?;
                binding
            }
            None => {
                resolved = self.resolve(resume)?;
                &resolved
            }
        };
        let key = claim_key(self.provider, &binding.identity, id);
        let file = open_claim(&key).map_err(|_| claim_error())?;
        #[cfg(debug_assertions)]
        crate::hooks::exit_gate("session-claim-file-open");
        lock_claim(file, id, check)
    }
}

fn check_claim(stop: &Stop, abandoned: bool, deadline: Instant) -> Result<(), Failure> {
    if abandoned || stop.is_set() {
        return Err(Failure::cancelled());
    }
    process::check_deadline(deadline)
}

fn lock_claim(
    file: File,
    id: &str,
    check: impl Fn() -> Result<(), Failure>,
) -> Result<Claim, Failure> {
    check()?;
    match file.try_lock() {
        Ok(()) => {
            let claim = Claim {
                file,
                id: id.into(),
            };
            if let Err(failure) = check() {
                Claim::release(Some(claim))?;
                return Err(failure);
            }
            Ok(claim)
        }
        Err(TryLockError::WouldBlock) => {
            check()?;
            Err(Failure::new(
                "session_busy",
                "Another library operation is writing to this session.",
            ))
        }
        Err(TryLockError::Error(_)) => Err(claim_error()),
    }
}

fn resolve_path(path: &Path) -> io::Result<Binding> {
    let path = platform::resolve(path)?;
    let identity = Identity::of(&path)?;
    Ok(Binding { path, identity })
}

fn resolve_error(error: io::Error, resume: bool) -> Failure {
    if resume && error.kind() == io::ErrorKind::NotFound {
        Failure::new(
            "session_not_found",
            "The provider's session store does not exist.",
        )
    } else {
        store_error()
    }
}

fn store_error() -> Failure {
    Failure::new(
        "core_error",
        "The provider's session store could not be resolved.",
    )
}

fn claim_error() -> Failure {
    Failure::new(
        "core_error",
        "The session writer claim could not be acquired.",
    )
}

fn namespace_paths() -> Option<(PathBuf, PathBuf)> {
    #[cfg(debug_assertions)]
    if let Some(path) = crate::hooks::get(crate::hooks::CONFINE).map(PathBuf::from) {
        return Some((path.clone(), path));
    }
    Namespace::account_paths()
}

fn open_claim(key: &str) -> io::Result<File> {
    let (anchor, base) = namespace_paths().ok_or(io::ErrorKind::PermissionDenied)?;
    open_claim_in(anchor, &base, key)
}

#[derive(Clone, Copy)]
pub(crate) enum DirectoryAccess {
    Ancestor,
    Private,
    #[cfg(test)]
    TemporaryAncestor,
    #[cfg(test)]
    TemporaryBase,
    #[cfg(test)]
    Schema,
}

impl DirectoryAccess {
    #[cfg(windows)]
    fn private(self) -> bool {
        match self {
            Self::Private => true,
            #[cfg(test)]
            Self::Schema => true,
            _ => false,
        }
    }
}

/// Visit each directory from the trusted anchor down without skipping a parent.
pub(crate) fn walk_directories(
    mut anchor: PathBuf,
    base: &Path,
    mut check: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let relative = base
        .strip_prefix(&anchor)
        .map_err(|_| io::ErrorKind::PermissionDenied)?;
    check(&anchor)?;
    for part in relative.components() {
        let Component::Normal(name) = part else {
            return Err(io::ErrorKind::PermissionDenied.into());
        };
        anchor.push(name);
        check(&anchor)?;
    }
    Ok(())
}

fn open_claim_in(anchor: PathBuf, base: &Path, key: &str) -> io::Result<File> {
    let security = Namespace::new()?;
    let claims = CLAIM_DIRECTORY_COMPONENTS
        .into_iter()
        .fold(base.to_path_buf(), |path, part| path.join(part));
    walk_directories(anchor.clone(), &claims, |path| {
        if path == anchor {
            return security.verify_directory(path, DirectoryAccess::Ancestor);
        }
        let access = if base.starts_with(path) {
            DirectoryAccess::Ancestor
        } else {
            DirectoryAccess::Private
        };
        match security.verify_directory(path, access) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match security.create_directory(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        security.verify_directory(path, access)
    })?;
    security.open_file(&claims.join(key))
}

fn claim_key(provider: Provider, store: &Identity, id: &str) -> String {
    let mut bytes = provider.name().as_bytes().to_vec();
    bytes.push(0);
    bytes.extend_from_slice(&store.0.to_le_bytes());
    bytes.extend_from_slice(&store.1.to_le_bytes());
    bytes.extend_from_slice(id.as_bytes());
    format!("{}.lock", sha256::hex(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    #[test]
    fn production_namespace_probe() {
        if std::env::var_os("WRITER_CLAIM_PROBE").is_some() {
            println!("path={:?}", namespace_paths().expect("account namespace"));
        }
    }

    #[test]
    fn production_namespace_ignores_environment() {
        let fixture = platform::TemporaryDirectory::new().unwrap();
        let probe = |home: &std::path::Path| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            #[cfg(debug_assertions)]
            command.env_remove(crate::hooks::CONFINE);
            let output = command
                .args([
                    "--exact",
                    "claims::tests::production_namespace_probe",
                    "--nocapture",
                ])
                .env("WRITER_CLAIM_PROBE", "1")
                .envs(
                    ["HOME", "XDG_STATE_HOME", "USERPROFILE", "LOCALAPPDATA"]
                        .map(|key| (key, home)),
                )
                .output()
                .unwrap();
            assert!(output.status.success());
            let stdout = String::from_utf8(output.stdout).unwrap();
            stdout
                .lines()
                .find(|line| line.starts_with("path="))
                .unwrap()
                .to_owned()
        };
        let homes = ["synthetic-one", "synthetic-two"].map(|name| fixture.path().join(name));
        for home in &homes {
            fs::create_dir(home).unwrap();
            assert!(home.is_absolute());
        }
        assert!(probe(&homes[0]) == probe(&homes[1]));
    }

    #[test]
    fn explicit_unlock_releases_a_live_handle() {
        let directory = platform::TemporaryDirectory::new().unwrap();
        let path = directory.path().join("claim");
        let writer = fs::File::create(&path).unwrap();
        writer.try_lock().unwrap();
        let claim = Claim {
            file: writer,
            id: String::new(),
        };
        claim.unlock().unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .try_lock()
            .unwrap();
        drop(claim);
    }

    #[test]
    fn abandoned_claim_does_not_contend_with_retry() {
        use std::{cell::Cell, sync::mpsc, thread, time::Duration};

        let directory = platform::TemporaryDirectory::new().unwrap();
        let path = directory.path().join("claim");
        let wait = Duration::from_secs(5);
        for (checkpoint, expire) in [(0, false), (0, true), (1, false), (1, true)] {
            let (cancel, stop) = process::stop_channel();
            let worker = fs::File::create(&path).unwrap();
            let retry = fs::OpenOptions::new().write(true).open(&path).unwrap();
            let (reached, at_checkpoint) = mpsc::channel();
            let (resume, next) = mpsc::channel();
            let task = thread::spawn(move || {
                let count = Cell::new(0);
                let deadline = Cell::new(Instant::now() + wait);
                lock_claim(worker, "test", || {
                    if count.replace(count.get() + 1) == checkpoint {
                        reached.send(()).unwrap();
                        if next.recv_timeout(wait).unwrap() {
                            deadline.set(Instant::now());
                        }
                    }
                    check_claim(&stop, false, deadline.get())
                })
            });
            at_checkpoint.recv_timeout(wait).unwrap();
            if !expire {
                cancel.request(process::StopReason::Cancel);
            }
            let retry_result = retry.try_lock();
            if retry_result.is_ok() {
                retry.unlock().unwrap();
            }
            resume.send(expire).unwrap();
            let failure = task.join().unwrap().err().expect("accepted a late claim");
            if checkpoint == 0 {
                retry_result.expect("the worker acquired the lock before checking");
            } else {
                assert!(matches!(retry_result, Err(TryLockError::WouldBlock)));
            }
            assert_eq!(failure.code, if expire { "timeout" } else { "cancelled" });
            retry.try_lock().expect("the late claim was retained");
            retry.unlock().unwrap();
        }
    }
}
