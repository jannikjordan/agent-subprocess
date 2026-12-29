//! `check_chat` against every recorded chat case of all three systems, built
//! as an SDK builds them from the case tables.

use super::tests::{assert_blocks, encode, grid, marker, number, rules, sequence};
use super::chat::check_open_session;
use super::{Selection, check_chat};
use crate::providers::Provider;
use crate::rules::run_rules::table;
use crate::system::platform::Platform;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

fn setting(name: &str, spec: &Value) -> Value {
    match name {
        "native_tools" => sequence(spec),
        "app_tools" if marker(spec).is_none() => json!({"$invalid": true}),
        _ => encode(spec),
    }
}

/// The values of one setting: its kinds, then the sizes around its limits.
fn values<'a>(cases: &'a Value, name: &str) -> Vec<&'a Value> {
    let kinds = cases["settings"]["open_session"][name].as_array().unwrap().iter();
    let limits = cases["limits"]["open_session"].get(name).and_then(Value::as_array);
    kinds.chain(limits.into_iter().flatten()).collect()
}

fn pair_values<'a>(cases: &'a Value, first: &str, second: &str) -> [Vec<&'a Value>; 2] {
    let meets = [(first, second), (second, first)].into_iter().any(|(one, other)| {
        cases["meeting"]["open_session"][one]
            .as_array()
            .is_some_and(|others| others.iter().any(|name| name == other))
    });
    [first, second].map(|name| {
        let all = cases["settings"]["open_session"][name].as_array().unwrap();
        if meets {
            all.iter().collect()
        } else {
            let refused = cases["refused"]["open_session"][name].as_array().unwrap();
            refused.iter().map(|index| &all[number(index)]).collect()
        }
    })
}

#[derive(Default)]
struct Tally {
    total: usize,
    equal_refused: usize,
    /// Allowed by `check` and recorded as reaching a CLI.
    started: usize,
    different: Vec<String>,
}

/// The `refusal` a recorded answer stands for, or None for a started CLI.
fn recorded(outcome: &Value) -> Option<Value> {
    let outcome = outcome.get("start").unwrap_or(outcome).as_array().unwrap();
    if outcome.last().unwrap().as_u64().unwrap() > 0 {
        return None;
    }
    let (raise_as, fields) = match outcome[0].as_str().unwrap() {
        "raise" if outcome[1] == "RunSettingError" => ("setting", &outcome[2..]),
        "raise" if outcome[1] == "SessionError" => ("session", &outcome[2..]),
        "session" => {
            let finished = outcome[1].as_array().unwrap().last().unwrap().as_array().unwrap();
            assert_eq!(finished[2], "failed", "no refusal: {outcome:?}");
            ("result", &finished[3..])
        }
        _ => panic!("no refusal: {outcome:?}"),
    };
    Some(json!({
        "raise_as": raise_as, "code": fields[0], "message": fields[1],
        "reason": fields[2], "tool": fields[3], "remedy": fields[4],
    }))
}

impl Tally {
    fn case(&mut self, name: &str, fields: &Map<String, Value>, platform: Platform, outcome: &Value) {
        self.total += 1;
        let members = fields
            .iter()
            .map(|(name, spec)| (name.clone(), setting(name, spec)))
            .collect();
        let mut selection = Selection::read_chat(&members).expect("only known markers");
        selection.platform = Some(platform);
        let got = check_chat(&selection).map(|refusal| refusal.to_json());
        let expected = recorded(outcome);
        if got != expected {
            self.different.push(format!("{name} {fields:?}: {got:?} != {expected:?}"));
        } else if got.is_some() {
            self.equal_refused += 1;
        } else {
            self.started += 1;
        }
    }
}

/// The settings of a base, with the provider of its block.
fn fields(cases: &Value, provider: &str, base: &str, chosen: &[(&str, &Value)]) -> Map<String, Value> {
    let mut fields = cases["bases"]["open_session"][base].as_object().unwrap().clone();
    fields.insert("provider".to_owned(), json!(provider));
    for (setting, spec) in chosen {
        fields.insert((*setting).to_owned(), (*spec).clone());
    }
    fields
}

