//! Actual agent-loop cancellation, including transcript/message pairing.
use super::*;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn session_stop_interrupts_bash_preserves_effects_and_does_not_infer_again() {
    let tmp = tempfile::tempdir().unwrap();
    let transcript = tmp.path().join("run.jsonl");
    let marker = tmp.path().join("started");
    let cancel = CancellationToken::new();
    let requested = cancel.clone();
    let observed_marker = marker.clone();
    let requester = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !observed_marker.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("actual tool reached its mutation");
        requested.cancel();
    });
    let provider = MockProvider::new(vec![
        ScriptedTurn::AssistantBlocks {
            content: vec![
                ContentBlock::ToolUse {
                    id: "call_wait".into(),
                    name: "bash".into(),
                    input: serde_json::json!({"command":"printf started > started; sleep 20"}),
                },
                ContentBlock::ToolUse {
                    id: "call_later".into(),
                    name: "bash".into(),
                    input: serde_json::json!({"command":"printf forbidden > must-not-exist"}),
                },
            ],
            stop: StopReason::ToolUse,
        },
        ScriptedTurn::Panic("MUST_NOT_INFER_AFTER_STOP".into()),
    ]);
    // No workflow pause token: the distinct session signal must suffice alone.
    let mut opts = super::pause_tests::opts_for(
        Box::new(provider),
        None,
        tmp.path(),
        transcript.clone(),
        Vec::new(),
        "run bounded command",
    );
    opts.tool_context.services.active_run_cancel = Some(cancel);
    let result = tokio::time::timeout(Duration::from_secs(5), run_agent(opts))
        .await
        .expect("prompt command Stop")
        .unwrap();
    requester.await.unwrap();
    assert!(result.paused);
    assert_eq!(result.status, RunStatus::Aborted);
    assert_eq!(
        std::fs::read_to_string(marker).unwrap(),
        "started",
        "Stop does not roll back writes"
    );
    let events: Vec<Event> = std::fs::read_to_string(transcript)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::ToolCall { .. }))
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::ToolResult { .. }))
            .count(),
        2
    );
    assert!(events.iter().any(|event| matches!(event, Event::ToolResult { error: Some(error), structured: Some(value), .. }
        if error == "tool_interrupted_outcome_unknown" && value["schema"] == "tool.interruption.v1" && value["side_effects"] == "unknown")));
    assert!(events.iter().any(
        |event| matches!(event, Event::ToolAudit { decision: Some(decision), blocked: false, .. }
        if decision == "interrupted:outcome_unknown")
    ));
    assert!(!events.iter().any(|event| matches!(event, Event::AssistantMessage { content, .. } if content.contains("MUST_NOT_INFER"))));
    let results: Vec<_> = result
        .final_messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => Some((tool_use_id, content, is_error)),
            _ => None,
        })
        .collect();
    assert!(!tmp.path().join("must-not-exist").exists());
    assert!(events.iter().any(|event| matches!(event, Event::ToolResult { call_id, structured: Some(value), .. }
        if call_id == "call_later" && value["state"] == "not_started" && value["side_effects"] == "none")));
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].0, "call_wait");
    assert!(*results[0].2);
}
