use super::*;
use crate::protocol;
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
