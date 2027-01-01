//! A `.env` in the account folder refuses every Codex start of the mode.

use super::*;
use crate::run_test_hooks::BEFORE_SPAWN;
use crate::system::process::Spec;

const NAMED: &str = "`.env` in the Codex account folder";

fn marked() -> Fake {
    let fake = host();
    fs::write(account_folder(&fake).join(".env"), "PATH=/planted\n").unwrap();
    fake
}

fn assert_named(name: &str, fake: &Fake, result: &Value) {
    assert_eq!(result["error"]["code"], "local_only_refused", "{name}: {result}");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains(NAMED), "{name}: {message}");
    assert!(!message.contains(account_folder(fake).to_str().unwrap()), "{name}: {message}");
    assert!(!message.contains("planted"), "{name}: {message}");
}

#[tokio::test]
async fn every_kind_of_start_is_refused_before_a_codex_process() {
    let runs = [
        ("run", json!({})),
        ("kept chat", json!({"session":"persistent"})),
        ("guarded run", json!({"max_used_percent":{"weekly":80}})),
    ];
    for (name, extra) in runs {
        let fake = marked();
        let result = run(&fake, &Server::new(), extra).await;
        assert_named(name, &fake, &result);
        assert!(fake.observations().is_empty(), "{name}: {:?}", fake.observations());
    }
    let calls = [
        ("status", json!({"action":"status"})),
        ("sign-in", json!({"action":"sign_in", "method":"device"})),
        ("sign-out", json!({"action":"sign_out"})),
    ];
    for (name, extra) in calls {
        let fake = marked();
        let frame = auth_frame(&fake, extra);
        let result = dispatch(&fake, frame, true).await;
        assert_named(name, &fake, &result);
        assert!(fake.observations().is_empty(), "{name}: {:?}", fake.observations());
    }
}

/// Nothing is kept from an earlier look, and a refused resume keeps its entry.
#[tokio::test]
async fn a_file_that_appears_refuses_the_next_start_and_keeps_the_chat() {
    let fake = host();
    let first = run(&fake, &Server::new().kept(), json!({"session":"persistent"})).await;
    assert_eq!(first["status"], "succeeded", "{first}");
    let extra = json!({"session":"persistent", "resume_session_id":THREAD});
    let file = account_folder(&fake).join(".env");
    fs::write(&file, "").unwrap();
    let before = fake.observations().len();
    let refused = run(&fake, &Server::resumed(), extra.clone()).await;
    assert_eq!(refused["error"]["code"], "local_only_refused", "{refused}");
    assert_eq!(fake.observations().len(), before);
    assert_eq!(entries(&fake).len(), 1);
    fs::remove_file(&file).unwrap();
    let resumed = run(&fake, &Server::resumed(), extra).await;
    assert_eq!(resumed["status"], "succeeded", "{resumed}");
}

/// The operations that start Codex, each with a Codex that would answer.
#[derive(Clone, Copy, Debug)]
enum Operation {
    Run,
    GuardedRun,
    Listing,
    SignInFacts,
    Status,
    SignOut,
    SignIn,
}

impl Operation {
    async fn perform(self, fake: &Fake) -> Value {
        match self {
            Self::Run => run(fake, &Server::new(), json!({})).await,
            Self::GuardedRun => {
                guarded_account(fake);
                let extra = json!({"provider":"codex", "max_used_percent":{"weekly":80}});
                dispatch(fake, run_frame(fake, &extra), true).await
            }
            Self::Listing => {
                listed_account(fake);
                let asked = json!({"include_usage":true, "include_models":true});
                codex_entry(&dispatch(fake, listing(fake, asked), true).await)
            }
            Self::SignInFacts => {
                // The listing asks the App Server as an account call does.
                let script = vec![
                    json!({"expect":{"id":3, "method":"account/read"}}),
                    respond(3, signed(json!({"type":"chatgpt", "planType":"plus"}))),
                ];
                let asked = json!({"operation":"auth", "include_usage":false, "operation_facts_v1":true});
                codex_entry(&account_call(fake, script, listing(fake, asked)).await)
            }
            Self::Status => {
                let script = vec![
                    json!({"expect":{"id":3, "method":"account/read"}}),
                    respond(3, signed(json!({"type":"chatgpt", "planType":"plus"}))),
                ];
                account_call(fake, script, auth_frame(fake, json!({"action":"status"}))).await
            }
            Self::SignOut => {
                let script = vec![
                    json!({"expect":{"id":3, "method":"account/read"}}),
                    respond(3, signed(json!({"type":"chatgpt", "planType":"plus"}))),
                    json!({"expect":{"id":4, "method":"account/logout"}}),
                    respond(4, json!({})),
                    json!({"expect":{"id":5, "method":"account/read"}}),
                    respond(5, signed(Value::Null)),
                ];
                account_call(fake, script, auth_frame(fake, json!({"action":"sign_out"}))).await
            }
            Self::SignIn => {
                let frame = auth_frame(fake, json!({"action":"sign_in", "method":"device"}));
                account_call(fake, device_sign_in(), frame).await
            }
        }
    }

