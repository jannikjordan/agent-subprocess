//! `check` against every recorded run case of all three systems. The
//! selections are built as an SDK builds them from the case tables; what
//! `check` leaves to the run is counted by kind.
//!
//! One host asks all three: the platform of a selection picks the system's
//! rules. Path rules follow the host, so those of another system (drive,
//! root-only, UNC) are proven only where the native rows below run.

use super::{Selection, check};
use crate::rules::run_rules::table;
use crate::system::platform::Platform;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Text beyond this goes into a selection as its length only.
const LONG: usize = 64 * 1024;

pub(super) fn workspace() -> &'static str {
    if cfg!(windows) { "C:\\workspace" } else { "/workspace" }
}

pub(super) fn rules(name: &str) -> Value {
    let path = format!("{}/../../../../tests/conformance/rules/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

pub(super) fn marker(spec: &Value) -> Option<(&str, &Value)> {
    let object = spec.as_object()?;
    ["$text", "$tuple", "$pairs", "$long", "$wide", "$odd", "$invalid", "$path", "$image",
     "$lazy_images", "$raw_images", "$image_path", "$image_file", "$prompt_file", "$report_spec",
     "$report_fields", "$raw_servers", "$tool_servers", "$names", "$tags", "$many_servers",
     "$reports", "$app", "$servers"]
        .into_iter()
        .find_map(|name| object.get(name).map(|content| (name, content)))
}

pub(super) fn number(content: &Value) -> usize {
    usize::try_from(content.as_u64().unwrap()).unwrap()
}

/// The text a case value stands for, where it is a string.
pub(super) fn text(spec: &Value) -> Option<String> {
    if spec == "$cwd" {
        return Some(workspace().to_owned());
    }
    if let Some(text) = spec.as_str() {
        return Some(text.to_owned());
    }
    match marker(spec)? {
        ("$long", content) => Some("x".repeat(number(content))),
        ("$wide", content) => Some("\u{e9}".repeat(number(content))),
        ("$odd", content) => Some("\u{e9}".repeat(number(content)) + "x"),
        _ => None,
    }
}

fn plain_text(text: String) -> Value {
    if text.len() > LONG && text.contains('\0') {
        json!({"$long": text.len(), "nul": true})
    } else if text.len() > LONG {
        json!({"$long": text.len()})
    } else {
        json!(text)
    }
}

fn invalid() -> Value {
    json!({"$invalid": true})
}

fn tuple(items: impl IntoIterator<Item = Value>) -> Value {
    json!({"$tuple": items.into_iter().collect::<Vec<_>>()})
}

/// A sequence that a config or request turns into a tuple.
pub(super) fn sequence(spec: &Value) -> Value {
    match spec {
        Value::Array(items) => tuple(items.iter().map(encode)),
        other => encode(other),
    }
}

/// One case value as an SDK writes it into a selection.
pub(super) fn encode(spec: &Value) -> Value {
    if let Some(text) = text(spec) {
        return plain_text(text);
    }
    if let Value::Array(items) = spec {
        return Value::Array(items.iter().map(encode).collect());
    }
    let Some((kind, content)) = marker(spec) else {
        return spec.clone();
    };
    match kind {
        "$text" => json!({"$text": content}),
        "$tuple" => tuple(content.as_array().unwrap().iter().map(encode)),
        "$pairs" => {
            let pairs = content.as_array().unwrap().iter();
            json!({"$pairs": pairs.map(|pair| json!([encode(&pair[0]), encode(&pair[1])])).collect::<Vec<_>>()})
        }
        "$invalid" if content == "surrogate" => json!({"$invalid": "text"}),
        "$invalid" => invalid(),
        "$path" => json!({"$path": text(content).unwrap()}),
        "$names" => tuple((0..number(content)).map(|n| json!(format!("name_{n}")))),
        "$app" => app(content),
        "$servers" => servers(
            content.as_object().unwrap().iter().map(|(name, fields)| (name.clone(), app(fields))),
            &json!([]),
        ),
        "$many_servers" => servers(
            (0..number(content)).map(|n| (format!("app{n}"), ping())),
            &json!([]),
        ),
        "$tool_servers" => servers([("one".to_owned(), ping())].into_iter(), content),
        "$raw_servers" => json!({"$servers": {"servers": encode(content), "native_tools": tuple([])}}),
        other => panic!("{other} is no plain value"),
    }
}

fn ping() -> Value {
    app(&json!({"allowed_tools": {"$tuple": ["ping"]}}))
}

pub(super) fn app(fields: &Value) -> Value {
    let fields = fields.as_object().unwrap();
    let command = fields
        .get("command")
        .map_or_else(|| json!(format!("{}{}synthetic-server", workspace(), std::path::MAIN_SEPARATOR)), Clone::clone);
    let mut config = Map::new();
    config.insert("args".to_owned(), tuple([]));
    config.insert("native_tools".to_owned(), tuple([]));
    for (name, value) in fields {
        if name != "command" && name != "$fill" {
            config.insert(name.clone(), sequence(value));
        }
    }
    if let Some(total) = fields.get("$fill") {
        // One argument fills up to the given launch size.
        let allowed = fields["allowed_tools"]["$tuple"].as_array().unwrap();
        let used: usize = text(&command).unwrap().len()
            + allowed.iter().map(|name| name.as_str().unwrap().len()).sum::<usize>();
        config.insert("args".to_owned(), tuple([plain_text("x".repeat(number(total) - used))]));
    }
    config.insert("command".to_owned(), encode(&command));
    json!({"$app": config})
}

fn servers(entries: impl Iterator<Item = (String, Value)>, native: &Value) -> Value {
    let pairs: Vec<Value> = entries.map(|(name, config)| json!([name, config])).collect();
    json!({"$servers": {"servers": {"$pairs": pairs}, "native_tools": sequence(native)}})
}

/// Whether an image prompt's text passes admission.
fn image_text(content: &Value) -> bool {
    text(content).is_some_and(|text| !text.trim().is_empty() && !text.contains('\0') && text.len() <= 1024 * 1024)
}

fn prompt(spec: &Value) -> Value {
    if text(spec).is_some() {
        return json!({"$present": true});
    }
    match marker(spec) {
        Some(("$image", content)) if image_text(content) => json!({"$present": true, "images": true}),
        Some(("$image", _)) => json!({"$invalid": true, "images": true}),
        Some(("$lazy_images" | "$raw_images" | "$image_file", _)) => {
            json!({"$present": true, "images": true})
        }
        Some(("$prompt_file", _)) => json!({"$present": true}),
        _ => invalid(),
    }
}

/// The tags an SDK accepts; it checks them itself and never sends them.
fn tags_fit(spec: &Value) -> bool {
    let entries: Vec<(Option<String>, Option<String>)> = match marker(spec) {
        Some(("$tags", sizes)) => sizes
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(n, size)| (Some(format!("k{n}")), Some("x".repeat(number(size)))))
            .collect(),
        Some(("$pairs", pairs)) => {
            pairs.as_array().unwrap().iter().map(|pair| (text(&pair[0]), text(&pair[1]))).collect()
        }
        _ => return false,
    };
    let mut total = 0;
    entries.len() <= 16
        && entries.into_iter().all(|(key, value)| {
            let (Some(key), Some(value)) = (key, value) else {
                return false;
            };
            total += key.len() + value.len();
            (1..=64).contains(&key.len()) && value.len() <= 256 && total <= 2048
        })
}

fn setting(name: &str, spec: &Value) -> Option<Value> {
    Some(match name {
        "prompt" => prompt(spec),
        "tags" if tags_fit(spec) => return None,
        "tags" => invalid(),
        "native_tools" => sequence(spec),
        "app_tools" if marker(spec).is_none() => invalid(),
        "output_schema" => match marker(spec) {
            Some(("$pairs", _)) => json!({"$present": true}),
            _ => invalid(),
        },
        "reports" => match marker(spec) {
            Some(("$reports", _)) => json!({"$present": true}),
            _ => invalid(),
        },
        _ => encode(spec),
    })
}

/// Why `check` allows a case the recording shows as refused or started.
fn later(outcome: &[Value]) -> String {
    let starts = outcome.last().unwrap().as_u64().unwrap();
    if starts > 0 {
        return "starts a CLI".to_owned();
    }
    assert_eq!(outcome[0], "result", "a setting error that check misses: {outcome:?}");
    let message = outcome[3].as_str().unwrap();
    let kind = LEFT.iter().find(|(kind, _)| message.starts_with(kind));
    kind.map_or_else(|| message.to_owned(), |(kind, _)| (*kind).to_owned())
}

/// What `check` leaves to the run, by kind: cases on macOS, Linux, Windows.
/// A rule that `check` loses moves a case into a kind and changes its count.
const LEFT: &[(&str, [usize; 3])] = &[
    ("built by the SDK", [136, 120, 120]),
    ("starts a CLI", [457, 419, 419]),
    ("A session ID must be a lowercase UUID.", [4, 4, 4]),
    ("An image is malformed or outside the supported media limits.", [9, 12, 12]),
    ("Choose an existing working directory.", [32, 32, 32]),
    ("Claude user configuration discovery is ambiguous.", [7, 7, 7]),
    ("Codex family selectors require a configured ephemeral run.", [20, 20, 20]),
    ("Codex user configuration discovery is ambiguous.", [7, 7, 7]),
    ("Image input has no live-qualified route for this request.", [6, 6, 0]),
    ("Model or effort is not a valid identifier.", [55, 55, 55]),
    ("Resuming a session needs a persistent session.", [30, 22, 22]),
    ("Supply a nonempty prompt within the 1 MiB limit without NUL characters.", [2, 2, 2]),
    ("The SDK sent an invalid protocol frame.", [7, 7, 7]),
    ("The output schema is outside the supported subset.", [24, 24, 24]),
    ("The prompt exceeds the 1 MiB limit.", [4, 4, 4]),
    ("The request frame is invalid.", [14, 14, 14]),
    ("The task report specification is invalid.", [11, 4, 4]),
    ("The terminal outcome does not match the command barrier.", [6, 6, 6]),
    ("Unknown permission profile.", [38, 38, 38]),
    ("Workspace-only reads are supported on macOS.", [0, 38, 38]),
];

/// The accepted runs recorded beside the grid, on macOS, Linux, Windows.
const ACCEPTED: [usize; 3] = [214, 212, 212];

struct Tally {
    system: String,
    platform: Platform,
    total: usize,
    equal_refused: usize,
    kinds: BTreeMap<String, usize>,
    different: Vec<String>,
}

impl Tally {
    fn case(&mut self, name: &str, base: &Value, chosen: &[(&str, &Value)], outcome: &Value) {
        self.total += 1;
        let outcome = outcome.get("start").unwrap_or(outcome).as_array().unwrap();
        if outcome[0] == "raise" && outcome[1] != "RunSettingError" {
            *self.kinds.entry("built by the SDK".to_owned()).or_default() += 1;
            return;
        }
        let mut fields = base.as_object().unwrap().clone();
        fields.insert("provider".to_owned(), json!(name.split_once('/').unwrap().0));
        for (setting, spec) in chosen {
            fields.insert((*setting).to_owned(), (*spec).clone());
        }
        let members = fields
            .iter()
            .filter_map(|(name, spec)| Some((name.clone(), setting(name, spec)?)))
            .collect();
        let mut selection = Selection::read(&members).expect("only known markers");
        selection.platform = Some(self.platform);
        match check(&selection) {
            Some(refusal) => {
                let got = refusal.to_json();
                let start = if outcome[0] == "raise" { ("setting", 2) } else { ("result", 2) };
                let expected = json!({
                    "raise_as": start.0, "code": outcome[start.1], "message": outcome[start.1 + 1],
                    "reason": outcome[start.1 + 2], "tool": outcome[start.1 + 3],
                    "remedy": outcome[start.1 + 4],
                });
                if got == expected {
                    self.equal_refused += 1;
                } else {
                    self.different.push(format!("{name} {chosen:?}: {got} != {expected}"));
                }
            }
            None if outcome[0] == "raise" => {
                self.different.push(format!("{name} {chosen:?}: allowed, recorded {outcome:?}"));
            }
            None => *self.kinds.entry(later(outcome)).or_default() += 1,
        }
    }
}

/// The values of one setting: its kinds, then the sizes around its limits.
fn values<'a>(cases: &'a Value, name: &str) -> Vec<&'a Value> {
    let kinds = cases["settings"]["run"][name].as_array().unwrap().iter();
    let limits = cases["limits"]["run"].get(name).and_then(Value::as_array);
    kinds.chain(limits.into_iter().flatten()).collect()
}

