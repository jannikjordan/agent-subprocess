//! The protocol's JSON schemas and the one way to validate against them.
//!
//! The schema files are built into the binaries, so a staged fake-core needs
//! no checkout, and the Rust schema tests use the same registry and options,
//! so a `$ref` that resolves for one resolves for the other. A test checks
//! that the list below is every file in `src/protocol/schema`.

use jsonschema::{Registry, Validator};
use serde_json::Value;

/// The `$id` prefix every schema declares.
pub const SCHEMA_BASE: &str = "https://agent-subprocess.invalid/protocol/v1/";

macro_rules! embed {
    ($($name:literal),* $(,)?) => {
        [$((
            $name,
            include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../protocol/schema/", $name)),
        )),*]
    };
}

/// Every schema file, by file name.
pub const SCHEMAS: [(&str, &str); 33] = embed!(
    "auth-event.schema.json",
    "auth.schema.json",
    "cancel.schema.json",
    "check.schema.json",
    "checked.schema.json",
    "chat-change.schema.json",
    "cli-update.schema.json",
    "codec-vectors.schema.json",
    "commands-done.schema.json",
    "common.schema.json",
    "conformance-case.schema.json",
    "event-credit.schema.json",
    "event.schema.json",
    "fake-cli-scenario.schema.json",
    "fake-core-scenario.schema.json",
    "feature-status.schema.json",
    "finished.schema.json",
    "hello.schema.json",
    "install-cli.schema.json",
    "list-providers.schema.json",
    "local-only-status.schema.json",
    "local-only.schema.json",
    "message.schema.json",
    "open-session.schema.json",
    "run.schema.json",
    "runner.schema.json",
    "sdk-case.schema.json",
    "self-test.schema.json",
    "session-case.schema.json",
    "session-command.schema.json",
    "session-event.schema.json",
    "status.schema.json",
    "workspace-trust.schema.json",
);

/// The parsed schema called `name`.
pub fn schema(name: &str) -> Result<Value, String> {
    let (_, text) = SCHEMAS
        .iter()
        .find(|(file, _)| *file == name)
        .ok_or_else(|| format!("no schema {name}"))?;
    serde_json::from_str(text).map_err(|error| format!("schema {name}: {error}"))
}

/// A registry holding every schema under its `$id`.
pub fn registry() -> Result<Registry<'static>, String> {
    let mut builder = Registry::new();
    for (name, _) in &SCHEMAS {
        builder = builder
            .add(format!("{SCHEMA_BASE}{name}"), schema(name)?)
            .map_err(|error| format!("schema {name}: {error}"))?;
    }
    builder
        .prepare()
        .map_err(|error| format!("schemas: {error}"))
}

/// The validator for the schema called `name`, with formats checked.
pub fn validator(registry: &Registry<'static>, name: &str) -> Result<Validator, String> {
    jsonschema::options()
        .with_registry(registry)
        .should_validate_formats(true)
        .build(&schema(name)?)
        .map_err(|error| format!("{name}: {error}"))
}
