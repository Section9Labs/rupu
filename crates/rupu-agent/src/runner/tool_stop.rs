//! Session Stop at an explicitly supported invocation boundary. Workflow pause
//! never enters this path, and unknown effects are never reported as rolled back.
use rupu_tools::{BoundTool, ToolCancellationSafety, ToolContext, ToolError, ToolOutput};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ToolStop {
    NotStarted,
    Interrupted,
}
impl ToolStop {
    pub(super) fn error_code(self) -> &'static str {
        match self {
            Self::NotStarted => "tool_not_dispatched_cancelled",
            Self::Interrupted => "tool_interrupted_outcome_unknown",
        }
    }
    pub(super) fn audit_decision(self) -> &'static str {
        match self {
            Self::NotStarted => "not_dispatched:cancelled",
            Self::Interrupted => "interrupted:outcome_unknown",
        }
    }
    pub(super) fn output(self) -> ToolOutput {
        let started = self == Self::Interrupted;
        ToolOutput {
            stdout: if started { "Interrupted by the operator. Changes already made may remain; review before trying again." } else { "Not started because the operator stopped this turn." }.into(),
            error: Some(self.error_code().into()), duration_ms: 0, derived: None,
            structured: Some(serde_json::json!({ "schema": "tool.interruption.v1", "state": if started { "interrupted" } else { "not_started" }, "side_effects": if started { "unknown" } else { "none" }, "retry": "operator_review_required" })),
        }
    }
}
pub(super) async fn invoke(
    tool: &BoundTool,
    input: Value,
    context: &ToolContext,
    cancel: &Option<CancellationToken>,
) -> (Result<ToolOutput, ToolError>, Option<ToolStop>) {
    // Recheck after permission/approval and immediately before polling the body.
    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        let stop = ToolStop::NotStarted;
        return (Ok(stop.output()), Some(stop));
    }
    if tool.cancellation_safety() != ToolCancellationSafety::Interruptible || cancel.is_none() {
        return (tool.invoke(input, context).await, None);
    }
    tokio::select! {
        biased;
        // Conservative interruption evidence wins if both arms are ready. It
        // does not assert that side effects were prevented or reversed.
        _ = super::wait_pause(cancel) => { let stop = ToolStop::Interrupted; (Ok(stop.output()), Some(stop)) },
        result = tool.invoke(input, context) => (result, None),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use rupu_tools::Tool;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::time::Duration;
    use tokio::sync::Notify;
    struct Operation {
        interruptible: bool,
        entered: Arc<Notify>,
        completed: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }
    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    #[async_trait]
    impl Tool for Operation {
        fn descriptor(&self) -> &'static rupu_tools::ToolDescriptor {
            &rupu_tools::bash::DESCRIPTOR
        }
        fn cancellation_safety(&self) -> ToolCancellationSafety {
            if self.interruptible {
                ToolCancellationSafety::Interruptible
            } else {
                ToolCancellationSafety::FinishBeforeStop
            }
        }
        async fn invoke(&self, _: Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
            let _drop = DropFlag(self.dropped.clone());
            self.entered.notify_one();
            tokio::time::sleep(Duration::from_millis(100)).await;
            self.completed.store(true, Ordering::SeqCst);
            Ok(ToolOutput {
                stdout: "committed".into(),
                error: None,
                duration_ms: 100,
                derived: None,
                structured: None,
            })
        }
    }
    fn operation(interruptible: bool) -> Arc<Operation> {
        Arc::new(Operation {
            interruptible,
            entered: Arc::new(Notify::new()),
            completed: Arc::new(AtomicBool::new(false)),
            dropped: Arc::new(AtomicBool::new(false)),
        })
    }
    #[tokio::test]
    async fn stop_drops_only_an_opted_in_tool_and_preserves_unknown_effects() {
        let operation = operation(true);
        let token = CancellationToken::new();
        let entered = operation.entered.clone();
        let cancel = token.clone();
        let request = tokio::spawn(async move {
            entered.notified().await;
            cancel.cancel();
        });
        let (result, stop) = invoke(
            &BoundTool::builtin(operation.clone()),
            Value::Null,
            &ToolContext::default(),
            &Some(token),
        )
        .await;
        request.await.unwrap();
        assert_eq!(stop, Some(ToolStop::Interrupted));
        assert!(operation.dropped.load(Ordering::SeqCst));
        assert!(!operation.completed.load(Ordering::SeqCst));
        let result = result.unwrap();
        assert_eq!(
            result.error.as_deref(),
            Some("tool_interrupted_outcome_unknown")
        );
        assert_eq!(result.structured.unwrap()["side_effects"], "unknown");
    }
    #[tokio::test]
    async fn stop_waits_for_noninterruptible_commit_and_preserves_actual_result() {
        let operation = operation(false);
        let token = CancellationToken::new();
        let entered = operation.entered.clone();
        let cancel = token.clone();
        let request = tokio::spawn(async move {
            entered.notified().await;
            cancel.cancel();
        });
        let (result, stop) = invoke(
            &BoundTool::builtin(operation.clone()),
            Value::Null,
            &ToolContext::default(),
            &Some(token),
        )
        .await;
        request.await.unwrap();
        assert_eq!(stop, None);
        assert!(operation.completed.load(Ordering::SeqCst));
        assert_eq!(result.unwrap().stdout, "committed");
    }
    #[tokio::test]
    async fn already_cancelled_turn_does_not_poll_a_mutating_tool() {
        let operation = operation(false);
        let token = CancellationToken::new();
        token.cancel();
        let (result, stop) = invoke(
            &BoundTool::builtin(operation.clone()),
            Value::Null,
            &ToolContext::default(),
            &Some(token),
        )
        .await;
        assert_eq!(stop, Some(ToolStop::NotStarted));
        assert!(!operation.dropped.load(Ordering::SeqCst));
        assert!(!operation.completed.load(Ordering::SeqCst));
        assert_eq!(result.unwrap().structured.unwrap()["side_effects"], "none");
    }
    #[tokio::test]
    async fn a_different_run_token_cannot_interrupt_the_current_tool() {
        let operation = operation(true);
        let exact = CancellationToken::new();
        let unrelated = CancellationToken::new();
        unrelated.cancel();
        let (result, stop) = invoke(
            &BoundTool::builtin(operation.clone()),
            Value::Null,
            &ToolContext::default(),
            &Some(exact),
        )
        .await;
        assert_eq!(stop, None);
        assert!(operation.completed.load(Ordering::SeqCst));
        assert!(result.unwrap().error.is_none());
    }
}
