//! Scripted stand-in for the `codex` and `claude` CLIs.
//!
//! Usage: `fake-cli <scenario.json> [provider arguments...]`
//!
//! The scenario path is a fixed launcher argument, because the library passes
//! only an allowlisted environment to provider processes. A copy of the binary
//! placed for discovery cannot receive launcher arguments, so a sidecar file
//! named `<executable>.scenario.json` takes precedence when it exists, and
//! then every argument is a provider argument.
//!
//! The fake classifies each invocation from the provider arguments, answers
//! it from the scenario and appends what it observed to a JSON-lines file next
//! to the scenario. It records only the environment variables the scenario
//! names in `record_env`. The scenario format is
//! `src/protocol/schema/fake-cli-scenario.schema.json`.

mod cli;

use cli::account::{claude_account, claude_agents, claude_usage, codex_account};
use cli::argv::check_argv;
use cli::metadata::{help, version};
use cli::mutation::claude_mutation;
use cli::run::{run, run_session};
use cli::steps::grandchild;
use cli::{Context, section};
use fake_cli::lineage::parent;
use fake_cli::scenario::{self, Observer};
use fake_cli::steps::{ASSERTION_EXIT, GRANDCHILD_FLAG};
use serde_json::{Map, Value, json};
use std::fs;
use std::io;
use std::process;

const USAGE: &str = "fake-cli <scenario.json> [provider arguments...]";

fn main() {
    let args = scenario::arguments();
    if args.first().map(String::as_str) == Some(GRANDCHILD_FLAG) {
        process::exit(grandchild(&args[1..]));
    }
    if args.first().map(String::as_str) == Some("--package-paths-absent") {
        process::exit(package_paths_absent(&args[1..]));
    }
    let opened = scenario::open_or_exit(&args, USAGE, "fake-cli", |message| {
        scenario::note_unopened(&args, USAGE, message);
    });
    let (scenario, base, cli_args) = (opened.scenario, opened.base, opened.args);
    let kind = classify(&scenario, cli_args);
    let observer = Observer::new(opened.observations, kind);
    let context = Context {
        base,
        observer: Some(&observer),
    };
    let outcome = record_invocation(&context, &scenario, cli_args).and_then(|()| match kind {
        "version" => version(&scenario),
        "help" => help(&context, &scenario, cli_args),
        "account" if cli_args.first().map(String::as_str) == Some("app-server") => {
            codex_account(&context, &scenario, cli_args)
        }
        "login" | "logout" => claude_mutation(&context, &scenario, cli_args, kind),
        "account" => claude_account(&context, &scenario, cli_args),
        "usage" => claude_usage(&context, &scenario, cli_args),
        "agents" => claude_agents(&context, &scenario, cli_args),
        "session" => run_session(&context, &observer, &scenario, cli_args),
        _ => run(&context, &scenario, cli_args),
    });
    match outcome {
        Ok(code) => process::exit(code),
        Err(message) => {
            observer.record_failure(&message);
            eprintln!("fake-cli: assertion failed: {message}");
            process::exit(ASSERTION_EXIT);
        }
    }
}

/// Observe paths from the same filesystem view as the trusted packaging check.
fn package_paths_absent(paths: &[String]) -> i32 {
    for path in paths {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                eprintln!("fake-cli: checking {path}: {error}");
                return 1;
            }
            Ok(_) => {
                eprintln!("fake-cli: {path} is visible");
                return 19;
            }
        }
    }
    0
}

/// Record what this invocation received, including who started it.
fn record_invocation(context: &Context, scenario: &Value, args: &[String]) -> Result<(), String> {
    let parent = parent();
    context.record(json!({
        "argv": args,
        "cwd": std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).ok(),
        "ppid": parent.as_ref().map(|parent| parent.pid),
        "parent_exe": parent
            .and_then(|parent| parent.executable)
            .map(|path| path.to_string_lossy().into_owned()),
        "env": declared_env(scenario),
    }))
}

/// Values of the variables the scenario names, null when unset. A value that
/// is not Unicode keeps its exact bytes as `{"hex": ...}`. Nothing else from
/// the environment is written to disk.
fn declared_env(scenario: &Value) -> Map<String, Value> {
    scenario
        .get("record_env")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|name| {
            let value = std::env::var_os(name).map(|value| match value.into_string() {
                Ok(text) => Value::String(text),
                Err(native) => {
                    let bytes = native.as_encoded_bytes().iter();
                    json!({ "hex": bytes.map(|byte| format!("{byte:02x}")).collect::<String>() })
                }
            });
            (name.to_owned(), value.unwrap_or(Value::Null))
        })
        .collect()
}

/// Name the invocation the way the library issues it. A `session` section
/// takes the stream-json and App Server invocations its `select_argv`
/// accepts (all of them without one); the probes keep the rest.
fn classify(scenario: &Value, args: &[String]) -> &'static str {
    let strings: Vec<&str> = args.iter().map(String::as_str).collect();
    let app_server = strings.first() == Some(&"app-server");
    let stream_json = strings
        .windows(2)
        .any(|pair| pair == ["--input-format", "stream-json"]);
    let selected = || {
        section(scenario, "session")
            .is_some_and(|spec| check_argv(spec.get("select_argv"), args).is_ok())
    };
    if strings.last() == Some(&"--version") {
        "version"
    } else if strings.last() == Some(&"--help") {
        "help"
    } else if (app_server || stream_json) && selected() {
        "session"
    } else if strings.ends_with(&["auth", "login"]) {
        "login"
    } else if strings.ends_with(&["auth", "logout"]) {
        "logout"
    } else if app_server || strings.ends_with(&["auth", "status", "--json"]) {
        "account"
    } else if stream_json {
        "usage"
    } else if strings.contains(&"agents") && strings.contains(&"--json") {
        "agents"
    } else {
        "run"
    }
}
