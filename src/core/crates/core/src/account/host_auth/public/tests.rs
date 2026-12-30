use super::*;
use serde_json::Value;

const ROWS: &str = include_str!("../../../../../../../../tests/conformance/auth-texts.json");

fn text(value: &Value) -> &str {
    value.as_str().expect("a text")
}

#[test]
fn every_recorded_row_reads_as_the_sdk_showed_it() {
    let file: Value = serde_json::from_str(ROWS).unwrap();
    let rows = file["rows"].as_array().unwrap();
    for row in rows {
        let method = match row[2].as_str() {
            None => None,
            Some("browser") => Some(Method::Browser),
            Some("device") => Some(Method::Device),
            Some("gui") => Some(Method::Gui),
            Some("terminal") => Some(Method::Terminal),
            Some("code") => Some(Method::Code),
            Some(other) => panic!("unknown method {other}"),
        };
        let provider = Provider::parse(text(&row[0])).unwrap();
        let route = Route {
            provider,
            action: match text(&row[1]) {
                "status" => Action::Status,
                "sign_in" => Action::SignIn,
                "sign_out" => Action::SignOut,
                other => panic!("unknown action {other}"),
            },
            method,
            // Only Claude Code has a GUI sign-in, which starts with the second event.
            gui_started: provider == Provider::Claude && method == Some(Method::Gui) && row[3] == 2,
        };
        let status = match text(&row[4]) {
            "signed_out" => Status::Out,
            "signed_in_eligible" => Status::Eligible,
            "signed_in_ineligible" => Status::Ineligible,
            "unknown" => Status::Unknown,
            other => panic!("unknown status {other}"),
        };
        let code = crate::rules::run_rules::table::AUTH_ERROR_CODES
            .iter()
            .copied()
            .find(|code| *code == text(&row[5]))
            .unwrap_or_else(|| panic!("unknown code {row}"));
        let public = failure(&route, &status, Failure::new(code, text(&row[6])));
        assert_eq!(
            (public.code, public.message.as_str()),
            (code, text(&row[7])),
            "{row}"
        );
    }
    assert!(rows.len() > 200, "{}", rows.len());
}

#[test]
fn every_failure_has_the_outcome_of_its_code() {
    let registry = fake_cli::schemas::registry().unwrap();
    let validator = fake_cli::schemas::validator(&registry, "message.schema.json").unwrap();
    for &code in crate::rules::run_rules::table::AUTH_ERROR_CODES {
        let mut result = serde_json::json!({"auth_id": "id", "provider": "codex", "action": "status",
            "status": "unknown", "plan": null, "cancellation": null});
        crate::account::host_auth::set_outcome(&mut result, Some(Failure::new(code, "Failed.")));
        let frame = serde_json::json!({"type": "finished", "auth": result});
        assert!(validator.is_valid(&frame), "{frame}");
    }
}

#[test]
fn a_logout_message_with_more_text_is_replaced() {
    let route = Route {
        provider: Provider::Codex,
        action: Action::SignOut,
        method: None,
        gui_started: false,
    };
    for &known in table::AUTH_LOGOUT_MESSAGES {
        let error = Failure::new("auth_flow_failed", format!("{known} more"));
        let public = failure(&route, &Status::Eligible, error);
        assert_eq!(public.message, table::AUTH_MESSAGE_AUTH_FLOW_FAILED);
    }
}

#[test]
fn every_sentence_fits_the_shared_message_limit() {
    let kept = [
        table::AUTH_MESSAGE_TERMINAL_RESTORE,
        table::AUTH_MESSAGE_AUTH_CLEANUP_UNSAFE,
    ];
    let routes = [Provider::Codex, Provider::Claude].into_iter().flat_map(|provider| {
        [Action::Status, Action::SignIn, Action::SignOut].into_iter().flat_map(move |action| {
            let methods = [Method::Browser, Method::Code, Method::Device, Method::Gui, Method::Terminal];
            std::iter::once(None).chain(methods.map(Some)).flat_map(move |method| {
                [false, true].map(|gui_started| Route { provider, action, method, gui_started })
            })
        })
    });
    for route in routes {
        for status in [Status::Out, Status::Eligible, Status::Ineligible, Status::Unknown] {
            let own = table::AUTH_ERROR_CODES.iter().map(|&code| Failure::new(code, "Own."));
            let kept = kept
                .iter()
                .chain(table::AUTH_LOGOUT_MESSAGES)
                .map(|&message| Failure::new("auth_flow_failed", message));
            for error in own.chain(kept) {
                let message = failure(&route, &status, error).message;
                assert!((1..=256).contains(&message.chars().count()), "{message}");
            }
        }
    }
}

#[test]
fn timeout_hint_requires_the_progress_named_in_the_shared_table() {
    for &(provider, method, expected, requires_progress) in table::AUTH_TIMEOUT_HINTS {
        let provider = Provider::parse(provider).unwrap();
        let method = match method {
            "device" => Method::Device,
            "gui" => Method::Gui,
            other => panic!("unknown timeout route {other}"),
        };
        for gui_started in [false, true] {
            let route = Route {
                provider,
                action: Action::SignIn,
                method: Some(method),
                gui_started,
            };
            let wanted = (!requires_progress || gui_started).then_some(expected);
            assert_eq!(hint(&route, &Status::Unknown, "timeout"), wanted);
        }
    }
}
