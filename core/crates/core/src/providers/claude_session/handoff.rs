use crate::failure::Failure;
use crate::process::{self, Invocation, Reply, Stop};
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
    result: oneshot::Receiver<Option<bool>>,
    deadline: Instant,
}

impl Probe {
    pub(super) async fn active(self) -> Option<bool> {
        timeout_at(self.deadline, self.result).await.ok()?.ok()?
    }
}

/// Keep cleanup owned by the session even when the advisory answer times out.
pub(super) fn start(
    executable: Vec<OsString>,
    cwd: PathBuf,
    environment: Vec<(OsString, OsString)>,
    id: String,
    startup: Instant,
) -> (Probe, impl Future<Output = ()> + 'static) {
    let now = Instant::now();
    let deadline = now + LIST_TIME.min(startup.saturating_duration_since(now) / 2);
    let (publish, result) = oneshot::channel();
    let (shutdown, stop) = process::stop_channel();
    let task = tokio::spawn(async move {
        active(
            &executable,
            &cwd,
            environment,
            &id,
            &stop,
            deadline,
            publish,
        )
        .await;
    });
    (Probe { result, deadline }, async move {
        shutdown.request(process::StopReason::Cancel);
        let _ = task.await;
    })
}

async fn active(
    executable: &[OsString],
    cwd: &Path,
    environment: Vec<(OsString, OsString)>,
    id: &str,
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
        blank_records: true,
        label: "claude-agents",
    };
    let output = Mutex::new(Vec::new());
    process::run_child_in(
        invocation,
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
    let live_pid = |pid: &Value| pid.as_u64().is_some_and(|pid| pid > 0);
    if entries.iter().any(|entry| {
        live_pid(&entry["pid"])
            && entry["sessionId"]
                .as_str()
                .is_some_and(|listed| listed.eq_ignore_ascii_case(id))
    }) {
        return Some(true);
    }
    entries
        .iter()
        .all(|entry| {
            entry.is_object()
                && (entry["pid"].is_null() || live_pid(&entry["pid"]))
                && (entry["sessionId"].is_null() || entry["sessionId"].is_string())
        })
        .then_some(false)
}