fn pair_values<'a>(cases: &'a Value, first: &str, second: &str) -> [Vec<&'a Value>; 2] {
    let meets = [(first, second), (second, first)].into_iter().any(|(one, other)| {
        cases["meeting"]["run"][one]
            .as_array()
            .is_some_and(|others| others.iter().any(|name| name == other))
    });
    [first, second].map(|name| {
        let all = cases["settings"]["run"][name].as_array().unwrap();
        if meets {
            all.iter().collect()
        } else {
            let refused = cases["refused"]["run"][name].as_array().unwrap();
            refused.iter().map(|index| &all[number(index)]).collect()
        }
    })
}

fn ask(system: &str, platform: Platform, cases: &Value, recording: &Value) -> Tally {
    let mut tally = Tally {
        system: system.to_owned(),
        platform,
        total: 0,
        equal_refused: 0,
        kinds: BTreeMap::new(),
        different: Vec::new(),
    };
    let outcomes = recording["outcomes"].as_array().unwrap();
    let outcome = |index: &Value| &outcomes[number(index)];
    let settings = cases["settings"]["run"].as_object().unwrap();
    let blocks = recording["systems"][system]["run"].as_object().unwrap();
    let bases = cases["bases"]["run"].as_object().unwrap();
    assert_blocks(blocks, bases);
    for (key, block) in blocks {
        let block = &recording["blocks"][block.as_str().unwrap()];
        let (_, base) = key.split_once('/').unwrap();
        let base = &cases["bases"]["run"][base];
        let name = key;
        tally.case(name, base, &[], outcome(&block["base"]));
        let (single, pairs) = grid(key, block, settings);
        for (setting, answers) in single {
            let values = values(cases, setting);
            assert_eq!(answers.as_array().unwrap().len(), values.len(), "{setting}");
            for (value, answer) in values.iter().zip(answers.as_array().unwrap()) {
                tally.case(name, base, &[(setting.as_str(), *value)], outcome(answer));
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
                    tally.case(name, base, &[(first, *one), (second, *other)], outcome(answer));
                }
            }
        }
    }
    tally
}

