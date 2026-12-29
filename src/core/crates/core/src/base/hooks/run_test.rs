//! Task-local hooks for typed run tests. These have no binary entry point.

use crate::system::process::Spec;
use std::cell::RefCell;
use std::io;
use tokio::sync::oneshot;

pub(crate) struct SettlementGate {
    pub entered: oneshot::Sender<()>,
    pub resume: oneshot::Receiver<()>,
}

/// Whether the screening of a configured run still holds its sources when the
/// result is published.
#[derive(Default)]
pub(crate) struct ScreenProbe {
    pub screen: RefCell<std::sync::Weak<crate::screening::user_cli::screen::Screen>>,
    pub held_at_finish: std::cell::Cell<Option<bool>>,
}

type SpawnHook = Box<dyn Fn(&Spec) -> io::Result<()>>;

tokio::task_local! {
    pub(crate) static BEFORE_SPAWN: SpawnHook;
    pub(crate) static SETTLEMENT: RefCell<Option<SettlementGate>>;
    pub(crate) static BEFORE_FINISHED: Box<dyn Fn()>;
    pub(crate) static SCREENED: std::rc::Rc<ScreenProbe>;
}

pub(crate) fn before_spawn(spec: &Spec) -> io::Result<()> {
    BEFORE_SPAWN.try_with(|hook| hook(spec)).unwrap_or(Ok(()))
}

pub(crate) async fn pause_settlement() {
    if let Ok(Some(gate)) = SETTLEMENT.try_with(|gate| gate.borrow_mut().take()) {
        let _ = gate.entered.send(());
        let _ = gate.resume.await;
    }
}
