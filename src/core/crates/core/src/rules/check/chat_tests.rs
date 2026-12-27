//! `check_chat` against every recorded chat case of all three systems, built
//! as an SDK builds them from the case tables.

use super::tests::{encode, marker, number, rules, sequence};
use super::chat::check_open_session;
use super::{Selection, check_chat};
use crate::providers::Provider;
use crate::rules::run_rules::table;
use crate::system::platform::Platform;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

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
    assert_eq!(blocks.len(), 2 * bases.len(), "every provider and base");
    for (key, block) in blocks {
        let block = &recording["blocks"][block.as_str().unwrap()];
        let (provider, base) = key.split_once('/').unwrap();
        let mut case = |chosen: &[(&str, &Value)], answer: &Value| {
            let fields = fields(cases, provider, base, chosen);
            tally.case(key, &fields, platform, outcome(answer));
        };
        case(&[], &block["base"]);
        let single = block["single"].as_object().unwrap();
        assert!(single.keys().eq(settings.keys()), "{key}: every setting alone");
        for (setting, answers) in single {
            let values = values(cases, setting);
            assert_eq!(answers.as_array().unwrap().len(), values.len(), "{setting}");
            for (value, answer) in values.iter().zip(answers.as_array().unwrap()) {
                case(&[(setting.as_str(), *value)], answer);
            }
        }
        let pairs = block["pairs"].as_object().unwrap();
        assert_eq!(pairs.len(), settings.len() * (settings.len() - 1) / 2, "{key}: every two");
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

/// The chats recorded as started beside the grid; `check` allows every one.
fn accepted(platform: Platform, system: &str, cases: &Value, recording: &Value) -> usize {
    let names = recording["systems"][system]["accepted"].as_object().unwrap().keys();
    let chats = names.filter_map(|name| name.strip_prefix("open_session/"));
    chats
        .map(|name| {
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
        })
        .count()
}

#[test]
fn check_answers_every_recorded_chat_case() {
    let cases = rules("cases.json");
    let recording = rules("recording.json");
    let mut report = BTreeMap::new();
    for (system, platform) in [
        ("darwin", Platform::Darwin),
        ("linux", Platform::Linux),
        ("win32", Platform::Win32),
    ] {
        let tally = ask(system, platform, &cases, &recording);
        let beside = accepted(platform, system, &cases, &recording);
        println!(
            "{system}: {} cases, {} equal refusals, {} allowed and started, {} different, {beside} accepted beside the grid",
            tally.total,
            tally.equal_refused,
            tally.started,
            tally.different.len()
        );
        for line in tally.different.iter().take(30) {
            println!("  DIFF {}", line.chars().take(600).collect::<String>());
        }
        report.insert(system, (tally.total, tally.equal_refused, tally.started, beside, tally.different.len()));
    }
    // Cases, equal refusals, started, beside the grid, different. A case that
    // is skipped changes a count.
    let expected = (2812, 2647, 165, 106, 0);
    assert!(report.values().all(|row| *row == expected), "{report:?}");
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
