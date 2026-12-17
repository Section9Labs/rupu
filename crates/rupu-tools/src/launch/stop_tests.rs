#![cfg(test)]
//! Exact-parent child wait cancellation. The tool cannot assert child cleanup;
//! that remains the launcher owner's subsequent finish/drain responsibility.
use super::*;
use crate::{
    ChildHandle, ChildKind, ChildRequest, ChildState, ChildStatus, ChildTarget, JoinSet,
    LaunchError, Launcher, ParentEnd, RunIdentity, Tool, ToolContext, Until,
};
use async_trait::async_trait;
use serde_json::json;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct WaitingLauncher {
    launched: Mutex<Vec<(String, ChildHandle)>>,
    entered_join: Notify,
    entered_launch: Notify,
    release_launch: Notify,
    hold_launch: AtomicBool,
    hide_snapshot: AtomicBool,
    cancel_on_launch: Mutex<Option<CancellationToken>>,
    finish_called: AtomicBool,
}
fn status(handle: &ChildHandle) -> ChildStatus {
    ChildStatus {
        handle: handle.handle.clone(),
        kind: handle.kind,
        name: handle.name.clone(),
        run_id: handle.run_id.clone(),
        codename: None,
        address: None,
        transcript: None,
        state: ChildState::Running,
        success: None,
        output: None,
        error: None,
        cause: None,
        tokens: None,
        duration_ms: None,
        elapsed: Duration::ZERO,
    }
}
#[async_trait]
impl Launcher for WaitingLauncher {
    async fn check(&self, _: &ChildRequest, _: &ToolContext) -> Result<(), LaunchError> {
        Ok(())
    }
    async fn launch(
        &self,
        req: ChildRequest,
        ctx: &ToolContext,
    ) -> Result<ChildHandle, LaunchError> {
        self.entered_launch.notify_one();
        if self.hold_launch.load(Ordering::SeqCst) {
            self.release_launch.notified().await;
        }
        let mut launched = self.launched.lock().unwrap();
        let handle = ChildHandle {
            handle: format!("ch_{}", launched.len()),
            kind: req.kind,
            name: req.target.label(),
            run_id: format!("run_child_{}", launched.len()),
            codename: None,
            address: None,
            transcript: None,
        };
        launched.push((ctx.identity.run_id.clone(), handle.clone()));
        if let Some(cancel) = self.cancel_on_launch.lock().unwrap().as_ref() {
            cancel.cancel();
        }
        Ok(handle)
    }
    async fn join(&self, _: &RunIdentity, _: JoinSet, _: Duration, _: Until) -> Vec<ChildStatus> {
        self.entered_join.notify_one();
        std::future::pending().await
    }
    async fn finish(&self, _: &RunIdentity, _: ParentEnd) {
        self.finish_called.store(true, Ordering::SeqCst);
    }
    fn children(&self, owner: &RunIdentity) -> Vec<ChildStatus> {
        if self.hide_snapshot.load(Ordering::SeqCst) {
            return Vec::new();
        }
        self.launched
            .lock()
            .unwrap()
            .iter()
            .filter(|(parent, _)| parent == &owner.run_id)
            .map(|(_, handle)| status(handle))
            .collect()
    }
}
fn context(launcher: Arc<WaitingLauncher>, owner: &str, cancel: CancellationToken) -> ToolContext {
    let mut ctx = ToolContext::default();
    ctx.identity_mut().run_id = owner.into();
    ctx.services.launcher = Some(launcher);
    ctx.services.active_run_cancel = Some(cancel);
    ctx
}
fn request(name: &str) -> ChildRequest {
    ChildRequest {
        kind: ChildKind::Subagent,
        target: ChildTarget::Name(name.into()),
        prompt: Some("bounded fixture".into()),
        inputs: Default::default(),
    }
}

