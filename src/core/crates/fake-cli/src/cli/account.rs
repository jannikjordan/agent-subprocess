//! The read-only probes: sign-in status, usage and the list of live sessions.

use super::argv::check_argv;
use super::input::{
    expect_eof, expect_equal, expect_field, read_message, read_optional_message, read_stdin,
};
use super::steps::run_before;
use super::{Context, Outcome, UNCONFIGURED_EXIT, configured, exit_code, section};
use fake_cli::steps::{write_bytes, write_json};
use serde_json::{Map, Value, json};
use std::io::{self, Write};

/// Answer the Codex App Server `account/read` probe and the optional rate limit read.
pub(crate) fn codex_account(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let Some(account) = configured(scenario, "account") else {
        return Ok(UNCONFIGURED_EXIT);
    };
    check_argv(account.get("expect_argv"), args)?;
    if let Some(code) = run_before(context, account)? {
        return Ok(code);
    }
    let mut input = io::stdin().lock();
    let mut output = io::stdout();

    let initialize = read_message(&mut input)?;
    expect_field(&initialize, "method", &json!("initialize"))?;
    // App Server names the home it uses. `codex_home` reports another one.
    let home = account.get("codex_home").cloned().or_else(|| {
        std::env::var("CODEX_HOME")
            .ok()
            .filter(|home| !home.is_empty())
            .map(Value::String)
    });
    let result = home.map_or_else(|| json!({}), |home| json!({ "codexHome": home }));
    write_json(
        &mut output,
        &json!({ "id": initialize["id"], "result": result }),
    );
    let initialized = read_message(&mut input)?;
    expect_equal(
        "initialized notification",
        &initialized,
        &json!({ "method": "initialized" }),
    )?;
    let mut read = read_message(&mut input)?;
    // "Local calls only" asks for the requirements before anything else.
    if read["method"] == "configRequirements/read" {
        let requirements = account.get("requirements").cloned().unwrap_or(Value::Null);
        let refused = !requirements.is_null();
        let reply = json!({ "id": read["id"], "result": { "requirements": requirements } });
        write_json(&mut output, &reply);
        if refused {
            expect_eof(&mut input)?;
            return exit_code(account, 0);
        }
        read = read_message(&mut input)?;
    }
    // A catalog read lists the models in the place of the account.
    if read["method"] == "model/list" {
        let result = account.get("models").cloned().unwrap_or_else(|| json!({ "data": [] }));
        write_json(&mut output, &json!({ "id": read["id"], "result": result }));
        expect_eof(&mut input)?;
        return exit_code(account, 0);
    }
    expect_field(&read, "method", &json!("account/read"))?;
    expect_field(&read, "params", &json!({ "refreshToken": false }))?;
    answer_probe(
        &mut output,
        account,
        |result| json!({ "id": read["id"], "result": result }),
    );

    if let Some(request) = read_optional_message(&mut input)? {
        expect_field(&request, "method", &json!("account/rateLimits/read"))?;
        context.record(json!({ "usage_requested": true }))?;
        let response = match section(scenario, "usage").and_then(|usage| usage.get("result")) {
            Some(result) => json!({ "id": request["id"], "result": result }),
            None => json!({ "id": request["id"], "error": { "message": usage_error(scenario) } }),
        };
        write_json(&mut output, &response);
        expect_eof(&mut input)?;
    }
    context.record(json!({ "control_eof": true }))?;
    exit_code(account, 0)
}

