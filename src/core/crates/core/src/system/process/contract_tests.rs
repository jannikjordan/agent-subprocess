//! The stop, settle and verdict contract of each way to run a child.

use crate::system::process::StartGate;
use super::session::Closed;
use super::*;
use crate::base::failure::{Error, Failure, Result};
use crate::system::platform::TemporaryDirectory;
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use tokio::time::Instant;

const PATIENCE: Duration = Duration::from_secs(30);

/// A fake CLI that runs `steps` and the directory its relative files land in.
struct Helper {
    directory: TemporaryDirectory,
}

impl Helper {
    fn new(steps: serde_json::Value) -> Self {
        start_test_spawner();
        let directory = TemporaryDirectory::for_test();
        let scenario = serde_json::json!({"run":{"steps":steps}});
        std::fs::write(directory.path().join("scenario.json"), scenario.to_string()).unwrap();
        Self { directory }
    }

    fn argv(&self) -> Vec<OsString> {
        vec![
            crate::rules::evidence::schema_fake_cli().into(),
            self.directory.path().join("scenario.json").into(),
        ]
    }

    fn spec(&self) -> Spec {
        Spec {
            argv: self.argv(),
            cwd: self.directory.path().to_owned(),
            env: vec![],
            label: "session",
        }
    }
}

fn code(error: Error) -> &'static str {
    error.into_failure().code
}

async fn read_to_end(mut output: ChildOutput) -> Result<()> {
    tokio::io::copy(&mut output, &mut tokio::io::sink()).await?;
    Ok(())
}

#[tokio::test]
async fn an_observed_helper_counts_as_settled_when_it_never_started() {
    let helper = Helper::new(serde_json::json!([{"touch":"started"}, {"exit":0}]));
    let (handle, stop) = stop_channel();
    handle.request(StopReason::Cancel);
    let (result, settled) = with_observed_child((helper.spec(), crate::system::process::StartGate::outside_local_only()), &stop, Instant::now() + PATIENCE, |_, _| async {
        Ok(())
    })
    .await;
    assert_eq!(code(result.unwrap_err()), "cancelled");
    assert!(settled);
    assert!(!helper.directory.path().join("started").exists());
}

#[tokio::test]
async fn an_observed_helper_that_fails_after_its_spawn_is_not_settled() {
    let helper = Helper::new(serde_json::json!([{"exit":0}]));
    let mut spec = helper.spec();
    spec.argv = vec![helper.directory.path().join("missing").into()];
    let (_handle, stop) = stop_channel();
    let (result, settled) =
        with_observed_child((spec, crate::system::process::StartGate::outside_local_only()), &stop, Instant::now() + PATIENCE, |_, _| async { Ok(()) }).await;
    assert!(result.is_err());
    // POSIX creates the child before it can report a failed exec.
    assert_eq!(settled, cfg!(windows));
}

#[tokio::test]
async fn an_observed_helper_returns_its_exchange_and_settles() {
    let helper = Helper::new(serde_json::json!([{"exit":0}]));
    let (_handle, stop) = stop_channel();
    let (result, settled) = with_observed_child((helper.spec(), crate::system::process::StartGate::outside_local_only()), &stop, Instant::now() + PATIENCE, |_, output| async {
        read_to_end(output).await?;
        Ok(7)
    })
    .await;
    assert_eq!(result.unwrap(), 7);
    assert!(settled);
}

#[tokio::test]
async fn a_stop_ends_an_observed_exchange() {
    let helper = Helper::new(serde_json::json!([{"sleep_ms":60000}, {"exit":0}]));
    let (handle, stop) = stop_channel();
    let (result, settled) = with_observed_child((helper.spec(), crate::system::process::StartGate::outside_local_only()), &stop, Instant::now() + PATIENCE, |_, _| async move {
        handle.request(StopReason::Cancel);
        std::future::pending::<Result<()>>().await
    })
    .await;
    assert_eq!(code(result.unwrap_err()), "cancelled");
    assert!(settled);
}

#[tokio::test]
async fn an_auth_exchange_handles_its_own_stop() {
    let helper = Helper::new(serde_json::json!([{"sleep_ms":60000}, {"exit":0}]));
    let (handle, stop) = stop_channel();
    let waited = stop.clone();
    let result = with_auth_child((helper.spec(), crate::system::process::StartGate::outside_local_only()), &stop, Instant::now() + PATIENCE, |_, _| async move {
        handle.request(StopReason::Cancel);
        waited.wait().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        Ok(7)
    })
    .await;
    assert_eq!(result.unwrap(), 7);
}

