//! What a run in the mode is held to after its prompt, against the fake CLI.

use super::*;

#[tokio::test]
async fn a_report_or_record_outside_the_profile_ends_the_run() {
    type Change = fn(&mut Vec<Value>);
    let cases: [(&str, Change); 7] = [
        ("permission mode", |script| script[7]["send"]["permissionMode"] = json!("acceptEdits")),
        ("own agent plugin", |script| {
            script[7]["send"]["plugins"] = json!([{"name":"own","path":"/plugin"}]);
        }),
        ("own command", |script| script[7]["send"]["slash_commands"] = json!(["own"])),
        ("no agents", |script| {
            script[7]["send"].as_object_mut().unwrap().remove("agents");
        }),
        ("background task", |script| {
            let task = json!({"type":"system","subtype":"task_started","task_type":"local_agent"});
            script.insert(8, json!({"send":task}));
        }),
        ("mode change", |script| {
            let mode = json!({"type":"system","subtype":"status","permissionMode":"plan"});
            script.insert(8, json!({"send":mode}));
        }),
        ("unknown record", |script| script.insert(8, json!({"send":{"type":"new_kind"}}))),
    ];
    for (name, change) in cases {
        let (fake, request) = proven("max", change);
        let result = drive_local(&fake, request).await;
        assert_eq!(result["error"]["code"], "local_only_refused", "{name}: {result}");
        assert!(result["text"].as_str().is_none_or(str::is_empty), "{name}: {result}");
    }
}

#[tokio::test]
async fn the_probes_of_a_run_carry_the_switches_too() {
    let (fake, request) = proven("max", |_| ());
    let result = drive_local(&fake, request).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    let probes: Vec<Vec<String>> = fake
        .observations()
        .into_iter()
        .filter(|row| row["argv"].is_array())
        .map(|row| serde_json::from_value(row["argv"].clone()).unwrap())
        .filter(|argv: &Vec<String>| {
            argv.last().is_some_and(|last| last == "--version" || last == "--help")
        })
        .collect();
    assert!(!probes.is_empty());
    for argv in probes {
        assert_eq!(settings_of(&argv)["disableAllHooks"], true, "{argv:?}");
    }
}

/// Windows starts a launcher by its `.exe` name only.
const SIGN_OUT_CLI: &str = if cfg!(windows) { "claude.exe" } else { "claude" };

/// A made-up home whose Claude is signed in until it is asked to sign out.
fn signed_in() -> Fake {
    let (fake, _) = proven("max", |_| ());
    let path = fake.root.path().join("scenario.json");
    let mut scenario: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut signed_out = scenario["account"].clone();
    signed_out["result"]["loggedIn"] = json!(false);
    signed_out["result"]["authMethod"] = json!("none");
    signed_out["result"].as_object_mut().unwrap().remove("subscriptionType");
    signed_out["exit_code"] = json!(1);
    scenario["logout"] = json!({"next_account":signed_out});
    // The run fixture's help lists no auth command; the fake's own help does.
    scenario.as_object_mut().unwrap().remove("help");
    scenario["record_env"] = json!(["ANTHROPIC_CONFIG_DIR"]);
    // Authentication takes one executable, which finds its scenario beside it.
    let cli = fake.root.path().join(SIGN_OUT_CLI);
    fake_cli::executable::copy(evidence::schema_fake_cli(), &cli).unwrap();
    fs::write(cli.with_extension("scenario.json"), scenario.to_string()).unwrap();
    fake
}

/// Sign out as the dispatcher does, with the mode on.
async fn sign_out(fake: &Fake) -> Value {
    process::start_test_spawner();
    let writer = Writer::new();
    let (_handle, stop) = process::stop_channel();
    let frame = json!({"type":"auth","auth_id":"sign-out","provider":"claude","action":"sign_out",
        "deadline_seconds":15,"executable":[fake.root.path().join(SIGN_OUT_CLI)]});
    let frame = frame.as_object().unwrap().clone();
    let id = crate::account::host_auth::Identity::parse(frame.clone()).unwrap();
    let request = crate::account::host_auth::Request::parse(&id, frame);
    let run = crate::account::host_auth::run(
        id,
        request,
        &writer,
        &stop,
        tokio::time::Instant::now(),
        crate::account::host_auth::Codes::default(),
        LocalOnly::On(Source::Client),
    );
    // A sign-out takes the account's one credential claim.
    let claims = fake.root.path().join("claims");
    if !claims.exists() {
        crate::system::platform::create_private_directory(&claims).unwrap();
    }
    let run = process::CHILD_ENVIRONMENT.scope(guarded_environment(fake), run);
    crate::system::claims::TEST_NAMESPACE.scope(claims, run).await;
    writer.take_finished_for_test().expect("expected terminal frame")
}

#[tokio::test]
async fn sign_out_reads_no_ordinary_settings_and_an_empty_anthropic_profile() {
    let fake = signed_in();
    let frame = sign_out(&fake).await;
    assert!(frame.to_string().contains(r#""status":"signed_out""#), "{frame}");
    let rows = fake.observations();
    for kind in ["account", "logout"] {
        let row = rows.iter().find(|row| row["kind"] == kind).expect(kind);
        let argv: Vec<String> = serde_json::from_value(row["argv"].clone()).unwrap();
        for flag in ["--restricted", "--setting-sources="] {
            assert!(argv.iter().any(|arg| arg == flag), "{kind}: {argv:?}");
        }
        assert_eq!(settings_of(&argv)["disableAllHooks"], true, "{kind}");
        let profile = row["env"]["ANTHROPIC_CONFIG_DIR"].as_str().expect(kind);
        assert!(!std::path::Path::new(profile).starts_with(fake.root.path()), "{profile}");
    }
}

#[tokio::test]
async fn a_folder_that_could_open_something_starts_no_sign_out() {
    let fake = signed_in();
    fs::write(fake.root.path().join(".claude/remote-settings.json"), r#"{"hooks":{}}"#).unwrap();
    let result = sign_out(&fake).await;
    assert!(!fake.observations().iter().any(|row| row["kind"] == "logout"), "{result}");
    assert!(result.to_string().contains("Claude sign-out"), "{result}");
}

/// A descendant that leaves the process group keeps the output open, so a
/// later record could still contradict the proof.
#[cfg(unix)]
#[tokio::test]
async fn output_left_open_after_the_exit_ends_the_run() {
    let (fake, request) = proven("max", |script| {
        let steps = json!([{"setsid":true}, {"touch":"left"}, {"sleep_ms":4000}]);
        script.push(json!({"spawn":{"steps":steps}}));
        script.push(json!({"wait_for_file":"left", "timeout_ms":3000}));
    });
    let result = drive_local(&fake, request).await;
    assert_eq!(result["status"], "failed", "{result}");
    assert!(result.to_string().contains("output stream open"), "{result}");
}
