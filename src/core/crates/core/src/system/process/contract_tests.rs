//! The stop, settle and verdict contract of each way to run a child.

use super::session::{ONE_TURN_EXIT, ONE_TURN_SETTLED};
use super::*;
use crate::base::failure::{Error, Failure, Result};
use crate::system::platform::TemporaryDirectory;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
    let helper = Helper::new(serde_json::json!([{"exit":0}]));
    let (handle, stop) = stop_channel();
    handle.request(StopReason::Cancel);
    let (result, settled) = with_observed_child(helper.spec(), &stop, Instant::now() + PATIENCE, |_, _| async {
        Ok(())
    })
    .await;
    assert_eq!(code(result.unwrap_err()), "cancelled");
    assert!(settled);
}

#[tokio::test]
async fn an_observed_helper_that_fails_after_its_spawn_is_not_settled() {
    let helper = Helper::new(serde_json::json!([{"exit":0}]));
    let mut spec = helper.spec();
    spec.argv = vec![helper.directory.path().join("missing").into()];
    let (_handle, stop) = stop_channel();
    let (result, settled) =
        with_observed_child(spec, &stop, Instant::now() + PATIENCE, |_, _| async { Ok(()) }).await;
    assert!(result.is_err());
    // POSIX creates the child before it can report a failed exec.
    assert_eq!(settled, cfg!(windows));
}

#[tokio::test]
async fn an_observed_helper_returns_its_exchange_and_settles() {
    let helper = Helper::new(serde_json::json!([{"exit":0}]));
    let (_handle, stop) = stop_channel();
    let (result, settled) = with_observed_child(helper.spec(), &stop, Instant::now() + PATIENCE, |_, output| async {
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
    let (result, settled) = with_observed_child(helper.spec(), &stop, Instant::now() + PATIENCE, |_, _| async move {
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
    let result = with_auth_child(helper.spec(), &stop, Instant::now() + PATIENCE, |_, _| async move {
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
        helper.spec(),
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
    let result = with_one_turn_child(helper.spec(), &stop, Instant::now() + PATIENCE, |_, output| async {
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
        let (value, verdict) = one_turn_exit(&stop, async {
            ONE_TURN_SETTLED.with(|cell| cell.set(settled));
            ONE_TURN_EXIT.with(|cell| cell.set(exit));
            Ok(7)
        })
        .await
        .unwrap();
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
        let asked = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&asked);
        let gate: InputGate = Box::new(move || {
            assert_eq!(std::thread::current().name(), Some("spawner"));
            seen.store(true, Ordering::SeqCst);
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
        let result = SPAWN_GATE
            .scope(
                Some(gate).into(),
                run_child(invocation, &mut |_| Ok(Reply::Nothing), &stop, Instant::now() + PATIENCE, None),
            )
            .await;
        assert!(asked.load(Ordering::SeqCst));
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
