use super::*;
use serde_json::json;

/// Made up, so that a test can look for it.
const KEY: &str = "made-up-api-key-that-must-not-show";

/// The member as a frame carries it: its JSON text.
fn member(text: &str) -> RunAuth {
    RunAuth::read(Some(&Value::from(text)))
}

fn auth() -> RunAuth {
    member(&json!({"type":"api_key", "key":KEY}).to_string())
}

#[test]
fn a_key_has_no_text_form() {
    let printed = format!("{:?} {:#?}", auth(), auth());
    assert!(!printed.contains("made-up-api-key"), "a text form carries the key");
}

#[test]
fn only_one_line_of_printable_ascii_is_a_key() {
    assert!(auth().key().is_some());
    assert!(matches!(RunAuth::read(None), RunAuth::Subscription));
    for (case, member) in [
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
    ].into_iter().enumerate() {
        let read = self::member(&member.to_string());
        assert!(matches!(read, RunAuth::Unreadable), "case {case}");
    }
    for repeated in [
        format!(r#"{{"type":"bedrock","type":"api_key","key":"{KEY}"}}"#),
        format!(r#"{{"type":"api_key","key":"another","key":"{KEY}"}}"#),
    ] {
        assert!(matches!(self::member(&repeated), RunAuth::Unreadable), "a repeated member");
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
    let expected = [("HOME", "/home/user"), ("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1"), (VARIABLE, KEY)];
    assert!(pairs == expected, "another environment");
}

#[tokio::test]
async fn the_environment_is_the_one_of_the_place_that_awaits() {
    let auth = auth();
    let work = auth.key().unwrap().holding(async { crate::system::process::restricted_environment() });
    let call = vec![("HOME".into(), "/home/of-the-call".into()), ("CLAUDE_CONFIG_DIR".into(), "/account".into())];
    let env = crate::system::process::CHILD_ENVIRONMENT.scope(call.clone(), work).await;
    assert!(env.starts_with(&call), "another environment");
}

#[test]
fn a_report_that_names_another_way_is_refused() {
    let report = json!({"apiKeySource":VARIABLE});
    assert!(report_names_the_key(&report));
    for (field, value) in [("apiProvider", "bedrock"), ("authMethod", "oauth_token")] {
        let mut report = report.clone();
        report[field] = json!(value);
        assert!(!report_names_the_key(&report), "{field}");
    }
}

#[test]
fn nothing_beside_the_key_may_be_named() {
    let status = json!({"loggedIn":true, "authMethod":"api_key", "apiProvider":"firstParty",
        "apiKeySource":VARIABLE});
    let account = json!({"tokenSource":"none", "apiKeySource":VARIABLE, "apiProvider":"firstParty"});
    assert!(status_names_the_key(&status));
    assert!(account_names_the_key(&account));
    for (field, value) in [
        ("apiKeySource", json!("apiKeyHelper")),
        ("apiKeySource", json!(null)),
        ("apiProvider", json!("bedrock")),
        ("apiProvider", json!(null)),
        ("tokenSource", json!("ANTHROPIC_AUTH_TOKEN")),
        ("tokenSource", json!("claude.ai")),
        ("tokenSource", json!(null)),
        ("subscriptionType", json!("Claude Max")),
        ("subscriptionType", json!(null)),
        ("planTier", json!("max")),
    ] {
        for record in [&account, &status] {
            let mut record = record.clone();
            record[field] = value.clone();
            assert!(!account_names_the_key(&record), "{field}");
        }
    }
    for (field, value) in [
        ("loggedIn", json!(false)),
        ("authMethod", json!("oauth_token")),
        ("apiProvider", json!("vertex")),
        ("apiKeySource", json!("/login managed key")),
    ] {
        let mut status = status.clone();
        status[field] = value;
        assert!(!status_names_the_key(&status), "{field}");
    }
}

#[test]
fn output_loses_a_key_of_a_usable_length_only() {
    let key = auth();
    let secret = key.key().unwrap().secret();
    let text = format!("a {KEY} b {KEY}");
    assert!(*secret.mask(text.as_bytes()) == *b"a [key removed] b [key removed]", "the key is left");
    // A kept start of a stream can end inside the key.
    let mut sample = vec![b'x'; 64 * 1024 - 10];
    sample.extend_from_slice(&KEY.as_bytes()[..10]);
    assert!(!secret.mask_sample(sample).windows(7).any(|window| window == b"made-up"));
    let quoted = r#"made-up-"quoted"-key"#;
    let record = json!({"result":quoted}).to_string();
    let secret = ApiKey::read(quoted).unwrap().secret();
    assert_eq!(&*secret.mask(record.as_bytes()), br#"{"result":"[key removed]"}"#);
    let short = ApiKey::read("short-made-up-k").unwrap().secret();
    assert_eq!(&*short.mask(b"short-made-up-k"), b"short-made-up-k");
}
