use super::*;
use serde_json::json;

/// Made up, so that a test can look for it.
const KEY: &str = "made-up-api-key-that-must-not-show";

fn auth() -> RunAuth {
    RunAuth::read(Some(&json!({"type":"api_key", "key":KEY})))
}

#[test]
fn a_key_has_no_text_form() {
    let printed = format!("{:?} {:#?}", auth(), auth());
    assert!(!printed.contains("made-up-api-key"), "{printed}");
}

#[test]
fn only_one_line_of_printable_ascii_is_a_key() {
    assert!(auth().key().is_some());
    assert!(matches!(RunAuth::read(None), RunAuth::Subscription));
    for member in [
        json!(null),
        json!("api_key"),
        json!({"type":"api_key"}),
        json!({"type":"bedrock", "key":KEY}),
        json!({"type":"api_key", "key":KEY, "region":"x"}),
        json!({"type":"api_key", "key":""}),
        json!({"type":"api_key", "key":"two\nlines"}),
        json!({"type":"api_key", "key":"with space"}),
        json!({"type":"api_key", "key":" spaced-before"}),
        json!({"type":"api_key", "key":"spaced-after "}),
        json!({"type":"api_key", "key":"ends-with-a-line\r\n"}),
        json!({"type":"api_key", "key":"nul\u{0}"}),
        json!({"type":"api_key", "key":"ümlaut"}),
        json!({"type":"api_key", "key":"k".repeat(MAX_KEY_BYTES + 1)}),
        json!({"type":"api_key", "key":7}),
    ] {
        assert!(matches!(RunAuth::read(Some(&member)), RunAuth::Unreadable), "{member}");
    }
}

#[test]
fn the_environment_holds_the_key_once_beside_its_guards() {
    let base = vec![
        ("anthropic_api_key".into(), "old".into()),
        ("claude_code_provider_managed_by_host".into(), "0".into()),
        ("HOME".into(), "/home/user".into()),
    ];
    let env = auth().key().unwrap().environment(base);
    let pairs: Vec<_> = env.iter().map(|(name, value)| (name.to_str().unwrap(), value.to_str().unwrap())).collect();
    assert_eq!(pairs, [
        ("HOME", "/home/user"),
        ("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1"),
        (VARIABLE, KEY),
    ]);
}

#[test]
fn nothing_beside_the_key_may_be_named() {
    let status = json!({"loggedIn":true, "authMethod":"api_key", "apiProvider":"firstParty",
        "apiKeySource":VARIABLE});
    let account = json!({"tokenSource":"none", "apiKeySource":VARIABLE, "apiProvider":"firstParty"});
    assert!(status_names_the_key(status.as_object().unwrap()));
    assert!(account_names_the_key(&account));
    for (field, value) in [
        ("apiKeySource", json!("apiKeyHelper")),
        ("apiKeySource", json!(null)),
        ("apiProvider", json!("bedrock")),
        ("apiProvider", json!(null)),
        ("tokenSource", json!("ANTHROPIC_AUTH_TOKEN")),
        ("subscriptionType", json!("Claude Max")),
    ] {
        let mut account = account.clone();
        account[field] = value;
        assert!(!account_names_the_key(&account), "{field}");
    }
    for (field, value) in [
        ("loggedIn", json!(false)),
        ("authMethod", json!("oauth_token")),
        ("apiProvider", json!("vertex")),
        ("apiKeySource", json!("/login managed key")),
    ] {
        let mut status = status.clone();
        status[field] = value;
        assert!(!status_names_the_key(status.as_object().unwrap()), "{field}");
    }
}
