//! Exclusive writer claims shared by persistent runs and interactive sessions.

mod entry;
mod marker;
mod namespace;
pub(crate) mod sha256;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

pub(crate) use entry::StartedChat;
pub(crate) use marker::Marker;
#[cfg(test)]
pub(crate) use entry::TEST_REMOVAL_FAILS;
pub(crate) use namespace::open_claim;
use namespace::{claim_directory_in, namespace_paths};
use namespace::open_claim_in;
#[cfg(unix)]
pub(crate) use unix::Namespace;
#[cfg(target_os = "macos")]
pub(crate) use unix::darwin_acl::check_file as check_schema_acl;
#[cfg(windows)]
pub(crate) use windows::Namespace;
#[cfg(windows)]
pub(crate) use windows::{Container, drive_letter, verified_drive, verified_volume_root};

use crate::base::failure::Failure;
use crate::rules::run_rules::table;
use crate::system::platform::{self, Identity};
use crate::system::process::{self, Stop};
use crate::providers::{Provider, is_session_id};
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::time::Instant;

#[cfg(target_os = "linux")]
pub(crate) const CLAIM_DIRECTORY_COMPONENTS: [&str; 2] = [".agent-subprocess", "claims"];
#[cfg(not(target_os = "linux"))]
pub(crate) const CLAIM_DIRECTORY_COMPONENTS: [&str; 2] = ["agent-subprocess", "claims"];

#[derive(Debug)]
pub(crate) struct LockedFile {
    file: File,
    locked: bool,
}

impl LockedFile {
    pub(crate) fn try_lock(file: File) -> Result<Self, TryLockError> {
        file.try_lock()?;
        Ok(Self { file, locked: true })
    }

    fn unlock(&mut self) -> io::Result<()> {
        // Windows can defer releasing a lock when its handle closes.
        if self.locked {
            self.file.unlock()?;
            self.locked = false;
        }
        Ok(())
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        let _ = self.unlock();
    }
}

/// Keep the file open until the provider and its children have been cleaned up.
pub(crate) struct Claim {
    file: LockedFile,
    id: String,
    /// The name of this chat's entry of "local calls only", from the account
    /// folder's identity that the claim was taken with.
    entry: String,
}

impl Claim {
    pub(crate) fn release(claim: Option<Self>) -> Result<(), Failure> {
        if let Some(mut claim) = claim {
            claim.unlock()?;
        }
        Ok(())
    }

    pub(crate) fn verify_id(&self, id: Option<&str>) -> Result<(), Failure> {
        if id == Some(self.id.as_str()) {
            Ok(())
        } else {
            Err(other_session())
        }
    }

    fn unlock(&mut self) -> Result<(), Failure> {
        #[cfg(test)]
        if TEST_UNLOCK_FAILS.try_with(|_| ()).is_ok() {
            return Err(claim_error());
        }
        self.file.unlock().map_err(|_| claim_error())
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_NAMESPACE: PathBuf;
    /// Set where a test lets the release of a claim fail.
    pub(crate) static TEST_UNLOCK_FAILS: ();
}

/// The store used by an adapter, before the native session ID is known.
#[derive(Clone)]
pub(crate) struct Store {
    provider: Provider,
    path: Option<PathBuf>,
    binding: Arc<OnceLock<Binding>>,
    /// Set for the one operation that finishes an unfinished delete.
    takes_marked: bool,
    #[cfg(test)]
    test_namespace: Option<PathBuf>,
}

struct Binding {
    path: PathBuf,
    identity: Identity,
    // For first use, path and identity describe the existing ancestor.
    missing_target: Option<PathBuf>,
    // The first directory seen at that target. Later checks accept no other.
    created: OnceLock<Identity>,
}

impl Binding {
    /// Whether `path` still leads to the first-use `target`.
    fn matches_first_use(&self, path: &Path, target: &Path) -> bool {
        resolve_store_prefix(path).is_ok_and(|binding| binding.launch_path() == target)
            && match Identity::of(target) {
                Ok(found) => {
                    let first = self.created.get_or_init(|| Identity(found.0, found.1));
                    *first == found
                }
                Err(error) => {
                    error.kind() == io::ErrorKind::NotFound && self.created.get().is_none()
                }
            }
    }

