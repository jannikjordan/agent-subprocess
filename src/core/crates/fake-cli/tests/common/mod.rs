//! Helpers shared by the integration tests: the repository, the protocol
//! schemas and private scratch directories.

#![allow(dead_code)]

use jsonschema::{Registry, Validator};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

mod private_directory;
pub use fake_cli::schemas::SCHEMA_BASE;
#[allow(unused_imports)] // The schema-only suite does not create test directories.
pub use private_directory::private_directory;

pub fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..")
}

pub fn read_json(path: &Path) -> Value {
    let text =
        fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

pub fn files(directory: &Path, extension: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).expect("readable directory") {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|value| value == extension) {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

pub fn schemas() -> Vec<(String, Value)> {
    files(&repository().join("src/protocol/schema"), "json")
        .into_iter()
        .map(|path| {
            let schema = read_json(&path);
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            assert_eq!(
                schema["$id"],
                json!(format!("{SCHEMA_BASE}{name}")),
                "{name} must declare its own $id"
            );
            (name, schema)
        })
        .collect()
}

pub fn registry() -> Registry<'static> {
    fake_cli::schemas::registry().expect("schemas resolve")
}

pub fn validator(registry: &Registry<'static>, name: &str) -> Validator {
    fake_cli::schemas::validator(registry, name).unwrap_or_else(|error| panic!("{error}"))
}

pub fn errors(validator: &Validator, instance: &Value) -> Vec<String> {
    validator
        .iter_errors(instance)
        .map(|error| format!("{} at {}", error, error.instance_path()))
        .collect()
}