/// Every provider with every base has its block.
pub(super) fn assert_blocks(blocks: &Map<String, Value>, bases: &Map<String, Value>) {
    let asked: BTreeSet<String> = ["claude", "codex"]
        .iter()
        .flat_map(|provider| bases.keys().map(move |base| format!("{provider}/{base}")))
        .collect();
    assert_eq!(blocks.keys().cloned().collect::<BTreeSet<_>>(), asked, "every provider and base");
}

/// The answers of a block: every setting alone and every two of them, once.
pub(super) fn grid<'a>(
    key: &str,
    block: &'a Value,
    settings: &Map<String, Value>,
) -> (&'a Map<String, Value>, &'a Map<String, Value>) {
    let single = block["single"].as_object().unwrap();
    assert!(single.keys().eq(settings.keys()), "{key}: every setting alone");
    let pairs = block["pairs"].as_object().unwrap();
    let met: BTreeSet<[&str; 2]> = pairs
        .keys()
        .map(|pair| {
            let (first, second) = pair.split_once('+').unwrap();
            assert!(first != second && settings.contains_key(first) && settings.contains_key(second));
            let mut two = [first, second];
            two.sort_unstable();
            two
        })
        .collect();
    assert_eq!(met.len(), settings.len() * (settings.len() - 1) / 2, "{key}: every two settings");
    assert_eq!(pairs.len(), met.len(), "{key}: each once");
    (single, pairs)
}

