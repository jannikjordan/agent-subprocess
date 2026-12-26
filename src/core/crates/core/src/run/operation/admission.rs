//! What a run needs before its prompt may be sent: the image route and usage
//! guard of the frame, the installed CLI, the signed-in subscription and the
//! usage check. `Admitted` and `Cleared` are the proofs the later steps take.

use crate::account::auth::{AuthSource, Window, account_launch, check_subscription, usage_launches};
use crate::account::auth::guard::{claude_state, preflight};
use crate::base::failure::{Failure, Result};
use crate::providers::{Launch, Provider, claude_session, codex_app_server};
use crate::rules::usage_headroom::{self, Guard, Route as GuardRoute, Snapshot};
use crate::run::image_input;
use crate::system::platform;
use crate::wire::protocol::RunFrame;
use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};

use super::record::RunState;
use super::request::Checked;
use super::outcome::generation_unavailable;
use super::{MAX_PROMPT_BYTES, Run, find_installation, is_python_space};
#[cfg(test)]
use super::TEST_IMAGE_ROUTE;

/// Proof that a CLI for this run is installed and current and, without a usage
/// guard, signed in with a subscription. Only `admit` makes one.
pub(super) struct Admitted {
    pub(super) argv: Vec<OsString>,
    /// The subscription plan, unknown when the usage guard checks the account.
    plan: Option<String>,
    _admitted: (),
}

/// The readings a usage guard admits or refuses, for the result.
pub(super) type Readings = Arc<Mutex<Vec<Window>>>;
/// A usage guard with the preflight readings that admitted the run.
pub(super) type Gate = (Guard, Arc<Snapshot>);

/// Proof that a run without its own usage request may send: a preflight
/// admitted it, or it has no guard. Only `Admitted::clear` makes one.
pub(super) struct Settled {
    pub(super) gate: Option<Gate>,
    pub(super) readings: Readings,
    _settled: (),
}

/// How the usage guard of an admitted run holds the prompt.
pub(super) enum Usage {
    /// Claude reports its usage in the process that answers the prompt.
    Claude(Box<claude_session::guarded::Policy>),
    Open(Settled),
}

/// Proof that the account and usage checks of this run are settled, so its
/// prompt may be sent. Only `Admitted::clear` makes one.
pub(super) struct Cleared {
    pub(super) plan: Option<String>,
    pub(super) usage: Usage,
    _cleared: (),
}

/// Find the CLI for the run, check its version and, without a guard, its account.
pub(super) async fn admit(
    run: Run<'_>,
    checked: &Checked<'_>,
    launch: &Launch,
    probe: &Path,
    guard: Option<&GuardRoute>,
    image_route: Option<ImageRoute>,
    state: &mut RunState<'_>,
) -> Result<Admitted> {
    let Run { request, stop, deadline, .. } = run;
    let platform = checked.platform;
    let account = account_launch(request.provider, probe)?;
    let usage = if request.usage_guard.is_some() { usage_launches(request.provider) } else { Vec::new() };
    let launches: Vec<_> = [&account, launch].into_iter().chain(&usage).collect();
    let installation = find_installation(
        request.provider,
        platform,
        request.executable.as_deref(),
        &launches,
        probe,
        stop,
        deadline,
    )
    .await
    .map_err(|error| {
        if request.max_turns.is_some()
            && matches!(error.code(), Some("unsupported_setting" | "protocol_error"))
        {
            return crate::rules::turn_limit::unsupported(error.into_failure().message).into();
        }
        error
    })?;
    if let Some(problem) = &installation.problem {
        if request.max_turns.is_some() {
            return Err(crate::rules::turn_limit::unsupported(problem.clone()).into());
        }
        let failure = Failure::new("unsupported_setting", problem);
        return Err(if request.native_web_search {
            failure.with_native_tool(
                "web_search",
                "capability_missing",
                "Select a Claude CLI with --tools and --allowedTools.",
            )
        } else if checked.generation.is_some() {
            generation_unavailable(failure)
        } else {
            failure
        }
        .into());
    }
    if checked.generation.is_some()
        && let Some(minimum) = crate::rules::run_rules::native_tool_minimum(
            codex_app_server::image_generation::TOOL, request.provider.name(), platform.name())
    {
        installation.require_version(minimum, "Image generation").await
            .map_err(|error| generation_unavailable(error.into_failure()))?;
    }
    if let Some(route) = image_route {
        installation.require_image_version(route.minimum).await?;
    } else if let Some(route) = guard {
        installation.require_version(route.minimum, usage_headroom::FEATURE).await?;
    }
    let mut plan = None;
    if request.usage_guard.is_none() {
        let subscription =
            check_subscription(request.provider, &installation.argv, probe, stop, deadline, false).await?;
        plan = Some(subscription.plan);
        state.auth_source = Some(AuthSource::Subscription);
    }
    Ok(Admitted { argv: installation.argv, plan, _admitted: () })
}

impl Admitted {
    /// Settle the usage guard: preflight it, or prepare Claude's own check.
    pub(super) async fn clear(
        self,
        run: Run<'_>,
        checked: &Checked<'_>,
        guard: Option<(&Guard, GuardRoute)>,
        probe: &Path,
        state: &mut RunState<'_>,
    ) -> Result<Cleared> {
        let Run { request, stop, deadline, cleanup } = run;
        let Admitted { argv, plan, .. } = self;
        let usage = match guard {
            Some((guard, route)) if reads_own_usage(request) => {
                Usage::Claude(Box::new(claude_session::guarded::Policy {
                    guard: guard.clone(),
                    route,
                    state: claude_state(&argv, &checked.cwd, stop, deadline, cleanup).await?,
                    readings: Arc::default(),
                    stop: stop.clone(),
                    deadline,
                }))
            }
            guard => {
                let gate = match guard {
                    Some((guard, route)) => {
                        let admission = preflight(
                            request.provider, &argv, probe, &checked.cwd, guard, &route, stop, deadline, cleanup,
                        ).await?;
                        state.auth_source = Some(AuthSource::Subscription);
                        admission.admit(guard, &mut state.usage_readings)?;
                        Some((guard.clone(), Arc::new(admission)))
                    }
                    None => None,
                };
                let readings = Arc::new(Mutex::new(std::mem::take(&mut state.usage_readings)));
                Usage::Open(Settled { gate, readings, _settled: () })
            }
        };
        Ok(Cleared { plan, usage, _cleared: () })
    }
}

/// Claude reports its usage in the process that answers the prompt.
pub(super) fn reads_own_usage(request: &RunFrame) -> bool {
    request.provider == Provider::Claude && request.usage_guard.is_some() && request.images.is_empty()
}

#[derive(Clone, Copy)]
pub(super) struct ImageRoute {
    minimum: [u32; 3],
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