#[tokio::test]
async fn child_wait_stop_returns_current_status_without_claiming_cleanup_or_touching_other_owner() {
    let launcher = Arc::new(WaitingLauncher::default());
    let cancel = CancellationToken::new();
    let ctx = context(launcher.clone(), "parent", cancel.clone());
    launcher.launch(request("owned"), &ctx).await.unwrap();
    let other = context(launcher.clone(), "unrelated", CancellationToken::new());
    launcher.launch(request("other"), &other).await.unwrap();
    let task = tokio::spawn(async move { JoinTool.invoke(json!({}), &ctx).await.unwrap() });
    launcher.entered_join.notified().await;
    cancel.cancel();
    let out = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    let evidence = out.structured.unwrap();
    assert_eq!(out.error.as_deref(), Some("child_wait_cancelled"));
    assert_eq!(evidence["cleanup"], "unconfirmed");
    assert_eq!(evidence["children"].as_array().unwrap().len(), 1);
    assert_eq!(evidence["children"][0]["status"], "running");
    assert_eq!(
        launcher.children(&other.identity)[0].state,
        ChildState::Running
    );
    assert!(
        !launcher.finish_called.load(Ordering::SeqCst),
        "wait cancellation is not child cleanup"
    );
}

#[tokio::test]
async fn child_wait_stop_during_launch_finishes_admission_and_preserves_unknown_handle() {
    let launcher = Arc::new(WaitingLauncher::default());
    launcher.hold_launch.store(true, Ordering::SeqCst);
    launcher.hide_snapshot.store(true, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    let ctx = context(launcher.clone(), "parent", cancel.clone());
    let task = tokio::spawn(async move {
        DispatchTool
            .invoke(
                json!({"kind":"subagent","name":"reviewer","prompt":"fixture","wait":true}),
                &ctx,
            )
            .await
            .unwrap()
    });
    launcher.entered_launch.notified().await;
    cancel.cancel();
    tokio::task::yield_now().await;
    assert!(
        !task.is_finished(),
        "must not drop an ambiguous launch mutation"
    );
    launcher.release_launch.notify_one();
    let out = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert!(out.stdout.contains("ch_0") && out.stdout.contains("run_child_0"));
    let evidence = out.structured.unwrap();
    assert_eq!(launcher.launched.lock().unwrap().len(), 1);
    assert_eq!(evidence["children"][0]["handle"], "ch_0");
    assert_eq!(evidence["children"][0]["run_id"], "run_child_0");
    assert_eq!(evidence["children"][0]["status"], "unknown");
}

#[tokio::test]
async fn child_wait_stop_partial_parallel_batch_does_not_launch_remaining_requests() {
    let launcher = Arc::new(WaitingLauncher::default());
    let cancel = CancellationToken::new();
    *launcher.cancel_on_launch.lock().unwrap() = Some(cancel.clone());
    let mut ctx = context(launcher.clone(), "parent", cancel);
    ctx.call.called_as = Some("dispatch_agents_parallel".into());
    let out = DispatchTool
        .invoke(
            json!({"max_parallel":2,"agents":[
                {"id":"first","agent":"one","prompt":"fixture"},
                {"id":"second","agent":"two","prompt":"fixture"},
                {"id":"third","agent":"three","prompt":"fixture"}
            ]}),
            &ctx,
        )
        .await
        .unwrap();
    let evidence = out.structured.unwrap();
    assert_eq!(launcher.launched.lock().unwrap().len(), 1);
    assert_eq!(evidence["children"][0]["status"], "running");
    assert_eq!(evidence["not_started"].as_array().unwrap().len(), 2);
    assert_eq!(evidence["not_started"][0]["request_id"], "second");
    assert!(!launcher.finish_called.load(Ordering::SeqCst));
}

#[tokio::test]
async fn child_wait_stop_before_dispatch_starts_nothing() {
    let launcher = Arc::new(WaitingLauncher::default());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let ctx = context(launcher.clone(), "parent", cancel);
    let out = DispatchTool
        .invoke(
            json!({"kind":"subagent","name":"reviewer","prompt":"fixture"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(launcher.launched.lock().unwrap().is_empty());
    assert_eq!(
        out.structured.unwrap()["not_started"][0]["name"],
        "reviewer"
    );
}

#[tokio::test]
async fn child_wait_unrelated_token_does_not_end_this_wait() {
    let launcher = Arc::new(WaitingLauncher::default());
    let exact = CancellationToken::new();
    let ctx = context(launcher.clone(), "parent", exact.clone());
    let task = tokio::spawn(async move { JoinTool.invoke(json!({}), &ctx).await.unwrap() });
    launcher.entered_join.notified().await;
    let unrelated = CancellationToken::new();
    unrelated.cancel();
    tokio::task::yield_now().await;
    assert!(!task.is_finished());
    exact.cancel();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
}
