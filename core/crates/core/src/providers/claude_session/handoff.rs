use crate::failure::Failure;
use crate::process::{self, Invocation, Reply, Stop};
use crate::providers::{Shape, parse_value};
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

const LIST_BYTES: usize = 256 * 1024;
const LIST_TIME: Duration = Duration::from_secs(2);

/// The native CLI lists active sessions across workspaces. Treat incomplete
/// output as unavailable and keep the raw listing out of session events.
pub(super) async fn active(
    executable: &[OsString],
    cwd: &Path,
    environment: &[(OsString, OsString)],
    id: &str,
    stop: &Stop,
    startup: Instant,
) -> Option<bool> {
    let argv = process::command(executable, ["agents", "--json"]);
    let invocation = Invocation {
        argv: &argv,
        cwd,
        input: Vec::new(),
        interactive: false,
        blank_records: true,
        label: "claude-agents",
    };
    let now = Instant::now();
    let deadline = now + LIST_TIME.min(startup.saturating_duration_since(now) / 2);
    let mut output = Vec::new();
    let exit = process::run_child_in(
        invocation,
        &mut |line| {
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
        environment.to_vec(),
    )
    .await
    .ok()?
    .complete()
    .ok()?;
    if exit.code != 0 {
        return None;
    }
    let entries = parse_value(
        std::str::from_utf8(&output).ok()?,
        &Shape::Array(&Shape::Unique),
    )?;
    let mut available = true;
    for entry in entries.as_array()? {
        match (entry["sessionId"].as_str(), entry["pid"].as_u64()) {
            (Some(listed), Some(pid)) if pid > 0 && listed.eq_ignore_ascii_case(id) => {
                return Some(true);
            }
            (Some(_), Some(pid)) if pid > 0 => {}
            _ => available = false,
        }
    }
    available.then_some(false)
}
