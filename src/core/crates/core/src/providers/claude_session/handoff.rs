use crate::system::policy::LocalOnly;
use crate::system::process::StartGate;
use crate::base::failure::Failure;
use crate::system::process::{self, Invocation, Reply, Stop};
use crate::providers::{Shape, parse_value};
use serde_json::Value;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout_at};

const LIST_BYTES: usize = 256 * 1024;
const LIST_TIME: Duration = Duration::from_secs(2);

/// The native CLI lists active sessions across workspaces. Treat incomplete
/// output as unavailable and keep the raw listing out of session events.
pub(super) struct Probe {
    begin: oneshot::Sender<Instant>,
    result: oneshot::Receiver<Option<bool>>,
}

impl Probe {
    pub(super) async fn active(self, startup: Instant) -> Option<bool> {
        let now = Instant::now();
        let deadline = now + LIST_TIME.min(startup.saturating_duration_since(now) / 2);
        self.begin.send(deadline).ok()?;
        timeout_at(deadline, self.result).await.ok()?.ok()?
    }
}

/// Prepare the advisory worker. Only the verified session can start its child.
pub(super) fn prepare(
    executable: Vec<OsString>,
    cwd: PathBuf,
    environment: Vec<(OsString, OsString)>,
    (id, local_only): (String, LocalOnly),
) -> (Probe, impl Future<Output = ()> + 'static) {
    let (begin, start) = oneshot::channel();
    let (publish, result) = oneshot::channel();
    let (shutdown, stop) = process::stop_channel();
    let task = tokio::spawn(async move {
        if let Ok(deadline) = start.await {
            active(
                &executable,
                &cwd,
                environment,
                (&id, local_only),
                &stop,
                deadline,
                publish,
            )
            .await;
        }
    });
    (Probe { begin, result }, async move {
        shutdown.request(process::StopReason::Cancel);
        let _ = task.await;
    })
}

async fn active(
    executable: &[OsString],
    cwd: &Path,
    environment: Vec<(OsString, OsString)>,
    (id, local_only): (&str, LocalOnly),
    stop: &Stop,
    deadline: Instant,
    publish: oneshot::Sender<Option<bool>>,
) {
    let argv = process::command(executable, ["agents", "--json"]);
    let invocation = Invocation {
        argv: &argv,
        cwd,
        input: Vec::new(),
        interactive: false,
        records: crate::system::process::RecordMode::Text,
        label: hook_label!("claude-agents"),
    };
    let output = Mutex::new(Vec::new());
    process::run_child_in(
        (invocation, StartGate::never_in_local_only(local_only, "A Claude chat")),
        &mut |line| {
            let mut output = output.lock().unwrap();
            if output.len() + line.len() > LIST_BYTES {
                return Err(Failure::protocol(
                    "The Claude active session list exceeds its limit.",
                ));
            }
            output.extend_from_slice(line);
            Ok(Reply::Nothing)
        },
        stop,
        deadline,
        None::<&mut fn()>,
        environment,
        |exit| {
            let active = exit
                .ok()
                .and_then(|exit| exit.complete().ok())
                .filter(|exit| exit.code == 0)
                .and_then(|_| parse_list(&output.lock().unwrap(), id));
            let _ = publish.send(active);
        },
    )
    .await;
}

fn parse_list(output: &[u8], id: &str) -> Option<bool> {
    let entries = parse_value(
        std::str::from_utf8(output).ok()?,
        &Shape::Array(&Shape::Unique),
    )?;
    let entries = entries.as_array()?;
    let mut valid = true;
    for entry in entries {
        if entry["pid"].as_u64().is_some_and(|pid| pid > 0)
            && entry["sessionId"]
                .as_str()
                .is_some_and(|listed| listed.eq_ignore_ascii_case(id))
        {
            return Some(true);
        }
        valid &= valid_entry(entry);
    }
    valid.then_some(false)
}

fn valid_entry(entry: &Value) -> bool {
    entry["cwd"].as_str().is_some_and(|cwd| !cwd.is_empty())
        && matches!(entry["kind"].as_str(), Some("interactive" | "background"))
        && entry["startedAt"].is_u64()
        && entry
            .get("pid")
            .is_none_or(|pid| pid.as_u64().is_some_and(|pid| pid > 0))
        && entry.get("sessionId").is_none_or(Value::is_string)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::system::platform::TemporaryDirectory;
    use crate::system::policy::Source;
    use crate::system::process::{marker_program, start_test_spawner};

    #[tokio::test]
    async fn the_session_listing_starts_nothing_in_the_mode() {
        start_test_spawner();
        for (local_only, ran) in [(LocalOnly::On(Source::Client), false), (LocalOnly::Off, true)] {
            let root = TemporaryDirectory::new().unwrap();
            let (argv, mark) = marker_program(root.path());
            let asked = ("00000000-0000-4000-8000-000000000001".to_owned(), local_only);
            let (probe, cleanup) = prepare(argv, root.path().to_owned(), Vec::new(), asked);
            probe.active(Instant::now() + Duration::from_secs(8)).await;
            cleanup.await;
            assert_eq!(mark.exists(), ran, "{local_only:?}");
        }
    }
}
