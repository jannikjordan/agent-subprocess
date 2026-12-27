//! A run with image prompts. An SDK checks only its envelope before it writes
//! the frame, so the core judges the other settings as part of the run: the
//! selectors and the closed routes, before it looks for an image route.

use super::setting::Setting;
use super::{Checked, Selection, app_tools, artifact_dir, configured, has_images, resumes};
use super::{retention, run_approvals, selectors, shape, tools};
use crate::rules::shape::Shape;
use crate::base::failure::Failure;
use crate::rules::run_rules;

pub(super) fn check(run: &Selection) -> Checked {
    if !has_images(run) {
        return Ok(());
    }
    let run = &run.framed();
    let judged = if names_an_opt_in(run) {
        rules(run)
    } else {
        Ok(())
    };
    // The run answers a malformed image request as a whole, and looks for an
    // image route before it names a closed one of another setting.
    if judged.as_ref().is_err_and(|failure| failure.code == "invalid_request") {
        return Err(Failure::invalid_frame());
    }
    // An SDK sends a long lower-case model as a family, which the frame refuses
    // as unreadable, and any other long model as an ID. Only the length came
    // here, so which of the two answers it gets is for the run to say.
    let maybe_family = run.get("provider").eq_text("codex")
        && *run.get("model_literal") == Setting::Bool(false)
        && matches!(run.get("model"), Setting::Long { .. });
    if maybe_family {
        return Ok(());
    }
    if !takes_images(run) {
        return Err(crate::run::image_input::unsupported());
    }
    judged
}

fn takes_images(run: &Selection) -> bool {
    let web_search = match run.get("native_tools") {
        Setting::List(tools) | Setting::Tuple(tools) => {
            tools.iter().any(|tool| tool.eq_text("web_search"))
        }
        _ => false,
    };
    let native = (web_search, !run.get("artifact_dir").is_null());
    // The frame reads an `answer_deltas` of false as none.
    let shape = Shape {
        answer_deltas: *run.get("answer_deltas") == Setting::Bool(true),
        ..shape(run)
    };
    shape.takes_images(run.platform, super::guarded(run), native)
}

/// Whether the run names anything beyond a plain one.
fn names_an_opt_in(run: &Selection) -> bool {
    let permissions = run.get("permissions");
    permissions.eq_text("user_cli")
        || permissions.eq_text("app_tools")
        || [
            "app_tools",
            "system_prompt",
            "max_turns",
            "artifact_dir",
            "approval_policy",
            "approval_timeout_seconds",
            "output_schema",
            "reports",
        ]
        .iter()
        .any(|name| !run.get(name).is_null())
        || run.get("native_tools").truthy()
        || *run.get("answer_deltas") != Setting::Bool(false)
}

fn rules(run: &Selection) -> Checked {
    if app_tools::check(run)? {
        return Ok(());
    }
    let tools = tools(run)?;
    let configured = run.get("permissions").eq_text("user_cli");
    if tools.is_empty() || !(configured || resumes(run)) {
        artifact_dir(run, &tools)?;
    }
    if configured {
        configured::consent(run)?;
    }
    let approvals = !run.get("approval_policy").is_null()
        || !configured && !run.get("approval_timeout_seconds").is_null();
    let selected = selectors(run);
    // A malformed value counts before a closed route does.
    let approval = (approvals && !configured).then(|| run_approvals(run));
    if let Some(failure) = approval.as_ref().filter(|failure| failure.code == "invalid_request") {
        return Err(Failure::invalid_request(failure.message.clone()));
    }
    selected?;
    let composed = !run.get("output_schema").is_null()
        || !run.get("reports").is_null()
        || *run.get("answer_deltas") == Setting::Bool(true);
    if let Some(failure) = run_rules::tool_failure(
        &tools,
        run.get("provider").text().unwrap_or_default(),
        run.get("permissions").text().unwrap_or_default(),
        retention(run),
        composed,
        run.platform,
    ) {
        return Err(failure);
    }
    match approval {
        Some(failure) => Err(failure),
        None if approvals => configured::policy(run, retention(run)),
        None => Ok(()),
    }
}
