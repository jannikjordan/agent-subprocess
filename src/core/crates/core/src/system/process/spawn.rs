//! Start a contained child: the one spawner thread and the startup bounds.

use crate::base::failure::{Error, Failure, Result};
#[cfg(debug_assertions)]
use crate::base::hooks;
use std::io;
use std::sync::mpsc as sync_mpsc;
use std::sync::OnceLock;
use tokio::sync::oneshot;
use tokio::time::Instant;
#[cfg(test)]
use super::TEST_SPAWN_REPLY_DELAY;
use super::{
    AUTH_VERIFICATION_UNSAFE, CHECK_RUN_ARGUMENTS, Child, CleanupNotice, GRACE, Spec,
    StartFailure, StartGate, StdioMode, Stop, before_stop, check_deadline, cleanup_with_notice, sys,
};

type SpawnRequest = (
    Spec,
    StdioMode,
    Stop,
    Instant,
    StartGate,
    oneshot::Sender<Result<Child>>,
);

static SPAWNER: OnceLock<std::sync::Mutex<sync_mpsc::Sender<SpawnRequest>>> = OnceLock::new();

/// Start the thread that creates every provider process.
///
/// One long-lived thread spawns all children. On Linux the parent-death
/// signal follows the thread that forked the child, so a short-lived worker
/// thread would kill its children when it exits.
pub fn start_spawner(runtime: tokio::runtime::Handle) -> io::Result<()> {
    let (sender, receiver) = sync_mpsc::channel::<SpawnRequest>();
    std::thread::Builder::new()
        .name("spawner".to_owned())
        .spawn(move || {
            let _context = runtime.enter();
            for (spec, mode, stop, deadline, gate, reply) in receiver {
                #[cfg(debug_assertions)]
                let delay = hooks::spawn_delay(spec.label);
                #[cfg(debug_assertions)]
                if mode == StdioMode::Terminal {
                    hooks::exit_gate("claude-terminal-before-spawn");
                }
                let started = if mode != StdioMode::Pipes && stop.is_set() {
                    Err(Failure::cancelled().into())
                } else if mode != StdioMode::Pipes && Instant::now() >= deadline {
                    Err(Failure::timeout().into())
                } else if let Err(failure) = gate.ask(&spec) {
                    Err(failure.into())
                } else {
                    sys::spawn(&spec, mode)
                };
                #[cfg(debug_assertions)]
                if started.is_ok() {
                    if mode == StdioMode::Terminal {
                        hooks::exit_gate("claude-terminal-after-spawn");
                    }
                    if let Some(delay) = delay {
                        std::thread::sleep(delay);
                    }
                }
                // Nobody waits for an unclaimed process; dropping its tree
                // kills and reaps it.
                drop(reply.send(started));
            }
        })?;
    SPAWNER
        .set(std::sync::Mutex::new(sender))
        .map_err(|_| io::Error::other("the spawner is already running"))
}

/// Keep the reactor used by the shared spawner alive across test runtimes.
#[cfg(test)]
pub(crate) fn start_test_spawner() {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        #[cfg(unix)]
        raise_descriptor_limit();
        let (ready, wait) = sync_mpsc::sync_channel(0);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            ready.send(start_spawner(runtime.handle().clone())).unwrap();
            runtime.block_on(std::future::pending::<()>());
        });
        wait.recv().unwrap().unwrap();
    });
}

