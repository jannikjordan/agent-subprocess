//! What a run needs before its prompt may be sent: the image route and usage
//! guard of the frame, the installed CLI, the signed-in subscription and the
//! usage check. `Admitted` and `Cleared` are the proofs the later steps take.

use crate::rules::shape::Shape;
use crate::account::auth::{AuthSource, Window, account_launch, check_api_key, check_subscription, codex_family_id, usage_launches};
use crate::account::auth::guard::{claude_state, preflight};
use crate::base::failure::{Failure, Result};
use crate::providers::{Provider, Session, claude_session, codex_app_server, validate_model_effort};
use crate::rules::run_rules::{admission_evidence, image_floor};
use crate::rules::turn_limit;
use crate::rules::usage_headroom::{self, Guard, Route as GuardRoute, Snapshot};
use crate::install::compat::CODEX_ISOLATED_MINIMUM;
use crate::run::image_input;
use crate::system::claims::StartedChat;
use crate::system::platform;
use crate::system::platform::schema_file::{PrivateFile, SCHEMA_FILE};
use crate::system::process::{command, restricted_environment};
use crate::wire::protocol::RunFrame;
use std::ffi::OsString;
use std::sync::{Arc, Mutex};

use super::execute::{Prepared, isolated_feature};
use super::record::RunState;
use super::resume::bind_chat;
use super::request::{Checked, prompt_problem};
use super::outcome::generation_unavailable;
use super::{Run, select_installation};
#[cfg(test)]
use super::TEST_IMAGE_ROUTE;

/// Proof that a CLI for this run is installed and current and, without a usage
/// guard, signed in with a subscription. Only `admit` makes one.
pub(super) struct Admitted<'a> {
    argv: Vec<OsString>,
    /// The subscription plan, unknown when the usage guard checks the account.
    plan: Option<String>,
    guard: Option<(&'a Guard, GuardRoute)>,
}

/// The readings a usage guard admits or refuses, for the result.
pub(super) type Readings = Arc<Mutex<Vec<Window>>>;

/// Proof that a run without its own usage request may send: a preflight
/// admitted it, or it has no guard. Only `Admitted::clear` makes one.
pub(super) struct Settled {
    command: Vec<OsString>,
    /// The usage guard with the preflight readings that admitted the run.
    gate: Option<(Guard, Arc<Snapshot>)>,
    /// The chat of "local calls only", confirmed before the prompt goes out.
    chat: Option<StartedChat>,
    readings: Readings,
}

impl Settled {
    /// The command to start, the usage check to repeat before the prompt is
    /// written, if the run has a guard, and the readings that check admits or
    /// refuses.
    pub(super) fn into_parts(
        self,
    ) -> (
        Vec<OsString>,
        Option<impl FnMut() -> std::result::Result<(), Failure> + Clone + Send + 'static>,
        Readings,
    ) {
        let admitted = Arc::clone(&self.readings);
        let Self { gate: guarded, chat, .. } = self;
        let gate = (guarded.is_some() || chat.is_some()).then(|| {
            // Short file checks on this thread: moved elsewhere they would
            // leave a gap between the check and the write of the prompt.
            move || {
                chat.as_ref().map_or(Ok(()), StartedChat::confirm)?;
                guarded.as_ref().map_or(Ok(()), |(guard, admission)| {
                    admission.admit(guard, &mut admitted.lock().unwrap())
                })
            }
        });
        (self.command, gate, self.readings)
    }
}

/// Proof that Claude's own usage check holds the prompt of an admitted run.
/// Only `Admitted::clear` makes one.
pub(super) struct OwnUsage {
    command: Vec<OsString>,
    policy: claude_session::guarded::Policy,
}

impl OwnUsage {
    pub(super) fn into_parts(self) -> (Vec<OsString>, claude_session::guarded::Policy) {
        (self.command, self.policy)
    }
}

/// How the usage guard of an admitted run holds the prompt.
pub(super) enum Usage {
    /// Claude reports its usage in the process that answers the prompt.
    Claude(Box<OwnUsage>),
    Open(Settled),
}

/// Proof that the account and usage checks of this run are settled, so its
/// prompt may be sent. Only `Admitted::clear` makes one.
pub(super) struct Cleared {
    plan: Option<String>,
    usage: Usage,
}

impl Cleared {
    /// The subscription plan and how the usage guard holds the prompt.
    pub(super) fn into_parts(self) -> (Option<String>, Usage) {
        (self.plan, self.usage)
    }
}

