use super::*;
use serde_json::json;
use crate::providers::claude_session::guarded::{GuardedTurn, Hold};
use crate::system::process::{InputGate, Prepared, Reply};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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
    json!({"remote_control_available":false,"commands":[],
        "agents":[{"name":"Explore"},{"name":"general-purpose"}],
        "account":{"apiProvider":"firstParty","subscriptionType":"Claude Max"}})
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
        ("sources", json!([flag, {"source":"policySettings","settings":{"hooks":{}}}])),
        ("sources", json!([flag, {"source":"policySettings"}])),
        ("sources", json!([flag, {"source":"userSettings","settings":{}}])),
        ("sources", json!([flag, {"source":"policySettings","settings":{}}, flag])),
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
fn a_managed_source_that_passes_the_judge_stands_next_to_the_flags() {
    let proof = Proof::local_only(&argv());
    let managed = json!({"disableRemoteControl":true,"channelsEnabled":false,
        "showTurnDuration":false,"env":{"CLAUDE_CODE_DISABLE_CRON":"1"}});
    let mut reply = settings_reply();
    reply["sources"].as_array_mut().unwrap()
        .push(json!({"source":"policySettings","settings":managed}));
    for (name, value) in [("channelsEnabled", json!(false)), ("showTurnDuration", json!(false))] {
        reply["effective"][name] = value;
    }
    proof.settings(&reply).unwrap();
    for (name, value) in [
        ("disableAllHooks", json!(false)),
        ("showTurnDuration", json!(true)),
        ("outputStyle", json!("own")),
    ] {
        let mut changed = reply.clone();
        changed["effective"][name] = value;
        assert_eq!(refusal(proof.settings(&changed)), "local_only_refused", "{name}");
    }
    // What `effective` carries beyond the flags must come from that source.
    reply["sources"].as_array_mut().unwrap().truncate(1);
    assert_eq!(refusal(proof.settings(&reply)), "local_only_refused");
}

#[test]
fn a_plan_name_is_refused_only_where_it_names_an_organization() {
    let proof = Proof::local_only(&argv());
    for (plan, accepted) in [
        (json!("Claude Pro"), true),
        (json!("Claude Ultra"), true),
        (json!("A New Personal Plan"), true),
        (json!("Claude Team"), false),
        (json!("claude enterprise"), false),
        (json!("Claude for Business"), false),
        (json!(""), false),
        (Value::Null, false),
        (json!(5), false),
    ] {
        let mut reply = initialize_reply();
        reply["account"]["subscriptionType"] = plan.clone();
        assert_eq!(proof.initialized(&reply).is_ok(), accepted, "{plan}");
    }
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
    // The real account reports neither field, so any value of them refuses.
    for name in ["apiKeySource", "tokenSource"] {
        for value in [json!("ANTHROPIC_API_KEY"), json!("none"), Value::Null] {
            let mut key = initialize_reply();
            key["account"][name] = value.clone();
            assert_eq!(refusal(proof.initialized(&key)), "local_only_refused", "{name} {value}");
        }
    }
    for (field, value) in [
        ("commands", json!([{"name":"own"}])),
        ("commands", Value::Null),
        ("agents", Value::Null),
        ("agents", json!([{"name":"own","source":"userSettings"}])),
        ("skills", json!([{"name":"own"}])),
    ] {
        let mut reply = initialize_reply();
        reply[field] = value.clone();
        assert_eq!(refusal(proof.initialized(&reply)), "local_only_refused", "{field} {value}");
    }
    for reply in [json!({"mcpServers":[{"name":"own"}]}), json!({}), json!({"mcpServers":null})] {
        assert_eq!(refusal(proof.no_servers(&reply)), "local_only_refused", "{reply}");
    }
}

