use super::*;
use tokio::io::BufReader;

fn lines(output: &[u8]) -> Vec<Value> {
    assert_eq!(output.last(), Some(&b'\n'));
    output[..output.len() - 1]
        .split(|&byte| byte == b'\n')
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

const INITIALIZE_RESULT: &str = r#"{"id":1,"result":{"userAgent":"fake","codexHome":"/scratch/codex","platformFamily":"unix","platformOs":"linux"}}"#;

#[tokio::test]
async fn initialize_waits_for_matching_reply_and_negotiates_only_stable_rpc() {
    let input = format!(
        "{{\"method\":\"remoteControl/status/changed\",\"params\":{{\"status\":\"disabled\"}}}}\n{INITIALIZE_RESULT}\n"
    );
    let mut reader = Reader::new(input.as_bytes());
    let mut writer = Writer::new(Vec::new());
    let mut observed = Vec::new();
    let result = initialize(&mut reader, &mut writer, |event| observed.push(event))
        .await
        .unwrap();
    assert_eq!(result.codex_home, "/scratch/codex");
    assert_eq!(result.user_agent, "fake");
    assert_eq!(result.platform_family, "unix");
    assert_eq!(result.platform_os, "linux");
    assert!(
        matches!(observed.as_slice(), [Received::Message(Message::Notification { method, .. })] if method == "remoteControl/status/changed")
    );

    assert_eq!(
        lines(&writer.output),
        [
            json!({"id": 1, "method": "initialize", "params": {"clientInfo": {"name": "agent_subprocess", "version": env!("CARGO_PKG_VERSION")}}}),
            json!({"method": "initialized"}),
        ]
    );
}

#[tokio::test]
async fn bad_or_missing_initialize_response_never_sends_initialized() {
    for input in [
        INITIALIZE_RESULT.replacen("\"id\":1", "\"id\":2", 1) + "\n",
        INITIALIZE_RESULT.replacen("\"id\":1", "\"id\":\"1\"", 1) + "\n",
        "{\"id\":1,\"result\":{}}\n".into(),
        "{\"id\":1,\"error\":{\"code\":-32603,\"message\":\"internal error\"}}\n".into(),
        String::new(),
    ] {
        let mut reader = Reader::new(input.as_bytes());
        let mut writer = Writer::new(Vec::new());
        assert!(initialize(&mut reader, &mut writer, |_| {}).await.is_err());
        let messages = lines(&writer.output);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["method"], "initialize");
    }
}

#[tokio::test]
async fn dispatch_preserves_rpc_kinds_and_ids_with_interleaved_messages() {
    let input = b"{\"id\":\"1\",\"method\":\"item/tool/requestUserInput\",\"params\":{\"questions\":[]},\"trace\":{}}\n\
                  {\"method\":\"serverRequest/resolved\",\"params\":{\"requestId\":\"1\"}}\n\
                  {\"id\":2,\"error\":{\"code\":-32600,\"message\":\"refused\",\"data\":{\"retry\":false}}}\n\
                  {\"id\":1,\"result\":null}\n";
    let mut reader = Reader::new(input.as_slice());
    let mut writer = Writer::new(Vec::new());
    let first = writer
        .request("config/read", json!({"cwd": "/work"}))
        .await
        .unwrap();
    let second = writer
        .request("thread/resume", json!({"threadId": "thread"}))
        .await
        .unwrap();
    assert_eq!(first, RequestId::Number(1));
    assert_eq!(second, RequestId::Number(2));

    let handler = ["item/tool/requestUserInput"];
    let event = receive(&mut reader, &mut writer, &handler).await.unwrap();
    let Some(Received::Message(Message::Request {
        id, method, params, ..
    })) = event
    else {
        panic!("expected server request");
    };
    assert_eq!(id, RequestId::Text("1".into()));
    assert_eq!(method, handler[0]);
    assert_eq!(params, Some(json!({"questions": []})));
    writer.respond(&id, json!({"answers": {}})).await.unwrap();

    let Some(Message::Notification { method, params }) = reader.next().await.unwrap() else {
        panic!("expected notification");
    };
    assert_eq!(method, "serverRequest/resolved");
    assert_eq!(params, Some(json!({"requestId": "1"})));
    let Some(Message::Error { id, error }) = reader.next().await.unwrap() else {
        panic!("expected RPC error");
    };
    assert_eq!(id, second);
    assert_eq!(error.code, -32600);
    assert_eq!(error.message, "refused");
    assert_eq!(error.data, Some(json!({"retry": false})));
    assert!(
        matches!(reader.next().await.unwrap(), Some(Message::Response { id, result: Value::Null }) if id == first)
    );
    assert!(reader.next().await.unwrap().is_none());

    assert_eq!(
        lines(&writer.output),
        [
            json!({"id": 1, "method": "config/read", "params": {"cwd": "/work"}}),
            json!({"id": 2, "method": "thread/resume", "params": {"threadId": "thread"}}),
            json!({"id": "1", "result": {"answers": {}}}),
        ]
    );
}