/// The runs recorded as started beside the grid; `check` allows every one.
fn accepted(platform: Platform, system: &str, cases: &Value, recording: &Value) -> usize {
    let names = recording["systems"][system]["accepted"].as_object().unwrap().keys();
    let runs = names.filter_map(|name| name.strip_prefix("run/"));
    runs.map(|name| {
        let mut parts = name.split('/');
        let (provider, base) = (parts.next().unwrap(), parts.next().unwrap());
        let mut fields = cases["bases"]["run"][base].as_object().unwrap().clone();
        fields.insert("provider".to_owned(), json!(provider));
        match parts.next().map(|single| single.split_once('=').unwrap()) {
            Some((setting, index)) => {
                let value = values(cases, setting)[index.parse::<usize>().unwrap()];
                fields.insert(setting.to_owned(), value.clone());
            }
            None => {
                let chosen = &cases["accepted"][format!("run/{name}")];
                fields.extend(chosen.as_object().unwrap().clone());
            }
        }
        let members = fields
            .iter()
            .filter_map(|(name, spec)| Some((name.clone(), setting(name, spec)?)))
            .collect();
        let mut selection = Selection::read(&members).expect("only known markers");
        selection.platform = Some(platform);
        assert_eq!(check(&selection).map(|refusal| refusal.to_json()), None, "{system} {name}");
    })
    .count()
}