#[test]
fn a_later_report_with_more_than_asked_ends_the_run() {
    let report = json!({"tools":["Read","Grep"],"mcp_servers":[],"permissionMode":"dontAsk",
        "apiKeySource":"none","slash_commands":[],"skills":[],"agents":["Explore"],
        "plugins":[{"name":"own-builtin","path":"builtin"}]});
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
        ("tools", json!(["Read", "Read"])),
        ("slash_commands", Value::Null),
        ("skills", Value::Null),
        ("agents", Value::Null),
        ("agents", json!(["Explore", "Explore"])),
        ("plugins", Value::Null),
        ("plugins", json!([{"name":"own","path":"/home/plugin"}])),
        ("plugins", json!([{"name":"a","path":"builtin"},{"name":"a","path":"builtin"}])),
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

/// A held exchange under the mode, driven record by record.
struct Exchange {
    turn: GuardedTurn,
}

impl Exchange {
    fn new() -> Self {
        let gate: InputGate = Box::new(|| Ok(()));
        let proof = Some(Proof::local_only(&argv()));
        let exchange = Self { turn: GuardedTurn::new(Hold::Gate(gate), proof, "prompt") };
        exchange.turn.opening().expect("tracked").store(true, Ordering::Release);
        exchange
    }

    fn take(&mut self, id: &str, response: &Value) -> Result<Reply, Failure> {
        let record = json!({"type":"control_response",
            "response":{"subtype":"success","request_id":id,"response":response}});
        self.send(&record)
    }

    fn send(&mut self, record: &Value) -> Result<Reply, Failure> {
        self.turn.record(record.to_string().as_bytes(), || (), |_| Ok(Reply::Nothing))
    }

    /// Answer a request and report its own request as completely written.
    fn answer(&mut self, id: &str, response: &Value) -> Reply {
        let reply = self.take(id, response).unwrap();
        if let Reply::SendGuarded(_, _, written) = &reply {
            written.store(true, Ordering::Release);
        }
        reply
    }

    /// The release of the prompt, after all three answers.
    fn release(&mut self) -> (Prepared, Arc<AtomicBool>) {
        self.answer("initialize", &initialize_reply());
        self.answer("settings", &settings_reply());
        let Reply::Prepare(release, delivered) = self.answer("mcp", &json!({"mcpServers":[]})) else {
            panic!("no release");
        };
        (release, delivered)
    }
}

fn code_of(result: Result<Reply, Failure>) -> &'static str {
    result.err().expect("refusal").code
}

#[test]
fn an_answer_before_the_opening_request_is_written_is_refused() {
    let gate: InputGate = Box::new(|| Ok(()));
    let proof = Some(Proof::local_only(&argv()));
    let mut exchange = Exchange { turn: GuardedTurn::new(Hold::Gate(gate), proof, "prompt") };
    assert_eq!(code_of(exchange.take("initialize", &initialize_reply())), "local_only_refused");
    assert!(exchange.turn.expired());
}

#[test]
fn an_answer_before_its_request_is_written_is_refused() {
    let mut exchange = Exchange::new();
    let ask = exchange.take("initialize", &initialize_reply()).unwrap();
    assert!(matches!(ask, Reply::SendGuarded(..)));
    assert_eq!(code_of(exchange.take("settings", &settings_reply())), "local_only_refused");
    assert!(exchange.turn.expired());
}

#[test]
fn a_swapped_or_doubled_answer_is_refused() {
    let mut swapped = Exchange::new();
    assert_eq!(code_of(swapped.take("settings", &settings_reply())), "local_only_refused");
    let mut doubled = Exchange::new();
    doubled.answer("initialize", &initialize_reply());
    assert_eq!(code_of(doubled.take("initialize", &initialize_reply())), "local_only_refused");
    let mut repeated_member = Exchange::new();
    let record = br#"{"type":"control_response","type":"control_response"}"#;
    let reply = repeated_member.turn.record(record, || (), |_| Ok(Reply::Nothing));
    assert_eq!(code_of(reply), "local_only_refused");
}

#[test]
fn a_session_that_changes_before_the_prompt_is_refused() {
    let notice = json!({"type":"system","subtype":"ui_invalidate"});
    assert!(matches!(Exchange::new().send(&notice), Ok(Reply::Nothing)));
    for record in [
        json!({"type":"system","subtype":"status","permissionMode":"acceptEdits"}),
        json!({"type":"system","subtype":"task_started"}),
        json!({"type":"system","subtype":"background_tasks_changed","tasks":[{}]}),
    ] {
        assert_eq!(code_of(Exchange::new().send(&record)), "local_only_refused", "{record}");
    }
}

