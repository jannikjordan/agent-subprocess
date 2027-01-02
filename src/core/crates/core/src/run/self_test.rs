//! `self_test`: short fixed prompts that show, on this host and account, whether
//! the features an app uses work. Every prompt is an ordinary run.

mod host;
mod report;
mod turns;
mod verdict;

use crate::base::failure::Failure;
use crate::wire::fields::{deadline, executable};
use crate::rules::local_only::{Operation, Profile, Route};
use crate::run::operation::{check_executable, deadline_after};
use crate::system::policy::LocalOnly;
use crate::system::process::Stop;
use crate::wire::protocol::RunIdentity;
use report::Report;
use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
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

/// The most features and prompts the schema allows.
const MOST_FEATURES: usize = 16;
const MOST_PROMPTS: u32 = i32::MAX as u32;

/// A `self_test` frame within the limits of its schema: anything else does not
/// deserialize, so nothing starts for it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    #[serde(rename = "type")]
    _kind: String,
    #[serde(rename = "operation_id")]
    _id: String,
    #[serde(rename = "provider")]
    _provider: String,
    /// Read by the stdin reader, as is the next.
    #[serde(default, rename = "local_only")]
    _local_only: bool,
    #[serde(default, rename = "require_local_only")]
    _require_local_only: bool,
    #[serde(deserialize_with = "feature_list")]
    features: Vec<Feature>,
    #[serde(deserialize_with = "prompt_limit")]
    max_prompts: u32,
    #[serde(deserialize_with = "seconds")]
    deadline_seconds: f64,
    #[serde(default, deserialize_with = "launcher")]
    executable: Option<Vec<String>>,
    model: Option<String>,
    /// Read as given, null included: the run frame's parser judges them.
    #[serde(default, deserialize_with = "given")]
    model_selector: Option<Value>,
    #[serde(default, deserialize_with = "given")]
    model_literal: Option<Value>,
    effort: Option<String>,
}

fn given<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(input).map(Some)
}

fn feature_list<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<Feature>, D::Error> {
    let features = Vec::deserialize(input)?;
    within((1..=MOST_FEATURES).contains(&features.len()), features)
}

fn prompt_limit<'de, D: Deserializer<'de>>(input: D) -> Result<u32, D::Error> {
    let prompts = u32::deserialize(input)?;
    within(prompts <= MOST_PROMPTS, prompts)
}

fn seconds<'de, D: Deserializer<'de>>(input: D) -> Result<f64, D::Error> {
    let frame = Map::from_iter([("deadline_seconds".to_owned(), Value::deserialize(input)?)]);
    deadline(&frame).map_err(|()| D::Error::custom("deadline_seconds"))
}

fn launcher<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Vec<String>>, D::Error> {
    let value = Value::deserialize(input)?;
    executable(Some(&value)).map_err(|()| D::Error::custom("executable"))
}

fn within<T, E: Error>(holds: bool, value: T) -> Result<T, E> {
    if holds { Ok(value) } else { Err(E::custom("outside the limits")) }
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

/// The report of a request that was refused before anything started, with a
/// row for every feature it asked for.
pub(crate) fn refused(id: &RunIdentity, request: Option<&Request>, failure: &Failure) -> Value {
    let mut report = Report::new(id, LocalOnly::Off, request);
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
        return refused(&id, None, &Failure::invalid_frame());
    };
    let mut report = Report::new(&id, local_only, Some(&request));
    let deadline = deadline_after(request.deadline_seconds, start);
    let tested = async {
        check_executable(request.executable.as_deref())?;
        turns::readable(&id, &request)?;
        let host = host::look(id.provider, &request, local_only, stop, deadline).await?;
        report.version.clone_from(&host.version);
        report.check.clone_from(&host.check);
        turns::carry_out((&id, &request, &host), &mut report, (local_only, stop, deadline)).await
    };
    if let Err(failure) = tested.await {
        report.fail(&failure);
    }
    report.into_value()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::Provider;
    use serde_json::json;

    fn frame(features: Value, more: Value) -> Value {
        let mut frame = json!({"type": "self_test", "operation_id": "op", "provider": "claude",
                               "features": features, "max_prompts": 3, "deadline_seconds": 1});
        for (name, value) in more.as_object().unwrap() {
            frame[name] = value.clone();
        }
        frame
    }

    #[test]
    fn a_frame_outside_the_schema_does_not_deserialize() {
        let one = || json!(["prompt_only"]);
        for (features, more) in [
            (json!([]), json!({})),
            (json!(vec!["persistent"; 17]), json!({})),
            (one(), json!({"max_prompts": 2_147_483_648_u32})),
            (one(), json!({"deadline_seconds": 0})),
            (one(), json!({"deadline_seconds": -1})),
            (one(), json!({"executable": []})),
            (one(), json!({"executable": [""]})),
            (one(), json!({"executable": null})),
            (one(), json!({"unknown": 1})),
        ] {
            let frame = frame(features, more);
            assert!(serde_json::from_value::<Request>(frame.clone()).is_err(), "{frame}");
        }
        assert!(serde_json::from_value::<Request>(frame(one(), json!({}))).is_ok());
    }

    #[test]
    fn a_model_setting_no_run_can_carry_is_refused_before_anything_starts() {
        let id = RunIdentity { run_id: "op".to_owned(), provider: Provider::Claude };
        // An explicit null is as wrong as another type.
        let refused = [json!({"model_selector": 5}), json!({"model_selector": null}), json!({"model_literal": null})];
        let read = [json!({}), json!({"model": null, "effort": null})];
        let cases = read.map(|more| (more, true)).into_iter().chain(refused.map(|more| (more, false)));
        for (more, readable) in cases {
            let request: Request = serde_json::from_value(frame(json!(["prompt_only"]), more.clone())).unwrap();
            assert_eq!(turns::readable(&id, &request).is_ok(), readable, "{more}");
        }
    }

    /// "Local calls only" is asked about the runs the test will make. No rule
    /// reads `output_schema` today, so only this holds the route to them.
    #[test]
    fn the_admitted_route_is_that_of_its_runs() {
        for (features, output_schema) in [(json!(["output_schema"]), true), (json!(["persistent"]), false)] {
            let request: Request = serde_json::from_value(frame(features, json!({}))).unwrap();
            let expected = Route { profile: Profile::PromptOnly, output_schema, ..Route::default() };
            let Operation::Run(route) = request.operation() else { panic!("not judged as a run") };
            assert_eq!(route, expected);
        }
    }
}
