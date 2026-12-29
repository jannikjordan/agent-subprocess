//! Scoped cleanup holds for native subprocess evidence tests.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::timeout;

pub(crate) const BOUND: Duration = Duration::from_secs(10);
static GATES: OnceLock<Mutex<HashMap<PathBuf, Arc<Gate>>>> = OnceLock::new();

#[derive(Default)]
pub(crate) struct Gate {
    /// The session's exchange ended, so all the output it waits for is read.
    pub exchanged: Notify,
    pub entered: Notify,
    pub arrived: AtomicBool,
    pub release: Notify,
    pub expired: AtomicBool,
}

impl Gate {
    pub async fn wait(&self) {
        self.arrived.store(true, Ordering::SeqCst);
        self.entered.notify_one();
        if timeout(BOUND, self.release.notified()).await.is_err() {
            self.expired.store(true, Ordering::SeqCst);
        }
    }
}

pub(crate) struct Scope {
    cwd: PathBuf,
    pub gate: Arc<Gate>,
}

impl Scope {
    pub fn new(cwd: &Path) -> Self {
        let gate = Arc::new(Gate::default());
        assert!(
            GATES
                .get_or_init(Default::default)
                .lock()
                .unwrap()
                .insert(cwd.into(), gate.clone())
                .is_none()
        );
        Self {
            cwd: cwd.into(),
            gate,
        }
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        self.gate.release.notify_one();
        GATES.get().unwrap().lock().unwrap().remove(&self.cwd);
    }
}

pub(crate) fn get(cwd: &Path) -> Option<Arc<Gate>> {
    GATES.get()?.lock().unwrap().get(cwd).cloned()
}
