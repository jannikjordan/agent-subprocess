//! The process `spawn` leaves behind to hold the inherited output pipes.

use crate::reader::Shared;
use fake_cli::scenario;
use fake_cli::stdio::{self, Stream};
use fake_cli::steps::count;
use serde_json::{Map, Value, json};
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Started by `spawn`: `--fake-core-holder <milliseconds> [<ready> <release>
/// [acknowledge] [--done <done>]]` keeps the output pipes it inherited open
/// until the release file exists or the time is up, and creates the ready
/// file once it holds them.
pub(crate) const HOLDER_FLAG: &str = "--fake-core-holder";

/// Holder argument that asks for the acknowledgment.
const ACKNOWLEDGE: &str = "acknowledge";

/// Holder argument before the file it creates once it closed its outputs.
const DONE_FLAG: &str = "--done";

/// What a released holder writes to the stdout it inherited.
const HOLDER_ACK: &[u8] = b"holder released\n";

const MAX_HOLD_MS: u64 = 600_000;

/// Hold the inherited output pipes, as `spawn` describes. The acknowledgment
/// is written only when asked for and only after the release file was seen,
/// never when the deadline ran out.
pub(crate) fn hold(args: &[String]) -> i32 {
    let Some(millis) = args.first().and_then(|value| value.parse().ok()) else {
        return 2;
    };
    if let [_, ready, release, rest @ ..] = args {
        if File::create(ready).is_err() {
            return 2;
        }
        let deadline = Instant::now() + Duration::from_millis(millis);
        while !Path::new(release).exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let released = Path::new(release).exists();
        if rest.iter().any(|arg| arg == ACKNOWLEDGE) && released {
            let _ = io::stdout().write_all(HOLDER_ACK);
        }
        if let Some(done) = rest
            .iter()
            .position(|arg| arg == DONE_FLAG)
            .and_then(|index| rest.get(index + 1))
        {
            // The done file proves the inherited outputs are closed, so a
            // fixture can wait for it instead of for an exit it cannot see.
            if stdio::close(&[Stream::Stdout, Stream::Stderr]).is_err()
                || File::create(done).is_err()
            {
                return 2;
            }
        }
    } else {
        thread::sleep(Duration::from_millis(millis));
    }
    0
}

/// Start a copy of this binary that inherits stdout and stderr and keeps them
/// open, as a provider process left behind by the core would. Its `ready`
/// file shows it holds them; its `release` file lets it go; its optional
/// `done` file shows it closed them again.
pub(crate) fn spawn_holder(
    shared: &Shared,
    base: &Path,
    spawn: &Map<String, Value>,
) -> Result<(), String> {
    let hold_ms = count(spawn, "hold_ms")?.ok_or("spawn needs hold_ms")?;
    if hold_ms > MAX_HOLD_MS {
        return Err(format!(
            "hold_ms must be at most {MAX_HOLD_MS}, got {hold_ms}"
        ));
    }
    let executable =
        std::env::current_exe().map_err(|error| format!("locate fake-core: {error}"))?;
    let mut command = Command::new(executable);
    command.arg(HOLDER_FLAG).arg(hold_ms.to_string());
    let named = |key| spawn.get(key).and_then(Value::as_str);
    match (named("ready"), named("release")) {
        (Some(ready), Some(release)) => {
            command.arg(scenario::resolve(base, ready)?);
            command.arg(scenario::resolve(base, release)?);
        }
        (None, None) => {}
        _ => return Err("spawn needs both ready and release, or neither".to_owned()),
    }
    if spawn.get("acknowledge") == Some(&Value::Bool(true)) {
        if named("release").is_none() {
            return Err("acknowledge needs a release file".to_owned());
        }
        command.arg(ACKNOWLEDGE);
    }
    if let Some(done) = named("done") {
        if named("release").is_none() {
            return Err("done needs a release file".to_owned());
        }
        command.arg(DONE_FLAG).arg(scenario::resolve(base, done)?);
    }
    let child = command
        .stdin(Stdio::null())
        .spawn()
        .map_err(|error| format!("spawn holder: {error}"))?;
    shared.record("spawned", json!({ "child_pid": child.id() }))?;
    Ok(())
}
