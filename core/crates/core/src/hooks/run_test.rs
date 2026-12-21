//! Task-local hooks for typed run tests. These have no binary entry point.

use crate::process::Spec;
use std::cell::RefCell;
use std::io;
use tokio::sync::oneshot;

pub(crate) struct SettlementGate {
    pub entered: oneshot::Sender<()>,
    pub resume: oneshot::Receiver<()>,
}

type SpawnHook = Box<dyn Fn(&Spec) -> io::Result<()>>;

tokio::task_local! {
    pub(crate) static BEFORE_SPAWN: SpawnHook;
    #[cfg(unix)]
    pub(crate) static BEFORE_PROVIDER_EXEC: Box<dyn Fn()>;
    pub(crate) static SETTLEMENT: RefCell<Option<SettlementGate>>;
    pub(crate) static BEFORE_FINISHED: Box<dyn Fn()>;
}

pub(crate) fn before_spawn(spec: &Spec) -> io::Result<()> {
    BEFORE_SPAWN.try_with(|hook| hook(spec)).unwrap_or(Ok(()))
}

#[cfg(unix)]
pub(crate) fn before_provider_exec() {
    let _ = BEFORE_PROVIDER_EXEC.try_with(|hook| hook());
}

pub(crate) async fn pause_settlement() {
    if let Ok(Some(gate)) = SETTLEMENT.try_with(|gate| gate.borrow_mut().take()) {
        let _ = gate.entered.send(());
        let _ = gate.resume.await;
    }
}
