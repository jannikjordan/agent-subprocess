use super::connection::{browser_url, challenge};
use crate::rules::run_rules::table;
use super::*;
use crate::wire::protocol;
use serde_json::Value;
use std::cell::RefCell;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

const LOGIN_ID: &str = "00000000-0000-4000-8000-00000000aabb";

#[tokio::test]
async fn browser_rpc_accepts_qualified_callback_and_verifies_account() {
    let (writer, server_input) = tokio::io::duplex(8192);
    let (mut server_output, reader) = tokio::io::duplex(8192);
    let server = async {
        let mut requests = BufReader::new(server_input).lines();
        let start: Value =
            serde_json::from_str(&requests.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(
            start,
            json!({"id":1, "method":"account/login/start", "params":{"type":"chatgpt"}})
        );
        let url = "https://auth.openai.com/oauth/authorize?redirect_uri=http%3A%2F%2F127.0.0.1%3A1457%2Fauth%2Fcallback&scope=openid+profile";
        for frame in [
            json!({"method":"account/login/completed", "params":{"loginId":LOGIN_ID, "success":true}}),
            json!({"id":1,"result":{"type":"chatgpt","loginId":LOGIN_ID,"authUrl":url}}),
        ] {
            server_output
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
        }
        let status: Value =
            serde_json::from_str(&requests.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(
            status,
            json!({"id":2,"method":"account/read","params":{"refreshToken":false}})
        );
        let reply = json!({"id":2,"result":{"account":{"type":"chatgpt","planType":"plus"},"requiresOpenaiAuth":true}});
        server_output
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .unwrap();
    };
    let client = async {
        let (_handle, stop) = process::stop_channel();
        let progress = RefCell::new(None);
        let mut snapshot = Snapshot::default();
        let mut connection = Connection {
            reader: rpc::Reader::new(BufReader::new(reader)),
            writer: rpc::Writer::new(writer),
            early: VecDeque::new(),
        };
        connection
            .sign_in(
                &Exchange {
                    action: Action::SignIn,
                    method: Some(Method::Browser),
                    include_identity: false,
                    deadline: Instant::now() + Duration::from_secs(3),
                    stop: &stop,
                    emit: &|event| {
                        progress.replace(Some(event));
                        Ok(())
                    },
                },
                &mut snapshot,
                &mut None,
            )
            .await
            .unwrap();
        assert!(matches!(progress.into_inner(), Some(Progress::Browser(_))));
        assert_eq!(snapshot.status, Status::Eligible);
    };
    tokio::join!(server, client);
}

#[test]
fn rejects_browser_url_variants_outside_the_qualified_callback() {
    let good = "https://auth.openai.com/oauth/authorize?redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&state=work";
    assert!(browser_url(good));
    for url in [
        good.replace("1455", "1456"),
        good.replace("127.0.0.1", "localhost"),
        good.replace("auth.openai.com", "auth.openai.com@elsewhere.test"),
        good.replace("/oauth/authorize", "/oauth%2Fauthorize"),
        good.to_owned() + "&state=duplicate",
        good.replace("state=work", "%73tate=work"),
        good.replace("%3A%2F%2F", "%253A%252F%252F"),
        good.to_owned() + "#fragment",
    ] {
        assert!(!browser_url(&url));
    }
}

#[test]
fn auth_request_attribution_does_not_authorize_unrecognized_input() {
    for suffix in [
        r#","token":"ignored""#,
        r#","method":"apiKey""#,
        r#","deadline_seconds":0"#,
    ] {
        let frame = format!(
            r#"{{"type":"auth","auth_id":"id","provider":"codex","action":"status","deadline_seconds":1{suffix}}}"#
        );
        assert!(matches!(
            protocol::parse_frame(frame.as_bytes(), true),
            protocol::Inbound::Auth(_, None)
        ));
    }
    assert!(matches!(
        protocol::parse_frame(
            br#"{"type":"auth","provider":"codex","action":"status"}"#,
            true
        ),
        protocol::Inbound::Invalid
    ));
}

#[test]
fn shared_auth_contradictions_violate_the_wire_schema() {
    let registry = fake_cli::schemas::registry().unwrap();
    let validator = fake_cli::schemas::validator(&registry, "message.schema.json").unwrap();
    let frames: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../../../../../tests/conformance/auth-invalid-frames.json"
    ))
    .unwrap();
    for frame in frames {
        assert!(!validator.is_valid(&frame), "{frame}");
    }
}

