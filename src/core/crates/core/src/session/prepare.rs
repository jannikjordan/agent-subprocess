//! Everything that has to succeed before the adapter of a session starts.

use super::*;

/// What a session needs before its adapter starts.
pub(super) struct Prepared {
    pub(super) adapter: Box<dyn Adapter>,
    pub(super) request: OpenSession,
    pub(super) startup: Instant,
    pub(super) claim: Arc<WriterClaim>,
    pub(super) modes: &'static [&'static str],
}

/// Select the adapter and claim the store. None when the session was closed
/// while the CLI was still being selected.
#[expect(
    clippy::too_many_arguments,
    reason = "the parts of the opening session that run_open owns and goes on using; a struct would exist for this one call"
)]
pub(super) async fn prepare(
    id: &RunIdentity,
    request: Result<OpenSession>,
    writer: &Writer,
    frames: &mut mpsc::Receiver<Inbound>,
    close: &mut watch::Receiver<Option<String>>,
    stop: &Stop,
    start: Instant,
    mode: &mut Mode<'_>,
) -> Result<Option<Prepared>> {
    let mut request = mode.bind_environment(request?);
    if mode.one_turn().is_none() {
        crate::account::folder::spell(id.provider, &mut request.environment, false)?;
    }
    let startup = deadline_after(request.startup, start);
    let (adapter, claim, modes) = {
        let (cancel, prep_stop) = crate::system::process::stop_channel();
        let prep = async {
            let folder =
                crate::account::folder::chat(id.provider, &mut request.environment, &prep_stop, startup).await;
            let adapter = Box::pin(adapter(id.provider, &request, &prep_stop, startup, mode));
            let adapter = folder.probing(adapter).await?;
            let modes = adapter.permission_modes();
            require_mode_mapping(&request.mode, modes)?;
            let store = adapter.store(id.provider, Path::new(&request.cwd));
            let held = match request.resume.as_deref() {
                Some(id) => {
                    let claim = store
                        .claim(id, true, &prep_stop, startup)
                        .await
                        .map_err(crate::base::failure::Error::into_failure)?;
                    // Chats never run in "local calls only".
                    store
                        .forget_started(id, &prep_stop, startup)
                        .await
                        .map_err(crate::base::failure::Error::into_failure)?;
                    Some(claim)
                }
                None => None,
            };
            Ok::<_, Failure>((adapter, Arc::new(WriterClaim::new(store, held)), modes))
        };
        tokio::pin!(prep);
        let selected = tokio::select! {
            biased;
            () = stop.wait() => None,
            Ok(()) = close.changed() => None,
            adapter = &mut prep => Some(adapter),
        };
        if let Some(adapter) = selected {
            adapter?
        } else {
            // Discovery owns its process until the probe has been reaped.
            cancel.request(StopReason::Cancel);
            let _ = prep.await;
            crate::system::process::settle_orphans(startup).await?;
            if stop.is_set() {
                return Err(input_stop(stop, frames, close, &HashSet::new()));
            }
            let command = close.borrow_and_update().clone().expect("priority close");
            settle_preparation_close(writer, id, frames, command).await?;
            return Ok(None);
        }
    };
    Ok(Some(Prepared {
        adapter,
        request,
        startup,
        claim,
        modes,
    }))
}

async fn settle_preparation_close(
    writer: &Writer,
    id: &RunIdentity,
    frames: &mut mpsc::Receiver<Inbound>,
    command: String,
) -> Result<()> {
    let mut admitted = HashSet::new();
    admit_id(&mut admitted, &command, COMMAND_LIMIT)?;
    writer.admit_command(&command, true);
    write_command_result(writer, id, &command, writer.close_slot().into(), None);
    for _ in 0..frames.len() {
        match frames.try_recv() {
            Ok(Inbound::Command(command, frame)) => {
                admit_id(&mut admitted, &command, COMMAND_LIMIT)?;
                writer.admit_command(&command, false);
                let slot = writer
                    .command_slot()
                    .await
                    .ok_or_else(output_closed)?;
                let error = if frame.is_empty() {
                    invalid()
                } else {
                    session_closing()
                };
                write_command_result(writer, id, &command, slot.into(), Some(&error));
            }
            // The marker represents dropped commands, not a malformed frame.
            Ok(Inbound::SessionOverflow) => break,
            _ => return Err(invalid()),
        }
    }
    Ok(())
}
