//! Scripted stand-in for `agent-subprocess-core`, for testing an SDK's side
//! of protocol 1 without a real core or provider.
//!
//! Usage: `fake-core <scenario.json>`, or a sidecar file named
//! `<executable>.scenario.json` for a launcher that can pass no arguments
//! (an SDK starts the core by path alone). The scenario format is
//! `src/protocol/schema/fake-core-scenario.schema.json`.
//!
//! The fake runs the scenario's steps in order, then exits with code 0.
//! Everything it learns about stdin goes to the observations file. No fake can
//! detect every early write; these records make a violation visible:
//!
//! - `checkpoint`: before the fake first writes or reads, a snapshot of how
//!   many bytes were already in the stdin pipe (`pending`; `null` when stdin
//!   is not a pipe). Nothing has consumed them, so this is a fact about the
//!   pipe. Above 0 means the SDK wrote before it saw any output.
//! - `first_output`: written after the first step whose output was flushed
//!   to the pipe successfully and nonempty (`bytes` says how much; a raw step
//!   can end mid-frame, so no complete frame is claimed), with the `pending`
//!   count at that moment. The SDK may have read the output and replied by
//!   then, so a count here is a lead to compare with the reads, not proof
//!   alone; with `on_demand` and no reader running it holds every byte sent
//!   so far. Its step may be one that was not announced as a write, such as
//!   a `read_stdin`; the record names it.
//! - `write_failed`: the first step whose output the pipe refused, with the
//!   error kind (`BrokenPipe` once the SDK closed its read end). A late
//!   reply the SDK never reads shows here instead of vanishing.
//! - record order: `seq` numbers the records in the order they were appended
//!   (not when bytes crossed the pipe). The reader starts after the
//!   checkpoint and a `write` record precedes the output it announces, so a
//!   `read` with a lower `seq` than the first `write` is early input too.
//!
//! `check_frame` validates the first complete line the fake read against the
//! protocol's message schema, with the same validator as the Rust schema
//! tests, so every SDK runner judges its request frame by one implementation.
//!
//! `fake-core --check-sdk-cases` validates SDK conformance cases instead:
//! it reads one JSON array of cases on stdin and prints one JSON array with
//! the `sdk-case.schema.json` errors of each, in order, so an SDK runner
//! checks every case it discovers by the same validator as the Rust tests.
//! `fake-core --check-frames` does the same for a JSON array of
//! `[schema file name, frame]` pairs.
//!
//! What stays undetectable: with a running reader, bytes that arrive after
//! the `write` record and before the output is flushed cannot be told from a
//! reply to the frame's first bytes. An SDK runner must record its own first
//! stdin write against receipt of the complete `hello`.

mod check;
mod holder;
mod reader;
mod steps;

use check::{CHECK_FRAMES_FLAG, CHECK_SDK_CASES_FLAG, check_frames, check_sdk_cases};
use fake_cli::scenario::{self, Observer};
use fake_cli::stdio;
use fake_cli::steps::ASSERTION_EXIT;
use holder::{HOLDER_FLAG, hold};
use reader::Shared;
use serde_json::{Value, json};
use std::process;
use std::sync::Arc;
use steps::run_steps;

const USAGE: &str = "fake-core <scenario.json> | fake-core --check-sdk-cases | --check-frames";

fn main() {
    let args = scenario::arguments();
    if args.first().map(String::as_str) == Some(HOLDER_FLAG) {
        process::exit(hold(&args[1..]));
    }
    let check = match args.as_slice() {
        [flag] if flag == CHECK_SDK_CASES_FLAG => Some(check_sdk_cases()),
        [flag] if flag == CHECK_FRAMES_FLAG => Some(check_frames()),
        _ => None,
    };
    if let Some(outcome) = check {
        process::exit(match outcome {
            Ok(()) => 0,
            Err(message) => {
                eprintln!("fake-core: {message}");
                2
            }
        });
    }
    let opened = scenario::open_or_exit(&args, USAGE, "fake-core", |_| {});
    let on_demand = opened.scenario.get("stdin").and_then(Value::as_str) == Some("on_demand");
    let steps = opened
        .scenario
        .get("steps")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let checks_frame = steps.iter().any(|step| step.get("check_frame").is_some());
    let shared = Arc::new(Shared::new(
        Observer::new(opened.observations, "core"),
        on_demand,
        checks_frame,
    ));
    let outcome = run_steps(&shared, &opened.base, steps);
    // Completed reads are on record before the terminal record, so the file
    // is whole when the process is gone.
    let stopped = shared.shutdown();
    let outcome = outcome.and_then(|code| stopped.map(|()| code));
    let code = match outcome {
        Ok(code) => code,
        Err(message) => {
            // Best effort: the failure may be that observations cannot be written.
            let _ = shared.record("assertion_failed", json!({ "message": message }));
            eprintln!("fake-core: assertion failed: {message}");
            ASSERTION_EXIT
        }
    };
    let unread = stdio::stdin_pending();
    if let Err(message) = shared.record("exit", json!({ "code": code, "unread": unread })) {
        eprintln!("fake-core: {message}");
        process::exit(ASSERTION_EXIT);
    }
    process::exit(code);
}