fn ask(system: &str, platform: Platform, cases: &Value, recording: &Value) -> Tally {
    let mut tally = Tally::default();
    let outcomes = recording["outcomes"].as_array().unwrap();
    let outcome = |index: &Value| &outcomes[number(index)];
    let settings = cases["settings"]["open_session"].as_object().unwrap();
    let blocks = recording["systems"][system]["open_session"].as_object().unwrap();
    let bases = cases["bases"]["open_session"].as_object().unwrap();
    assert_blocks(blocks, bases);
    for (key, block) in blocks {
        let block = &recording["blocks"][block.as_str().unwrap()];
        let (provider, base) = key.split_once('/').unwrap();
        let mut case = |chosen: &[(&str, &Value)], answer: &Value| {
            let fields = fields(cases, provider, base, chosen);
            tally.case(key, &fields, platform, outcome(answer));
        };
        case(&[], &block["base"]);
        let (single, pairs) = grid(key, block, settings);
        for (setting, answers) in single {
            let values = values(cases, setting);
            assert_eq!(answers.as_array().unwrap().len(), values.len(), "{setting}");
            for (value, answer) in values.iter().zip(answers.as_array().unwrap()) {
                case(&[(setting.as_str(), *value)], answer);
            }
        }
        for (pair, rows) in pairs {
            let (first, second) = pair.split_once('+').unwrap();
            let [left, right] = pair_values(cases, first, second);
            let rows = rows.as_array().unwrap();
            assert_eq!(rows.len(), left.len(), "{pair}");
            for (one, row) in left.iter().zip(rows) {
                assert_eq!(row.as_array().unwrap().len(), right.len(), "{pair}");
                for (other, answer) in right.iter().zip(row.as_array().unwrap()) {
                    case(&[(first, *one), (second, *other)], answer);
                }
            }
        }
    }
    tally
}

/// The chats a recording has to hold beside the grid: those the case tables
/// name, and every single setting recorded as reaching a CLI (a value no
/// provider process can take is none of them).
fn started_beside(system: &str, cases: &Value, recording: &Value) -> BTreeSet<String> {
    let outcomes = recording["outcomes"].as_array().unwrap();
    let named = cases["accepted"].as_object().unwrap().keys();
    let mut names: BTreeSet<String> = named
        .filter_map(|name| name.strip_prefix("open_session/"))
        .map(str::to_owned)
        .collect();
    for (key, block) in recording["systems"][system]["open_session"].as_object().unwrap() {
        let block = &recording["blocks"][block.as_str().unwrap()];
        for (setting, answers) in block["single"].as_object().unwrap() {
            let values = values(cases, setting);
            for (index, (value, answer)) in
                values.iter().zip(answers.as_array().unwrap()).enumerate()
            {
                let text = value.to_string();
                let outcome = &outcomes[number(answer)];
                let outcome = outcome.get("start").unwrap_or(outcome).as_array().unwrap();
                let reaches = outcome[0] != "raise" && outcome.last().unwrap().as_u64() > Some(0);
                if reaches && !text.contains("$long") && !text.contains("$bytes") {
                    names.insert(format!("{key}/{setting}={index}"));
                }
            }
        }
    }
    names
}

/// The chats recorded as started beside the grid; `check` allows every one.
fn accepted(platform: Platform, system: &str, cases: &Value, recording: &Value) {
    let names = recording["systems"][system]["accepted"].as_object().unwrap().keys();
    let chats: BTreeSet<String> = names
        .filter_map(|name| name.strip_prefix("open_session/"))
        .map(str::to_owned)
        .collect();
    assert_eq!(chats, started_beside(system, cases, recording), "{system}");
    for name in &chats {
        let accepted = &recording["systems"][system]["accepted"][format!("open_session/{name}")];
        let block = &recording["blocks"][accepted.as_str().unwrap()];
        let argv = &recording["outcomes"][number(&block["argv"])];
        // Either the session was launched, or the sign-in probe of a CLI
        // answered before the launch (app configs with many servers).
        let launched = argv.as_array().is_some_and(|argv| !argv.is_empty());
        let told = recording["outcomes"][number(&block["told"])].to_string();
        assert!(launched || told.contains("auth_check_failed"), "{system} {name}");
            let mut parts = name.split('/');
            let (provider, base) = (parts.next().unwrap(), parts.next().unwrap());
            let single = parts.next().map(|single| single.split_once('=').unwrap());
            let mut fields = fields(cases, provider, base, &[]);
            match single {
                Some((setting, index)) => {
                    let value = values(cases, setting)[index.parse::<usize>().unwrap()];
                    fields.insert(setting.to_owned(), value.clone());
                }
                None => {
                    let chosen = &cases["accepted"][format!("open_session/{name}")];
                    fields.extend(chosen.as_object().unwrap().clone());
                }
            }
            let members = fields
                .iter()
                .map(|(name, spec)| (name.clone(), setting(name, spec)))
                .collect();
            let mut selection = Selection::read_chat(&members).expect("only known markers");
            selection.platform = Some(platform);
            let refusal = check_chat(&selection).map(|refusal| refusal.to_json());
            assert_eq!(refusal, None, "{system} {name}");
    }
}

