use super::allowlist::{Operation, Profile, Route, check, route_rule};
use super::{refused, without_the_mode};
use super::rows;
use crate::account::host_auth::Method;
use crate::providers::Provider;
use crate::system::policy::{LocalOnly, Source};

const ON: [LocalOnly; 2] = [
    LocalOnly::On(Source::Client),
    LocalOnly::On(Source::Policy),
];

fn operations(provider: Provider) -> Vec<Operation> {
    let plain = Route {
        profile: Profile::PromptOnly,
        ..Route::default()
    };
    vec![
        Operation::Run(plain),
        Operation::Chat,
        Operation::Probe { extra_arguments: false },
        Operation::Usage { extra_arguments: false },
        Operation::Models { extra_arguments: false },
        Operation::SignIn { method: Some(Method::by_code(provider)), extra_arguments: false },
        Operation::SignOut { extra_arguments: false },
        Operation::Trust,
        Operation::Install,
        Operation::Update,
    ]
}

#[test]
fn claude_signs_in_by_code_window_or_terminal_and_codex_by_code() {
    use Method::{Browser, Code, Device, Gui, Terminal};
    for local in ON {
        for (provider, offered) in [(Provider::Claude, &[Code, Gui, Terminal][..]), (Provider::Codex, &[Device])] {
            for method in [Browser, Device, Gui, Terminal, Code] {
                let asked = Operation::SignIn { method: Some(method), extra_arguments: false };
                let checked = check(local, provider, asked);
                assert_eq!(checked.is_ok(), offered.contains(&method), "{provider:?} {method:?}");
            }
        }
    }
}

#[test]
fn without_the_mode_no_operation_is_refused() {
    for provider in Provider::ALL {
        for operation in operations(provider) {
            assert!(check(LocalOnly::Off, provider, operation).is_ok());
        }
    }
}

#[test]
fn the_table_offers_no_chat_trust_or_install() {
    for local in ON {
        for provider in Provider::ALL {
            for operation in operations(provider) {
                let offered = match operation {
                    Operation::Chat | Operation::Trust | Operation::Install => false,
                    _ => true,
                };
                let checked = check(local, provider, operation);
                assert_eq!(checked.is_ok(), offered, "{provider:?} {operation:?}");
                if let Err(failure) = checked {
                    assert_eq!(failure.code, "local_only_refused", "{operation:?}");
                    assert!(failure.message.contains("is not available with local calls only: "));
                }
            }
        }
    }
}

#[test]
fn codex_runs_serve_text_only() {
    let base = Route { profile: Profile::PromptOnly, ..Route::default() };
    let cases = [
        (Route { profile: Profile::WorkspaceRead, ..base }, "shell tool"),
        (Route { profile: Profile::AppTools, ..base }, "app tools"),
        (Route { reports: true, ..base }, "reports"),
        (Route { turn_limit: true, ..base }, "turn limit"),
    ];
    for (route, reason) in cases {
        let failure = check(ON[0], Provider::Codex, Operation::Run(route)).unwrap_err();
        assert!(failure.message.contains(reason), "{route:?} {}", failure.message);
        assert!(check(ON[0], Provider::Claude, Operation::Run(route)).is_ok(), "{route:?}");
    }
}

#[test]
fn the_reason_names_the_rule() {
    let reason = |provider, operation| check(ON[0], provider, operation).unwrap_err().message;
    assert!(reason(Provider::Claude, Operation::Chat).contains("interactive chat"));
}

#[test]
fn only_listed_routes_are_offered() {
    let offered = [Profile::PromptOnly, Profile::WorkspaceRead, Profile::AppTools];
    for profile in offered {
        assert_eq!(route_rule(Route { profile, ..Route::default() }), None, "{profile:?}");
    }
    for permissions in ["user_cli", "full_access", "", "Prompt_Only"] {
        let route = Route {
            profile: Profile::parse(permissions),
            ..Route::default()
        };
        assert!(route_rule(route).is_some(), "{permissions}");
    }
    let base = Route {
        profile: Profile::PromptOnly,
        ..Route::default()
    };
    for route in [
        Route { images: true, ..base },
        Route { native_tools: true, ..base },
        Route { extra_arguments: true, ..base },
        Route { api_key: true, ..base },
    ] {
        assert!(route_rule(route).is_some(), "{route:?}");
    }
}

#[test]
fn each_function_is_listed_once_with_a_state() {
    let rows = rows(true);
    let mut names: Vec<&str> = rows.iter().map(|row| row["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), rows.len());
    for row in &rows {
        let state = row["state"].as_str().unwrap();
        assert!(["closed_by_switch", "closed_no_call", "not_checked"].contains(&state));
        assert!(!row["reason"].as_str().unwrap().is_empty());
    }
}

#[test]
fn without_the_mode_nothing_is_claimed_as_closed() {
    let rows = rows(false);
    assert_eq!(rows.len(), super::rows(true).len());
    assert!(rows.iter().all(|row| row["state"] == "not_checked"));
}

#[test]
fn the_host_owned_programs_are_named_as_not_checked() {
    let rows = rows(true);
    let row = rows.iter().find(|row| row["name"] == "program_ownership").unwrap();
    assert_eq!(row["state"], "not_checked");
}

#[test]
fn a_renamed_refusal_keeps_what_the_failure_knows() {
    let failure = refused("This run", "a rule").defect().account_wide();
    let renamed = without_the_mode(failure, "Live text");
    assert_eq!(renamed.code, "unsupported_setting");
    assert!(renamed.shows_a_defect() && renamed.is_account_wide());
}
