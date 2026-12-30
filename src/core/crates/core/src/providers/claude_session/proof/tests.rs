use super::*;

/// The flag settings of a clean run plus every switch, written out so that
/// the test does not follow the implementation.
pub(crate) fn in_force() -> Value {
    json!({"disableAllHooks":true,"disableClaudeAiConnectors":true,"fastMode":false,
        "disableRemoteControl":true,"disableAgentView":true,"disableDeepLinkRegistration":"disable",
        "env":{"CLAUDE_CODE_DISABLE_AGENT_VIEW":"1","CLAUDE_CODE_DISABLE_CRON":"1"}})
}

pub(crate) fn settings_reply() -> Value {
    json!({"effective":in_force(),
        "sources":[{"source":"flagSettings","settings":in_force()}],
        "remote_control_policy_lock_reason":"locked","served_settings_state":"ineligible"})
}

pub(crate) fn initialize_reply() -> Value {
    json!({"remote_control_available":false,"account":{"apiProvider":"firstParty"}})
}

fn argv() -> Vec<OsString> {
    ["claude", "--settings", r#"{"disableAllHooks":true,"disableClaudeAiConnectors":true,"fastMode":false}"#,
        "--tools", "Read,Grep"].map(OsString::from).into()
}

fn refusal(result: Result<(), Failure>) -> &'static str {
    result.unwrap_err().code
}

#[test]
fn the_expected_answers_prove_the_run() {
    let proof = Proof::local_only(&argv());
    proof.initialized(&initialize_reply()).unwrap();
    proof.settings(&settings_reply()).unwrap();
    proof.no_servers(&json!({"mcpServers":[]})).unwrap();
}

#[test]
fn each_switch_missing_or_looser_is_refused() {
    let proof = Proof::local_only(&argv());
    for name in in_force().as_object().unwrap().keys() {
        for value in [None, Some(json!(false)), Some(json!("enable")), Some(json!({}))] {
            let mut reply = settings_reply();
            let effective = reply["effective"].as_object_mut().unwrap();
            match value.clone() {
                Some(value) if effective[name] != value => {
                    effective.insert(name.clone(), value);
                }
                Some(_) => continue,
                None => {
                    effective.remove(name);
                }
            }
            assert_eq!(refusal(proof.settings(&reply)), "local_only_refused", "{name} {value:?}");
        }
    }
}

#[test]
fn another_source_a_free_lock_or_an_organization_is_refused() {
    let proof = Proof::local_only(&argv());
    let flag = settings_reply()["sources"][0].clone();
    let cases = [
        ("sources", json!([])),
        ("sources", json!([{"source":"userSettings","settings":in_force()}])),
        ("sources", json!([flag, {"source":"policySettings","settings":{}}])),
        ("sources", Value::Null),
        ("effective", Value::Null),
        ("remote_control_policy_lock_reason", Value::Null),
        ("remote_control_policy_lock_reason", json!("")),
        ("served_settings_state", json!("pending")),
        ("served_settings_state", json!("applied")),
        ("served_settings_state", Value::Null),
    ];
    for (field, value) in cases {
        let mut reply = settings_reply();
        reply[field] = value.clone();
        assert_eq!(refusal(proof.settings(&reply)), "local_only_refused", "{field} {value}");
    }
    let mut extra = settings_reply();
    extra["effective"]["apiKeyHelper"] = json!("helper");
    assert_eq!(refusal(proof.settings(&extra)), "local_only_refused");
}

#[test]
fn an_initialize_reply_that_allows_more_is_refused() {
    let proof = Proof::local_only(&argv());
    for (pointer, value) in [
        ("/remote_control_available", json!(true)),
        ("/remote_control_available", Value::Null),
        ("/account/apiProvider", json!("bedrock")),
        ("/account/apiProvider", Value::Null),
    ] {
        let mut reply = initialize_reply();
        *reply.pointer_mut(pointer).unwrap() = value.clone();
        assert_eq!(refusal(proof.initialized(&reply)), "local_only_refused", "{pointer} {value}");
    }
    let mut key = initialize_reply();
    key["account"]["apiKeySource"] = json!("ANTHROPIC_API_KEY");
    assert_eq!(refusal(proof.initialized(&key)), "local_only_refused");
    for reply in [json!({"mcpServers":[{"name":"own"}]}), json!({}), json!({"mcpServers":null})] {
        assert_eq!(refusal(proof.no_servers(&reply)), "local_only_refused", "{reply}");
    }
}

#[test]
fn a_later_report_with_more_than_asked_ends_the_run() {
    let report = json!({"tools":["Read","Grep"],"mcp_servers":[],"permissionMode":"dontAsk",
        "apiKeySource":"none","slash_commands":[],"skills":[]});
    let proof = Proof::local_only(&argv());
    proof.report(&report).unwrap();
    for (field, value) in [
        ("tools", json!(["Read", "Bash"])),
        ("tools", json!(["StructuredOutput"])),
        ("tools", Value::Null),
        ("mcp_servers", json!([{"name":"own"}])),
        ("permissionMode", json!("default")),
        ("apiKeySource", json!("user")),
        ("slash_commands", json!(["own"])),
        ("skills", json!(["own"])),
    ] {
        let mut report = report.clone();
        report[field] = value.clone();
        assert_eq!(refusal(proof.report(&report)), "local_only_refused", "{field} {value}");
    }
    let mut schema = argv();
    schema.extend(["--json-schema", "{}"].map(OsString::from));
    let mut report = report.clone();
    report["tools"] = json!(["StructuredOutput"]);
    Proof::local_only(&schema).report(&report).unwrap();
}

#[test]
fn a_command_line_without_the_switches_cannot_be_proven() {
    let bare: Vec<OsString> = ["claude"].map(OsString::from).into();
    let mut reply = settings_reply();
    reply["effective"] = json!({});
    reply["sources"] = json!([{"source":"flagSettings","settings":{}}]);
    assert_eq!(refusal(Proof::local_only(&bare).settings(&reply)), "local_only_refused");
}