#[test]
fn check_answers_every_recorded_run_case() {
    let cases = rules("cases.json");
    let recording = rules("recording.json");
    let mut report = Vec::new();
    for (index, (system, platform)) in [
        ("darwin", Platform::Darwin),
        ("linux", Platform::Linux),
        ("win32", Platform::Win32),
    ]
    .into_iter()
    .enumerate()
    {
        let tally = ask(system, platform, &cases, &recording);
        let left: usize = tally.kinds.values().sum();
        println!(
            "{}: {} cases, {} equal refusals, {} left to the run, {} different",
            tally.system,
            tally.total,
            tally.equal_refused,
            left,
            tally.different.len()
        );
        for (kind, count) in &tally.kinds {
            println!("  {count} {kind}");
        }
        for line in tally.different.iter().take(40) {
            println!("  DIFF {line}");
        }
        assert_eq!(tally.total, 29_840);
        assert_eq!(tally.total, tally.equal_refused + left + tally.different.len());
        let expected: BTreeMap<String, usize> = LEFT
            .iter()
            .filter(|(_, counts)| counts[index] > 0)
            .map(|(kind, counts)| ((*kind).to_owned(), counts[index]))
            .collect();
        report.push((tally.different.len(), expected == tally.kinds));
        let beside = accepted(platform, system, &cases, &recording);
        println!("  {beside} accepted runs beside the grid");
        assert_eq!(beside, ACCEPTED[index], "{system}");
    }
    assert_eq!(report, [(0, true); 3], "different cases, counts of the kinds");
}

/// The literals an SDK encoder has to write for a str subclass.
#[test]
fn a_str_subclass_is_judged_per_setting_as_python_judged_it() {
    let mut table = rules("str_subclass.json");
    // The app tool command of the table is absolute on the system that runs it.
    if cfg!(windows) {
        let spelled = table.to_string().replace("/synthetic/server", "C:\\\\synthetic\\\\server");
        table = serde_json::from_str(&spelled).unwrap();
    }
    let answer = |selection: &Value| {
        let read = Selection::read(selection.as_object().unwrap()).expect("only known markers");
        check(&read).map(|refusal| refusal.to_json())
    };
    for row in table["rows"].as_array().unwrap() {
        let subclass = answer(&row["selection"]);
        let Some(raises) = row["raises"].as_str() else {
            let mut plain = row["selection"].clone();
            let setting = row["setting"].as_str().unwrap();
            plain[setting] = plain[setting]["$text"].take();
            assert_eq!(subclass, answer(&plain), "{row}");
            continue;
        };
        let refusal = subclass.unwrap_or_else(|| panic!("allowed: {row}"));
        assert_eq!(refusal["raise_as"], "setting", "{row}");
        assert!(refusal["message"].as_str().unwrap().starts_with(raises), "{row}");
    }
}