    fn launch_path(&self) -> &Path {
        self.missing_target.as_deref().unwrap_or(&self.path)
    }
}

impl Store {
    pub(crate) fn new(provider: Provider, path: Option<PathBuf>) -> Self {
        Self {
            provider,
            path,
            binding: Arc::new(OnceLock::new()),
            takes_marked: false,
            #[cfg(test)]
            test_namespace: TEST_NAMESPACE.try_with(Clone::clone).ok(),
        }
    }

    /// Keep private adapter fixtures out of the real account's claim namespace.
    #[cfg(test)]
    pub(crate) fn with_fixture_namespace(mut self, root: PathBuf) -> Self {
        self.test_namespace = Some(root);
        self
    }

    /// Pin the launch path and the identity used to take every claim.
    pub(crate) fn bind(&self, resume: bool, allow_missing: bool) -> Result<(), Failure> {
        self.bind_inner(resume, allow_missing, false)
    }

    /// Keep a first-use explicit path tied to its resolved directory ancestor.
    pub(crate) fn bind_claude_auth(
        &self,
        allow_missing: bool,
        explicit: bool,
    ) -> Result<(), Failure> {
        self.bind_inner(false, allow_missing, explicit)
    }

    fn bind_inner(
        &self,
        resume: bool,
        allow_missing: bool,
        pin_missing: bool,
    ) -> Result<(), Failure> {
        if self.binding.get().is_none() {
            let path = self.path.as_deref().ok_or_else(store_error)?;
            let binding = match resolve_path(path) {
                Ok(binding) => Some(binding),
                Err(error) if allow_missing && error.kind() == io::ErrorKind::NotFound => {
                    if self.provider == Provider::Claude {
                        let ancestor = resolve_store_prefix(path)
                            .map_err(|error| resolve_error(error, self.provider, resume))?;
                        pin_missing.then_some(ancestor)
                    } else {
                        None
                    }
                }
                Err(error) => return Err(resolve_error(error, self.provider, resume)),
            };
            if let Some(binding) = binding {
                self.binding.get_or_init(|| binding);
            }
        }
        Ok(())
    }

    pub(crate) fn exists_as_bound(&self) -> bool {
        self.binding.get().is_some_and(|binding| binding.missing_target.is_none())
    }

    pub(crate) fn bound_path(&self) -> Option<&Path> {
        self.binding.get().map(Binding::launch_path)
    }

    pub(crate) fn verify(&self) -> Result<(), Failure> {
        if let Some(binding) = self.binding.get()
            && Identity::of(&binding.path).ok().as_ref() != Some(&binding.identity)
        {
            return Err(store_changed());
        }
        Ok(())
    }

    /// Recheck the path the child will resolve, including any directory alias.
    pub(crate) fn verify_launch_path(&self) -> Result<(), Failure> {
        if let Some(binding) = self.binding.get() {
            let matches = if let Some(target) = &binding.missing_target {
                // Follow the configured path again. An alias in it can move.
                self.path
                    .as_deref()
                    .is_some_and(|path| binding.matches_first_use(path, target))
            } else {
                self.resolve(false)
                    .is_ok_and(|current| current.identity == binding.identity)
            };
            if !matches {
                return Err(store_changed());
            }
        }
        self.verify()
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
            return Err(foreign_store());
        }
        Ok(())
    }

