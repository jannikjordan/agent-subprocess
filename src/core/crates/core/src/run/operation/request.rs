//! What a run frame asks for, checked against the core's rules before anything starts.

use crate::account::auth::api_key::RunAuth;
use crate::base::failure::{Failure, Result};
use crate::base::schema_subset::Schema;
use crate::providers::{Permission, Provider, Session, Settings, select_run};
use crate::rules::api_key;
use crate::rules::evidence::{self, RunRoute};
use crate::rules::shape::Shape;
use crate::rules::run_rules::CHECK_PROMPT_SIZE;
use crate::rules::usage_headroom;
use crate::run::image_input;
use crate::run::reports::ReportSpec;
use crate::system::platform::{self, Platform};
use crate::wire::protocol::RunFrame;
use std::path::{Path, PathBuf};

use super::{MAX_PROMPT_BYTES, check_executable, check_platform, is_python_space};

/// A frame whose settings, workspace and prompt passed. Only `check` makes one,
/// so no later step can run without these checks.
pub(super) struct Checked<'a> {
    platform: Platform,
    cwd: PathBuf,
    settings: Settings<'a>,
    opt_in: Option<((Permission, Session<'a>), OptIn)>,
    /// Where image generation publishes its images.
    generation: Option<PathBuf>,
}

impl<'a> Checked<'a> {
    pub(super) fn platform(&self) -> Platform {
        self.platform
    }

    pub(super) fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub(super) fn settings(&self) -> &Settings<'a> {
        &self.settings
    }

    pub(super) fn generation(&self) -> Option<&Path> {
        self.generation.as_deref()
    }

    /// The route of a run with an opt-in.
    pub(super) fn selection(&self) -> Option<(Permission, Session<'a>)> {
        self.opt_in.as_ref().map(|(selection, _)| *selection)
    }

    /// The compiled opt-in, which the launch consumes once.
    pub(super) fn take_opt_in(&mut self) -> Option<OptIn> {
        self.opt_in.take().map(|(_, opt_in)| opt_in)
    }
}

/// Every check that needs no process and writes nothing.
pub(super) fn check(request: &RunFrame) -> Result<Checked<'_>> {
    if let Some(failure) = &request.selector_failure
        && (request.max_turns.is_none() || failure.code != "unsupported_setting")
    {
        return Err(failure.as_ref().clone().into());
    }
    let platform = check_platform()?;
    if request.max_turns.is_some() {
        crate::rules::turn_limit::check(&Shape::from(request), platform)?;
        if let Some(failure) = &request.selector_failure {
            return Err(crate::rules::turn_limit::unsupported(failure.message.clone()).into());
        }
    }
    // Safety net behind the selector check: a key never reaches another route,
    // where the run would go on with the plan.
    check_auth(request)?;
    let settings = Settings {
        provider: request.provider,
        model: request.selection.model.as_deref(),
        effort: request.selection.effort.as_deref(),
        permissions: &request.permissions,
        persistent: request.persistent,
        resume_session_id: request.resume_session_id.as_deref(),
    };
    let features = requested_features(request);
    let opt_in = if features.is_empty() || request.app_tools.is_some() {
        None
    } else {
        let selection = select_run(&settings, true)?;
        if let Some(failure) = run_mode_refusal(
            &features,
            request.provider,
            platform,
            selection,
            request.executable.as_deref(),
        ) {
            return Err(failure.into());
        }
        let compiled = OptIn::compile(request)?;
        crate::providers::validate_model_effort(settings.provider, settings.model, settings.effort)?;
        Some((selection, compiled))
    };
    let cwd = platform::resolve(Path::new(&request.cwd))
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(Failure::missing_directory)?;
    if let Some(problem) = prompt_problem(&request.prompt) {
        return Err(Failure::invalid_request(problem).into());
    }
    check_executable(request.executable.as_deref())?;
    // A selector failure returned above, so a destination means the tool is allowed.
    let generation = request.artifact_dir.as_deref().map(|path| {
        crate::run::artifacts::destination(Path::new(path)).ok_or_else(|| {
            Failure::invalid_request("Choose an existing artifact_dir with an absolute path.")
                .with_native_tool("image_generation", "invalid", "Create the directory first.")
        })
    }).transpose()?;
    Ok(Checked { platform, cwd, settings, opt_in, generation })
}

