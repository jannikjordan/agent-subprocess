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
        let code = crate::rules::run_rules::table::ERROR_CODES
            .iter()
            .copied()
            .chain(AUTH_ONLY_CODES)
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

/// The codes only a sign-in uses.
const AUTH_ONLY_CODES: [&str; 11] = [
    "auth_busy",
    "auth_check_failed",
    "auth_cleanup_unsafe",
    "auth_device_disabled",
    "auth_flow_failed",
    "auth_port_conflict",
    "auth_superseded",
    "auth_terminal_required",
    "cli_too_old",
    "subscription_required",
    "unqualified_platform",
];