/// What this system takes as an absolute app tool command.
#[test]
fn an_app_tool_command_is_absolute_by_the_rules_of_the_system() {
    #[cfg(not(windows))]
    let rows = [("/opt/server", true), ("server", false), ("C:\\tools\\server.exe", false)];
    #[cfg(windows)]
    let rows = [
        ("C:\\tools\\server.exe", true),
        ("\\\\host\\share\\server.exe", true),
        ("\\tools\\server.exe", false),
        ("/tools/server.exe", false),
        ("C:server.exe", false),
        ("server.exe", false),
    ];
    for (command, absolute) in rows {
        let config = app(&json!({"command": command, "allowed_tools": {"$tuple": ["ping"]}}));
        let members = json!({"provider": "claude", "cwd": "work", "permissions": "app_tools", "app_tools": config});
        let read = Selection::read(members.as_object().unwrap()).unwrap();
        assert_eq!(check(&read).is_none(), absolute, "{command}");
    }
}

/// The refusal message of a run with these further settings.
fn refused_for(settings: Value) -> Option<String> {
    let mut members = json!({"provider": "claude", "cwd": "work", "prompt": {"$present": true}});
    members.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
    let read = Selection::read(members.as_object().unwrap()).expect("only known markers");
    check(&read).map(|refusal| refusal.to_json()["message"].as_str().unwrap().to_owned())
}

#[test]
fn a_path_sent_without_its_text_keeps_its_nul() {
    let generation = |artifact_dir: Value| {
        refused_for(json!({"provider": "codex", "native_tools": {"$tuple": ["image_generation"]}, "artifact_dir": artifact_dir}))
    };
    let destination = Some("Provide a nonempty artifact_dir only when native_tools includes image_generation.".to_owned());
    assert_eq!(generation(json!({"$long": 70000, "nul": true})), destination);
    assert_ne!(generation(json!({"$long": 70000})), destination);
    // Text UTF-8 cannot carry comes without a length, however long it is.
    assert_eq!(generation(json!({"$invalid": "text", "nul": true})), destination);
    assert_ne!(generation(json!({"$invalid": "text"})), destination);
    let other = json!({"cwd": {"$invalid": true, "nul": true}});
    assert!(Selection::read(other.as_object().unwrap()).is_none(), "nul marks text only");
    let marked = json!({"cwd": {"$path": "w", "nul": true}});
    assert!(Selection::read(marked.as_object().unwrap()).is_none(), "nul marks text only");
}

/// A string UTF-8 cannot carry is a string until the frame is written.
#[test]
fn an_unencodable_text_is_still_text() {
    let surrogate = json!({"$invalid": "text"});
    let unencodable = Some(table::CHECK_UNENCODABLE.to_owned());
    assert_eq!(refused_for(json!({"permissions": surrogate})), unencodable);
    let resumed = json!({"session": "persistent", "resume_session_id": surrogate});
    assert_eq!(refused_for(resumed), unencodable);
}

#[test]
fn more_app_tool_texts_than_the_profile_takes_are_refused_unread() {
    let long = json!({"$long": 70000});
    for (member, most) in [("args", 64), ("allowed_tools", 32), ("native_tools", 3)] {
        let mut config = json!({"command": "/synthetic/server", "args": {"$tuple": []},
            "allowed_tools": {"$tuple": ["ping"]}, "native_tools": {"$tuple": []}});
        config[member] = json!({"$tuple": vec![long.clone(); most + 1]});
        let refusal = refused_for(json!({"permissions": "app_tools", "app_tools": {"$app": config}}));
        assert!(refusal.is_some(), "{member}");
    }
}