/// The usage guard of the frame and the route that checks it.
pub(super) fn usage_guard(request: &RunFrame) -> Result<Option<(&Guard, GuardRoute)>> {
    request
        .usage_guard
        .as_ref()
        .map(|guard| Ok((guard, GuardRoute::select(request.provider).ok_or_else(usage_headroom::unsupported)?)))
        .transpose()
}

/// Find the CLI for the run, check its version and, without a guard, its account.
pub(super) async fn admit<'a>(
    run: Run<'a>,
    checked: &Checked<'_>,
    prepared: &Prepared<'_>,
    state: &mut RunState<'_>,
) -> Result<Admitted<'a>> {
    let Run { request, stop, deadline, local_only, .. } = run;
    let guard = usage_guard(request)?;
    // Before the first process: a resume that the mode did not start ends here.
    bind_chat(run, checked, prepared, state).await?;
    let platform = checked.platform();
    let probe = prepared.probe.path();
    let account = account_launch(request.provider, probe, local_only)?;
    let usage = if request.usage_guard.is_some() { usage_launches(request.provider) } else { Vec::new() };
    let launches: Vec<_> = [&account, &prepared.launch].into_iter().chain(&usage).collect();
    let installation = select_installation(
        false,
        request.provider,
        platform,
        request.executable.as_deref(),
        (&launches, Default::default()),
        local_only,
        probe,
        stop,
        deadline,
    )
    .await
    .map_err(|error| {
        if request.max_turns.is_some()
            && matches!(error.code(), Some("unsupported_setting" | "protocol_error"))
        {
            return turn_limit::unsupported(error.into_failure().message).into();
        }
        error
    })?;
    if let Some(problem) = &installation.problem {
        if request.max_turns.is_some() {
            return Err(turn_limit::unsupported(problem.clone()).into());
        }
        let failure = Failure::unsupported(problem);
        return Err(if request.native_web_search {
            failure.with_native_tool(
                "web_search",
                "capability_missing",
                "Select a Claude CLI with --tools and --allowedTools.",
            )
        } else if checked.generation().is_some() {
            generation_unavailable(failure)
        } else {
            failure
        }
        .into());
    }
    if checked.generation().is_some()
        && let Some(minimum) = crate::rules::run_rules::native_tool_minimum(
            codex_app_server::image_generation::TOOL, request.provider.name(), platform.name())
    {
        installation.require_version(minimum, "Image generation").await
            .map_err(|error| generation_unavailable(error.into_failure()))?;
    }
    // Live text and compaction of Codex take the isolated thread. The runs the
    // mode sends there without them have no floor of their own.
    if request.provider == Provider::Codex
        && let Some(feature) = isolated_feature(request)
    {
        installation.require_version(CODEX_ISOLATED_MINIMUM, feature).await?;
    }
    if let Some(route) = prepared.image_route {
        installation.require_image_version(route.minimum).await?;
    } else if let Some((_, route)) = &guard {
        installation.require_version(route.minimum, usage_headroom::FEATURE).await?;
    }
    let mut plan = None;
    if let Some(key) = request.auth.key() {
        // The held process has to name the key again before the prompt.
        check_api_key(&installation.argv, probe, stop, deadline, key).await?;
    } else if request.usage_guard.is_none() {
        let subscription =
            check_subscription(
                request.provider, &installation.argv, probe, stop, deadline, false, local_only,
            )
            .await?;
        plan = Some(subscription.plan);
        state.auth_source = Some(AuthSource::Subscription);
    }
    Ok(Admitted { argv: installation.argv, plan, guard })
}

impl Admitted<'_> {
    /// Build the command of the admitted CLI, then settle the usage guard:
    /// preflight it, or prepare Claude's own check.
    pub(super) async fn clear(
        self,
        run: Run<'_>,
        checked: &Checked<'_>,
        prepared: &mut Prepared<'_>,
        state: &mut RunState<'_>,
    ) -> Result<Cleared> {
        let Run { request, stop, deadline, cleanup, local_only, .. } = run;
        let Admitted { argv, mut plan, guard } = self;
        let mut command = command_line(run, checked, prepared, &argv, state).await?;
        let probe = prepared.probe.path();
        let usage = match guard {
            Some((guard, route)) if reads_own_usage(request) => {
                let policy = claude_session::guarded::Policy {
                    guard: guard.clone(),
                    route,
                    state: claude_state(&argv, checked.cwd(), stop, (deadline, local_only), cleanup)
                        .await?,
                    readings: Arc::default(),
                    stop: stop.clone(),
                    deadline,
                };
                Usage::Claude(Box::new(OwnUsage { command, policy }))
            }
            guard => {
                let gate = match guard {
                    Some((guard, route)) => {
                        let (admission, proven) = preflight(
                            request.provider, &argv, probe, checked.cwd(), guard, &route, (stop, deadline, local_only), cleanup,
                        ).await?;
                        state.auth_source = Some(AuthSource::Subscription);
                        admission.admit(guard, &mut state.usage_readings)?;
                        // The held turn of the mode checks the plan once more.
                        if local_only != crate::system::policy::LocalOnly::Off {
                            plan = proven;
                        }
                        Some((guard.clone(), Arc::new(admission)))
                    }
                    None => None,
                };
                name_model(run, prepared, &argv, &mut command, state).await?;
                let readings = Arc::new(Mutex::new(std::mem::take(&mut state.usage_readings)));
                // The gate confirms the entry of a resumed chat, so it must see it gone.
                if request.compact {
                    super::compact::suspend(state)?;
                }
                let chat = state.chat.clone();
                Usage::Open(Settled { command, gate, chat, readings })
            }
        };
        Ok(Cleared { plan, usage })
    }
}