#[tokio::test]
async fn a_session_stop_beats_the_result_of_its_exchange() {
    let helper = Helper::new(serde_json::json!([{"sleep_ms":60000}, {"exit":0}]));
    let (handle, stop) = stop_channel();
    let result = with_session_child_diagnostics(
        (helper.spec(), crate::system::process::StartGate::outside_local_only()),
        &stop,
        Instant::now() + PATIENCE,
        |_, _| async move {
            handle.request(StopReason::Cancel);
            tokio::task::yield_now().await;
            Ok(())
        },
        |_| None,
        None,
        |error, _| error,
    )
    .await;
    assert_eq!(code(result.unwrap_err()), "cancelled");
}

#[tokio::test]
async fn a_one_turn_reports_the_session_error_before_the_exit_status() {
    let helper = Helper::new(serde_json::json!([{"exit":7}]));
    let (_handle, stop) = stop_channel();
    let result = with_one_turn_child((helper.spec(), crate::system::process::StartGate::outside_local_only()), &stop, Instant::now() + PATIENCE, |_, output| async {
        read_to_end(output).await?;
        Err::<(), _>(Failure::protocol("The session failed.").into())
    })
    .await;
    assert_eq!(result.unwrap_err().into_failure().message, "The session failed.");
}

#[tokio::test]
async fn a_one_turn_verdict_judges_stop_settlement_and_exit_status_in_order() {
    for (stopped, settled, exit, expected) in [
        (true, false, None, Some(("cancelled", "cancelled"))),
        (false, false, Some(0), Some(("protocol_error", "did not exit and settle"))),
        (false, true, Some(1), Some(("provider_error", "exited unsuccessfully"))),
        (false, true, None, Some(("protocol_error", "without an observed exit status"))),
        (false, true, Some(0), None),
    ] {
        let (handle, stop) = stop_channel();
        if stopped {
            handle.request(StopReason::Cancel);
        }
        let (value, verdict) = Closed { value: 7, exit, settled }.verdict(&stop);
        assert_eq!(value, 7);
        match expected {
            None => verdict.unwrap(),
            Some((expected, message)) => {
                let failure = verdict.unwrap_err().into_failure();
                assert_eq!(failure.code, expected, "{failure:?}");
                assert!(failure.message.to_lowercase().contains(message), "{failure:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_spawn_gate_is_asked_on_the_spawner_and_can_refuse() {
    for refuse in [true, false] {
        let helper = Helper::new(serde_json::json!([{"touch":"started"}, {"exit":0}]));
        let asked = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&asked);
        let gate: InputGate = Box::new(move || {
            assert_eq!(std::thread::current().name(), Some("spawner"));
            seen.fetch_add(1, Ordering::SeqCst);
            if refuse {
                Err(Failure::new("usage_unavailable", "Synthetic proof expired."))
            } else {
                Ok(())
            }
        });
        let argv = helper.argv();
        let invocation = Invocation {
            argv: &argv,
            cwd: helper.directory.path(),
            input: Vec::new(),
            interactive: false,
            records: RecordMode::Json,
            label: "run",
        };
        let (_handle, stop) = stop_channel();
        let result = run_child(
            (invocation, StartGate::checked(gate)),
            &mut |_| Ok(Reply::Nothing),
            &stop,
            Instant::now() + PATIENCE,
            None,
        )
        .await;
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert_eq!(helper.directory.path().join("started").exists(), !refuse);
        match result {
            Ok(exit) => assert!(!refuse && exit.code == 0),
            Err(error) => {
                assert!(refuse);
                assert_eq!(code(error), "usage_unavailable");
            }
        }
    }
}

#[tokio::test]
async fn a_start_without_a_check_creates_no_process_in_the_mode() {
    let helper = Helper::new(serde_json::json!([{"touch":"started"}, {"exit":0}]));
    let (_handle, stop) = stop_channel();
    let deadline = Instant::now() + PATIENCE;
    let on = crate::system::policy::LocalOnly::On(crate::system::policy::Source::Client);
    // A second check behind it does not open the start again.
    let gate = StartGate::never_in_local_only(on, "Test").and(Box::new(|| Ok(())));
    let started = start(helper.spec(), &stop, deadline, StdioMode::Pipes, None, gate);
    let failure = started.await.err().expect("refused");
    assert_eq!(code(failure.error), "local_only_refused");
    assert!(!helper.directory.path().join("started").exists());
}

#[tokio::test]
async fn a_spawn_gate_judges_the_moment_a_queued_start_is_served() {
    let helper = Helper::new(serde_json::json!([{"touch":"started"}, {"exit":0}]));
    let (_handle, stop) = stop_channel();
    let refusal = || Failure::new("usage_unavailable", "Synthetic proof expired.");
    // The first gate holds the one spawner thread while the second start waits behind it.
    let (release, held) = mpsc::channel::<()>();
    let blocker: InputGate = Box::new(move || {
        assert_eq!(std::thread::current().name(), Some("spawner"));
        // A failed test drops `release`, so the shared spawner never stays held.
        let _ = held.recv_timeout(PATIENCE);
        Err(refusal())
    });
    let expired = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&expired);
    let gate: InputGate = Box::new(move || {
        if seen.load(Ordering::SeqCst) {
            Err(refusal())
        } else {
            Ok(())
        }
    });
    // A first spec may build the fake CLI, which must not use up the deadline.
    let (held_spec, queued_spec) = (helper.spec(), helper.spec());
    let deadline = Instant::now() + PATIENCE;
    let first = start(held_spec, &stop, deadline, StdioMode::Pipes, None, StartGate::checked(blocker));
    let queued = start(queued_spec, &stop, deadline, StdioMode::Pipes, None, StartGate::checked(gate));
    tokio::pin!(first, queued);
    // One poll sends each request; the held gate keeps both unanswered.
    tokio::select! {
        biased;
        _ = &mut first => panic!("the first start is held"),
        _ = &mut queued => panic!("the queued start is not served yet"),
        () = std::future::ready(()) => {}
    }
    expired.store(true, Ordering::SeqCst);
    release.send(()).unwrap();
    assert!(first.await.is_err());
    let failure = queued.await.err().expect("the expired check refuses the start");
    assert!(!failure.child_may_have_started);
    assert_eq!(code(failure.error), "usage_unavailable");
    assert!(!helper.directory.path().join("started").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_dropped_exchange_leaves_stderr_readable_for_a_descendant() {
    start_test_spawner();
    let directory = TemporaryDirectory::for_test();
    let path = |name: &str| directory.path().join(name);
    // The descendant starts its own session: one left in the group ends with the drop.
    // Both loops give up on their own, so a failed test leaves no process behind.
    // The late write is far more than a pipe holds: it needs a live reader.
    let script = r#"
        perl -MPOSIX -e 'POSIX::setsid() > 0 or die; exec @ARGV' /bin/sh -c '
            n=0
            while :; do
                case "$(ps -o stat= -p $1)" in ""|Z*) break;; esac
                n=$((n+1)); [ $n -lt 3000 ] || exit 1; sleep 0.01
            done
            : > leader_gone
            n=0
            while [ ! -e go ]; do n=$((n+1)); [ $n -lt 3000 ] || exit 1; sleep 0.01; done
            dd if=/dev/zero bs=65536 count=64 >&2 2>/dev/null && : > wrote
        ' sh $$ </dev/null >/dev/null &
    "#;
    let spec = Spec {
        argv: ["/bin/sh", "-c", script].map(OsString::from).to_vec(),
        cwd: directory.path().to_owned(),
        env: vec![],
        label: "session",
    };
    let appears = async |name: &str| {
        let until = Instant::now() + PATIENCE;
        while !path(name).exists() {
            assert!(Instant::now() < until, "{name} did not appear");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    // No test here turns orphan adoption on, so no other test's sweep reaps the descendant.
    #[cfg(target_os = "linux")]
    assert!(!sys::orphan_adoption_available());
    let (_handle, stop) = stop_channel();
    let (entered, exchange_entered) = tokio::sync::oneshot::channel();
    let abandoned = with_auth_child((spec, crate::system::process::StartGate::outside_local_only()), &stop, Instant::now() + PATIENCE, |input, output| async move {
        let _pipes = (input, output);
        entered.send(()).unwrap();
        std::future::pending::<Result<()>>().await
    });
    tokio::select! {
        result = abandoned => panic!("the exchange never ends: {result:?}"),
        () = async {
            exchange_entered.await.unwrap();
            appears("leader_gone").await;
        } => {}
    }
    std::fs::write(path("go"), b"").unwrap();
    appears("wrote").await;
}

/// A started run whose leader left one descendant in its group. Nothing here
/// is signalled by number: each process answers when the test lets it go, and
/// gives up on its own.
#[cfg(unix)]
struct Grouped {
    helper: Helper,
    child: Child,
}

#[cfg(unix)]
impl Grouped {
    /// With `leader_stays` the leader waits like its descendant, else it has exited.
    async fn start(leader_stays: bool) -> Self {
        let descendant = serde_json::json!([
            {"touch":"ready"},
            {"wait_for_file":"go", "timeout_ms":30000},
            {"touch":"answered"}
        ]);
        let mut steps = vec![
            serde_json::json!({"write_pid":"leader"}),
            serde_json::json!({"spawn":{"steps":descendant}}),
            serde_json::json!({"wait_for_file":"ready"}),
        ];
        if leader_stays {
            steps.push(serde_json::json!({"wait_for_file":"go", "timeout_ms":30000}));
            steps.push(serde_json::json!({"touch":"leader_answered"}));
        }
        let helper = Helper::new(steps.into());
        let spec = helper.spec();
        let (_handle, stop) = stop_channel();
        let mut child = start(spec, &stop, Instant::now() + PATIENCE, StdioMode::Pipes, None, crate::system::process::StartGate::outside_local_only())
            .await
            .map_err(|failure| failure.error)
            .unwrap();
        if leader_stays {
            assert!(helper.appears("ready", PATIENCE).await);
        } else {
            assert_eq!(child.tree.wait().await, 0);
        }
        Self { helper, child }
    }
}

#[cfg(unix)]
impl Helper {
    /// Whether the scenario file `name` shows up within `limit`.
    async fn appears(&self, name: &str, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        while !self.directory.path().join(name).exists() {
            if Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        true
    }

    /// Let the waiting processes go.
    fn release_processes(&self) {
        std::fs::write(self.directory.path().join("go"), b"").unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn descendants_end_with_a_dropped_run_whose_leader_exited() {
    let run = Grouped::start(false).await;
    drop(run.child);
    run.helper.release_processes();
    let answered = run.helper.appears("answered", Duration::from_secs(2)).await;
    assert!(!answered, "the descendant outlived its run");
}

#[cfg(unix)]
#[tokio::test]
async fn a_released_tree_signals_nothing_more() {
    for leader_stays in [false, true] {
        let mut run = Grouped::start(leader_stays).await;
        run.child.tree.release();
        drop(run.child);
        run.helper.release_processes();
        assert!(run.helper.appears("answered", PATIENCE).await, "the descendant was signalled");
        if leader_stays {
            assert!(run.helper.appears("leader_answered", PATIENCE).await, "the leader was signalled");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_exit_poll_leaves_the_tree_able_to_stop() {
    let mut run = Grouped::start(true).await;
    let leader = std::fs::read_to_string(run.helper.directory.path().join("leader")).unwrap();
    let leader: i32 = leader.parse().unwrap();
    let mut status = 0;
    // SAFETY: ends and reaps the leader of this test's run in place of the tree.
    unsafe {
        assert_eq!(libc::kill(leader, libc::SIGKILL), 0);
        assert_eq!(libc::waitpid(leader, &mut status, 0), leader);
    }
    let polled = tokio::time::timeout(Duration::from_millis(100), run.child.tree.wait()).await;
    assert!(polled.is_err(), "no exit can be seen");
    // The descendant still holds the group, so the number is still this run's.
    assert!(run.child.tree.stop(true).await, "the group was not signalled");
    run.helper.release_processes();
    let answered = run.helper.appears("answered", Duration::from_millis(500)).await;
    assert!(!answered, "the descendant was not ended");
}

#[cfg(unix)]
#[tokio::test]
async fn a_drop_signals_nothing_once_the_leader_is_not_the_core_child() {
    let run = Grouped::start(false).await;
    let leader = std::fs::read_to_string(run.helper.directory.path().join("leader")).unwrap();
    let leader: i32 = leader.parse().unwrap();
    let mut status = 0;
    // SAFETY: reaps the exited leader of this test's run in place of the tree.
    assert_eq!(unsafe { libc::waitpid(leader, &mut status, 0) }, leader);
    drop(run.child);
    run.helper.release_processes();
    let answered = run.helper.appears("answered", PATIENCE).await;
    assert!(answered, "the drop signalled a number it no longer owned");
}
