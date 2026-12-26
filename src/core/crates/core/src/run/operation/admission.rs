//! What a run needs before its prompt may be sent.

use super::*;

#[derive(Clone, Copy)]
pub(super) struct ImageRoute {
    pub(super) minimum: [u32; 3],
}

pub(super) fn image_launch(
    provider: Provider,
    model: Option<&str>,
    effort: Option<&str>,
    private: &Path,
) -> std::result::Result<Launch, Failure> {
    Ok(match provider {
        Provider::Claude => claude_session::images::launch(model, effort),
        Provider::Codex => codex_app_server::images::launch(config_path(private)?),
    })
}


pub(super) fn new_admission(request: &RunFrame) -> Result<Option<ImageRoute>> {
    if request.images.is_empty() {
        if request.usage_guard.is_some()
            && (!Guard::eligible(request) || GuardRoute::select(request.provider).is_none())
        {
            return Err(usage_headroom::unsupported().into());
        }
        return Ok(None);
    }
    if request.prompt.len() > MAX_PROMPT_BYTES || request.prompt.contains('\0')
        || request.prompt.chars().all(is_python_space)
    {
        return Err(Failure::invalid_frame().into());
    }
    if request.selector_failure.as_ref().is_some_and(|failure| failure.code == "invalid_request") {
        return Err(Failure::invalid_frame().into());
    }
    let selectable = match request.provider {
        Provider::Claude => !(cfg!(windows) && request.usage_guard.is_some()),
        Provider::Codex => request.usage_guard.is_none(),
    };
    // Codex image generation takes images as templates.
    let templates = request.provider == Provider::Codex
        && request.artifact_dir.is_some() && !request.native_web_search;
    let shape = if templates { Guard::fresh_restricted(request) } else { Guard::eligible(request) };
    if !selectable || !shape {
        return Err(image_input::unsupported().into());
    }
    #[cfg(test)]
    if TEST_IMAGE_ROUTE.try_with(|_| ()).is_ok() {
        return Ok(Some(match request.provider {
            Provider::Claude => ImageRoute { minimum: [2, 1, 0] },
            Provider::Codex => ImageRoute { minimum: [0, 180, 0] },
        }));
    }
    let platform = platform::current().ok_or_else(image_input::unsupported)?;
    let provider = request.provider.name();
    let floor = crate::rules::run_rules::admission_evidence(image_input::FEATURE, provider, platform.name(), "")
        .ok_or_else(image_input::unsupported)?;
    if let Some(guard) = &request.usage_guard {
        let combined = crate::rules::run_rules::admission_evidence("usage_headroom_with_images", "claude", platform.name(), "")
            .ok_or_else(image_input::unsupported)?;
        let mut minimum = floor.max(combined);
        for kind in crate::account::auth::LimitKind::ALL.into_iter().filter(|kind| guard.threshold(*kind).is_some()) {
            let window_floor = crate::rules::run_rules::admission_evidence(
                usage_headroom::FEATURE, "claude", platform.name(), kind.name(),
            ).ok_or_else(image_input::unsupported)?;
            minimum = minimum.max(window_floor);
        }
        return Ok(Some(ImageRoute { minimum }));
    }
    // The combination adds its floor once it has a live receipt.
    let combined = templates.then(|| crate::rules::run_rules::admission_evidence(
        "image_generation_with_images", provider, platform.name(), "")).flatten();
    Ok(Some(ImageRoute { minimum: combined.map_or(floor, |combined| floor.max(combined)) }))
}
