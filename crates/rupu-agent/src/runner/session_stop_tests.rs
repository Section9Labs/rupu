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

#[tokio::test]
async fn session_stop_before_dispatch_never_polls_provider() {
    let tmp = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut opts = super::pause_tests::opts_for(
        Box::new(MockProvider::new(vec![ScriptedTurn::Panic(
            "stopped run must not poll provider".into(),
        )])),
        None,
        tmp.path(),
        tmp.path().join("run.jsonl"),
        Vec::new(),
        "already stopped",
    );
    opts.tool_context.services.active_run_cancel = Some(cancel);
    let result = run_agent(opts).await.unwrap();
    assert_eq!(result.status, RunStatus::Aborted);
    assert_eq!(result.error.as_deref(), Some("cancelled by operator"));
    assert_eq!(result.turns, 0);
}

struct WaitingApproval {
    owner: rupu_tools::approval::ApprovalOwner,
    cancel: CancellationToken,
}
#[async_trait::async_trait]
impl rupu_tools::approval::CallAuthorizer for WaitingApproval {
    fn root_owner(&self) -> rupu_tools::approval::ApprovalOwner {
        self.owner.clone()
    }
    async fn check_owner(
        &self,
        _: &rupu_tools::approval::ApprovalOwner,
    ) -> Result<(), rupu_tools::approval::ApprovalError> {
        Ok(())
    }
    async fn authorize(
        &self,
        _: rupu_tools::approval::CallApprovalRequest,
        _: &mut rupu_tools::approval::ApprovalObserver<'_>,
    ) -> Result<rupu_tools::approval::ApprovalOutcome, rupu_tools::approval::ApprovalError> {
        self.cancel.cancel();
        std::future::pending().await
    }
}

#[tokio::test]
async fn session_stop_awaiting_approval_pairs_call_without_dispatch() {
    let tmp = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let transcript = tmp.path().join("run.jsonl");
    let mut opts = super::pause_tests::opts_for(
        Box::new(MockProvider::new(vec![
            ScriptedTurn::AssistantToolUse {
                text: None,
                tool_id: "waiting_call".into(),
                tool_name: "bash".into(),
                tool_input: serde_json::json!({"command":"printf forbidden > must-not-exist"}),
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::Panic("must not infer after approval Stop".into()),
        ])),
        None,
        tmp.path(),
        transcript.clone(),
        Vec::new(),
        "bounded fixture",
    );
    let owner = rupu_tools::approval::ApprovalOwner {
        session_id: "session_fixture".into(),
        root_turn_run_id: "run_pause_test".into(),
        run_id: "run_pause_test".into(),
        parent_run_id: None,
        root_run_id: "run_pause_test".into(),
        workspace_id: opts.tool_context.workspace.id.clone(),
        workspace_path: tmp.path().to_string_lossy().into_owned(),
        settings_revision: 1,
        orchestration_revision: 1,
        host_mcp_registry_fingerprint: None,
    };
    opts.permission = rupu_tools::PermissionPolicy::unattended(PermissionMode::Ask)
        .with_authorizer(Some(std::sync::Arc::new(WaitingApproval {
            owner,
            cancel: cancel.clone(),
        })));
    opts.tool_context.services.active_run_cancel = Some(cancel);
    let result = tokio::time::timeout(Duration::from_secs(2), run_agent(opts))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.status, RunStatus::Aborted);
    assert!(!tmp.path().join("must-not-exist").exists());
    let events: Vec<Event> = std::fs::read_to_string(transcript)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(events.iter().any(|event| matches!(event, Event::ToolResult { call_id, structured: Some(value), .. }
        if call_id == "waiting_call" && value["state"] == "not_started" && value["side_effects"] == "none")));
    assert!(events.iter().any(|event| matches!(event, Event::ToolAudit { blocked: true, decision: Some(decision), .. } if decision == "not_dispatched:cancelled")));
    assert!(result.final_messages.iter().flat_map(|message| &message.content).any(|block|
        matches!(block, ContentBlock::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == "waiting_call")));
}

