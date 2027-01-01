//! The scripted run and interactive session.

use super::argv::check_argv;
use super::input::{MAX_STDIN_BYTES, read_stdin};
use super::steps::{run_before, run_steps};
use super::{Context, Outcome, UNCONFIGURED_EXIT, configured, section};
use fake_cli::scenario::Observer;
use fake_cli::session;
use serde_json::{Map, Value, json};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Run the scripted interactive session of the `session` section.
pub(crate) fn run_session(
    context: &Context,
    observer: &Observer,
    scenario: &Value,
    args: &[String],
) -> Outcome {
    let spec = section(scenario, "session").ok_or("no session configured")?;
    check_argv(spec.get("expect_argv"), args)?;
    if let Some(code) = run_before(context, spec)? {
        return Ok(code);
    }
    match earlier(&context.base, spec)? {
        Some(script) => {
            let mut spec = spec.clone();
            spec.insert("script".to_owned(), script);
            session::run(&context.base, observer, &spec)
        }
        None => session::run(&context.base, observer, spec),
    }
}

/// The script of an earlier process: the first processes of a session take the
/// scripts of `first` in turn, one each, and every later one takes `script`.
fn earlier(base: &Path, spec: &Map<String, Value>) -> Result<Option<Value>, String> {
    let Some(first) = spec.get("first").and_then(Value::as_array) else {
        return Ok(None);
    };
    for (index, script) in first.iter().enumerate() {
        let marker = base.join(format!("claimed-{index}"));
        match OpenOptions::new().write(true).create_new(true).open(&marker) {
            Ok(_) => return Ok(Some(script.clone())),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("claiming a script: {error}")),
        }
    }
    Ok(None)
}

pub(crate) fn run(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let Some(run) = configured(scenario, "run") else {
        return Ok(UNCONFIGURED_EXIT);
    };
    check_argv(run.get("expect_argv"), args)?;
    if let Some(option) = run.get("record_file_arg").and_then(Value::as_str) {
        record_file_arg(context, option, args)?;
    }
    if let Some(cases) = run.get("by_prompt").and_then(Value::as_array) {
        return by_prompt(context, cases);
    }
    let steps = run
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    run_steps(context, &steps)
}

/// The words before a code word the prompt asks to remember.
const CODE_WORD: &str = "Remember the code word ";

/// Run the steps of the first case whose `contains` the prompt holds. In them
/// `{remembered}` is the code word of the latest prompt that named one, and
/// `{secret}` the text of `secret.txt` in the working directory, as a CLI with
/// a file tool would know it.
fn by_prompt(context: &Context, cases: &[Value]) -> Outcome {
    let prompt = read_stdin(context)?;
    let kept = context.path("remembered")?;
    if let Some((_, rest)) = prompt.split_once(CODE_WORD) {
        let word: String = rest.chars().take_while(char::is_ascii_alphanumeric).collect();
        if !word.is_empty() {
            fs::write(&kept, word).map_err(|error| format!("remember: {error}"))?;
        }
    }
    let case = cases
        .iter()
        .find(|case| case["contains"].as_str().is_none_or(|part| prompt.contains(part)))
        .ok_or("no case for this prompt")?;
    let mut steps = case["steps"].to_string();
    for (mark, path) in [("{remembered}", kept), ("{secret}", PathBuf::from("secret.txt"))] {
        let text = fs::read_to_string(path).unwrap_or_default();
        steps = steps.replace(mark, text.trim());
    }
    let steps: Vec<Value> = serde_json::from_str(&steps).map_err(|error| error.to_string())?;
    run_steps(context, &steps)
}

/// Record the path that follows `option` and the text of that file at launch,
/// so a runner can compare the content and check the file is gone after the
/// run. The path is made absolute against this process's working directory,
/// where the CLI would resolve it, so a runner elsewhere checks the same file.
/// Null values mean the option, or a readable UTF-8 file, was absent.
fn record_file_arg(context: &Context, option: &str, args: &[String]) -> Result<(), String> {
    let path = args
        .iter()
        .position(|arg| arg == option)
        .and_then(|index| args.get(index + 1))
        .map(|path| std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path)));
    let content = path.as_ref().and_then(|path| {
        let mut data = Vec::new();
        fs::File::open(path)
            .and_then(|file| file.take(MAX_STDIN_BYTES).read_to_end(&mut data))
            .ok()
            .and_then(|_| String::from_utf8(data).ok())
    });
    let path = path.map(|path| path.to_string_lossy().into_owned());
    context.record(json!({ "file_arg": { "option": option, "path": path, "content": content } }))
}
