//! What a run frame asks for, checked against the core's rules before anything starts.

use crate::base::failure::{Failure, Result};
use crate::base::schema_subset::Schema;
use crate::providers::{Permission, Provider, Session, Settings, select_run};
use crate::rules::evidence::{self, RunOptIn, RunRoute};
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
    if request.model_family.is_some() {
        return Err(Failure::new(
            crate::rules::model_catalog::UNAVAILABLE,
            "Codex family selectors require a configured ephemeral run. Use a literal model ID for restricted runs.",
        ).into());
    }
    let platform = check_platform()?;
    if request.max_turns.is_some() {
        crate::rules::turn_limit::check(request, platform)?;
        if let Some(failure) = &request.selector_failure {
            return Err(crate::rules::turn_limit::unsupported(failure.message.clone()).into());
        }
    }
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
        .ok_or_else(|| Failure::new("invalid_request", "Choose an existing working directory."))?;
    if let Some(problem) = prompt_problem(&request.prompt) {
        return Err(Failure::new("invalid_request", problem).into());
    }
    check_executable(request.executable.as_deref())?;
    // A selector failure returned above, so a destination means the tool is allowed.
    let generation = request.artifact_dir.as_deref().map(|path| {
        crate::run::artifacts::destination(Path::new(path)).ok_or_else(|| {
            Failure::new("invalid_request", "Choose an existing artifact_dir with an absolute path.")
                .with_native_tool("image_generation", "invalid", "Create the directory first.")
        })
    }).transpose()?;
    Ok(Checked { platform, cwd, settings, opt_in, generation })
}

/// Why the prompt cannot be sent, or None.
pub(super) fn prompt_problem(prompt: &str) -> Option<&'static str> {
    if prompt.len() > MAX_PROMPT_BYTES {
        Some("The prompt exceeds the 1 MiB limit.")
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
    run_feature_refusal(mode, provider, platform, executable)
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
    run_feature_refusal(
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

fn run_feature_refusal(
    mode: crate::rules::run_rules::RunMode<'_>,
    provider: Provider,
    platform: Platform,
    executable: Option<&[String]>,
) -> Option<Failure> {
    crate::rules::run_rules::refusal(mode, &|feature, target| {
        let opt_in = RunOptIn::ALL
            .into_iter()
            .find(|entry| entry.name() == feature)
            .unwrap();
        let permission = match target.permissions {
            "prompt_only" => Permission::PromptOnly,
            "workspace_read" => Permission::WorkspaceRead,
            "user_cli" => {
                return feature == "answer_deltas"
                    && target.retention == "ephemeral"
                    && evidence::configured_deltas(provider, platform);
            }
            _ => unreachable!("generated permissions"),
        };
        let session = match target.retention {
            "ephemeral" => Session::Ephemeral,
            "persistent" => Session::Persistent,
            "resume" => Session::Resume(""),
            _ => unreachable!("generated retention"),
        };
        evidence::supports_route(
            opt_in,
            RunRoute::new(provider, platform, permission, session),
            executable,
        )
    })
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
                    Failure::new(
                        "invalid_request",
                        "The output schema is outside the supported subset.",
                    )
                })
        } else if let Some(raw) = &request.reports {
            ReportSpec::read(raw.get().as_bytes()).map(Self::Reports)
        } else {
            Ok(Self::AnswerDeltas)
        }
    }
}
