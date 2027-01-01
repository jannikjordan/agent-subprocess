//! `self_test`: short fixed prompts that show, on this host and account, whether
//! the features an app uses work. Every prompt is an ordinary run.

mod host;
mod report;
mod turns;
mod verdict;

use crate::base::failure::Failure;
use crate::rules::local_only::{Operation, Profile, Route};
use crate::run::operation::{check_executable, deadline_after};
use crate::system::policy::LocalOnly;
use crate::system::process::Stop;
use crate::wire::protocol::RunIdentity;
use report::Report;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::Instant;

/// The `hello` feature of the operation.
pub(crate) const FEATURE_NAME: &str = "self_test";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Feature {
    PromptOnly,
    OutputSchema,
    Persistent,
    AppTools,
    ImageInput,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Request {
    features: Vec<Feature>,
    max_prompts: u32,
    deadline_seconds: f64,
    executable: Option<Vec<String>>,
    model: Option<String>,
    model_selector: Option<Value>,
    model_literal: Option<bool>,
    effort: Option<String>,
}

impl Request {
    /// What "local only" judges: the runs the test makes.
    pub(crate) fn operation(&self) -> Operation {
        Operation::Run(Route {
            profile: Profile::PromptOnly,
            extra_arguments: self.executable.as_ref().is_some_and(|words| words.len() > 1),
            output_schema: self.features.contains(&Feature::OutputSchema),
            ..Route::default()
        })
    }

    /// The features in the order named, each once.
    fn features(&self) -> Vec<Feature> {
        let mut features: Vec<Feature> = Vec::new();
        for feature in &self.features {
            if !features.contains(feature) {
                features.push(*feature);
            }
        }
        features
    }
}

impl Feature {
    /// Whether this library version has a test for the feature.
    fn testable(self) -> bool {
        !matches!(self, Self::AppTools | Self::ImageInput)
    }
}

/// The report of a request that was refused before anything started.
pub(crate) fn refused(id: &RunIdentity, failure: &Failure) -> Value {
    let mut report = Report::new(id, LocalOnly::Off, None);
    report.fail(failure);
    report.into_value()
}

/// Test the features of `request` and give the report of it.
pub(crate) async fn run(
    id: RunIdentity,
    request: Option<Request>,
    stop: &Stop,
    start: Instant,
    local_only: LocalOnly,
) -> Value {
    let Some(request) = request else {
        return refused(&id, &Failure::invalid_frame());
    };
    let mut report = Report::new(&id, local_only, Some(&request));
    let deadline = deadline_after(request.deadline_seconds, start);
    let tested = async {
        check_executable(request.executable.as_deref())?;
        let host = host::look(id.provider, &request, local_only, stop, deadline).await?;
        report.version = host.version;
        report.check = host.check;
        turns::carry_out(&id, &request, &mut report, (local_only, stop, deadline)).await
    };
    if let Err(failure) = tested.await {
        report.fail(&failure);
    }
    report.into_value()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// "Local calls only" is asked about the runs the test will make. No rule
    /// reads `output_schema` today, so only this holds the route to them.
    #[test]
    fn the_admitted_route_is_that_of_its_runs() {
        for (features, output_schema) in [(json!(["output_schema"]), true), (json!(["persistent"]), false)] {
            let request: Request = serde_json::from_value(
                json!({"features": features, "max_prompts": 3, "deadline_seconds": 1}),
            )
            .unwrap();
            let expected = Route { profile: Profile::PromptOnly, output_schema, ..Route::default() };
            let Operation::Run(route) = request.operation() else { panic!("not judged as a run") };
            assert_eq!(route, expected);
        }
    }
}