    /// That the operation gave what its scripted Codex holds.
    fn assert_answered(self, result: &Value) {
        match self {
            Self::Run | Self::GuardedRun => assert_eq!(result["status"], "succeeded", "{result}"),
            Self::Status | Self::SignOut | Self::SignIn => {
                assert_eq!(result["outcome"], "succeeded", "{self:?}: {result}");
            }
            Self::Listing | Self::SignInFacts => {
                assert_eq!(result["error"], Value::Null, "{self:?}: {result}");
                assert_eq!(result["auth_status"], "signed_in", "{self:?}: {result}");
                assert_eq!(result["plan"], "plus", "{self:?}: {result}");
                if matches!(self, Self::Listing) {
                    assert_eq!(result["models"][0]["id"], "gpt-small", "{result}");
                    assert_eq!(result["limits"][0]["used_percent"], 40.0, "{result}");
                }
            }
        }
    }
}

/// A listing in which no program of another provider starts.
fn listing(fake: &Fake, asked: Value) -> Value {
    let mut frame = json!({"type":"list_providers", "deadline_seconds":18.0,
        "executables":{"codex":[launcher(fake)], "claude":["/nonexistent/claude"]}});
    frame.as_object_mut().unwrap().extend(asked.as_object().unwrap().clone());
    frame
}

fn codex_entry(listed: &Value) -> Value {
    listed["providers"].as_array().unwrap().iter()
        .find(|entry| entry["provider"] == "codex").unwrap().clone()
}

/// Write the file right before the start with this index, and give what the
/// operation answered, the labels of its starts and its processes.
async fn appearing(operation: Operation, index: usize) -> (Fake, Value, Vec<&'static str>, usize) {
    let fake = host();
    let file = account_folder(&fake).join(".env");
    let starts = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = std::rc::Rc::clone(&starts);
    let hook: Box<dyn Fn(&Spec) -> std::io::Result<()>> = Box::new(move |spec| {
        if seen.borrow().len() == index {
            fs::write(&file, "")?;
        }
        seen.borrow_mut().push(spec.label);
        Ok(())
    });
    let result = BEFORE_SPAWN.scope(hook, operation.perform(&fake)).await;
    let processes = fake.observations().iter().filter(|row| row["argv"].is_array()).count();
    let starts = starts.borrow().clone();
    (fake, result, starts, processes)
}

/// Whatever was started before, no later start happens: version and help
/// probes, account, usage and model reading, the session and the sign-in.
#[tokio::test]
async fn a_file_that_appears_refuses_every_later_start() {
    use Operation::*;
    for operation in [Run, GuardedRun, Listing, SignInFacts, Status, SignOut, SignIn] {
        for index in 0.. {
            let (fake, result, starts, processes) = appearing(operation, index).await;
            let Some(label) = starts.get(index) else {
                operation.assert_answered(&result);
                assert!(!result.to_string().contains(NAMED), "{operation:?}: {result}");
                if matches!(operation, Listing) {
                    assert!(result["version"].is_string(), "{result}");
                }
                assert!(index > 0, "{operation:?}: {result}");
                break;
            };
            let at = format!("{operation:?} before {label} ({index} of {starts:?})");
            assert_eq!(processes, index, "{at}: {result}");
            // The listing's version probe is optional and drops its refusal: the
            // version is missing and what was read before stays.
            if matches!(operation, Listing) && *label == "version" {
                assert_eq!(result["version"], Value::Null, "{at}: {result}");
                operation.assert_answered(&result);
            } else {
                assert!(result.to_string().contains(NAMED), "{at}: {result}");
            }
            assert!(!result.to_string().contains(account_folder(&fake).to_str().unwrap()), "{at}: {result}");
        }
    }
}

#[tokio::test]
async fn without_the_mode_the_file_changes_nothing() {
    let fake = marked();
    let frame = auth_frame(&fake, json!({"action":"status"}));
    let result = dispatch(&fake, frame, false).await;
    assert!(!result.to_string().contains(NAMED), "{result}");
    assert!(!fake.observations().is_empty(), "{result}");
}
