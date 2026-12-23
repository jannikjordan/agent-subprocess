//! The authentication source of app-only runs and sessions.

use super::session::{chat, interrupted, playing, prompt, send, session_result};
use super::*;

const CANARY: &str = "canary@example.invalid";

fn keyed(fake: &Fake) -> Value {
    let mut init = init(fake, &[]);
    init["send"]["apiKeySource"] = json!("ANTHROPIC_API_KEY");
    init["send"]["account"] = json!({"email":CANARY});
    init
}

fn rejected(error: &str) -> Value {
    json!({"send":{"type":"assistant", "session_id":ID, "error":error,
        "message":{"id":"m-error", "model":"<synthetic>", "content":[{"type":"text", "text":CANARY}]}}})
}

fn failed(mut result: Value, text: &str) -> Value {
    result["send"]["subtype"] = json!("error_during_execution");
    result["send"]["is_error"] = json!(true);
    result["send"]["errors"] = json!([text]);
    result["send"]["result"] = json!(CANARY);
    result
}

#[tokio::test]
async fn app_tools_run_reports_a_consistent_subscription() {
    type Script = fn(&Fake) -> Vec<Value>;
    let cases: [(&str, Script, Option<&str>, bool); 7] = [
        ("success", |fake| vec![init(fake, &[]), result()], None, true),
        (
            "other failure",
            |fake| vec![init(fake, &[]), rejected("server_error"), failed(result(), "Overloaded")],
            Some("provider_error"),
            true,
        ),
        ("key", |fake| vec![keyed(fake)], Some("subscription_required"), false),
        (
            "later key",
            |fake| vec![init(fake, &[]), keyed(fake)],
            Some("protocol_error"),
            false,
        ),
        (
            "rejected sign-in",
            |fake| vec![init(fake, &[]), rejected("authentication_failed"), result()],
            None,
            false,
        ),
        (
            "rejected result",
            |fake| vec![init(fake, &[]), failed(result(), "Please run /login")],
            Some("auth_required"),
            false,
        ),
        ("no init", |_| vec![json!({"exit":1})], Some("protocol_error"), false),
    ];
    for (name, turn, code, expected) in cases {
        let mut script = released();
        // No status request is expected during these turns.
        script.pop();
        let fake = Fake::new(script);
        let turn = turn(&fake);
        update(&fake, |scenario| {
            let script = scenario["session"]["script"].as_array_mut().unwrap();
            script.extend(turn);
        });
        let (result, _) = fake.run().await;
        assert_eq!(result["error"]["code"], json!(code), "{name}: {result}");
        assert_eq!(
            result.get("auth_source"),
            expected.then(|| json!("subscription")).as_ref(),
            "{name}: {result}"
        );
        assert!(!result.to_string().contains(CANARY), "{name}: {result}");
    }
}

#[tokio::test]
async fn app_tools_account_refusal_reports_no_source() {
    for method in ["api_key", "oauth_token"] {
        let fake = Fake::new(vec![]);
        update(&fake, |scenario| {
            scenario["account"]["result"]["authMethod"] = json!(method);
            scenario["account"]["result"]["email"] = json!(CANARY);
        });
        let (result, _) = fake.run().await;
        assert_eq!(result["error"]["code"], "subscription_required", "{result}");
        assert!(result.get("auth_source").is_none(), "{result}");
        let (finished, _) = chat(&fake, &[]).await;
        assert_eq!(finished["session"]["error"]["code"], "subscription_required", "{finished}");
        assert!(finished["session"].get("auth_source").is_none(), "{finished}");
        assert!(!format!("{result}{finished}").contains(CANARY));
    }
}

#[tokio::test]
async fn app_tools_session_reports_a_consistent_subscription() {
    type Script = fn(&Fake) -> Vec<Value>;
    let cases: [(&str, Script, Option<&str>, bool); 5] = [
        ("success", |fake| vec![init(fake, &[]), session_result()], None, true),
        (
            "other failure",
            |fake| vec![init(fake, &[]), failed(session_result(), "Overloaded")],
            None,
            true,
        ),
        (
            "rejected sign-in",
            |fake| vec![init(fake, &[]), rejected("authentication_failed"), session_result()],
            None,
            false,
        ),
        (
            "rejected result",
            |fake| vec![init(fake, &[]), failed(session_result(), "Please run /login")],
            None,
            false,
        ),
        ("key", |fake| vec![keyed(fake)], Some("subscription_required"), false),
    ];
    for (name, second, code, expected) in cases {
        let fake = playing(|fake| {
            let mut script = vec![prompt("first"), init(fake, &[]), session_result(), prompt("second")];
            script.extend(second(fake));
            script
        });
        let (finished, events) = chat(
            &fake,
            &[
                ("awaiting_attestation", send("first")),
                ("turn_finished", send("second")),
                ("turn_finished", json!({"type":"close"})),
            ],
        )
        .await;
        let session = &finished["session"];
        assert_eq!(session["error"]["code"], json!(code), "{name}: {finished}");
        assert_eq!(
            session.get("auth_source"),
            expected.then(|| json!("subscription")).as_ref(),
            "{name}: {finished}"
        );
        assert!(!format!("{finished}{events:?}").contains("ANTHROPIC_API_KEY"), "{name}");
    }
}

#[tokio::test]
async fn app_tools_session_without_an_init_reports_no_source() {
    let fake = playing(|_| vec![]);
    let (finished, _) = chat(&fake, &[("awaiting_attestation", json!({"type":"close"}))]).await;
    assert_eq!(finished["session"]["status"], "closed", "{finished}");
    assert!(finished["session"].get("auth_source").is_none(), "{finished}");
}

#[tokio::test]
async fn app_tools_session_late_key_after_another_failure_clears_the_source() {
    for contradicted in [false, true] {
        let fake = playing(|fake| {
            let mut script = vec![prompt("first"), init(fake, &[]), json!({"touch":"opened"})];
            script.push(interrupted());
            // The changed mode fails the session before the key appears.
            let mut drifted = init(fake, &[]);
            drifted["send"]["permissionMode"] = json!("default");
            script.push(drifted);
            if contradicted {
                script.push(keyed(fake));
            }
            script
        });
        let (finished, _) = chat(
            &fake,
            &[
                ("awaiting_attestation", send("first")),
                ("file:opened", json!({"type":"interrupt"})),
            ],
        )
        .await;
        let session = &finished["session"];
        assert_eq!(session["status"], "failed", "{finished}");
        assert_ne!(session["error"]["code"], "subscription_required", "{finished}");
        assert_eq!(session.get("auth_source").is_some(), !contradicted, "{finished}");
    }
}