#[tokio::test]
async fn unknown_requests_get_method_not_found_with_original_ids() {
    let input = b"{\"method\":\"attestation/generate\",\"id\":-2}\n\
                  {\"method\":\"account/chatgptAuthTokens/refresh\",\"id\":\"refresh\"}\n\
                  {\"method\":\"future/notification\"}\n";
    let mut reader = Reader::new(input.as_slice());
    let mut writer = Writer::new(Vec::new());
    for (name, id) in [
        ("attestation/generate", json!(-2)),
        ("account/chatgptAuthTokens/refresh", json!("refresh")),
    ] {
        assert!(matches!(
            receive(&mut reader, &mut writer, &[]).await.unwrap(),
            Some(Received::UnsupportedRequest { method }) if method == name
        ));
        assert_eq!(
            lines(&writer.output).pop().unwrap(),
            json!({
                "id": id, "error": {"code": -32601, "message": "Method not found"}
            })
        );
    }
    assert!(matches!(
        receive(&mut reader, &mut writer, &[]).await.unwrap(),
        Some(Received::Message(Message::Notification { .. }))
    ));
    assert_eq!(lines(&writer.output).len(), 2);
}

#[tokio::test]
async fn malformed_or_ambiguous_envelopes_are_refused() {
    for line in [
        b"not-json\n".as_slice(),
        b"[]\n",
        b"{\"jsonrpc\":\"2.0\",\"method\":\"test\"}\n",
        b"{\"id\":null,\"method\":\"test\"}\n",
        b"{\"id\":9223372036854775808,\"result\":{}}\n",
        b"{\"id\":1,\"id\":2,\"result\":{}}\n",
        b"{\"id\":1,\"result\":{},\"error\":{\"code\":1,\"message\":\"ambiguous\"}}\n",
        b"{\"id\":1,\"method\":\"ambiguous\",\"result\":{}}\n",
        b"{\"id\":1,\"error\":{\"code\":1}}\n",
        b"{\"id\":1,\"error\":{\"code\":1,\"code\":2,\"message\":\"ambiguous\"}}\n",
    ] {
        assert!(matches!(
            Reader::new(line).next().await,
            Err(ReadError::InvalidMessage)
        ));
    }
}

#[tokio::test]
async fn line_limit_accepts_boundary_and_stops_before_reading_excess() {
    let message = br#"{"method":"bounded"}"#;
    let mut input = message.to_vec();
    input.resize(MAX_LINE_BYTES - 1, b' ');
    input.push(b'\n');
    input.extend_from_slice(message);
    input.resize(2 * MAX_LINE_BYTES + 32, b' ');
    let mut reader = Reader::new(input.as_slice());
    assert!(matches!(
        reader.next().await.unwrap(),
        Some(Message::Notification { .. })
    ));
    assert!(matches!(reader.next().await, Err(ReadError::LineTooLong)));
    assert_eq!(reader.input.len(), 32);

    let mut reader = Reader::new(message.as_slice());
    assert!(matches!(
        reader.next().await,
        Err(ReadError::UnterminatedLine)
    ));
}

#[tokio::test]
async fn cancelled_read_preserves_partial_frame_for_the_next_poll() {
    let (mut fake, output) = tokio::io::duplex(128);
    let mut reader = Reader::new(BufReader::new(output));
    fake.write_all(b"{\"method\":").await.unwrap();
    tokio::select! {
        biased;
        _ = reader.next() => panic!("a partial line ended the read"),
        _ = std::future::ready(()) => {}
    }
    fake.write_all(b"\"ready\"}\n").await.unwrap();
    assert!(
        matches!(reader.next().await.unwrap(), Some(Message::Notification { method, .. }) if method == "ready")
    );
}