    /// Match the reported directory for a Claude read, including a fresh install.
    pub(crate) fn verify_claude_status_store(&self, reported: &Path) -> Result<(), Failure> {
        if let Some(binding) = self.binding.get()
            && let Some(target) = &binding.missing_target
        {
            if reported.is_absolute() && binding.matches_first_use(reported, target) {
                return self.verify();
            }
            return Err(foreign_store());
        }
        if reported.is_absolute()
            && self.bound_path().is_none()
            && self.path.as_deref() == Some(reported)
            && std::fs::symlink_metadata(reported)
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            return Ok(());
        }
        self.verify_reported(reported)
    }

    fn resolve(&self, resume: bool) -> Result<Binding, Failure> {
        let path = self.path.as_deref().ok_or_else(store_error)?;
        resolve_path(path).map_err(|error| resolve_error(error, self.provider, resume))
    }

    /// Acquire a writer claim off the runtime, within the caller's budget.
    pub(crate) async fn claim(
        &self,
        id: &str,
        resume: bool,
        stop: &Stop,
        deadline: Instant,
    ) -> crate::base::failure::Result<Claim> {
        let claim = self
            .lookup(id, resume, stop, deadline, |claim, check| recheck(claim, check))
            .await?;
        if let Err(failure) = check_claim(stop, false, deadline) {
            Claim::release(Some(claim))?;
            return Err(failure.into());
        }
        Ok(claim)
    }

    /// Claim a chat that a run or a chat without the mode goes on with, and
    /// remove its entry: the mode can no longer vouch for it.
    pub(crate) async fn claim_without_mode(
        &self,
        id: &str,
        stop: &Stop,
        deadline: Instant,
    ) -> crate::base::failure::Result<Claim> {
        let store = self.clone();
        let claim = self
            .lookup(id, true, stop, deadline, move |claim, check| {
                store.forget(&claim)?;
                recheck(claim, check)
            })
            .await?;
        if let Err(failure) = check_claim(stop, false, deadline) {
            Claim::release(Some(claim))?;
            return Err(failure.into());
        }
        Ok(claim)
    }

    /// Acquire a writer claim that `keep` owns from the moment it is locked. A
    /// cancel or deadline then still fails, and the claim is released by its
    /// owner, after the process has ended. Only chats use this, and they never
    /// run in the mode: the entry goes first, while the worker holds the claim.
    pub(crate) async fn claim_into(
        &self,
        id: &str,
        stop: &Stop,
        deadline: Instant,
        keep: impl FnOnce(Claim) + Send + 'static,
    ) -> crate::base::failure::Result<()> {
        let store = self.clone();
        self.lookup(id, false, stop, deadline, move |claim, _| {
            let forgotten = store.forget(&claim);
            keep(claim);
            forgotten
        })
        .await?;
        Ok(check_claim(stop, false, deadline)?)
    }

    async fn lookup<T: Send + 'static>(
        &self,
        id: &str,
        resume: bool,
        stop: &Stop,
        deadline: Instant,
        then: impl FnOnce(Claim, &dyn Fn() -> Result<(), Failure>) -> Result<T, Failure> + Send + 'static,
    ) -> crate::base::failure::Result<T> {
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
                then(store.acquire(&id, resume, check)?, &check)
            },
        );
        let found = process::before_stop(task, stop, deadline).await??;
        drop(waiting);
        Ok(found)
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
        let open = || {
            #[cfg(test)]
            if let Some(base) = &self.test_namespace {
                return open_claim_in(base.clone(), base, &key);
            }
            open_claim(&key)
        };
        let file = open().map_err(|_| namespace_error())?;
        #[cfg(debug_assertions)]
        crate::base::hooks::exit_gate("session-claim-file-open");
        let mut claim = try_claim(file, id, check)?;
        claim.entry = entry::name(self.provider, &binding.identity, id);
        // The one place where a chat with an unfinished delete is refused.
        if !self.takes_marked {
            self.refuse_marked(&claim)?;
        }
        Ok(claim)
    }
}