#[tokio::test]
async fn the_release_is_taken_back_until_the_prompt_is_written() {
    let mut exchange = Exchange::new();
    let (release, _) = exchange.release();
    let mut released = release.await.unwrap();
    (released.gate)().unwrap();
    assert_eq!(code_of(exchange.take("mcp", &json!({"mcpServers":[]}))), "local_only_refused");
    assert_eq!((released.gate)().unwrap_err().code, "local_only_refused");
}

#[tokio::test]
async fn no_turn_data_passes_before_the_report() {
    for kind in ["assistant", "user", "stream_event", "tool_progress"] {
        let mut exchange = Exchange::new();
        let (release, delivered) = exchange.release();
        drop(release.await.unwrap());
        delivered.store(true, Ordering::Release);
        assert_eq!(code_of(exchange.send(&json!({"type":kind}))), "local_only_refused", "{kind}");
    }
}

#[test]
fn a_contradiction_after_the_result_fails_a_proven_run() {
    let finished = || {
        let mut exchange = Exchange::new();
        let (release, delivered) = exchange.release();
        drop(release);
        delivered.store(true, Ordering::Release);
        let end = json!({"type":"result","is_error":true});
        assert!(matches!(exchange.send(&end), Ok(Reply::Close)));
        exchange
    };
    let notice = json!({"type":"system","subtype":"ui_invalidate"});
    assert!(matches!(finished().send(&notice), Ok(Reply::Nothing)));
    for record in [
        json!({"type":"system","subtype":"status","permissionMode":"acceptEdits"}),
        json!({"type":"system","subtype":"task_started"}),
        json!({"type":"system","subtype":"background_tasks_changed","tasks":[{}]}),
    ] {
        assert_eq!(code_of(finished().send(&record)), "local_only_refused", "{record}");
    }
    for record in [json!({"type":"system","subtype":"init"}), json!({"type":"assistant"})] {
        assert!(finished().send(&record).is_err(), "{record}");
    }
}

#[test]
fn a_personal_plan_name_does_not_replace_the_served_settings_state() {
    for state in ["pending", "applied"] {
        let mut exchange = Exchange::new();
        let ready = initialize_reply();
        assert_eq!(ready["account"]["apiProvider"], "firstParty");
        exchange.answer("initialize", &ready);
        let mut settings = settings_reply();
        settings["served_settings_state"] = json!(state);
        assert_eq!(code_of(exchange.take("settings", &settings)), "local_only_refused", "{state}");
        assert!(!exchange.turn.released());
    }
}

/// How a reply is judged: it passes, lacks a part, or says it is not closed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Class {
    Shown,
    Missing,
    Contradiction,
}
use Class::{Contradiction as C, Missing as M, Shown as S};

