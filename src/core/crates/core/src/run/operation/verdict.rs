//! What a provider's end means for the run.

use crate::base::failure::{Failure, Result};
use crate::providers::{Decoder, codex_app_server};
use crate::system::process::Exit;

use super::record::RunState;
use super::{Run, is_python_space};

/// Judge a CLI that got the prompt as its whole input.
pub(super) async fn plain_verdict(run: Run<'_>, exit: Exit, state: &mut RunState<'_>) -> Result<()> {
    let Run { request, stop, deadline, .. } = run;
    let decoder = &state.decoder;
    if let Some(schema) = &mut state.schema {
        state.structured_output = Some(
            schema
                .settle(request.provider, decoder, exit, stop, deadline)
                .await?,
        );
        return Ok(());
    }
    // A terminal result decoded within the budget stands, however the
    // drain ended on legacy routes. A monitored run needs complete output
    // because a later record can still report a forbidden tool.
    if let Some(failure) = exit.incomplete()
        && (request.native_web_search || request.max_turns.is_some() || !decoder.terminal)
    {
        return Err(failure.into());
    }
    if decoder.turn_cutoff {
        return Err(if exit.code == 1 {
            Failure::new("limit_turns", "Claude reached the requested turn limit.")
        } else {
            Failure::protocol("Claude reported a turn cutoff with an unexpected exit status.")
        }.into());
    }
    settle_provider(
        decoder,
        &exit,
        None,
        usable_run_answer(decoder),
        FailureOrder::Plain,
    )?;
    Ok(())
}

pub(super) fn image_run_result(decoder: &Decoder, released: bool, exit: &Exit) -> std::result::Result<(), Failure> {
    let answer = if !released {
        Err(exit.incomplete().unwrap_or_else(|| ended_before_release(exit.code)))
    } else if let Some(failure) = exit.incomplete() {
        return Err(failure);
    } else {
        usable_run_answer(decoder)
    };
    settle_provider(decoder, exit, None, answer, FailureOrder::Plain)
}

/// A generation run succeeds with images, so its answer text may be empty.
pub(super) fn generation_run_result(
    decoder: &Decoder,
    released: bool,
    exit: &Exit,
) -> std::result::Result<(), Failure> {
    if let Some(failure) = exit.incomplete() {
        return Err(failure);
    }
    if !released {
        return Err(Failure::new("provider_error", "The CLI failed before the prompt was sent."));
    }
    // Typed failures only: neither prose nor stderr classifies this route.
    match &decoder.error {
        Some(failure) => Err(failure.clone()),
        None if exit.code != 0 => Err(unsuccessful_exit()),
        None if !decoder.terminal => Err(missing_terminal()),
        None => Ok(()),
    }
}

/// The CLI cannot run image generation, told as a setting of the tool.
pub(super) fn generation_unavailable(failure: Failure) -> Failure {
    // A cancel, a timeout or a system error carries no tool details.
    if failure.code != "unsupported_setting" {
        return failure;
    }
    failure.with_native_tool(
        codex_app_server::image_generation::TOOL,
        "capability_missing",
        "Update Codex or omit native_tools.",
    )
}

fn ended_before_release(code: i32) -> Failure {
    if code == 0 {
        return missing_terminal();
    }
    Failure::new("provider_error", "The CLI failed before it accepted the images. The prompt was not sent.")
}

pub(super) fn usable_run_answer(decoder: &Decoder) -> std::result::Result<(), Failure> {
    let answered = decoder
        .text
        .as_deref()
        .is_some_and(|text| !text.chars().all(is_python_space));
    if decoder.terminal && answered {
        Ok(())
    } else {
        Err(missing_terminal())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FailureOrder {
    Plain,
    Schema,
}

pub(super) fn settle_provider(
    decoder: &Decoder,
    exit: &Exit,
    terminal_problem: Option<Failure>,
    answer: std::result::Result<(), Failure>,
    order: FailureOrder,
) -> std::result::Result<(), Failure> {
    let native = decoder.error.as_ref();
    if native.is_none() && exit.code == 0 && terminal_problem.is_none() && answer.is_ok() {
        return Ok(());
    }
    let plain = order == FailureOrder::Plain;
    if let Some(failure) = native
        && failure.code != "provider_error"
        && (plain || failure.code != "output_invalid")
    {
        return Err(failure.clone());
    }
    // A plain native failure already folded its own hints into the decoder's
    // decision. A schema defect can still compete with a separate native hint.
    let hint = if !plain || native.is_none() {
        decoder.hint.clone()
    } else {
        None
    };
    if let Some(failure) = hint.or_else(|| decoder.recognize_run_stderr(&exit.stderr)) {
        return Err(failure);
    }
    if let Some(failure) = terminal_problem.or_else(|| native.cloned()) {
        return Err(failure);
    }
    if exit.code != 0 && decoder.terminal {
        return Err(unsuccessful_exit());
    }
    answer
}

pub(super) fn missing_terminal() -> Failure {
    Failure::protocol("The CLI exited without a usable terminal answer.")
}

fn unsuccessful_exit() -> Failure {
    Failure::new(
        "provider_error",
        "The CLI exited unsuccessfully after its terminal event.",
    )
}
