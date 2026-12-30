//! The app's own system prompt: refusals, its private file and its lifetime.

use super::session::{chat, chat_with, playing, prompt, send, session_result};
use super::*;

const TEXT: &str = "Synthetic house rules\nAnswer as the h\u{e4}rbor desk.";
const FLAG: &str = "--system-prompt-file";

/// The file Claude was started with, or `None` before its launch.
fn launched(fake: &Fake) -> Option<PathBuf> {
    let log = fs::read_to_string(fake.directory.join("observations.jsonl")).ok()?;
    log.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|row| {
            let argv = row["argv"].as_array()?;
            let flag = argv.iter().position(|arg| arg == FLAG)?;
            Some(argv[flag + 1].as_str()?.into())
        })
}

/// Check the file while Claude runs, then let the fake continue.
async fn inspect(fake: &Fake) -> PathBuf {
    let by = Instant::now() + PATIENCE;
    let path = loop {
        if let Some(path) = launched(fake) {
            break path;
        }
        assert!(Instant::now() < by, "Claude got no system prompt file");
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert!(path.is_absolute() && !path.starts_with(&fake.workspace));
    assert_eq!(fs::read_to_string(&path).unwrap(), TEXT);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }
    fs::write(fake.directory.join("inspected"), "").unwrap();
    path
}

fn inspected() -> Value {
    json!({"wait_for_file":"inspected", "timeout_ms":30_000})
}

fn assert_removed(path: &Path) {
    assert!(!path.exists());
    assert!(!path.parent().unwrap().exists());
}

/// Nothing the core reports or passes to a process may repeat the text.
fn assert_private(fake: &Fake, reported: &str) {
    for name in ["observations.jsonl", "server.jsonl"] {
        let log = fs::read_to_string(fake.directory.join(name)).unwrap_or_default();
        assert!(!log.contains("house rules"), "{name}");
    }
    assert!(!reported.contains("house rules"), "{reported}");
}

fn answering_once(first: Value) -> Fake {
    let mut script = released();
    script.insert(0, first);
    let mut fake = Fake::new(script);
    play(&fake, [init(&fake, &[]), result()]);
    fake.request["system_prompt"] = json!(TEXT);
    fake
}

fn stuck(fake: &Fake, step: Value) {
    update(fake, |scenario| {
        scenario["session"]["script"] = json!([inspected(), step])
    });
}

#[tokio::test]
async fn app_tools_system_prompt_file_lives_as_long_as_the_run() {
    let never = json!({"wait_for_file":"never", "timeout_ms":60_000});
    for (case, status) in [
        ("success", "succeeded"),
        ("failure", "failed"),
        ("cancel", "cancelled"),
        ("timeout", "timed_out"),
    ] {
        let mut fake = answering_once(inspected());
        match case {
            "failure" => stuck(&fake, json!({"exit":1})),
            "cancel" => stuck(&fake, never.clone()),
            "timeout" => {
                // Claude takes the prompt and never starts the turn.
                update(&fake, |scenario| {
                    let script = scenario["session"]["script"].as_array_mut().unwrap();
                    script.truncate(script.len() - 3);
                    script.push(never.clone());
                });
                fake.request["deadline_seconds"] = json!(4.0);
            }
            _ => {}
        }
        let path = std::cell::OnceCell::new();
        let (launching, seen) = (&fake, &path);
        let (result, events) = fake
            .run_with(|stop| async move {
                seen.set(inspect(launching).await).unwrap();
                if case == "cancel" {
                    stop.request(process::StopReason::Cancel);
                }
            })
            .await;
        assert_eq!(result["status"], status, "{case}: {result}");
        assert_removed(path.get().unwrap());
        assert_private(&fake, &format!("{result} {events:?}"));
    }
}

#[tokio::test]
async fn app_tools_system_prompt_file_is_removed_when_claude_never_starts() {
    let fake = answering_once(inspected());
    let path = std::rc::Rc::new(std::cell::OnceCell::new());
    let seen = path.clone();
    let hook = Box::new(move |spec: &Spec| {
        if spec.label != "run" {
            return Ok(());
        }
        let flag = spec.argv.iter().position(|arg| arg == FLAG).unwrap();
        let file = PathBuf::from(&spec.argv[flag + 1]);
        assert_eq!(fs::read_to_string(&file).unwrap(), TEXT);
        seen.set(file).unwrap();
        Err(std::io::ErrorKind::PermissionDenied.into())
    });
    let (result, _) = crate::run_test_hooks::BEFORE_SPAWN
        .scope(hook, fake.run())
        .await;
    assert_eq!(result["status"], "failed", "{result}");
    assert_removed(path.get().unwrap());
}