/// Answer `claude auth status --json`.
///
/// `result_if_env_set` models the macOS keychain, which Claude Code keys by
/// `CLAUDE_CONFIG_DIR`: when the variable is set, the stored login is not found.
pub(crate) fn claude_account(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let Some(account) = configured(scenario, "account") else {
        return Ok(UNCONFIGURED_EXIT);
    };
    let mut account = account.clone();
    if let Some(result) = account.get("result_if_env_set").cloned()
        && std::env::var_os("CLAUDE_CONFIG_DIR").is_some()
    {
        account.insert("result".to_owned(), result);
    }
    let account = &account;
    check_argv(account.get("expect_argv"), args)?;
    if let Some(code) = run_before(context, account)? {
        return Ok(code);
    }
    let stdin = read_stdin(context)?;
    if !stdin.is_empty() {
        return Err("the account status probe received stdin".to_owned());
    }
    let mut output = io::stdout();
    answer_probe(&mut output, account, |result| {
        // Pretty output checks that the reader accepts a multi-line document.
        let mut result = result;
        if account.get("report_config_dir") == Some(&Value::Bool(true))
            && let Some(data) = result.as_object_mut()
        {
            data.entry("configDirectory")
                .or_insert_with(|| json!(std::env::var("CLAUDE_CONFIG_DIR").ok()));
        }
        Value::String(serde_json::to_string_pretty(&result).unwrap_or_default())
    });
    let signed_out = account
        .get("result")
        .and_then(|result| result.get("loggedIn"))
        == Some(&Value::Bool(false));
    exit_code(account, i32::from(signed_out))
}

/// Answer the Claude `initialize` and `get_usage` control requests.
pub(crate) fn claude_usage(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let usage = section(scenario, "usage");
    if let Some(usage) = usage {
        check_argv(usage.get("expect_argv"), args)?;
    }
    let mut input = io::stdin().lock();
    let mut output = io::stdout();
    let initialize = read_message(&mut input)?;
    expect_field(&initialize, "type", &json!("control_request"))?;
    expect_field(&initialize, "request", &json!({ "subtype": "initialize" }))?;
    write_json(
        &mut output,
        &json!({ "type": "control_response", "response": {
            "request_id": initialize["request_id"], "subtype": "success", "response": {},
        }}),
    );
    let request = read_message(&mut input)?;
    expect_field(&request, "type", &json!("control_request"))?;
    expect_field(
        &request,
        "request",
        &json!({ "subtype": "get_usage", "skip_behaviors": true }),
    )?;
    context.record(json!({ "usage_requested": true }))?;
    let response = match usage.and_then(|usage| usage.get("result")) {
        Some(result) => json!({
            "request_id": request["request_id"], "subtype": "success", "response": result,
        }),
        None => json!({
            "request_id": request["request_id"], "subtype": "error", "error": usage_error(scenario),
        }),
    };
    write_json(
        &mut output,
        &json!({ "type": "control_response", "response": response }),
    );
    expect_eof(&mut input)?;
    context.record(json!({ "control_eof": true }))?;
    usage.map_or(Ok(0), |usage| exit_code(usage, 0))
}

/// Answer `claude agents --json`, the advisory list of live Claude sessions.
pub(crate) fn claude_agents(context: &Context, scenario: &Value, args: &[String]) -> Outcome {
    let Some(agents) = configured(scenario, "agents") else {
        return Ok(UNCONFIGURED_EXIT);
    };
    check_argv(agents.get("expect_argv"), args)?;
    if let Some(code) = run_before(context, agents)? {
        return Ok(code);
    }
    answer_probe(&mut io::stdout(), agents, |result| result);
    exit_code(agents, 0)
}

fn usage_error(scenario: &Value) -> String {
    section(scenario, "usage")
        .and_then(|usage| usage.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("usage unavailable")
        .to_owned()
}

/// Write `raw` verbatim, or the wrapped `result`, as one stdout line.
fn answer_probe(
    output: &mut impl Write,
    spec: &Map<String, Value>,
    wrap: impl FnOnce(Value) -> Value,
) {
    let line = match spec.get("raw").and_then(Value::as_str) {
        Some(raw) => raw.to_owned(),
        None => match wrap(spec.get("result").cloned().unwrap_or(Value::Null)) {
            Value::String(text) => text,
            message => message.to_string(),
        },
    };
    write_bytes(output, format!("{line}\n").as_bytes(), None);
}