/// Refuse a key the run cannot use.
fn check_auth(request: &RunFrame) -> Result<()> {
    match request.auth {
        RunAuth::Subscription => Ok(()),
        RunAuth::Unreadable => Err(api_key::unreadable().into()),
        RunAuth::ApiKey(_) => {
            api_key::check(api_key::Route {
                provider: Some(request.provider),
                chat: false,
                permissions: &request.permissions,
                app_tools: request.app_tools.is_some(),
                images: !request.images.is_empty(),
                usage_guard: request.usage_guard.is_some(),
                native_tools: request.uses_native_tools(),
            })?;
            // Nothing sends a key yet.
            Err(Failure::unsupported("API keys are not offered yet.").into())
        }
    }
}

/// Why the prompt cannot be sent, or None.
pub(super) fn prompt_problem(prompt: &str) -> Option<&'static str> {
    if prompt.len() > MAX_PROMPT_BYTES {
        Some(CHECK_PROMPT_SIZE)
    } else if prompt.chars().all(is_python_space) || prompt.contains('\0') {
        Some("Supply a nonempty prompt without NUL characters.")
    } else {
        None
    }
}

fn requested_features(request: &RunFrame) -> Vec<&'static str> {
    [
        (request.output_schema.is_some(), "output_schema"),
        (request.reports.is_some(), "reports"),
        (request.answer_deltas, "answer_deltas"),
    ]
    .into_iter()
    .filter_map(|(present, name)| present.then_some(name))
    .collect()
}

/// Bind the generated matcher to the core's evidence and fixture predicate.
pub(super) fn run_mode_refusal(
    features: &[&str],
    provider: Provider,
    platform: Platform,
    (permission, session): (Permission, Session<'_>),
    executable: Option<&[String]>,
) -> Option<Failure> {
    let mode = crate::rules::run_rules::RunMode {
        provider: provider.name(),
        os: platform.name(),
        permissions: permission.name(),
        retention: RunRoute::new(provider, platform, permission, session)
            .retention
            .name(),
        features,
    };
    evidence::run_feature_refusal(mode, provider, platform, executable)
}

/// Refuse configured feature selections before decoding their payloads.
pub(crate) fn configured_feature_refusal(request: &RunFrame) -> Option<Failure> {
    if !request.images.is_empty() {
        return Some(image_input::unsupported());
    }
    if request.usage_guard.is_some() {
        return Some(usage_headroom::unsupported());
    }
    let features = requested_features(request);
    let platform = check_platform().ok()?;
    evidence::run_feature_refusal(
        crate::rules::run_rules::RunMode {
            provider: request.provider.name(),
            os: platform.name(),
            permissions: "user_cli",
            retention: if request.resume_session_id.is_some() {
                "resume"
            } else if request.persistent {
                "persistent"
            } else {
                "ephemeral"
            },
            features: &features,
        },
        request.provider,
        platform,
        request.executable.as_deref(),
    )
}

/// A compiled run opt-in payload.
pub(super) enum OptIn {
    Schema(Schema),
    Reports(ReportSpec),
    AnswerDeltas,
}

impl OptIn {
    fn compile(request: &RunFrame) -> std::result::Result<Self, Failure> {
        if let Some(raw) = &request.output_schema {
            Schema::compile(raw.get().as_bytes())
                .map(Self::Schema)
                .map_err(|_| {
                    Failure::invalid_request("The output schema is outside the supported subset.")
                })
        } else if let Some(raw) = &request.reports {
            ReportSpec::read(raw.get().as_bytes()).map(Self::Reports)
        } else {
            Ok(Self::AnswerDeltas)
        }
    }
}
