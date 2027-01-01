//! The version and help probes.

use super::steps::run_before;
use super::{Context, Outcome, UNCONFIGURED_EXIT, section};
use fake_cli::steps::{count, repeated, status, write_bytes};
use serde_json::{Value, json};
use std::io;
use std::thread;
use std::time::Duration;

/// Synthetic help by the exact subcommand whose help is probed.
const HELP: [(&[&str], &str); 6] = [
    (
        &["exec"],
        include_str!("../../../../../../tests/conformance/help/codex-exec.txt"),
    ),
    (
        &["exec", "resume"],
        include_str!("../../../../../../tests/conformance/help/codex-exec-resume.txt"),
    ),
    (
        &["app-server"],
        include_str!("../../../../../../tests/conformance/help/codex-app-server.txt"),
    ),
    (
        &[],
        include_str!("../../../../../../tests/conformance/help/claude.txt"),
    ),
    (
        &["auth"],
        "Usage: claude auth [command]\n\nCommands:\n  login  Sign in\n  logout  Sign out\n  status  Print status\n",
    ),
    (
        &["auth", "status"],
        include_str!("../../../../../../tests/conformance/help/claude-auth-status.txt"),
    ),
];

pub(crate) fn version(scenario: &Value) -> Outcome {
    if scenario.pointer("/version/hang").is_some() {
        // Longer than any metadata deadline; cleanup ends the process.
        thread::sleep(Duration::from_secs(60));
    }
    // A version that does not know an option it is asked with, as the CLI says it.
    if let Some(option) = scenario.pointer("/version/unknown_option").and_then(Value::as_str) {
        eprintln!("error: unknown option '{option}'");
        return Ok(1);
    }
    match scenario.get("version").and_then(Value::as_str) {
        Some(text) => {
            write_bytes(&mut io::stdout(), format!("{text}\n").as_bytes(), None);
            Ok(0)
        }
        None => {
            eprintln!("fake-cli: no version configured");
            Ok(UNCONFIGURED_EXIT)
        }
    }
}

/// Print the probed subcommand's synthetic help, as the scenario's `help`
/// section changes it. An unknown subcommand fails like a real CLI.
pub(crate) fn help(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let spec = section(scenario, "help");
    if let Some(spec) = spec
        && let Some(code) = run_before(context, spec)?
    {
        return Ok(code);
    }
    if let Some(milliseconds) = spec.map_or(Ok(None), |spec| count(spec, "sleep_ms"))? {
        thread::sleep(Duration::from_millis(milliseconds));
    }
    let field = |name: &str| spec.and_then(|spec| spec.get(name));
    let mut scope: Vec<&str> = args[..args.len() - 1].iter().map(String::as_str).collect();
    // "Local calls only" puts its settings before the probed command.
    if scope.first() == Some(&"--settings") {
        scope.drain(..scope.len().min(2));
        while matches!(scope.first(), Some(&("--restricted" | "--setting-sources="))) {
            scope.remove(0);
        }
    }
    if scope.len() > 1
        && let Some(before) = field("nested_before")
        && let Some(code) = run_before(context, json!({"before": before}).as_object().unwrap())?
    {
        return Ok(code);
    }
    if field("parent_for_nested") == Some(&Value::Bool(true)) && scope.len() > 1 {
        // Like a CLI that ignores an unknown word after a subcommand.
        scope.pop();
    }
    let Some((_, default)) = HELP.iter().find(|(known, _)| *known == scope) else {
        eprintln!("fake-cli: no help for {scope:?}");
        return Ok(UNCONFIGURED_EXIT);
    };
    let omitted: Vec<&str> = field("omit")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    // Only declaration lines are removed; descriptions stay as decoys.
    let declares = |line: &str, option: &str| {
        !line.contains("description") && line.split([' ', ',']).any(|word| word == option)
    };
    let mut text = match field("raw").and_then(Value::as_str) {
        Some(raw) => raw.to_owned(),
        None => default
            .lines()
            .filter(|line| !omitted.iter().any(|option| declares(line, option)))
            .map(|line| format!("{line}\n"))
            .collect(),
    };
    if let Some(padding) = field("padding").and_then(Value::as_object) {
        let chunk = padding
            .get("stdout")
            .and_then(Value::as_str)
            .unwrap_or("\n");
        let count = count(padding, "repeat")?.unwrap_or(1);
        let count = usize::try_from(count).map_err(|_| "repeat is too large")?;
        text.push_str(&repeated(chunk, count)?);
    }
    write_bytes(&mut io::stdout(), text.as_bytes(), None);
    Ok(spec
        .map_or(Ok(None), |spec| status(spec, "exit_code"))?
        .unwrap_or(0))
}
