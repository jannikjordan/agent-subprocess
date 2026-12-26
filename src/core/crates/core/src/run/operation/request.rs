//! What a run frame asks for, checked against the core's rules.

use super::*;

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
    let features: Vec<_> = [
        (request.output_schema.is_some(), "output_schema"),
        (request.reports.is_some(), "reports"),
        (request.answer_deltas, "answer_deltas"),
    ]
    .into_iter()
    .filter_map(|(present, name)| present.then_some(name))
    .collect();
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

pub(super) fn run_feature_refusal(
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
    pub(super) fn compile(request: &RunFrame) -> std::result::Result<Self, Failure> {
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
