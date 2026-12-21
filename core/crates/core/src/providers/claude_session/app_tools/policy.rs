//! Supervisor enrollment and local managed-policy checks for a restricted worker.

use super::{policy_failure, unsupported};
use crate::failure::{Failure, Result as CoreResult};
use crate::platform::{self, Platform};
use crate::process::{self, Spec, Stop};
use crate::providers::Provider;
use crate::user_cli::screen::Screen;
use serde::Deserialize;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Enrollment {
    worker: String,
    executable: PathBuf,
    executable_identity: Vec<i128>,
    #[serde(default)]
    prefix: Vec<String>,
    credential_store: PathBuf,
    credential_store_identity: Vec<i128>,
    credential_identity: Vec<i128>,
    login_generation: String,
    policy_generation: String,
    expires_at: u64,
}

#[derive(Clone)]
pub(super) struct Sources {
    record: PathBuf,
    managed_root: PathBuf,
    worker: String,
    fixture: bool,
}

/// Keeps the enrolled generation current through a single publication.
pub(crate) struct Permit {
    _lock: fs::File,
}

#[cfg(unix)]
impl Drop for Permit {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // A concurrent provider spawn can inherit the descriptor until exec.
        // SAFETY: the live descriptor belongs to this permit.
        unsafe { libc::flock(self._lock.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
tokio::task_local! { pub(super) static TEST_SOURCES: Sources; }

impl Sources {
    fn host(platform: Platform) -> Option<Self> {
        #[cfg(test)]
        if let Ok(sources) = TEST_SOURCES.try_with(Clone::clone) {
            return Some(sources);
        }
        let worker = worker()?;
        let root = match platform {
            // A Keychain account can change independently of the files in CLAUDE_CONFIG_DIR.
            Platform::Darwin => return None,
            Platform::Linux => "/etc/agent-subprocess/app-tools",
            Platform::Win32 => return None,
        };
        Some(Self {
            record: Path::new(root).join(format!("{worker}.json")),
            managed_root: super::super::configured::Sources::default().root()?,
            worker,
            fixture: false,
        })
    }

    fn local_policy(&self, store: &Path, deadline: Instant) -> Result<(), Failure> {
        let unresolved = |_| {
            policy_failure(
                "managed_policy_unresolved",
                "Claude managed policy could not be ruled out.",
            )
        };
        let present = || {
            policy_failure(
                "managed_policy_present",
                "Claude managed policy is present.",
            )
        };
        let mut screen = Screen::new(Provider::Claude, Default::default(), deadline);
        let root = &self.managed_root;
        if !self.fixture {
            #[cfg(target_os = "linux")]
            if crate::providers::codex_app_server::trust::detect_wsl(&[]) != Some(false) {
                return Err(policy_failure(
                    "managed_policy_unresolved",
                    "Claude managed policy could not be ruled out on this host.",
                ));
            }
        }
        if !screen
            .json_directory(&root.join("managed-settings.d"))
            .map_err(unresolved)?
            .is_empty()
        {
            return Err(present());
        }
        for path in [
            root.join("managed-settings.json"),
            root.join("managed-mcp.json"),
            store.join("remote-settings.json"),
        ] {
            if screen.read_bytes(&path).map_err(unresolved)?.is_some() {
                return Err(present());
            }
        }
        screen.recheck_namespace(deadline).map_err(unresolved)
    }

    fn read(&self, deadline: Instant) -> Result<Enrollment, Failure> {
        if !self.fixture && !trusted_record(&self.record) {
            return Err(unverified());
        }
        let mut screen = Screen::new(Provider::Claude, Default::default(), deadline);
        let bytes = screen
            .read(&self.record)
            .map_err(|_| unverified())?
            .ok_or_else(unverified)?;
        let record: Enrollment = serde_json::from_slice(&bytes).map_err(|_| unverified())?;
        if record.worker != self.worker
            || !super::super::super::is_token(&record.login_generation)
            || !super::super::super::is_token(&record.policy_generation)
        {
            return Err(unverified());
        }
        Ok(record)
    }

    #[cfg(unix)]
    fn lock(&self, mode: libc::c_int) -> Result<(Permit, (u64, u64)), Failure> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;
        let path = self.record.with_extension("lock");
        if !self.fixture && !trusted_record(&path) {
            return Err(unverified());
        }
        let file = crate::user_cli::filesystem::open(&path).map_err(|_| unverified())?;
        let meta = file.metadata().map_err(|_| unverified())?;
        if !meta.is_file()
            || meta.nlink() != 1
            || (!self.fixture && (meta.uid() != 0 || meta.mode() & 0o022 != 0))
        {
            return Err(unverified());
        }
        // SAFETY: the live descriptor belongs to file and mode is a flock operation.
        if unsafe { libc::flock(file.as_raw_fd(), mode) } != 0 {
            return Err(unverified());
        }
        let permit = Permit { _lock: file };
        let current = fs::symlink_metadata(path).map_err(|_| unverified())?;
        let id = (meta.dev(), meta.ino());
        if (current.dev(), current.ino()) != id {
            return Err(unverified());
        }
        Ok((permit, id))
    }

    #[cfg(unix)]
    fn lock_current(&self) -> Result<(Permit, (u64, u64)), Failure> {
        self.lock(libc::LOCK_SH | libc::LOCK_NB)
    }

    #[cfg(not(unix))]
    fn lock_current(&self) -> Result<(Permit, (u64, u64)), Failure> {
        Err(unverified())
    }
}

pub(crate) struct Policy {
    source: Sources,
    record: Enrollment,
    lock_id: (u64, u64),
    deadline: Instant,
    revoked: tokio::sync::watch::Sender<bool>,
    #[cfg(target_os = "linux")]
    supervisor: std::sync::Mutex<Option<Supervision>>,
}

#[cfg(target_os = "linux")]
struct Supervision {
    control: Arc<super::supervisor::Control>,
    containment: super::containment::Containment,
}

impl Policy {
    pub(super) async fn acquire(
        platform: Platform,
        executable: Option<&[String]>,
        cwd: Option<&Path>,
        stop: &Stop,
        deadline: Instant,
    ) -> CoreResult<Arc<Self>> {
        Self::acquire_for(platform, executable, cwd, stop, deadline, false).await
    }

    pub(super) async fn acquire_for(
        platform: Platform, executable: Option<&[String]>, cwd: Option<&Path>,
        stop: &Stop, deadline: Instant, chat: bool,
    ) -> CoreResult<Arc<Self>> {
        let source = Sources::host(platform).ok_or_else(|| {
            unsupported("Claude app_tools cannot resolve this worker's managed policy.")
        })?;
        let executable = executable.map(<[String]>::to_vec);
        let cwd = cwd.map(Path::to_owned);
        let policy =
            bounded(stop, deadline, move || {
                Self::load(
                    source,
                    platform,
                    executable.as_deref(),
                    cwd.as_deref(),
                    deadline,
                    chat,
                )
            })
            .await?;
        #[cfg(test)]
        let policy = if let Ok(revoked) = super::TEST_SUPERVISOR_FENCE.try_with(Clone::clone) {
            Self { revoked, ..policy }
        } else {
            policy
        };
        Ok(Arc::new(policy))
    }

    fn load(
        source: Sources,
        platform: Platform,
        executable: Option<&[String]>,
        cwd: Option<&Path>,
        deadline: Instant,
        chat: bool,
    ) -> Result<Self, Failure> {
        let (permit, lock_id) = source.lock_current()?;
        let record = source.read(deadline)?;
        drop(permit);
        let deadline = if chat {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| unverified())?;
            let remaining = Duration::from_secs(record.expires_at).saturating_sub(now);
            Instant::now().checked_add(remaining.saturating_sub(Duration::from_secs(2))).ok_or_else(unverified)?
        } else {
            deadline
        };
        let policy = Self {
            source,
            record,
            lock_id,
            deadline,
            revoked: tokio::sync::watch::channel(false).0,
            #[cfg(target_os = "linux")]
            supervisor: std::sync::Mutex::new(None),
        };
        let record = &policy.record;
        let selected = match executable {
            Some(argv) => argv
                .first()
                .and_then(|path| platform::resolve(Path::new(path)).ok()),
            None => super::default_candidate(platform),
        };
        if selected.as_ref() != Some(&record.executable)
            || executable.map_or(&[][..], |argv| &argv[1..]) != record.prefix
            || cwd.is_some_and(|cwd| {
                record.credential_store.starts_with(cwd) || policy.source.record.starts_with(cwd)
            })
        {
            return Err(policy_failure(
                "enrollment_mismatch",
                "Claude app_tools enrollment does not cover the selected launch.",
            ));
        }
        policy.check()?;
        Ok(policy)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }

    pub(super) fn argv(&self) -> Vec<OsString> {
        process::command(
            &[self.record.executable.as_os_str().into()],
            &self.record.prefix,
        )
    }

    pub(super) fn store(&self) -> crate::claims::Store {
        crate::claims::Store::new(Provider::Claude, Some(self.record.credential_store.clone()))
    }

    pub(super) fn environment(
        &self,
        mut env: Vec<(OsString, OsString)>,
    ) -> Vec<(OsString, OsString)> {
        env.retain(|(name, _)| !name.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR"));
        env.push((
            "CLAUDE_CONFIG_DIR".into(),
            self.record.credential_store.as_os_str().into(),
        ));
        env
    }

    pub(crate) fn check(&self) -> Result<(), Failure> {
        self.check_host()?;
        let _permit = self.current_generation()?;
        Ok(())
    }

    pub(super) async fn supervise(&self, operation: &str, relay: bool, stop: &Stop, deadline: Instant) -> CoreResult<()> {
        #[cfg(test)]
        if self.source.fixture {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        {
            let socket = self.source.record.with_extension("sock");
            let stream = super::supervisor::connect(&socket, stop, deadline).await?;
            let control = super::supervisor::attach(
                stream, operation, &self.record.policy_generation, self.lock_id, relay, self.revoked.clone(), stop, deadline,
            ).await?;
            let path = control.cgroup.clone();
            let containment = process::bounded_fs("app-cgroup-enrollment", deadline,
                "The app tools cgroup could not be verified.", move || super::containment::Containment::open(&path)).await?;
            *self.supervisor.lock().unwrap() = Some(Supervision { control: Arc::new(control), containment });
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (operation, relay, stop, deadline);
            Err(unsupported("This platform has no qualified app tools supervisor channel.").into())
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn turn(&self, opening: bool, token: &str, stop: &Stop, deadline: Instant) -> CoreResult<()> {
        #[cfg(test)]
        if self.source.fixture {
            return self.while_live(|| ()).ok_or_else(|| super::revoked().into());
        }
        let control = self.supervisor.lock().unwrap().as_ref()
            .map(|state| Arc::clone(&state.control)).ok_or_else(unverified)?;
        control.turn(opening, token, stop, deadline).await
    }

    #[cfg(target_os = "linux")]
    pub(super) fn fence_delivery(&self) -> Option<tokio::sync::watch::Receiver<Option<bool>>> {
        self.supervisor.lock().unwrap().as_ref().map(|state| state.control.fenced())
    }

    pub(super) async fn await_fence_delivery(&self) {
        #[cfg(target_os = "linux")]
        if let Some(mut delivery) = self.fence_delivery() {
            let _ = tokio::time::timeout(Duration::from_secs(2), delivery.wait_for(Option::is_some)).await;
        }
    }

    pub(super) async fn seal(&self, stop: &Stop, deadline: Instant) -> CoreResult<()> {
        #[cfg(test)]
        if self.source.fixture {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        {
            let control = self.supervisor.lock().unwrap().as_ref()
                .map(|supervisor| Arc::clone(&supervisor.control)).ok_or_else(unverified)?;
            tokio::select! {
                biased;
                () = self.wait_revoked() => Err(super::revoked().into()),
                result = control.seal(stop, deadline) => result,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (stop, deadline);
            Err(unverified().into())
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn requires_live_relay(&self) -> bool {
        !self.source.fixture
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn check_member(&self, pid: u32) -> Result<(), Failure> {
        #[cfg(test)]
        if self.source.fixture {
            return Ok(());
        }
        let containment = self.supervisor.lock().unwrap().as_ref()
            .ok_or_else(unverified)?.containment.clone();
        containment.check(pid)
    }

    pub(super) async fn wait_revoked(&self) {
        let mut state = self.revoked.subscribe();
        let _ = state.wait_for(|revoked| *revoked).await;
    }

    pub(super) fn fence(&self) {
        self.revoked.send_replace(true);
    }

    pub(crate) fn while_live<T>(&self, action: impl FnOnce() -> T) -> Option<T> {
        let state = self.revoked.borrow();
        (!*state).then(action)
    }

    #[cfg(any(target_os = "linux", all(test, unix)))]
    pub(super) fn under_generation<T>(&self, write: impl FnOnce() -> T) -> Result<T, Failure> {
        let _generation = self.current_generation().map_err(|_| super::revoked())?;
        self.while_live(write).ok_or_else(super::revoked)
    }

    fn check_host(&self) -> Result<(), Failure> {
        if *self.revoked.borrow() {
            return Err(super::revoked());
        }
        process::check_deadline(self.deadline)?;
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).ok();
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        let expiry = std::time::Duration::from_secs(self.record.expires_at);
        if wall
            .and_then(|now| now.checked_add(remaining))
            .is_none_or(|end| end >= expiry)
        {
            return Err(policy_failure(
                "enrollment_expired",
                "Claude app_tools enrollment must cover the run deadline.",
            ));
        }
        self.source
            .local_policy(&self.record.credential_store, self.deadline)?;
        if identity(&self.record.executable, false).as_ref() != Some(&self.record.executable_identity)
            || identity(&self.record.credential_store, true).as_ref()
                != Some(&self.record.credential_store_identity)
            || identity(
                &self.record.credential_store.join(".credentials.json"),
                false,
            )
            .as_ref()
                != Some(&self.record.credential_identity)
        {
            return Err(changed());
        }
        Ok(())
    }

    pub(super) fn current_generation(&self) -> Result<Permit, Failure> {
        if *self.revoked.borrow() {
            return Err(super::revoked());
        }
        let (permit, lock_id) = self.source.lock_current()?;
        if lock_id != self.lock_id || self.source.read(self.deadline)? != self.record {
            return Err(changed());
        }
        process::check_deadline(self.deadline)?;
        Ok(permit)
    }

    pub(crate) async fn validate(
        self: &Arc<Self>,
        stop: &Stop,
        deadline: Instant,
    ) -> CoreResult<()> {
        let policy = Arc::clone(self);
        bounded(stop, deadline.min(self.deadline), move || policy.check()).await
    }

    pub(crate) async fn admit(self: &Arc<Self>, stop: &Stop, deadline: Instant) -> CoreResult<Permit> {
        let policy = Arc::clone(self);
        let deadline = deadline.min(self.deadline);
        bounded(stop, deadline, move || policy.check_host()).await?;
        #[cfg(test)]
        if let Ok(hold) = super::TEST_GENERATION_HOLD.try_with(Arc::clone) {
            hold.entered.notify_one();
            process::before_stop(hold.resume.notified(), stop, deadline).await?;
        }
        let policy = Arc::clone(self);
        bounded(stop, deadline, move || policy.current_generation()).await
    }

    pub(crate) fn check_spec(
        &self,
        spec: &Spec,
        environment: &[(OsString, OsString)],
    ) -> Result<(), Failure> {
        let prefix = self.argv();
        if !spec.argv.starts_with(&prefix) || spec.env != environment {
            return Err(policy_failure(
                "enrollment_mismatch",
                "Claude app_tools enrollment does not cover the provider launch.",
            ));
        }
        self.check()
    }
}

fn unverified() -> Failure {
    policy_failure(
        "enrollment_unverified",
        "Claude app_tools requires a current supervisor enrollment and generation lock for this worker.",
    )
}

fn changed() -> Failure {
    policy_failure(
        "enrollment_changed",
        "Claude app_tools enrollment or its bound login or executable changed.",
    )
}

async fn bounded<T: Send + 'static>(
    stop: &Stop,
    deadline: Instant,
    check: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> CoreResult<T> {
    let by = deadline.min(Instant::now() + Duration::from_secs(1));
    let result = process::before_stop(
        process::bounded_fs(
            "app-tools-policy",
            by,
            "Claude app_tools policy could not be checked.",
            check,
        ),
        stop,
        deadline,
    )
    .await?;
    if by < deadline
        && result
            .as_ref()
            .is_err_and(|error| error.code() == Some("timeout"))
    {
        return Err(policy_failure(
            "managed_policy_unresolved",
            "Claude app_tools policy could not be checked within its filesystem budget.",
        )
        .into());
    }
    result
}

#[cfg(unix)]
fn worker() -> Option<String> {
    // SAFETY: geteuid reads process metadata and has no pointer arguments.
    let uid = unsafe { libc::geteuid() };
    (uid != 0).then(|| uid.to_string())
}

#[cfg(not(unix))]
fn worker() -> Option<String> {
    None
}

#[cfg(unix)]
fn trusted_record(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    path.ancestors().enumerate().all(|(index, path)| {
        let safe = fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.uid() == 0
                && meta.mode() & 0o022 == 0
                && if index == 0 {
                    meta.is_file()
                } else {
                    meta.is_dir()
                }
        });
        #[cfg(target_os = "macos")]
        let safe = safe
            && crate::user_cli::filesystem::open(path)
                .and_then(|file| crate::claims::check_schema_acl(&file))
                .is_ok();
        safe
    })
}

#[cfg(not(unix))]
fn trusted_record(_: &Path) -> bool {
    false
}

#[cfg(unix)]
fn identity(path: &Path, directory: bool) -> Option<Vec<i128>> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    if if directory {
        !meta.is_dir()
    } else {
        !meta.is_file()
    } {
        return None;
    }
    if platform::resolve(path).ok()?.as_path() != path {
        return None;
    }
    let mut id = vec![meta.dev().into(), meta.ino().into()];
    if !directory {
        id.extend([
            i128::from(meta.size()),
            i128::from(meta.mtime()),
            i128::from(meta.mtime_nsec()),
            i128::from(meta.ctime()),
            i128::from(meta.ctime_nsec()),
        ]);
    }
    Some(id)
}

#[cfg(not(unix))]
fn identity(_: &Path, _: bool) -> Option<Vec<i128>> {
    None
}

#[cfg(all(test, unix))]
pub(super) fn fixture(directory: &Path, binary: &Path, prefix: String) -> Sources {
    let source = Sources {
        record: directory.join("enrollment.json"),
        managed_root: directory.join("managed"),
        worker: "test-worker".to_owned(),
        fixture: true,
    };
    let store = directory.join("credentials");
    fs::create_dir(&store).unwrap();
    let credentials = store.join(".credentials.json");
    fs::write(&credentials, "synthetic login revision").unwrap();
    let record = serde_json::json!({
        "worker": source.worker,
        "executable": binary,
        "executable_identity": identity(binary, false).unwrap(),
        "prefix": [prefix],
        "credential_store": store,
        "credential_store_identity": identity(&store, true).unwrap(),
        "credential_identity": identity(&credentials, false).unwrap(),
        "login_generation": "login-1",
        "policy_generation": "policy-1",
        "expires_at": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 600,
    });
    fs::write(&source.record, record.to_string()).unwrap();
    fs::write(source.record.with_extension("lock"), []).unwrap();
    source
}

#[cfg(all(test, unix))]
impl Sources {
    pub(super) fn modify(&self, field: &str, value: serde_json::Value) {
        let _permit = self.lock(libc::LOCK_EX).unwrap();
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&self.record).unwrap()).unwrap();
        record[field] = value;
        fs::write(&self.record, record.to_string()).unwrap();
    }

    pub(super) fn remove(&self) {
        let _permit = self.lock(libc::LOCK_EX).unwrap();
        fs::remove_file(&self.record).unwrap();
    }

    pub(super) fn managed(&self) -> &Path {
        &self.managed_root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn generation_permit_serializes_updates_on_the_bound_lock() {
        let root = platform::TemporaryDirectory::for_test();
        let directory = platform::resolve(root.path()).unwrap();
        let binary = platform::resolve(&crate::evidence::schema_fake_cli()).unwrap();
        let source = fixture(&directory, &binary, "fixture".into());
        let argv = [binary.to_str().unwrap().to_owned(), "fixture".to_owned()];
        let policy = Policy::load(
            source.clone(),
            Platform::Linux,
            Some(&argv),
            None,
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap();
        let permit = policy.current_generation().unwrap();
        assert!(source.lock(libc::LOCK_EX | libc::LOCK_NB).is_err());
        drop(permit);

        let (exclusive, _) = source.lock(libc::LOCK_EX | libc::LOCK_NB).unwrap();
        assert!(policy.current_generation().is_err());
        drop(exclusive);

        let lock = source.record.with_extension("lock");
        fs::rename(&lock, directory.join("former.lock")).unwrap();
        fs::write(lock, []).unwrap();
        let failure = policy.current_generation().err().unwrap();
        assert_eq!(failure.to_json()["reason"], "enrollment_changed");
    }

    #[tokio::test]
    async fn cancellation_does_not_wait_for_a_stalled_policy_lookup() {
        let (cancel, stop) = process::stop_channel();
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let check = bounded(&stop, Instant::now() + Duration::from_secs(2), move || {
            entered.send(()).unwrap();
            let _ = paused.recv();
            Ok(())
        });
        let (failure, ()) = tokio::join!(check, async {
            waiting.await.unwrap();
            cancel.request(process::StopReason::Cancel);
        });
        resume.send(()).unwrap();
        assert_eq!(failure.unwrap_err().code(), Some("cancelled"));
    }
}