/// Cover the file identity and the provider's shared native credential namespace.
pub(crate) async fn auth_mutation(
    store: &Store,
    stop: &Stop,
    deadline: Instant,
) -> crate::base::failure::Result<Vec<LockedFile>> {
    let store = store.clone();
    let task = process::bounded_fs(
        "auth-claim",
        deadline,
        "The auth lock lookup did not finish.",
        move || {
            store.verify()?;
            let mut keys = vec![format!(
                "{}.lock",
                sha256::hex(format!("host-auth:{}:native", store.provider.name()).into_bytes())
            )];
            if let Some(binding) = store
                .binding
                .get()
                .filter(|binding| binding.missing_target.is_none())
            {
                keys.push(claim_key(store.provider, &binding.identity, "host-auth"));
            } else if store.provider != Provider::Claude {
                return Err(store_error());
            }
            // Claude can create an explicit store on first login. The provider
            // claim also excludes other auth mutations while it has no identity.
            // Parallel tests would otherwise share the account's one lock.
            #[cfg(test)]
            if let Some(base) = &store.test_namespace {
                return lock_auth_keys(&keys, |key| open_claim_in(base.clone(), base, key));
            }
            lock_auth_keys(&keys, open_claim)
        },
    );
    process::before_stop(task, stop, deadline).await?
}

fn lock_auth_keys(
    keys: &[String],
    open: impl Fn(&str) -> io::Result<File>,
) -> Result<Vec<LockedFile>, Failure> {
    keys.iter()
        .map(|key| {
            let file = open(key).map_err(|_| {
                Failure::unsupported("The credential-store lock namespace is unavailable.")
            })?;
            LockedFile::try_lock(file).map_err(|error| match error {
                TryLockError::WouldBlock => {
                    Failure::new("auth_busy", table::AUTH_MESSAGE_AUTH_BUSY)
                }
                TryLockError::Error(_) => Failure::unsupported(
                    "The credential store cannot be locked.",
                ),
            })
        })
        .collect()
}

#[test]
fn auth_file_identity_and_partial_acquisition_release_independently() {
    let root = platform::TemporaryDirectory::new().unwrap();
    let canonical = resolve_path(root.path()).unwrap();
    let alias = resolve_path(&root.path().join(".")).unwrap();
    let key = |binding: &Binding| claim_key(Provider::Codex, &binding.identity, "host-auth");
    let keys = [key(&canonical), "native.lock".into()];
    assert_eq!(key(&alias), keys[0]);
    let open = |name: &str| {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.path().join(name))
    };
    let native = LockedFile::try_lock(open(&keys[1]).unwrap()).unwrap();
    assert_eq!(lock_auth_keys(&keys, open).unwrap_err().code, "auth_busy");
    let file = lock_auth_keys(&[key(&alias)], open).unwrap();
    assert_eq!(
        lock_auth_keys(&keys[..1], open).unwrap_err().code,
        "auth_busy"
    );
    drop(file);
    drop(native);
    drop(lock_auth_keys(&keys, open).unwrap());
    assert!(lock_auth_keys(&keys, open).is_ok());
}

fn check_claim(stop: &Stop, abandoned: bool, deadline: Instant) -> Result<(), Failure> {
    if abandoned || stop.is_set() {
        return Err(Failure::cancelled());
    }
    process::check_deadline(deadline)
}

/// Give a claim up again if it was cancelled while it was locked.
fn recheck(
    claim: Claim,
    check: impl Fn() -> Result<(), Failure>,
) -> Result<Claim, Failure> {
    if let Err(failure) = check() {
        Claim::release(Some(claim))?;
        return Err(failure);
    }
    Ok(claim)
}

#[cfg(test)]
fn lock_claim(
    file: File,
    id: &str,
    check: impl Fn() -> Result<(), Failure>,
) -> Result<Claim, Failure> {
    recheck(try_claim(file, id, &check)?, check)
}