#[test]
fn check_answers_every_recorded_chat_case() {
    let cases = rules("cases.json");
    let recording = rules("recording.json");
    let mut different = Vec::new();
    for (system, platform) in [
        ("darwin", Platform::Darwin),
        ("linux", Platform::Linux),
        ("win32", Platform::Win32),
    ] {
        let tally = ask(system, platform, &cases, &recording);
        accepted(platform, system, &cases, &recording);
        println!(
            "{system}: {} cases, {} equal refusals, {} allowed and started, {} different",
            tally.total,
            tally.equal_refused,
            tally.started,
            tally.different.len()
        );
        for line in tally.different.iter().take(30) {
            println!("  DIFF {}", line.chars().take(600).collect::<String>());
        }
        different.push(tally.different.len());
    }
    assert_eq!(different, [0; 3]);
}

/// Windows compares the names of variables without their case.
#[test]
fn a_chat_check_refuses_what_only_the_launch_of_a_system_would() {
    let cwd = std::env::temp_dir().display().to_string();
    let refusal = |platform, settings: Value| {
        let mut members = json!({"provider": "claude", "cwd": cwd, "workspace_trusted": true});
        members.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
        let mut chat = Selection::read_chat(members.as_object().unwrap()).unwrap();
        chat.platform = Some(platform);
        check_chat(&chat).map(|refusal| refusal.failure.message)
    };
    let twice = json!({"env_passthrough": ["Path_A", "PATH_A"]});
    assert_eq!(refusal(Platform::Linux, twice.clone()), None);
    assert_eq!(
        refusal(Platform::Win32, twice).as_deref(),
        Some("env_passthrough cannot include duplicate names.")
    );
    let reserved = json!({"env_passthrough": ["do_not_track"]});
    assert_eq!(refusal(Platform::Darwin, reserved.clone()), None);
    assert_eq!(
        refusal(Platform::Win32, reserved).as_deref(),
        Some("env_passthrough cannot include a reserved name.")
    );
    for settings in [
        json!({"model": "bad model"}),
        json!({"model": {"$long": 70000}}),
        json!({"effort": {"$long": 70000}}),
    ] {
        assert_eq!(
            refusal(Platform::Linux, settings.clone()).as_deref(),
            Some("Model or effort is not a valid identifier."),
            "{settings}"
        );
    }
}

/// A raw frame leaves settings out; each has the default an SDK would send.
#[test]
fn an_open_session_frame_is_judged_with_the_defaults_of_what_it_leaves_out() {
    let cwd = std::env::temp_dir().display().to_string();
    let refusal = |members: Value| {
        let frame = members.as_object().unwrap().clone();
        check_open_session(Provider::Claude, &frame).map(|refusal| refusal.failure.message)
    };
    let chat = json!({"cwd": cwd, "permissions": "user_cli", "workspace_trusted": true});
    assert_eq!(refusal(chat), None);
    let untrusted = json!({"cwd": cwd, "permissions": "user_cli"});
    assert_eq!(refusal(untrusted).as_deref(), Some(table::CHAT_CONSENT));
}

#[test]
fn a_context_window_is_judged_before_any_start_with_the_same_text_everywhere() {
    let cwd = std::env::temp_dir().display().to_string();
    let refusal = |provider, window: Value| {
        let frame = json!({"cwd": cwd, "permissions": "user_cli", "workspace_trusted": true,
            "context_window": window});
        check_open_session(provider, frame.as_object().unwrap())
            .map(|refusal| (refusal.failure.code.to_string(), refusal.failure.message))
    };
    let refused = |code: &str, text: &str| Some((code.to_owned(), text.to_owned()));
    for provider in [Provider::Claude, Provider::Codex] {
        for window in [json!(0), json!(-1), json!(1.5), json!("200000"), json!(true)] {
            let expected = refused("invalid_request", table::CHAT_CONTEXT_WINDOW);
            assert_eq!(refusal(provider, window.clone()), expected, "{window}");
        }
    }
    assert_eq!(
        refusal(Provider::Claude, json!(99_999)),
        refused("unsupported_setting", table::CHAT_CONTEXT_WINDOW_SMALL)
    );
    for (provider, window) in [(Provider::Claude, 100_000), (Provider::Codex, 1)] {
        assert!(refusal(provider, json!(window)).is_none());
    }
}