/// macOS gives a login 256 descriptors, and the tests of this one process run
/// many fake CLIs at the same time. A core runs one operation and needs no more.
#[cfg(all(test, unix))]
fn raise_descriptor_limit() {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: getrlimit only writes the structure it is given.
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
    // macOS refuses more than 10240 for an unlimited maximum.
    let wanted = limit.rlim_max.min(10240);
    if limit.rlim_cur < wanted {
        limit.rlim_cur = wanted;
        // SAFETY: setrlimit only reads the structure it is given.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    }
}

#[cfg(test)]
tokio::task_local! {
    /// How many processes of this task started behind a check.
    pub(crate) static TEST_CHECKED_STARTS: std::sync::Arc<std::sync::atomic::AtomicUsize>;
}

fn request_spawn(
    spec: Spec,
    mode: StdioMode,
    stop: Stop,
    deadline: Instant,
    gate: StartGate,
) -> io::Result<oneshot::Receiver<Result<Child>>> {
    let (reply, receiver) = oneshot::channel();
    let spawner = SPAWNER
        .get()
        .ok_or_else(|| io::Error::other("the spawner is not running"))?;
    spawner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .send((spec, mode, stop, deadline, gate, reply))
        .map_err(|_| io::Error::other("the spawner stopped"))?;
    Ok(receiver)
}

/// Start a contained child and finish its start-up within the caller's budget.
/// `gate` is asked on the spawner thread, right before the process starts.
pub(super) async fn start(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
    mode: StdioMode,
    notice: Option<&CleanupNotice<'_>>,
    gate: StartGate,
) -> std::result::Result<Child, StartFailure> {
    let report_spawn = || {
        let primary = if stop.is_set() {
            Some(Failure::cancelled())
        } else {
            check_deadline(deadline).err()
        };
        if let Some(notice) = notice {
            notice(primary.as_ref(), None);
        }
    };
    let report_spawn = notice.map(|_| &report_spawn as &(dyn Fn() + Sync));
    let gate = match stop.start_check() {
        Some(check) => gate.and(Box::new(move || check())),
        None => gate,
    };
    if stop.is_set() {
        return Err(StartFailure::before_spawn(Failure::cancelled()));
    }
    check_deadline(deadline).map_err(StartFailure::before_spawn)?;
    if CHECK_RUN_ARGUMENTS.try_with(|_| ()).is_ok() {
        spec.check_argument_size()
            .map_err(StartFailure::before_spawn)?;
    }
    #[cfg(test)]
    crate::run_test_hooks::before_spawn(&spec).map_err(StartFailure::before_spawn)?;
    let mut child = spawn_contained_with_status(spec, stop, deadline, mode, report_spawn, gate).await?;
    let started = before_stop(child.tree.start(), stop, deadline)
        .await
        .map_err(Error::from)
        .and_then(|started| started);
    if let Err(error) = started {
        let report = || {
            if let Some(notice) = notice {
                let primary = match &error {
                    Error::Fail(failure) => failure.clone(),
                    Error::Os(error) => crate::base::failure::os_failure(error),
                };
                notice(Some(&primary), None);
            }
        };
        cleanup_with_notice(&mut child, notice.map(|_| &report as &(dyn Fn() + Sync))).await;
        return Err(StartFailure::after_spawn(error));
    }
    if stop.is_set() {
        cleanup_with_notice(&mut child, report_spawn).await;
        return Err(StartFailure::after_spawn(Failure::cancelled()));
    }
    Ok(child)
}

pub(super) async fn spawn_contained_with_status(
    spec: Spec,
    stop: &Stop,
    deadline: Instant,
    mode: StdioMode,
    unconfirmed: Option<&(dyn Fn() + Sync)>,
    gate: StartGate,
) -> std::result::Result<Child, StartFailure> {
    let missing_confirmation = || {
        if mode == StdioMode::GuiAuth {
            StartFailure::after_spawn(Failure::new(
                "auth_cleanup_unsafe",
                AUTH_VERIFICATION_UNSAFE,
            ))
        } else {
            StartFailure::after_spawn(io::Error::other("the spawner stopped"))
        }
    };
    #[cfg(test)]
    let delay = TEST_SPAWN_REPLY_DELAY.try_with(|(label, ready, permit)| {
        (*label == spec.label).then(|| (ready.clone(), permit.clone()))
    }).ok().flatten();
    #[cfg(test)]
    let checked = !gate.is_open();
    let reply = request_spawn(spec, mode, stop.clone(), deadline, gate)
        .map_err(StartFailure::before_spawn)?;
    let spawn = async {
        let result = reply.await;
        #[cfg(test)]
        if let Some((ready, permit)) = delay {
            ready.notify_one();
            permit.notified().await;
        }
        result
    };
    tokio::pin!(spawn);
    match before_stop(&mut spawn, stop, deadline).await {
        Ok(Ok(Ok(child))) => {
            #[cfg(test)]
            if checked {
                let _ = TEST_CHECKED_STARTS.try_with(|starts| starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
            }
            Ok(child)
        }
        Ok(Ok(Err(error))) => Err(StartFailure::before_spawn(error)),
        Ok(Err(_)) => Err(missing_confirmation()),
        Err(failure) => {
            #[cfg(debug_assertions)]
            if mode == StdioMode::Terminal {
                for stage in [
                    "claude-terminal-before-spawn",
                    "claude-terminal-after-spawn",
                ] {
                    if let Some(directory) = hooks::exit_gate_directory(stage) {
                        let _ = hooks::touch(&directory.join("cancel-observed"));
                    }
                }
            }
            // The spawner still owns a possible child. Report the bound while
            // retaining its reply and taking ownership once it arrives.
            let spawned = if let Some(notice) = unconfirmed {
                match tokio::time::timeout(GRACE, &mut spawn).await {
                    Ok(result) => result,
                    Err(_) => {
                        notice();
                        spawn.await
                    }
                }
            } else {
                spawn.await
            };
            match spawned {
                Ok(Ok(mut child)) => {
                    cleanup_with_notice(&mut child, unconfirmed).await;
                    Err(StartFailure::after_spawn(failure))
                }
                Ok(Err(_)) => Err(StartFailure::before_spawn(failure)),
                Err(_) if mode == StdioMode::GuiAuth => Err(missing_confirmation()),
                Err(_) => Err(StartFailure::after_spawn(failure)),
            }
        }
    }
}