#[tokio::test]
async fn saturated_writer_cancels_the_provider_without_publishing_a_challenge() {
    let writer = protocol::Writer::new();
    let (_handle, stop) = process::stop_channel();
    let deadline = Instant::now() + Duration::from_secs(3);
    let id = Identity {
        id: "pressure".into(),
        provider: Provider::Codex,
        action: Action::SignIn,
    };
    let events = Event {
        finished: std::sync::atomic::AtomicBool::new(false),
        method: Some(Method::Device),
        takes_details: false,
        gui_started: std::sync::atomic::AtomicBool::new(false),
        identity: &id,
        writer: &writer,
        stop: &stop,
    };
    let (rpc_writer, server_input) = tokio::io::duplex(8192);
    let (mut server_output, reader) = tokio::io::duplex(8192);
    let sentinel = format!("CODE{}", std::process::id());
    let server = async {
        let mut input = BufReader::new(server_input).lines();
        assert!(
            input
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .contains("account/login/start")
        );
        let challenge = json!({"id":1,"result":{"type":"chatgptDeviceCode","loginId":LOGIN_ID,
            "verificationUrl":"https://auth.openai.com/codex/device","userCode":sentinel}});
        server_output
            .write_all(format!("{challenge}\n").as_bytes())
            .await
            .unwrap();
        let cancel: Value =
            serde_json::from_str(&input.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(
            cancel,
            json!({"id":2,"method":"account/login/cancel","params":{"loginId":LOGIN_ID}})
        );
        server_output
            .write_all(b"{\"id\":2,\"result\":{\"status\":\"canceled\"}}\n")
            .await
            .unwrap();
        assert!(input.next_line().await.unwrap().is_none());
    };
    let client = async {
        let mut connection = Connection {
            reader: rpc::Reader::new(BufReader::new(reader)),
            writer: rpc::Writer::new(rpc_writer),
            early: VecDeque::new(),
        };
        let mut cancellation = None;
        let failure = connection
            .sign_in(
                &Exchange {
                    action: Action::SignIn,
                    method: Some(Method::Device),
                    include_identity: false,
                    deadline,
                    stop: &stop,
                    emit: &|event| {
                        for _ in 0..protocol::WRITER_QUEUE {
                            writer.event(protocol::RunEvent::Plain(
                                crate::providers::EventKind::Started,
                                None,
                            ));
                        }
                        events.emit(event, deadline)
                    },
                },
                &mut Snapshot::default(),
                &mut cancellation,
            )
            .await
            .unwrap_err()
            .into_failure();
        assert_eq!(failure.code, "auth_flow_failed");
        assert_eq!(cancellation, Some("accepted"));
        let mut terminal = id.envelope();
        terminal["error"] = failure.to_json();
        writer.finish_auth(terminal);
        assert!(
            !writer
                .take_finished_for_test()
                .unwrap()
                .to_string()
                .contains(&sentinel)
        );
    };
    tokio::time::timeout_at(deadline, async {
        tokio::join!(server, client);
    })
    .await
    .unwrap();
}

/// The list every SDK checks too.
const ADDRESSES: &str =
    include_str!("../../../../../../../../tests/conformance/auth-addresses.json");

#[test]
fn accepts_and_refuses_the_shared_sign_in_addresses() {
    let file: serde_json::Value = serde_json::from_str(ADDRESSES).unwrap();
    for (list, accepted) in [("accepted", true), ("refused", false)] {
        for url in file[list].as_array().unwrap() {
            assert_eq!(browser_url(url.as_str().unwrap()), accepted, "{url}");
        }
    }
}

#[test]
fn accepts_and_refuses_the_shared_device_addresses_and_codes() {
    let file: serde_json::Value = serde_json::from_str(ADDRESSES).unwrap();
    let device = &file["device"];
    let fixed = [
        ("urls", "verificationUrl", "userCode", "ABCD"),
        ("codes", "userCode", "verificationUrl", table::AUTH_DEVICE_URL),
    ];
    for (list, member, other, value) in fixed {
        for (verdict, accepted) in [("accepted", true), ("refused", false)] {
            for case in device[list][verdict].as_array().unwrap() {
                let answer = serde_json::json!({ member: case, other: value });
                let challenge = challenge(Method::Device, &answer);
                assert_eq!(challenge.is_some(), accepted, "{case}");
            }
        }
    }
}

#[test]
fn the_device_code_constraint_of_the_schema_judges_the_shared_codes() {
    let schema: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../../../../src/protocol/schema/auth-event.schema.json"
    ))
    .unwrap();
    let code = schema["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|frame| frame["properties"]["data"]["properties"].get("code"))
        .unwrap();
    let validator = jsonschema::validator_for(code).unwrap();
    let file: serde_json::Value = serde_json::from_str(ADDRESSES).unwrap();
    for (verdict, accepted) in [("accepted", true), ("refused", false)] {
        for case in file["device"]["codes"][verdict].as_array().unwrap() {
            assert_eq!(validator.is_valid(case), accepted, "{case}");
        }
    }
}
