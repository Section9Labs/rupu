//! Stop only the wait for child work. Launch mutations are never dropped, and
//! stopping a wait does not itself prove that a child has stopped.
use crate::{ChildHandle, ChildStatus, JoinSet, Launcher, ToolContext, ToolOutput, Until};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

pub(super) fn requested(ctx: &ToolContext) -> bool {
    ctx.services
        .active_run_cancel
        .as_ref()
        .is_some_and(|token| token.is_cancelled())
}

/// `None` means the operator stopped waiting. No child status is fabricated;
/// the caller takes the launcher's cheap, exact-owner snapshot separately.
pub(super) async fn join(
    launcher: &Arc<dyn Launcher>,
    ctx: &ToolContext,
    which: JoinSet,
    timeout: Duration,
    until: Until,
) -> Option<Vec<ChildStatus>> {
    let Some(cancel) = &ctx.services.active_run_cancel else {
        return Some(launcher.join(&ctx.identity, which, timeout, until).await);
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        statuses = launcher.join(&ctx.identity, which, timeout, until) => Some(statuses),
    }
}

/// Preserve every admitted handle even if a status snapshot cannot find it.
/// `all_children_of_run` intentionally includes already joined children: the
/// snapshot interface does not claim to distinguish them.
pub(super) fn output(
    launcher: &Arc<dyn Launcher>,
    ctx: &ToolContext,
    which: &JoinSet,
    launched: &[ChildHandle],
    not_started: Vec<Value>,
    completed: Option<Value>,
) -> ToolOutput {
    let current = launcher.children(&ctx.identity);
    let picked: Vec<&ChildStatus> = current
        .iter()
        .filter(|status| match which {
            JoinSet::All => true,
            JoinSet::Handles(handles) => handles.contains(&status.handle),
        })
        .collect();
    let mut children: Vec<Value> = picked.iter().map(|status| status.to_json()).collect();
    for handle in launched {
        if !children
            .iter()
            .any(|value| value["handle"] == handle.handle)
        {
            let mut value = Value::Object(super::dispatch::handle_json(handle));
            value["status"] = json!("unknown");
            children.push(value);
        }
    }
    if let JoinSet::Handles(handles) = which {
        for handle in handles {
            if !children.iter().any(|value| value["handle"] == *handle) {
                children.push(json!({"handle":handle,"status":"unknown"}));
            }
        }
    }
    // Persist human-readable identities in the model conversation as well:
    // structured metadata lives in the transcript, while final_messages keeps
    // stdout. A stopped dispatch must not lose its returned handles on resume.
    let mut stdout =
        String::from("Stopped waiting for child work. Child cleanup has not yet been confirmed.");
    for child in &children {
        stdout.push_str(&format!(
            "\nChild {} · handle {} · run {} · status {}",
            child["name"].as_str().unwrap_or("unnamed"),
            child["handle"].as_str().unwrap_or("unknown"),
            child["run_id"].as_str().unwrap_or("unknown"),
            child["status"].as_str().unwrap_or("unknown")
        ));
    }
    for request in &not_started {
        stdout.push_str(&format!(
            "\nNot started: {} ({})",
            request["name"].as_str().unwrap_or("unnamed"),
            request["request_id"].as_str().unwrap_or("request")
        ));
    }
    if let Some(Value::Object(results)) = &completed {
        for (request, result) in results {
            if let Some(text) = result["output"].as_str().filter(|text| !text.is_empty()) {
                stdout.push_str(&format!("\nCollected result {request}: {text}"));
            } else if let Some(error) = result["error"].as_str() {
                stdout.push_str(&format!("\nRecorded result {request}: {error}"));
            }
        }
    }
    let mut structured = json!({
        "schema":"tool.child_wait.v1", "state":"stopped_waiting", "cleanup":"unconfirmed",
        "scope":match which { JoinSet::All => "all_children_of_run", JoinSet::Handles(_) => "requested_handles" },
        "children":children, "not_started":not_started,
    });
    if let Some(results) = completed {
        structured["completed_results"] = results;
    }
    ToolOutput {
        stdout,
        error: Some("child_wait_cancelled".into()),
        duration_ms: 0,
        derived: None,
        structured: Some(structured),
    }
}

/// An already-starting launch finishes its admission protocol and returns its
/// actual handle. There is deliberately no select/drop around launcher.launch.
pub(super) async fn launch(
    launcher: &Arc<dyn Launcher>,
    ctx: &ToolContext,
    request: crate::ChildRequest,
) -> Result<ChildHandle, ToolOutput> {
    if requested(ctx) {
        return Err(output(
            launcher,
            ctx,
            &JoinSet::Handles(Vec::new()),
            &[],
            vec![json!({"name":request.target.label()})],
            None,
        ));
    }
    launcher
        .launch(request, ctx)
        .await
        .map_err(|error| crate::output::failed(error.to_string()))
}