/// Claim a resumed session and complete the command of the admitted CLI.
async fn command_line(
    run: Run<'_>,
    checked: &Checked<'_>,
    prepared: &mut Prepared<'_>,
    argv: &[OsString],
    state: &mut RunState<'_>,
) -> Result<Vec<OsString>> {
    let Run { request, stop, deadline, .. } = run;
    let cwd = checked.cwd();
    // In "local calls only" the claim was taken at admission.
    if let Session::Resume(id) = prepared.session
        && state.claim.is_none()
    {
        let provider = request.provider;
        // run_child uses the same cached restricted launch environment.
        let store = crate::account::folder::store(provider, &restricted_environment(), cwd);
        state.claim = Some(store.claim_without_mode(id, stop, deadline).await?);
    }
    let mut command = command(argv, prepared.launch.argv());
    if let (Some(schema), Some(operand)) = (&state.schema, prepared.schema_operand.take()) {
        let value = match request.provider {
            Provider::Claude => std::ffi::OsStr::new(schema.schema.compact()),
            Provider::Codex => state
                .private_file
                .insert(PrivateFile::new(&SCHEMA_FILE, cwd, schema.schema.compact().as_bytes())?)
                .path_for_launch()?
                .as_os_str(),
        };
        operand.bind(&mut command[argv.len()..], value);
    }
    Ok(command)
}

/// Resolve a Codex short name after the account check and put its ID on the
/// command line. An ID starts nothing extra.
async fn name_model(
    run: Run<'_>,
    prepared: &mut Prepared<'_>,
    argv: &[OsString],
    command: &mut [OsString],
    state: &mut RunState<'_>,
) -> Result<()> {
    let Run { request, stop, deadline, .. } = run;
    let (Some(operand), Some(family)) = (prepared.model_operand.take(), request.model_family.as_deref()) else {
        return Ok(());
    };
    let name = (family, request.selection.effort.as_deref());
    let id = codex_family_id(argv, prepared.probe.path(), name, (stop, deadline, run.local_only)).await?;
    validate_model_effort(Provider::Codex, Some(&id), None)?;
    operand.bind(&mut command[argv.len()..], std::ffi::OsStr::new(&id));
    state.resolved_model = Some(id);
    Ok(())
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
    if prompt_problem(&request.prompt).is_some() {
        return Err(Failure::invalid_frame().into());
    }
    if request.selector_failure.as_ref().is_some_and(|failure| failure.code == "invalid_request") {
        return Err(Failure::invalid_frame().into());
    }
    let native = (request.native_web_search, request.artifact_dir.is_some());
    let guarded = request.usage_guard.is_some();
    if !Shape::from(request).takes_images(crate::system::platform::current(), guarded, native) {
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
    if let Some(guard) = &request.usage_guard {
        let windows: Vec<_> = crate::account::auth::LimitKind::ALL
            .into_iter()
            .filter(|kind| guard.threshold(*kind).is_some())
            .collect();
        let minimum = image_floor(provider, "claude", platform.name(), &windows)
            .ok_or_else(image_input::unsupported)?;
        return Ok(Some(ImageRoute { minimum }));
    }
    let floor = image_floor(provider, provider, platform.name(), &[])
        .ok_or_else(image_input::unsupported)?;
    // The combination adds its floor once it has a live receipt.
    // Codex image generation takes the images as templates.
    let templates = request.provider == Provider::Codex
        && request.artifact_dir.is_some() && !request.native_web_search;
    let combined = templates.then(|| admission_evidence(
        "image_generation_with_images", provider, platform.name(), "")).flatten();
    Ok(Some(ImageRoute { minimum: combined.map_or(floor, |combined| floor.max(combined)) }))
}