#[tokio::test]
async fn app_tools_system_prompt_file_lives_as_long_as_the_session() {
    let turns = |fake: &Fake| {
        let turn = |text| [prompt(text), init(fake, &[]), session_result()];
        [turn("first"), turn("second")].concat()
    };
    let settings = json!({"system_prompt":TEXT});
    let mut chatting = playing(turns);
    update(&chatting, |scenario| {
        let script = scenario["session"]["script"].as_array_mut().unwrap();
        script.insert(0, inspected());
    });
    let steps = [
        ("awaiting_attestation", send("first")),
        ("turn_finished", send("second")),
        ("turn_finished", json!({"type":"close"})),
    ];
    let ((finished, events), path) = tokio::join!(
        chat_with(&chatting, settings.clone(), &steps),
        inspect(&chatting)
    );
    assert_eq!(finished["session"]["status"], "closed", "{finished}");
    assert_eq!(
        events.iter().filter(|event| event["kind"] == "turn_finished").count(),
        2
    );
    assert_removed(&path);
    assert_private(&chatting, &format!("{finished} {events:?}"));

    // Ends before the limits Claude's initialization has, so it is the one that passes.
    let limit = CONTROL_TIMEOUT - Duration::from_secs(5);
    for (step, status) in [
        (json!({"exit":1}), "failed"),
        (json!({"wait_for_file":"never", "timeout_ms":60_000}), "timed_out"),
    ] {
        let fake = playing(|_| Vec::new());
        update(&fake, |scenario| {
            scenario["session"]["script"] = json!([
                expect("initialize"),
                {"write_pid":"initializing.pid"},
                inspected(),
                step
            ]);
        });
        let mut settings = settings.clone();
        settings["startup_timeout_seconds"] = json!(limit.as_secs_f64());
        let begun = Instant::now();
        let started = async {
            let path = inspect(&fake).await;
            if status == "timed_out" {
                // Claude is in its initialization: move the clock just over the limit.
                pid(fake.directory.join("initializing.pid")).await;
                let over = begun + limit + Duration::from_secs(1);
                tokio::time::pause();
                tokio::time::advance(over.saturating_duration_since(Instant::now())).await;
                tokio::time::resume();
            }
            path
        };
        let ((finished, events), path) = tokio::join!(chat_with(&fake, settings, &[]), started);
        assert_eq!(finished["session"]["status"], status, "{finished}");
        assert_removed(&path);
        assert_private(&fake, &format!("{finished} {events:?}"));
    }

    // Without the setting the launch keeps Claude's default prompt.
    chatting = playing(turns);
    chat(&chatting, &steps).await;
    assert_eq!(launched(&chatting), None);
}

#[test]
fn app_tools_system_prompt_is_checked_before_a_launch() {
    let fake = Fake::new(vec![]);
    let failure = |edit: &dyn Fn(&mut Value)| {
        let mut request = fake.request.clone();
        request["system_prompt"] = json!(TEXT);
        edit(&mut request);
        let Inbound::Run(run) = crate::wire::protocol::parse_frame(request.to_string().as_bytes(), true)
        else {
            panic!("attributable request");
        };
        assert!(!format!("{run:?}").contains("house rules"));
        request["type"] = json!("open_session");
        request["session_ref"] = json!("chat");
        request["session"] = json!("ephemeral");
        let Inbound::OpenSession(_, Some(session)) =
            crate::wire::protocol::parse_frame(request.to_string().as_bytes(), true)
        else {
            panic!("attributable request");
        };
        let of_session = session_config(Provider::Claude, &session).err();
        let of_run = run.selector_failure.map(|failure| *failure);
        assert_eq!(
            of_run.as_ref().map(|failure| failure.code),
            of_session.as_ref().map(|failure| failure.code)
        );
        of_run
    };
    assert!(failure(&|_| {}).is_none());
    // The limit counts UTF-8 bytes.
    assert!(failure(&|request| request["system_prompt"] = json!("\u{e4}".repeat(8192))).is_none());
    for bad in [
        json!(""),
        json!(" \n\t"),
        json!("a\0b"),
        json!("\u{e4}".repeat(8192) + "x"),
        json!(7),
        Value::Null,
    ] {
        let failure = failure(&|request| request["system_prompt"] = bad.clone()).unwrap();
        assert_eq!(failure.code, "invalid_request");
        assert_eq!(
            failure.message,
            "Supply a nonempty system_prompt of at most 16 KiB of UTF-8 text without NUL characters."
        );
    }
    for permissions in ["prompt_only", "workspace_read", "user_cli"] {
        let failure = failure(&|request| {
            request["permissions"] = json!(permissions);
            request.as_object_mut().unwrap().remove("app_tools");
        })
        .unwrap();
        assert_eq!(failure.code, "unsupported_setting");
        assert_eq!(
            failure.message,
            "system_prompt requires permissions=\"app_tools\"."
        );
    }
}

#[tokio::test]
async fn app_tools_system_prompt_needs_a_cli_with_the_option() {
    let mut fake = answering_once(inspected());
    update(&fake, |scenario| {
        scenario["help"] = json!({"omit":["--system-prompt"]})
    });
    let (result, _) = fake.run().await;
    assert_eq!(result["error"]["code"], "unsupported_setting", "{result}");
    assert!(
        result["error"]["message"].as_str().unwrap().contains(FLAG),
        "{result}"
    );
    assert_eq!(launched(&fake), None);

    // The same CLI still runs without the setting.
    fake.request.as_object_mut().unwrap().remove("system_prompt");
    fs::write(fake.directory.join("inspected"), "").unwrap();
    let (result, _) = fake.run().await;
    assert_eq!(result["status"], "succeeded", "{result}");
}

#[tokio::test]
async fn app_tools_system_prompt_reaches_a_run_with_named_servers() {
    let mut fake = session::named_servers(false, false);
    fake.request["system_prompt"] = json!(TEXT);
    let ((result, _), path) = tokio::join!(fake.run(), inspect(&fake));
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_removed(&path);
}
