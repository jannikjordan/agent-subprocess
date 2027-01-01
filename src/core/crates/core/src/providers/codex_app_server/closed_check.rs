//! The proof of "local calls only" without a prompt: whether a version of Codex
//! still shows that a run's thread is closed. No model is called.

use super::held::{HeldTurn, Route};
use super::local_only::{LocalText, launch, qualification};
use crate::account::local_only::claimed_codex_start;
use crate::base::failure::{Failure, Result};
use crate::providers::{codex_local_only_settings, config_path, unknown_launch_pin};
use crate::rules::local_only::{refused, unknown_pin};
use crate::system::claims::Store;
use crate::system::platform::Environment;
use crate::system::policy::LocalOnly;
use crate::system::process::{
    Invocation, RecordMode, Stop, command, restricted_environment, run_child_in,
};
use std::ffi::OsString;
use std::path::Path;
use tokio::time::Instant;

const FUNCTION: &str = "This run";

/// Start the App Server of `binary` in the private folder `cwd`, with the
/// claimed account folder of this call, and let it show its thread. Only a complete
/// proof and a clean end count. A failure that contradicts the proof says that
/// this version is not closed, every other failure says nothing.
pub(crate) async fn shows_closed(
    binary: &Path,
    cwd: &Path,
    local_only: LocalOnly,
    store: &Store,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    let unproven = || refused(FUNCTION, "Codex did not prove that everything is closed");
    let private = config_path(cwd)?;
    let argv: Vec<OsString> = command(&[binary.as_os_str().into()], launch(private).argv());
    let mut environment: Environment = restricted_environment().into_iter().collect();
    // Whatever replaced the claimed folder is never started on.
    let gate = claimed_codex_start(local_only, store.clone(), &mut environment);
    let environment: Vec<_> = environment.into_iter().collect();
    let mut held = qualification(private, store.clone(), environment.clone())?;
    let invocation = Invocation {
        argv: &argv,
        cwd,
        input: HeldTurn::<LocalText>::start(),
        interactive: true,
        records: RecordMode::LongJson(held.route.record_limit()),
        label: hook_label!("update-proof"),
    };
    let mut on_record = |line: &[u8]| held.record(line, stop, deadline, || Ok::<_, Failure>(()), |_| Ok(()));
    let started = None::<&mut fn()>;
    let child = (invocation, gate);
    let exit = run_child_in(child, &mut on_record, stop, deadline, started, environment, std::convert::identity)
        .await?
        .complete()?;
    if let Some(pin) = unknown_launch_pin(&exit.stderr, &codex_local_only_settings(private)) {
        return Err(unknown_pin(FUNCTION, pin).contradicting().into());
    }
    if !held.attested() || exit.code != 0 {
        return Err(unproven().into());
    }
    Ok(())
}
