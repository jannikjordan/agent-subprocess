//! Which turn the updates of a tool call count for.

use super::*;

#[tokio::test]
async fn ends_of_a_reset_say_when_calls_went_untracked() {
    let (events, mut received) = ProviderEvents::for_test();
    let mut output = Events::default();
    for number in 0..=CALLS {
        let block = json!({"id":format!("c{number}"), "name":"Read"});
        let id = format!("c{number}");
        output.start_call(&events, (1, ""), None, &id, &block).await.unwrap();
        received.try_recv().unwrap();
    }
    output.end_calls(&events).await.unwrap();
    let Ok(ProviderEvent::Late(1, "tool_call", data)) = received.try_recv() else {
        panic!("an end of the first turn")
    };
    assert_eq!(data["truncated"], true);
}

#[tokio::test]
async fn a_call_of_an_earlier_turn_ends_in_its_own_turn_and_only_once() {
    let (events, mut received) = ProviderEvents::for_test();
    let mut output = Events::default();
    let block = json!({"id":"old", "name":"Read"});
    output.start_call(&events, (1, ""), None, "old", &block).await.unwrap();
    received.try_recv().unwrap();
    output.start_turn();
    let done = json!({"tool_use_id":"old", "content":"read"});
    output.complete_call(&events, 2, None, "old", &done, &Value::Null).await.unwrap();
    let Ok(ProviderEvent::Late(1, "tool_call", data)) = received.try_recv() else {
        panic!("the end of the first turn's call")
    };
    assert_eq!(data["status"], "completed");
    output.end_calls(&events).await.unwrap();
    assert!(received.try_recv().is_err());
}


#[tokio::test]
async fn a_late_result_counts_under_its_calls_own_prompt_only() {
    let (events, mut received) = ProviderEvents::for_test();
    let mut output = Events::default();
    let mine = |content| json!({"type":"assistant", "uuid":"a", "session_id":"s",
        "user_message_uuid":"first", "message":{"model":"claude-haiku-5-5", "content":content}});
    let block = json!([{"type":"tool_use", "id":"old", "name":"TodoWrite", "input":{}}]);
    let checked = |frame| Checked::of(frame, Some("s"), &Default::default(), false).unwrap();
    output.receive(&events, 1, "first", &checked(mine(block)), true).await.unwrap();
    received.try_recv().unwrap();
    output.start_turn();
    let result = |prompt: &str| json!({"type":"user", "uuid":prompt, "session_id":"s",
        "user_message_uuid":prompt,
        "tool_use_result":{"newTodos":[{"content":"step", "status":"pending"}]},
        "message":{"content":[{"type":"tool_result", "tool_use_id":"old", "content":"done"}]}});
    for frame in [result("other"), mine(json!([{"type":"text", "text":"stale"}]))] {
        output.receive(&events, 2, "second", &checked(frame), true).await.unwrap();
        assert!(received.try_recv().is_err());
    }
    output.receive(&events, 2, "second", &checked(result("first")), true).await.unwrap();
    for kind in ["tool_call", "plan"] {
        let Ok(ProviderEvent::Late(1, late, _)) = received.try_recv() else {
            panic!("a late {kind} of the first turn")
        };
        assert_eq!(late, kind);
    }
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn a_result_that_names_its_calls_message_ends_a_call_of_this_turn() {
    let (events, mut received) = ProviderEvents::for_test();
    let mut output = Events::default();
    let checked = |frame| Checked::of(frame, Some("s"), &Default::default(), false).unwrap();
    let block = json!({"id":"c", "name":"Read"});
    output.start_call(&events, (1, "first"), None, "c", &block).await.unwrap();
    received.try_recv().unwrap();
    let result = json!({"type":"user", "uuid":"r", "session_id":"s", "user_message_uuid":"first",
        "message":{"content":[{"type":"tool_result", "tool_use_id":"c", "content":"done"}]}});
    output.receive(&events, 2, "second", &checked(result), true).await.unwrap();
    assert!(received.try_recv().is_ok(), "the call ends");
}