fn try_claim(
    file: File,
    id: &str,
    check: impl Fn() -> Result<(), Failure>,
) -> Result<Claim, Failure> {
    check()?;
    match LockedFile::try_lock(file) {
        Ok(file) => Ok(Claim {
            file,
            id: id.into(),
            entry: String::new(),
        }),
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

// A missing directory can be created by the CLI. Its existing prefix
// still has to resolve to a directory, including on platforms that report
// a missing child when its parent is a file.
fn resolve_store_prefix(path: &Path) -> io::Result<Binding> {
    for component in path.ancestors() {
        match std::fs::symlink_metadata(component) {
            Ok(_) => {
                let mut binding = resolve_path(component)?;
                let suffix = path.strip_prefix(component).map_err(io::Error::other)?;
                if !suffix.as_os_str().is_empty() {
                    binding.missing_target = Some(binding.path.join(suffix));
                }
                return Ok(binding);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::from(io::ErrorKind::NotFound))
}

fn resolve_path(path: &Path) -> io::Result<Binding> {
    let path = platform::resolve(path)?;
    let identity = Identity::of(&path)?;
    Ok(Binding {
        path,
        identity,
        missing_target: None,
        created: OnceLock::new(),
    })
}

fn resolve_error(error: io::Error, provider: Provider, resume: bool) -> Failure {
    if resume && error.kind() == io::ErrorKind::NotFound {
        Failure::new(
            "session_not_found",
            "The provider's session store does not exist.",
        )
    } else if provider == Provider::Codex && error.kind() == io::ErrorKind::NotFound {
        Failure::new(
            "auth_check_failed",
            "Codex home does not exist. Check CODEX_HOME, then run codex login with the same environment to initialize Codex and sign in before retrying.",
        )
    } else {
        store_error()
    }
}

/// The failure of a record that names another session than the one that counts.
pub(crate) fn other_session() -> Failure {
    Failure::protocol("The provider reported a different session ID.")
}

fn store_changed() -> Failure {
    Failure::new("core_error", "The provider's session store changed.")
}

fn foreign_store() -> Failure {
    Failure::new(
        "core_error",
        "The provider reported a different session store.",
    )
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

fn namespace_error() -> Failure {
    #[cfg(target_os = "linux")]
    return Failure::new(
        "core_error",
        "The session writer claim could not be acquired. Check account-home ancestry ownership, symlinks and group/world write access; .agent-subprocess and claims must be account-owned 0700 directories with empty 0600 lock files. Stop all library operations before repairing this namespace.",
    );
    #[cfg(not(target_os = "linux"))]
    claim_error()
}

fn claim_key(provider: Provider, store: &Identity, id: &str) -> String {
    format!("{}.lock", session_key(provider, store, id))
}

/// The name of one native session in one store.
fn session_key(provider: Provider, store: &Identity, id: &str) -> String {
    let mut bytes = provider.name().as_bytes().to_vec();
    bytes.push(0);
    bytes.extend_from_slice(&store.0.to_le_bytes());
    bytes.extend_from_slice(&store.1.to_le_bytes());
    bytes.extend_from_slice(id.as_bytes());
    sha256::hex(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    #[test]
    fn claude_auth_first_use_rejects_a_replaced_ancestor() {
        let directory = platform::TemporaryDirectory::new().unwrap();
        let parent = directory.path().join("parent");
        fs::create_dir(&parent).unwrap();
        let path = parent.join("nested").join("store");
        #[cfg(unix)]
        let configured = {
            let alias = directory.path().join("alias");
            std::os::unix::fs::symlink(&parent, &alias).unwrap();
            alias.join("nested").join("store")
        };
        #[cfg(windows)]
        let configured = path.clone();
        let store = Store::new(Provider::Claude, Some(configured));
        store.bind_claude_auth(true, true).unwrap();
        let pinned = platform::resolve(&parent)
            .unwrap()
            .join("nested")
            .join("store");
        assert_eq!(store.bound_path(), Some(pinned.as_path()));
        store.verify_launch_path().unwrap();
        store.verify_claude_status_store(&pinned).unwrap();
        fs::create_dir_all(&path).unwrap();
        store.verify_claude_status_store(&pinned).unwrap();

        // Both callers share the pin of the directory that appeared first.
        let first = path.with_file_name("first");
        fs::rename(&path, &first).unwrap();
        assert!(store.verify_launch_path().is_err(), "removed");
        assert!(store.verify_claude_status_store(&pinned).is_err(), "removed");
        fs::create_dir(&path).unwrap();
        assert!(store.verify_launch_path().is_err(), "replaced");
        assert!(store.verify_claude_status_store(&pinned).is_err(), "replaced");
        fs::remove_dir(&path).unwrap();
        fs::rename(&first, &path).unwrap();
        store.verify_launch_path().unwrap();
        store.verify_claude_status_store(&pinned).unwrap();

        #[cfg(unix)]
        {
            let alias = directory.path().join("alias");
            let elsewhere = directory.path().join("elsewhere");
            fs::create_dir(&elsewhere).unwrap();
            for (target, valid) in [(&elsewhere, false), (&parent, true)] {
                fs::remove_file(&alias).unwrap();
                std::os::unix::fs::symlink(target, &alias).unwrap();
                assert_eq!(store.verify_launch_path().is_ok(), valid);
            }
        }

        fs::rename(&parent, directory.path().join("original")).unwrap();
        fs::create_dir_all(&path).unwrap();
        assert!(store.verify_launch_path().is_err());
        assert!(store.verify_claude_status_store(&pinned).is_err());
    }

    #[test]
    fn claude_auth_can_bind_a_missing_store_under_a_directory() {
        let directory = crate::system::platform::TemporaryDirectory::new().unwrap();
        let missing = directory.path().join("first-use").join("store");
        let store = super::Store::new(super::Provider::Claude, Some(missing.clone()));
        store.bind(false, true).unwrap();
        assert!(store.bound_path().is_none());
        assert!(!missing.exists());

        let file = directory.path().join("file");
        std::fs::write(&file, "").unwrap();
        let blocked = super::Store::new(super::Provider::Claude, Some(file.join("store")));
        assert!(blocked.bind(false, true).is_err());
    }

    #[test]
    fn missing_store_error_preserves_resume_and_other_failures() {
        for provider in [Provider::Codex, Provider::Claude] {
            for resume in [false, true] {
                for kind in [
                    io::ErrorKind::NotFound,
                    io::ErrorKind::PermissionDenied,
                    io::ErrorKind::NotADirectory,
                ] {
                    let expected = match (kind, resume, provider) {
                        (io::ErrorKind::NotFound, true, _) => "session_not_found",
                        (io::ErrorKind::NotFound, false, Provider::Codex) => "auth_check_failed",
                        _ => "core_error",
                    };
                    assert_eq!(resolve_error(kind.into(), provider, resume).code, expected);
                }
            }
        }
    }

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
            command.env_remove(crate::base::hooks::CONFINE);
            #[cfg(all(debug_assertions, target_os = "linux"))]
            command.env_remove(crate::base::hooks::CLAIM_ACCOUNT_HOME);
            let output = command
                .args([
                    "--exact",
                    "system::claims::tests::production_namespace_probe",
                    "--nocapture",
                ])
                .env("WRITER_CLAIM_PROBE", "1")
                .envs(
                    ["HOME", "XDG_STATE_HOME", "USERPROFILE", "LOCALAPPDATA"]
                        .map(|key| (key, home)),
                )
                .output()
                .unwrap();
            crate::child_test::assert_ran_one_test(&output);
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
        let mut claim = Claim {
            file: LockedFile::try_lock(writer).unwrap(),
            id: String::new(),
            entry: String::new(),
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
