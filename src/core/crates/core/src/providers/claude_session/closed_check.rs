//! The proof of "local calls only" without a prompt: whether a version of
//! Claude Code still shows that it is closed. No model is called.

use super::guarded::{GuardedTurn, Hold};
use super::proof::Proof;
use crate::account::local_only::admit_start;
use crate::base::failure::Result;
use crate::system::policy::LocalOnly;
use crate::system::process::{Invocation, RecordMode, Reply, Stop, run_child_with_settlement};
use std::ffi::OsString;
use std::path::Path;
use tokio::time::Instant;

/// Ask the process of `argv`, a run's launch, for its setup and settings and
/// its MCP servers, then close its input. Only a clean end proves anything.
/// A failure that contradicts the proof says that this version is not closed,
/// every other failure says nothing.
pub(crate) async fn shows_closed(
    argv: &[OsString],
    cwd: &Path,
    local_only: LocalOnly,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    let proof = Proof::local_only(argv);
    let unproven = proof.unproven();
    let gate = admit_start(local_only, "Updating a CLI", cwd, stop, deadline).await?;
    let mut turn = GuardedTurn::new(Hold::Nothing, Some(proof), "");
    let invocation = Invocation {
        argv,
        cwd,
        input: GuardedTurn::start(),
        interactive: true,
        records: RecordMode::StrictJson,
        label: hook_label!("update-proof"),
    };
    let opened = turn.opening();
    let mut on_record = |line: &[u8]| turn.record(line, || (), |_| Ok(Reply::Nothing));
    let exit = run_child_with_settlement(
        (invocation, gate, opened), &mut on_record, stop, deadline, None, &|_, _| (),
    )
    .await?
    .complete()?;
    if !turn.released() || exit.code != 0 {
        return Err(unproven.into());
    }
    Ok(())
}
