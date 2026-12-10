//! Exclusive writer claims shared by persistent runs and interactive sessions.

mod sha256;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix::Namespace;
#[cfg(windows)]
use windows::Namespace;

use crate::failure::Failure;
use crate::platform::{self, Identity};
use crate::providers::{Provider, is_session_id};
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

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
        deadline: tokio::time::Instant,
    ) -> crate::failure::Result<Claim> {
        let store = self.clone();
        let id = id.to_owned();
        let (worker, waiting) = tokio::sync::oneshot::channel::<()>();
        let stage = if resume {
            "session-resume-claim"
        } else {
            "session-writer-claim"
        };
        let result = crate::process::bounded_fs(
            stage,
            deadline,
            "The session writer claim lookup could not finish.",
            move || {
                if worker.is_closed() {
                    return Err(Failure::cancelled());
                }
                crate::process::check_deadline(deadline)?;
                store.acquire(&id, resume)
            },
        )
        .await;
        drop(waiting);
        result
    }

    fn acquire(&self, id: &str, resume: bool) -> Result<Claim, Failure> {
        if !is_session_id(id) {
            return Err(Failure::protocol(
                "The provider reported an invalid session ID.",
            ));
        }
        let resolved;
        let binding = match self.binding.get() {
            Some(binding) => {
                if self.provider == Provider::Claude {
                    self.verify_launch_path()?;
                }
                binding
            }
            None => {
                resolved = self.resolve(resume)?;
                &resolved
            }
        };
        let key = claim_key(self.provider, &binding.identity, id);
        let file = open_claim(&key).map_err(|_| claim_error())?;
        match file.try_lock() {
            Ok(()) => Ok(Claim {
                file,
                id: id.into(),
            }),
            Err(TryLockError::WouldBlock) => Err(Failure::new(
                "session_busy",
                "Another library operation is writing to this session.",
            )),
            Err(TryLockError::Error(_)) => Err(claim_error()),
        }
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
    crate::hooks::get(crate::hooks::CONFINE)
        .map(|path| {
            let path = PathBuf::from(path);
            (path.clone(), path)
        })
        .or_else(Namespace::account_paths)
}

fn open_claim(key: &str) -> io::Result<File> {
    let (anchor, base) = namespace_paths().ok_or(io::ErrorKind::PermissionDenied)?;
    open_claim_in(anchor, &base, key)
}

fn open_claim_in(mut anchor: PathBuf, base: &std::path::Path, key: &str) -> io::Result<File> {
    let relative = base
        .strip_prefix(&anchor)
        .map_err(|_| io::ErrorKind::PermissionDenied)?;
    let security = Namespace::new()?;
    security.verify_directory(&anchor, false)?;
    for part in relative.components().chain(
        CLAIM_DIRECTORY_COMPONENTS
            .into_iter()
            .map(|name| Component::Normal(name.as_ref())),
    ) {
        let Component::Normal(name) = part else {
            return Err(io::ErrorKind::PermissionDenied.into());
        };
        anchor.push(name);
        let private = !base.starts_with(&anchor);
        match security.verify_directory(&anchor, private) {
            Ok(()) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match security.create_directory(&anchor) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        security.verify_directory(&anchor, private)?;
    }
    security.open_file(&anchor.join(key))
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
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "claims::tests::production_namespace_probe",
                    "--nocapture",
                ])
                .env_remove(crate::hooks::CONFINE)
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
}
