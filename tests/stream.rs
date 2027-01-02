use kodama::stream::Streams;
use serde_json::json;
use std::fs;

#[test]
fn separate_agents_record_visible_turns_only() {
    let dir = std::env::temp_dir().join(format!("kodama-stream-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let mut logs = Streams::new(&dir, "Echo");
    for id in ["s1", "s2"] {
        logs.receive(&json!({"id":id,"result":{"sessionId":id}}))
            .unwrap();
        logs.start(&json!({"method":"session/prompt","id":id,"params":{"sessionId":id,"prompt":[{"type":"text","text":format!("question {id}")}]}})).unwrap();
    }
    let path = logs.path("s1").unwrap().to_owned();
    assert_ne!(logs.path("s2").unwrap(), path);
    for (kind, text) in [
        ("agent_thought_chunk", "hidden"),
        ("agent_message_chunk", "one"),
        ("agent_message_chunk", " two"),
    ] {
        logs.receive(&json!({"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":kind,"content":{"type":"text","text":text}}}})).unwrap();
    }
    assert!(fs::read_to_string(&path).unwrap().contains("one two"));
    logs.receive(&json!({"id":"s1","result":{"stopReason":"cancelled"}}))
        .unwrap();
    logs.start(&json!({"method":"session/prompt","id":4,"params":{"sessionId":"s1","prompt":[{"type":"text","text":"again"}]}})).unwrap();
    logs.receive(&json!({"id":4,"error":{"message":"secret"}}))
        .unwrap();
    let text = fs::read_to_string(path).unwrap();
    for yes in ["question s1", "one two", "cancelled", "again", "failed"] {
        assert!(text.contains(yes));
    }
    for no in ["s2", "hidden", "secret"] {
        assert!(!text.contains(no));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn action_receipt_excludes_tool_payloads_and_ignores_late_updates() {
    let dir = std::env::temp_dir().join(format!("kodama-action-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let mut logs = Streams::new(&dir, "Echo");
    logs.start(&json!({"method":"session/prompt","id":9,"params":{"sessionId":"../unexpected","prompt":[{"type":"text","text":"update"}]}})).unwrap();
    let path = logs.path("../unexpected").unwrap().to_owned();
    assert!(path.starts_with(&dir));
    let event = |update| json!({"method":"session/update","params":{"sessionId":"../unexpected","update":update}});
    logs.receive(&event(json!({"sessionUpdate":"tool_call","toolCallId":"a","name":"edit","title":"edit Guide.md","rawInput":{"old_text":"private"}}))).unwrap();
    logs.receive(&event(json!({"sessionUpdate":"tool_call_update","toolCallId":"a","status":"completed","rawOutput":"private"}))).unwrap();
    logs.receive(&json!({"id":9,"result":{"stopReason":"end_turn"}}))
        .unwrap();
    logs.receive(&event(
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"late"}}),
    ))
    .unwrap();
    let text = fs::read_to_string(path).unwrap();
    assert!(text.contains("edit Guide.md (completed)"));
    assert!(!text.contains("private") && !text.contains("late"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn registered_agent_shares_zed_turns_in_its_event_stream() {
    let root = std::env::temp_dir().join(format!("kodama-shared-{}", std::process::id()));
    let agent = root.join("agents/scout");
    fs::create_dir_all(&agent).unwrap();
    fs::write(agent.join("agent.md"), "---\nruntime: kodama\n---\n").unwrap();
    let log = kodama::agent_log::AgentLog::open(&agent, "zed").unwrap();
    let mut logs = Streams::new(&root.join("threads"), "Kodama").with_agent(log);
    logs.start(&json!({"method":"session/prompt","id":3,"params":{"sessionId":"t1","prompt":[{"type":"text","text":"hello"}]}})).unwrap();
    let err = logs
        .start(&json!({"method":"session/prompt","id":3,"params":{"sessionId":"t2","prompt":[]}}))
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert!(logs.path("t2").is_none());
    logs.receive(&json!({"id":null,"error":{"code":-32600}}))
        .unwrap();
    assert!(logs.turn("t1").is_some());
    for (kind, text) in [
        ("agent_thought_chunk", "hidden"),
        ("agent_message_chunk", "hi there"),
    ] {
        logs.receive(&json!({"method":"session/update","params":{"sessionId":"t1","update":{"sessionUpdate":kind,"content":{"type":"text","text":text}}}})).unwrap();
    }
    logs.receive(&json!({"id":3,"result":{"stopReason":"end_turn"}}))
        .unwrap();
    // Zed's own thread history is unchanged.
    assert!(
        fs::read_to_string(logs.path("t1").unwrap())
            .unwrap()
            .contains("hi there")
    );
    let events: Vec<serde_json::Value> = fs::read_to_string(agent.join("events.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events.len(), 2);
    assert_eq!(
        (&events[0]["kind"], &events[0]["text"]),
        (&json!("user"), &json!("hello"))
    );
    assert_eq!(
        (&events[1]["text"], &events[1]["status"]),
        (&json!("hi there"), &json!("done"))
    );
    assert!(
        !fs::read_to_string(agent.join("events.jsonl"))
            .unwrap()
            .contains("hidden")
    );
    // Without agent.md there is no shared stream.
    let unregistered = root.join("agents/other");
    fs::create_dir_all(&unregistered).unwrap();
    assert!(kodama::agent_log::AgentLog::open(&unregistered, "zed").is_err());
    fs::remove_dir_all(root).unwrap();
}
