use chrono::{TimeZone, Utc};
use rupu_transcript::event::{Event, FileEditKind, RunMode, RunStatus};

fn assert_roundtrip(e: &Event) {
    let json = serde_json::to_string(e).expect("serialize");
    let back: Event = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(
        e, &back,
        "roundtrip differed:\n  in:  {e:?}\n  out: {back:?}"
    );
}

#[test]
fn roundtrip_run_start() {
    assert_roundtrip(&Event::RunStart {
        run_id: "run_01HXXX".into(),
        workspace_id: "ws_01HXXX".into(),
        agent: "fix-bug".into(),
        provider: "anthropic".into(),
        model: "claude-sonnet-4-6".into(),
        started_at: Utc.with_ymd_and_hms(2026, 5, 1, 17, 0, 0).unwrap(),
        mode: RunMode::Ask,
        schema: None,
        system_prompt: None,
        codename: None,
        customer: None,
        launch_skills: Vec::new(),
        launch_preload_skills: Vec::new(),
        launch_args: Vec::new(),
    });
}

#[test]
fn roundtrip_turn_start() {
    assert_roundtrip(&Event::TurnStart { turn_idx: 0 });
}

#[test]
fn roundtrip_assistant_message() {
    assert_roundtrip(&Event::AssistantDelta {
        content: "Looking".into(),
    });
    assert_roundtrip(&Event::AssistantMessage {
        content: "Looking at the failing test now.".into(),
        thinking: None,
    });
    assert_roundtrip(&Event::AssistantMessage {
        content: "Here's my plan.".into(),
        thinking: Some("First I'll grep for the symbol...".into()),
    });
}

#[test]
fn roundtrip_tool_call_and_result() {
    assert_roundtrip(&Event::ToolCall {
        call_id: "call_1".into(),
        tool: "bash".into(),
        input: serde_json::json!({ "command": "cargo test" }),
    });
    assert_roundtrip(&Event::ToolResult {
        call_id: "call_1".into(),
        output: "test result: ok. 12 passed".into(),
        error: None,
        duration_ms: 421,
        structured: None,
    });
    assert_roundtrip(&Event::ToolResult {
        call_id: "call_2".into(),
        output: String::new(),
        error: Some("permission_denied".into()),
        duration_ms: 0,
        structured: None,
    });
}

#[test]
fn roundtrip_file_edit() {
    assert_roundtrip(&Event::FileEdit {
        path: "src/lib.rs".into(),
        kind: FileEditKind::Modify,
        diff: "@@ -1,3 +1,4 @@\n fn foo() {\n+    todo!()\n }".into(),
    });
}

#[test]
fn roundtrip_command_run() {
    assert_roundtrip(&Event::CommandRun {
        argv: vec!["cargo".into(), "test".into()],
        cwd: "/Users/matt/Code/Oracle/rupu".into(),
        exit_code: 0,
        stdout_bytes: 4096,
        stderr_bytes: 128,
    });
}

#[test]
fn roundtrip_action_emitted() {
    assert_roundtrip(&Event::ActionEmitted {
        kind: "open_pr".into(),
        payload: serde_json::json!({ "title": "fix bug", "branch": "fix/123" }),
        allowed: true,
        applied: false,
        reason: None,
    });
    assert_roundtrip(&Event::ActionEmitted {
        kind: "delete_branch".into(),
        payload: serde_json::json!({}),
        allowed: false,
        applied: false,
        reason: Some("not in step allowlist".into()),
    });
}

#[test]
fn roundtrip_gate_requested() {
    assert_roundtrip(&Event::GateRequested {
        gate_id: "gate_1".into(),
        prompt: "Approve PR open?".into(),
        decision: None,
        decided_by: None,
    });
}

#[test]
fn roundtrip_turn_end() {
    assert_roundtrip(&Event::TurnEnd {
        turn_idx: 0,
        tokens_in: Some(1234),
        tokens_out: Some(567),
        stop_reason: Some("end_turn".into()),
        response_id: Some("msg_01".into()),
        discarded: false,
        stop: None,
    });
}

#[test]
fn roundtrip_turn_end_no_token_counts() {
    assert_roundtrip(&Event::TurnEnd {
        turn_idx: 0,
        tokens_in: None,
        tokens_out: None,
        stop_reason: None,
        response_id: None,
        discarded: false,
        stop: None,
    });
}

#[test]
fn roundtrip_run_complete_ok() {
    assert_roundtrip(&Event::RunComplete {
        run_id: "run_01HXXX".into(),
        status: RunStatus::Ok,
        total_tokens: 5000,
        duration_ms: 12345,
        error: None,
        outcome: None,
    });
}

#[test]
fn roundtrip_run_complete_error_with_reason() {
    assert_roundtrip(&Event::RunComplete {
        run_id: "run_01HXXX".into(),
        status: RunStatus::Error,
        total_tokens: 5000,
        duration_ms: 12345,
        error: Some("context_overflow".into()),
        outcome: None,
    });
}

#[test]
fn roundtrip_message_and_injected_with_a_pinned_wire_shape() {
    use rupu_transcript::{MessageDirection, MessageVia};
    let sent = Event::Message {
        reply_to: None,
        id: "msg_01".into(),
        direction: MessageDirection::Sent,
        from: "lynx#1".into(),
        from_codename: Some("cobalt-harbor/lynx#1".into()),
        to: Some("role:recon".into()),
        kind: "direct".into(),
        post_kind: None,
        body: "hi".into(),
        urgent: false,
        via: MessageVia::Tool,
        delivery: Some(serde_json::json!({"resolved": ["otter#1"]})),
    };
    assert_roundtrip(&sent);
    assert_eq!(
        serde_json::to_value(&sent).unwrap(),
        serde_json::json!({"type": "message", "data": {
            "id": "msg_01", "direction": "sent", "from": "lynx#1",
            "from_codename": "cobalt-harbor/lynx#1", "to": "role:recon", "kind": "direct",
            "body": "hi", "via": "tool", "delivery": {"resolved": ["otter#1"]}
        }})
    );
    for direction in ["sent", "received"] {
        let mut wire = serde_json::to_value(&sent).unwrap();
        wire["data"]["reply_to"] = serde_json::json!("msg_original");
        wire["data"]["direction"] = serde_json::json!(direction);
        let decoded: Event = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
    }
    let injected = Event::Injected {
        source: "mailbox:otter#1".into(),
        kind: "message".into(),
        cadence: "once".into(),
        content: "from lynx#1 at t: hi".into(),
        message_ids: vec!["msg_01".into()],
    };
    assert_roundtrip(&injected);
    assert_eq!(
        serde_json::to_value(&injected).unwrap()["type"],
        serde_json::json!("injected")
    );
}

#[test]
fn message_post_subtype_is_additive_and_legacy_absence_stays_absent() {
    let legacy = serde_json::json!({"type":"message","data":{
        "id":"msg_post","direction":"received","from":"operator","to":"reader",
        "kind":"post","body":"Please review","via":"injected"
    }});
    let decoded: Event = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), legacy);
    let mut current = legacy;
    current["data"]["post_kind"] = serde_json::json!("question");
    let decoded: Event = serde_json::from_value(current.clone()).unwrap();
    assert_roundtrip(&decoded);
    assert_eq!(serde_json::to_value(decoded).unwrap(), current);
}
