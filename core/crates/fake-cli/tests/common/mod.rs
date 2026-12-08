//! Helpers shared by the integration tests: the repository, the protocol
//! schemas and private scratch directories.

#![allow(dead_code)]

use jsonschema::{Registry, Validator};
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT: AtomicUsize = AtomicUsize::new(0);

pub const SCHEMA_BASE: &str = "https://agent-subprocess.invalid/protocol/v1/";

pub fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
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
    files(&repository().join("protocol/schema"), "json")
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
    schemas()
        .into_iter()
        .fold(Registry::new(), |builder, (name, schema)| {
            builder
                .add(format!("{SCHEMA_BASE}{name}"), schema)
                .expect("valid schema URI")
        })
        .prepare()
        .expect("schemas resolve")
}

pub fn validator(registry: &Registry<'static>, name: &str) -> Validator {
    let schema = read_json(&repository().join("protocol/schema").join(name));
    jsonschema::options()
        .with_registry(registry)
        .should_validate_formats(true)
        .build(&schema)
        .unwrap_or_else(|error| panic!("{name}: {error}"))
}

pub fn errors(validator: &Validator, instance: &Value) -> Vec<String> {
    validator
        .iter_errors(instance)
        .map(|error| format!("{} at {}", error, error.instance_path()))
        .collect()
}

/// Create a new directory only this user can open. Creation fails rather
/// than reuses a directory that already exists, so the name cannot be
/// planted in advance.
pub fn private_directory() -> PathBuf {
    for _ in 0..32 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.subsec_nanos());
        let directory = std::env::temp_dir().join(format!(
            "fake-cli-test-{}-{}-{nanos:09}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&directory) {
            Ok(()) => return directory,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("create {}: {error}", directory.display()),
        }
    }
    panic!("no unique temporary directory");
}

/// Make `link` a directory link to `target`: a symbolic link on POSIX and a
/// junction on Windows, which needs no privilege.
pub fn link_directory(link: &Path, target: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
    }
}