/// One member: its JSON pointer, a wrong type, a wrong value and the expected
/// class of absent, null, wrong type and wrong value.
type Member = (&'static str, Value, Value, [Class; 4]);

fn initialize_members() -> Vec<Member> {
    let account = json!({"apiProvider":"bedrock","subscriptionType":"Claude Max"});
    vec![
        ("/remote_control_available", json!("no"), json!(true), [M, M, C, C]),
        ("/account", json!("me"), account, [M, M, C, C]),
        ("/account/apiProvider", json!(1), json!("bedrock"), [M, M, C, C]),
        ("/account/apiKeySource", json!(1), json!("ANTHROPIC_API_KEY"), [S, C, C, C]),
        ("/account/tokenSource", json!(1), json!("none"), [S, C, C, C]),
        ("/account/subscriptionType", json!(5), json!("Claude Team"), [M, M, C, C]),
        ("/commands", json!({}), json!(["x"]), [M, M, C, C]),
        ("/skills", json!({}), json!(["x"]), [S, C, C, C]),
        ("/agents", json!({}), json!([{"source":"userSettings"}]), [M, M, C, C]),
        ("/agents/0/source", json!(1), json!("userSettings"), [S, C, C, C]),
    ]
}

fn settings_members() -> Vec<Member> {
    let other = json!({"source":"userSettings","settings":{}});
    let sources = json!([other]);
    let hooks = json!({"disableAllHooks":false});
    vec![
        ("/sources", json!("flags"), sources, [M, M, C, C]),
        ("/sources/0", json!("flags"), other.clone(), [C, C, C, C]),
        ("/sources/0/source", json!(1), json!("userSettings"), [C, C, C, C]),
        ("/sources/0/settings", json!("all"), hooks.clone(), [M, M, C, C]),
        // Without the managed record the flag settings stand alone.
        ("/sources/1", json!("policy"), other, [S, C, C, C]),
        ("/sources/1/source", json!(1), json!("userSettings"), [C, C, C, C]),
        ("/sources/1/settings", json!("all"), json!({"hooks":{}}), [M, M, C, C]),
        ("/effective", json!("all"), hooks, [M, M, C, C]),
        ("/effective/disableAllHooks", json!("yes"), json!(false), [C, C, C, C]),
        // Additions that no managed source may make, also with incomplete sources.
        ("/effective/hooks", json!({}), json!({"Stop":[]}), [S, C, C, C]),
        ("/effective/env/ANTHROPIC_BASE_URL", json!(1), json!("http://127.0.0.1"), [S, C, C, C]),
        ("/remote_control_policy_lock_reason", json!(1), json!(""), [M, M, C, C]),
        ("/served_settings_state", json!(1), json!("pending"), [M, M, C, C]),
    ]
}

/// What a compaction adds to `initialize`: every command is the CLI's own and
/// `compact` is listed once. The other rows are those of a run.
fn compact_members() -> Vec<Member> {
    let mut members = vec![
        ("/commands", json!({}), json!([{"name":"own"}]), [M, M, C, C]),
        ("/commands/0", json!("compact"), json!({"name":"compact"}), [C, C, C, C]),
        ("/commands/0/name", json!(1), json!("other"), [C, C, C, C]),
        ("/commands/0/builtin", json!("yes"), json!(false), [C, C, C, C]),
        ("/commands/1/aliases", json!("reset"), json!(["compact"]), [S, S, S, C]),
    ];
    let shared = ["/skills", "/agents", "/agents/0/source"];
    members.extend(initialize_members().into_iter().filter(|member| shared.contains(&member.0)));
    members
}

/// The rows of `initialize` that only the mode asks for.
fn mode_members() -> Vec<Member> {
    let mut members = initialize_members();
    members.retain(|member| member.0.starts_with("/account") || member.0 == "/remote_control_available");
    members
}

/// `get_settings` without the mode: the flag settings and nothing else.
fn flags_members() -> Vec<Member> {
    let other = json!([{"source":"userSettings","settings":{}}]);
    let hooks = json!({"disableAllHooks":false});
    vec![
        ("/sources", json!("flags"), other, [M, M, C, C]),
        ("/sources/0", json!("flags"), json!({}), [C, C, C, C]),
        ("/sources/0/source", json!(1), json!("userSettings"), [C, C, C, C]),
        ("/sources/0/settings", json!("all"), hooks.clone(), [M, M, C, C]),
        ("/effective", json!("all"), hooks, [M, M, C, C]),
        // No managed source may add anything here.
        ("/effective/channelsEnabled", json!("no"), json!(false), [S, C, C, C]),
    ]
}

fn servers() -> Vec<Member> {
    vec![("/mcpServers", json!("none"), json!([{}]), [M, M, C, C])]
}

const FLAGS: &str = r#"{"disableAllHooks":true,"disableClaudeAiConnectors":true,"fastMode":false}"#;

/// Set the member at `pointer`, or remove it.
fn change(reply: &mut Value, pointer: &str, value: Option<&Value>) {
    let (parent, name) = pointer.rsplit_once('/').unwrap();
    match reply.pointer_mut(parent).unwrap() {
        Value::Array(list) => {
            let at: usize = name.parse().unwrap();
            match value {
                Some(value) => list[at] = value.clone(),
                None => drop(list.remove(at)),
            }
        }
        parent => {
            let members = parent.as_object_mut().unwrap();
            match value {
                Some(value) => drop(members.insert(name.to_owned(), value.clone())),
                None => drop(members.remove(name)),
            }
        }
    }
}

fn class(result: Result<(), Failure>) -> Class {
    match result {
        Ok(()) => S,
        Err(failure) if failure.contradicts_the_proof() => C,
        Err(_) => M,
    }
}

/// Every member absent, null, of a wrong type and with a wrong value, alone and
/// beside a wrong value of every later member.
#[test]
fn every_member_of_every_reply_has_its_class() {
    let mut managed = settings_reply();
    managed["sources"].as_array_mut().unwrap().push(json!({"source":"policySettings","settings":{}}));
    let mut initialize = initialize_reply();
    initialize["skills"] = json!([]);
    type Check = fn(&Proof, &Value) -> Result<(), Failure>;
    type Reply = (fn() -> Proof, Value, Vec<Member>, Check);
    // A compaction holds one proof for one reply to `initialize`.
    let run: fn() -> Proof = || Proof::local_only(&argv());
    let in_mode: fn() -> Proof = || Proof::compact(&argv(), true);
    let without: fn() -> Proof = || Proof::compact(&argv(), false);
    let mut compaction = initialize.clone();
    compaction["commands"] = compact_reply()["commands"].clone();
    let mut without_mode = compaction.clone();
    without_mode.as_object_mut().unwrap().remove("account");
    without_mode.as_object_mut().unwrap().remove("remote_control_available");
    let flags: Value = serde_json::from_str(FLAGS).unwrap();
    let flags_alone = json!({"effective":flags.clone(),"sources":[{"source":"flagSettings","settings":flags}]});
    let nothing = || json!({"mcpServers":[]});
    let replies: [Reply; 8] = [
        (run, initialize, initialize_members(), Proof::initialized),
        (run, managed.clone(), settings_members(), Proof::settings),
        (run, nothing(), servers(), Proof::no_servers),
        (in_mode, compaction, [compact_members(), mode_members()].concat(), Proof::initialized),
        (in_mode, managed, settings_members(), Proof::settings),
        (without, without_mode, compact_members(), Proof::initialized),
        (without, flags_alone, flags_members(), Proof::settings),
        (without, nothing(), servers(), Proof::no_servers),
    ];
    let mut wrong = Vec::new();
    for (proof, base, members, check) in replies {
        assert_eq!(class(check(&proof(), &base)), S, "{base}");
        for (at, (pointer, wrong_type, wrong_value, expected)) in members.iter().enumerate() {
            let variants = [None, Some(&Value::Null), Some(wrong_type), Some(wrong_value)];
            for (variant, expected) in variants.into_iter().zip(expected) {
                let mut reply = base.clone();
                change(&mut reply, pointer, variant);
                let found = class(check(&proof(), &reply));
                if found != *expected {
                    wrong.push(format!("{pointer} {variant:?}: {found:?}, not {expected:?}"));
                }
                for (later, _, contradiction, _) in &members[at + 1..] {
                    if later.starts_with(&format!("{pointer}/")) {
                        continue;
                    }
                    // The later member first: removing a list entry moves the ones after it.
                    let mut reply = base.clone();
                    change(&mut reply, later, Some(contradiction));
                    change(&mut reply, pointer, variant);
                    if class(check(&proof(), &reply)) != C {
                        wrong.push(format!("{pointer} {variant:?} beside {later}: no contradiction"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn incomplete_sources_leave_only_what_a_managed_source_may_add_open() {
    let proof = Proof::local_only(&argv());
    let mut reply = settings_reply();
    reply.as_object_mut().unwrap().remove("sources");
    reply["effective"]["channelsEnabled"] = json!(false);
    reply["effective"]["env"]["DISABLE_UPDATES"] = json!("1");
    assert_eq!(class(proof.settings(&reply)), M);
    reply["effective"].as_object_mut().unwrap().remove("fastMode");
    assert_eq!(class(proof.settings(&reply)), C);
}

fn compact_reply() -> Value {
    let mut reply = initialize_reply();
    reply["commands"] = json!([{"name":"compact","builtin":true},
        {"name":"clear","aliases":["reset"],"builtin":true}]);
    reply
}

#[test]
fn a_compaction_takes_only_the_commands_of_the_cli() {
    for mode in [false, true] {
        let proof = || Proof::compact(&argv(), mode);
        proof().initialized(&compact_reply()).unwrap();
        let foreign = [json!({"name":"own"}), json!({"name":"own","builtin":false}),
            json!({"name":"own","builtin":"yes"}), json!({"name":"other","aliases":["compact"],"builtin":true})];
        for command in foreign {
            let mut reply = compact_reply();
            reply["commands"].as_array_mut().unwrap().push(command.clone());
            assert!(proof().initialized(&reply).is_err(), "{mode} {command}");
        }
        for commands in [json!([]), json!([{"name":"clear","builtin":true}]), json!([{"name":"compact"}]),
            Value::Null] {
            let mut reply = compact_reply();
            reply["commands"] = commands.clone();
            assert!(proof().initialized(&reply).is_err(), "{mode} {commands}");
        }
        // An ordinary run takes no command at all.
        assert!(Proof::local_only(&argv()).initialized(&compact_reply()).is_err());
    }
}

#[test]
fn the_report_after_the_command_names_only_what_was_listed() {
    let proof = Proof::compact(&argv(), false);
    let mut report = json!({"slash_commands":["compact","reset"],"skills":[],"agents":["general-purpose"],
        "plugins":[],"tools":[],"mcp_servers":[],"permissionMode":"dontAsk","apiKeySource":"none"});
    assert!(proof.report(&report).is_err(), "nothing was listed yet");
    proof.initialized(&compact_reply()).unwrap();
    proof.report(&report).unwrap();
    for name in ["slash_commands", "skills"] {
        let listed = report[name].clone();
        report[name] = json!(["own"]);
        assert!(proof.report(&report).is_err(), "{name}");
        report[name] = listed;
    }
}

/// Bundled skills carry the names of built-in commands and pass. A skill named
/// `compact`, or the command not listed exactly once, leaves it open what runs.
#[test]
fn a_skill_named_compact_is_refused_beside_the_bundled_ones() {
    let proof = Proof::compact(&argv(), false);
    let mut reply = compact_reply();
    reply["commands"].as_array_mut().unwrap().push(json!({"name":"batch","builtin":true}));
    proof.initialized(&reply).unwrap();
    let report = json!({"slash_commands":["batch","compact"],"skills":["batch"],"agents":[],
        "plugins":[],"tools":[],"mcp_servers":[],"permissionMode":"dontAsk","apiKeySource":"none"});
    proof.report(&report).unwrap();
    for (name, value) in [("skills", json!(["batch", "compact"])), ("slash_commands", json!(["batch"])),
        ("slash_commands", json!(["compact", "batch", "compact"]))] {
        let mut report = report.clone();
        report[name] = value.clone();
        assert!(proof.report(&report).is_err(), "{name} {value}");
    }
}

#[test]
fn a_compaction_without_the_mode_takes_the_flag_settings_alone() {
    let flags: Value = serde_json::from_str(FLAGS).unwrap();
    let flag = json!({"source":"flagSettings","settings":flags});
    let proof = Proof::compact(&argv(), false);
    proof.settings(&json!({"effective":flags,"sources":[flag]})).unwrap();
    for sources in [json!([]), json!([flag, {"source":"policySettings","settings":{}}]),
        json!([{"source":"userSettings","settings":flags}])] {
        let reply = json!({"effective":flags,"sources":sources.clone()});
        assert_eq!(refusal(proof.settings(&reply)), "unsupported_setting", "{sources}");
    }
    // With the mode, every switch of it is asked for.
    let in_mode = Proof::compact(&argv(), true);
    assert!(in_mode.settings(&json!({"effective":flags,"sources":[flag]})).is_err());
    in_mode.settings(&settings_reply()).unwrap();
}