#[tokio::test]
async fn session_stop_during_compaction_preserves_history() {
    let tmp = tempfile::tempdir().unwrap();
    let transcript = tmp.path().join("run.jsonl");
    let cancel = CancellationToken::new();
    let mut opts = super::pause_tests::opts_for(
        Box::new(MockProvider::new(vec![ScriptedTurn::Slow {
            ms: 20_000,
            turn: Box::new(ScriptedTurn::Panic(
                "cancelled summary must not finish".into(),
            )),
        }])),
        None,
        tmp.path(),
        transcript.clone(),
        Vec::new(),
        "compaction fixture",
    );
    opts.limits = rupu_providers::model_limits::ModelLimits::unknown()
        .with_input(1_000_000)
        .with_percent(75);
    opts.tool_context.services.active_run_cancel = Some(cancel.clone());
    let mut run = Run::new(opts);
    let mut messages = vec![
        Message::user("task"),
        Message::assistant("step one"),
        Message::user("result one"),
        Message::assistant("step two"),
    ];
    let before = serde_json::to_value(&messages).unwrap();
    let mut writer = JsonlWriter::create(&transcript).unwrap();
    let request = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
    });
    let compacted = tokio::time::timeout(
        Duration::from_secs(2),
        compact_context(
            &mut messages,
            &mut run,
            "run_fixture",
            1,
            &mut writer,
            800_000,
        ),
    )
    .await
    .unwrap();
    request.await.unwrap();
    writer.flush().unwrap();
    assert!(!compacted);
    assert_eq!(serde_json::to_value(&messages).unwrap(), before);
    assert!(!std::fs::read_to_string(transcript)
        .unwrap()
        .lines()
        .any(|line| matches!(
            serde_json::from_str::<Event>(line).unwrap(),
            Event::Compaction { .. }
        )));
}

struct ChildWaitLauncher {
    waiting: std::sync::Arc<tokio::sync::Notify>,
    finished: std::sync::Mutex<Vec<String>>,
}
#[async_trait::async_trait]
impl rupu_tools::Launcher for ChildWaitLauncher {
    async fn check(
        &self,
        _: &rupu_tools::ChildRequest,
        _: &rupu_tools::ToolContext,
    ) -> Result<(), rupu_tools::LaunchError> {
        Ok(())
    }
    async fn launch(
        &self,
        _: rupu_tools::ChildRequest,
        _: &rupu_tools::ToolContext,
    ) -> Result<rupu_tools::ChildHandle, rupu_tools::LaunchError> {
        panic!("join does not launch")
    }
    async fn join(
        &self,
        _: &rupu_tools::RunIdentity,
        _: rupu_tools::JoinSet,
        _: Duration,
        _: rupu_tools::Until,
    ) -> Vec<rupu_tools::ChildStatus> {
        self.waiting.notify_one();
        std::future::pending().await
    }
    async fn finish(&self, from: &rupu_tools::RunIdentity, how: rupu_tools::ParentEnd) {
        assert_eq!(how, rupu_tools::ParentEnd::OperatorStopped);
        self.finished.lock().unwrap().push(from.run_id.clone());
    }
    fn children(&self, _: &rupu_tools::RunIdentity) -> Vec<rupu_tools::ChildStatus> {
        Vec::new()
    }
}

#[tokio::test]
async fn session_stop_child_wait_reaches_exact_parent_cleanup_and_another_run_still_works() {
    let tmp = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let waiting = std::sync::Arc::new(tokio::sync::Notify::new());
    let launcher = std::sync::Arc::new(ChildWaitLauncher {
        waiting: waiting.clone(),
        finished: Default::default(),
    });
    let mut opts = super::pause_tests::opts_for(
        Box::new(MockProvider::new(vec![
            ScriptedTurn::AssistantToolUse {
                text: None,
                tool_id: "wait_children".into(),
                tool_name: "join".into(),
                tool_input: serde_json::json!({"handles":["existing_child"]}),
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::Panic("must not infer after child wait Stop".into()),
        ])),
        None,
        tmp.path(),
        tmp.path().join("parent.jsonl"),
        Vec::new(),
        "wait for child",
    );
    opts.tool_context.services.active_run_cancel = Some(cancel.clone());
    opts.tool_context.services.launcher = Some(launcher.clone());
    opts = crate::grant::with_grant(opts, Some(&["join".into()]), &[]).unwrap();
    let request = tokio::spawn(async move {
        waiting.notified().await;
        cancel.cancel();
    });
    let result = tokio::time::timeout(Duration::from_secs(2), run_agent(opts))
        .await
        .unwrap()
        .unwrap();
    request.await.unwrap();
    assert_eq!(result.status, RunStatus::Aborted);
    assert_eq!(*launcher.finished.lock().unwrap(), vec!["run_pause_test"]);
    assert!(result.final_messages.iter().flat_map(|message| &message.content).any(|block|
        matches!(block, ContentBlock::ToolResult { tool_use_id, is_error:true, content } if tool_use_id == "wait_children" && content.contains("cleanup has not yet been confirmed"))));
    // This is run-isolation evidence; actual warm-worker survival is a separate
    // process-level acceptance check owned by the runtime harness.
    let next = super::pause_tests::opts_for(
        Box::new(MockProvider::new(vec![ScriptedTurn::AssistantText {
            text: "next run works".into(),
            stop: StopReason::EndTurn,
            input_tokens: 1,
            output_tokens: 1,
        }])),
        None,
        tmp.path(),
        tmp.path().join("next.jsonl"),
        Vec::new(),
        "another independent run",
    );
    assert_eq!(run_agent(next).await.unwrap().status, RunStatus::Ok);
}
