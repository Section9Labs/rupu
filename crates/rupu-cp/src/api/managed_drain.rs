//! Review and cooperatively stop exactly recorded managed work.
//!
//! Fencing stops new admissions; it does not mean existing work stopped. Every
//! response carries the observed inventory and its limitations. This module
//! never signals the control plane, a worker, or a process group.
use crate::{
    error::{ApiError, ApiResult},
    state::AppState,
};
use axum::{
    extract::{Path, Query, State},
    routing::{get, post},
    Json, Router,
};
use rupu_runtime::managed_work::{Context, OwnerStamp, Snapshot};
use serde::{Deserialize, Serialize};

use super::managed_drain_observation::Observation;
use super::managed_drain_scan::{Cache, Phase};

pub(crate) const FEATURE: &str = "runtime.managed_drain.v1";

/// Negotiate only the complete local contract, never process identity alone.
/// Every installed producer must explicitly implement managed admission.
pub(crate) fn enabled(state: &AppState) -> bool {
    uncovered_producers(state).is_empty()
        && state.launcher.is_some()
        && state.managed_shutdown.is_some()
        && context(state, None).is_ok()
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/managed-runtime/drain", get(status))
        .route("/api/managed-runtime/drain/intents/:id", get(intent))
        .route("/api/managed-runtime/drain/fence", post(fence))
        .route("/api/managed-runtime/drain/cancel", post(cancel))
        .route("/api/managed-runtime/drain/stop", post(stop))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusQuery {
    host: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    expected_instance_id: String,
    expected_generation: u64,
    expected_launch_id: String,
}

impl Binding {
    fn check(&self, context: &Context) -> ApiResult<()> {
        if self.expected_instance_id != context.instance_id
            || self.expected_generation != context.generation
            || self.expected_launch_id != context.launch_id
        {
            return Err(ApiError::conflict(
                "managed runtime identity changed; review it again",
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FenceBody {
    binding: Binding,
    expected_revision: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelBody {
    binding: Binding,
    owner: OwnerStamp,
}

#[derive(Serialize)]
struct DrainView {
    schema: &'static str,
    scope: &'static str,
    excluded_scopes: &'static [&'static str],
    inventory: Snapshot,
    observation: Observation,
    qualification: QualificationProgress,
    actions: Vec<IntentAction>,
    /// No client may turn an empty *journal page* into permission to stop.
    safe_to_stop: bool,
    producer_coverage_complete: bool,
    uncovered_producers: Vec<&'static str>,
}

#[derive(Serialize)]
struct QualificationProgress {
    phase: Phase,
    processed_items: usize,
    pending_items: usize,
    validated_items: usize,
    receipt: Option<String>,
}

#[derive(Serialize)]
struct IntentAction {
    intent_id: String,
    cancellation: &'static str,
}

fn cancellation_mode(kind: &str) -> &'static str {
    match kind {
        "session_turn" | "session_compaction" => "queued_or_active",
        "agent_run"
        | "workflow_run"
        | "agentiflow_run"
        | "agent_process"
        | "workflow_process"
        | "agentiflow_process"
        | "definition_generation"
        | "mcp_call"
        | "command_supervisor"
        | "session_compaction_process" => "cooperative",
        _ => "wait_only",
    }
}

const EXCLUDED_SCOPES: &[&str] = &[
    "remote_execution",
    "other_instances",
    "untracked_escaped_background_work",
];

fn uncovered_producers(state: &AppState) -> Vec<&'static str> {
    state.uncovered_managed_producers()
}

fn require_managed_producers(state: &AppState) -> ApiResult<()> {
    if !state.uncovered_managed_producers().is_empty() {
        return Err(ApiError::not_available(
            "an installed work launcher does not support managed admission",
        ));
    }
    Ok(())
}

fn context(state: &AppState, host: Option<&str>) -> ApiResult<Context> {
    if !matches!(host, None | Some("local")) {
        return Err(ApiError::not_available("managed drain is local-only"));
    }
    if !state.token_set
        || state.managed_runtime.is_none()
        || !state
            .bind
            .parse::<std::net::SocketAddr>()
            .is_ok_and(|address| address.ip().is_loopback())
    {
        return Err(ApiError::not_available(
            "managed drain requires an authenticated, app-started local runtime",
        ));
    }
    let context = state.managed_work.clone().ok_or_else(|| {
        ApiError::not_available(
            "this runtime has process identity but no managed producer ownership",
        )
    })?;
    if context.parent_intent.is_some()
        || !state
            .managed_runtime
            .as_ref()
            .is_some_and(|identity| identity.matches_launch(&context.launch_id))
    {
        return Err(ApiError::not_available(
            "managed process and admission identities differ",
        ));
    }
    Ok(context)
}

fn io_error(error: std::io::Error) -> ApiError {
    match error.kind() {
        std::io::ErrorKind::InvalidInput => ApiError::bad_request(error.to_string()),
        std::io::ErrorKind::WouldBlock
        | std::io::ErrorKind::PermissionDenied
        | std::io::ErrorKind::NotFound => ApiError::conflict(error.to_string()),
        _ => ApiError::internal(error.to_string()),
    }
}

fn view(
    context: &Context,
    inventory: Snapshot,
    cache: &Cache,
    uncovered: Vec<&'static str>,
) -> DrainView {
    let qualified = cache.advance(context, &inventory);
    let qualification = QualificationProgress {
        phase: qualified.phase,
        processed_items: qualified.processed_items,
        pending_items: qualified.pending_items,
        validated_items: qualified.validated_items,
        receipt: qualified.receipt.clone(),
    };
    let observation = qualified.observation;
    let safe_to_stop = stop_inventory_ready(&inventory, uncovered.is_empty())
        && qualified.phase == Phase::Complete
        && observation.complete
        && observation.blockers.is_empty()
        && observation.owned.is_empty()
        && qualified.receipt.is_some();
    let mut actions: Vec<IntentAction> = inventory
        .entries
        .iter()
        .map(|entry| IntentAction {
            intent_id: entry.owner.intent_id.clone(),
            cancellation: cancellation_mode(&entry.owner.kind),
        })
        .collect();
    // A parked workflow's execution has returned, so it is intentionally
    // absent from unresolved journal entries. The observer qualifies its
    // exact archived owner against the current parked business record.
    for work in &observation.owned {
        if work.collection == "parked_workflows"
            && !actions
                .iter()
                .any(|action| action.intent_id == work.owner.intent_id)
        {
            actions.push(IntentAction {
                intent_id: work.owner.intent_id.clone(),
                cancellation: "parked_workflow",
            });
        }
    }
    DrainView {
        schema: "rupu.managed_drain.v1",
        scope: "recorded_local_managed_work",
        excluded_scopes: EXCLUDED_SCOPES,
        inventory,
        observation,
        qualification,
        actions,
        safe_to_stop,
        producer_coverage_complete: uncovered.is_empty(),
        uncovered_producers: uncovered,
    }
}

fn stop_inventory_ready(inventory: &Snapshot, producer_coverage_complete: bool) -> bool {
    producer_coverage_complete
        && inventory.fenced
        && inventory.complete
        && !inventory.truncated
        && inventory.total_unresolved == 0
        && inventory.entries.is_empty()
}

fn current_snapshot(context: &Context, limit: usize) -> ApiResult<Snapshot> {
    let snapshot = context.snapshot(limit).map_err(io_error)?;
    if snapshot.instance_id != context.instance_id
        || snapshot.generation != context.generation
        || snapshot.launch_id != context.launch_id
    {
        return Err(ApiError::conflict(
            "another managed launch is current; reconnect before reviewing drain",
        ));
    }
    Ok(snapshot)
}

async fn status(
    State(state): State<AppState>,
    Query(query): Query<StatusQuery>,
) -> ApiResult<Json<DrainView>> {
    let context = context(&state, query.host.as_deref())?;
    let limit = query.limit.unwrap_or(256);
    if !(1..=1000).contains(&limit) {
        return Err(ApiError::bad_request("limit must be between 1 and 1000"));
    }
    let cache = state.managed_drain_scan.clone();
    let uncovered = uncovered_producers(&state);
    crate::api::runs::blocking(move || {
        let inventory = current_snapshot(&context, limit)?;
        Ok(Json(view(&context, inventory, &cache, uncovered)))
    })
    .await
}

#[derive(Serialize)]
struct IntentView {
    schema: &'static str,
    instance_id: String,
    generation: u64,
    launch_id: String,
    record: rupu_runtime::managed_work::IntentRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution_status: Option<rupu_orchestrator::runs::ManagedExecutionStatus>,
}

/// Exact durable outcome, including archived terminal proofs. Disappearance
/// from a bounded inventory page is never used as terminal evidence.
async fn intent(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<StatusQuery>,
) -> ApiResult<Json<IntentView>> {
    let context = context(&state, query.host.as_deref())?;
    super::runs::validate_id(&id)?;
    super::runs::blocking(move || {
        current_snapshot(&context, 1)?;
        let record = context.intent_record(&id).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                ApiError::not_found("no recorded managed intent; outcome is unknown")
            } else {
                io_error(error)
            }
        })?;
        let execution_status = if record.owner.kind == "workflow_run"
            && record.state == rupu_runtime::managed_work::IntentState::Terminal
        {
            let mut roots = record.storage_roots.iter().filter(|root| {
                root.kind == "execution"
                    && root.path.file_name().and_then(|name| name.to_str())
                        == Some(record.owner.target.as_str())
            });
            let directory = roots.next().ok_or_else(|| {
                ApiError::conflict(
                    "workflow execution storage is missing; current outcome is unknown",
                )
            })?;
            if roots.next().is_some() {
                return Err(ApiError::conflict(
                    "workflow execution storage is ambiguous; current outcome is unknown",
                ));
            }
            let collection = directory
                .path
                .parent()
                .ok_or_else(|| ApiError::conflict("workflow execution storage is invalid"))?;
            Some(
                rupu_orchestrator::runs::RunStore::new(collection.to_path_buf())
                    .managed_execution_status(
                        &context.global_dir,
                        &record.owner.target,
                        &record.owner,
                    )
                    .map_err(|error| ApiError::conflict(error.to_string()))?,
            )
        } else {
            None
        };
        Ok(Json(IntentView {
            schema: "rupu.managed_intent.v1",
            instance_id: context.instance_id,
            generation: context.generation,
            launch_id: context.launch_id,
            record,
            execution_status,
        }))
    })
    .await
}

async fn fence(
    State(state): State<AppState>,
    Query(query): Query<StatusQuery>,
    Json(body): Json<FenceBody>,
) -> ApiResult<Json<DrainView>> {
    super::config::require_writable_to(&state, "fencing managed work")?;
    require_managed_producers(&state)?;
    let context = context(&state, query.host.as_deref())?;
    body.binding.check(&context)?;
    let cache = state.managed_drain_scan.clone();
    let uncovered = uncovered_producers(&state);
    crate::api::runs::blocking(move || {
        let inventory = context
            .fence_if_revision(body.expected_revision)
            .map_err(io_error)?;
        Ok(Json(view(&context, inventory, &cache, uncovered)))
    })
    .await
}

#[derive(Serialize)]
struct StopResponse {
    shutdown_requested: bool,
    scope: &'static str,
    excluded_scopes: &'static [&'static str],
    launch_id: String,
    generation: u64,
}

/// Ask this authenticated process to finish serving. The durable admission
/// fence remains closed while final evidence is checked and the process-local
/// shutdown token is signalled. A restarted app needs no saved-PID signal.
async fn stop(
    State(state): State<AppState>,
    Query(query): Query<StatusQuery>,
    Json(body): Json<FenceBody>,
) -> ApiResult<Json<StopResponse>> {
    super::config::require_writable_to(&state, "stopping this managed runtime")?;
    require_managed_producers(&state)?;
    let context = context(&state, query.host.as_deref())?;
    body.binding.check(&context)?;
    let shutdown = state.managed_shutdown.clone().ok_or_else(|| {
        ApiError::not_available("this runtime has no process-local shutdown authority")
    })?;
    let cache = state.managed_drain_scan.clone();
    let complete_producers = uncovered_producers(&state).is_empty();
    super::runs::blocking(move || {
        request_shutdown(
            &context,
            body.expected_revision,
            &cache,
            complete_producers,
            &shutdown,
        )?;
        Ok(Json(StopResponse {
            shutdown_requested: true,
            scope: "recorded_local_managed_work",
            excluded_scopes: EXCLUDED_SCOPES,
            launch_id: context.launch_id,
            generation: context.generation,
        }))
    })
    .await
}

fn request_shutdown(
    context: &Context,
    expected_revision: u64,
    cache: &Cache,
    complete_producers: bool,
    shutdown: &tokio_util::sync::CancellationToken,
) -> ApiResult<()> {
    context
        .with_fenced_revision(expected_revision, |snapshot| {
            // No nested journal acquisition: a completed receipt is a pure cache
            // read bound to this exact fenced revision and invalidation generation.
            if !stop_inventory_ready(snapshot, complete_producers)
                || cache.completed_receipt(context, snapshot).is_none()
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "managed work has not been completely and authoritatively observed as drained",
                ));
            }
            shutdown.cancel();
            Ok(())
        })
        .map_err(io_error)
}

#[derive(Serialize)]
struct CancelResponse {
    intent_id: String,
    outcome: &'static str,
    terminal_observed: bool,
}

async fn cancel(
    State(state): State<AppState>,
    Query(query): Query<StatusQuery>,
    Json(body): Json<CancelBody>,
) -> ApiResult<Json<CancelResponse>> {
    super::config::require_writable_to(&state, "cancelling managed work")?;
    require_managed_producers(&state)?;
    let context = context(&state, query.host.as_deref())?;
    body.binding.check(&context)?;
    let cache = state.managed_drain_scan.clone();
    crate::api::runs::blocking(move || {
        let result = cancel_exact(&context, body.owner);
        // A parked business-record update need not change its already-terminal
        // execution receipt. Requalify after every attempt, including an error
        // after a durable marker was accepted.
        cache.invalidate();
        result
    })
    .await
    .map(Json)
}

fn cancel_exact(context: &Context, owner: OwnerStamp) -> ApiResult<CancelResponse> {
    // The owner is an exact persisted capability, not a caller-supplied path.
    // Locking it validates every field against the durable intent.
    {
        let _owner = context.lock_owner(&owner).map_err(io_error)?;
    }
    if !current_snapshot(context, 1)?.fenced {
        return Err(ApiError::conflict(
            "review and fence managed admissions before cancelling",
        ));
    }
    match owner.kind.as_str() {
        "session_turn" | "session_compaction" => {
            let (session, run) = owner
                .target
                .split_once('/')
                .ok_or_else(|| ApiError::conflict("recorded session target is invalid"))?;
            super::runs::validate_id(session)?;
            super::runs::validate_id(run)?;
            context.request_cancel(&owner).map_err(io_error)?;
            use rupu_runtime::session_pending_cancel::{request, PendingCancelResult};
            let pending = request(&context.global_dir, session, run, &owner)
                .map_err(|e| ApiError::conflict(e.to_string()))?;
            let (outcome, terminal_observed) = match pending {
                PendingCancelResult::Cancelled | PendingCancelResult::AlreadyCancelled => {
                    ("queued_turn_cancelled", true)
                }
                PendingCancelResult::AlreadyClaimed | PendingCancelResult::NotFound => {
                    // Active cancellation remains exact-run and cooperative.
                    // An absent queue record is never evidence of completion.
                    match rupu_runtime::session_cancel::request(
                        &context.global_dir.join("sessions").join(session),
                        run,
                        rupu_launch::proc::process_alive,
                    ) {
                        Ok(_) => ("active_turn_cancel_requested", false),
                        Err(error) => {
                            // The exact durable marker is already accepted.
                            // A claimed turn can be between dequeue and control
                            // publication; its managed watcher observes the same
                            // marker when execution begins. Never report this
                            // accepted request as a failed mutation or terminal.
                            tracing::debug!(%error, "managed cancellation awaits active turn control");
                            ("durable_cancel_requested", false)
                        }
                    }
                }
            };
            Ok(CancelResponse {
                intent_id: owner.intent_id,
                outcome,
                terminal_observed,
            })
        }
        "workflow_run"
            if context
                .intent_record(&owner.intent_id)
                .map_err(io_error)?
                .state
                == rupu_runtime::managed_work::IntentState::Terminal =>
        {
            // A parked workflow has no active execution monitor. Cancel its
            // exact current business record under the run store's strict
            // claim/resume lock; never fall through to PID-based cancellation.
            let record = context.intent_record(&owner.intent_id).map_err(io_error)?;
            let mut roots = record.storage_roots.iter().filter(|root| {
                root.kind == "execution"
                    && root.path.file_name().and_then(|name| name.to_str())
                        == Some(owner.target.as_str())
            });
            let directory = roots.next().ok_or_else(|| {
                ApiError::conflict("parked workflow execution storage is missing")
            })?;
            if roots.next().is_some() {
                return Err(ApiError::conflict(
                    "parked workflow execution storage is ambiguous",
                ));
            }
            let collection = directory.path.parent().ok_or_else(|| {
                ApiError::conflict("parked workflow execution storage is invalid")
            })?;
            let store = rupu_orchestrator::runs::RunStore::new(collection.to_path_buf());
            let outcome = store
                .cancel_managed_parked(
                    &context.global_dir,
                    &owner.target,
                    &owner,
                    chrono::Utc::now(),
                )
                .map_err(|error| ApiError::conflict(error.to_string()))?;
            Ok(CancelResponse {
                intent_id: owner.intent_id,
                outcome: match outcome {
                    rupu_orchestrator::runs::ManagedParkedCancelOutcome::Cancelled => {
                        "parked_workflow_cancelled"
                    }
                    rupu_orchestrator::runs::ManagedParkedCancelOutcome::AlreadyCancelled => {
                        "parked_workflow_already_cancelled"
                    }
                },
                terminal_observed: true,
            })
        }
        "agent_run"
        | "workflow_run"
        | "agentiflow_run"
        | "agent_process"
        | "workflow_process"
        | "agentiflow_process"
        | "definition_generation"
        | "mcp_call"
        | "command_supervisor"
        | "session_compaction_process" => {
            // Actual execution monitors this exact durable intent (and its
            // validated ancestor chain). A process or model may still be
            // unwinding after this acknowledgement; status observes that
            // separately. This sends no process signal.
            context.request_cancel(&owner).map_err(io_error)?;
            Ok(CancelResponse {
                intent_id: owner.intent_id,
                outcome: "cooperative_cancel_requested",
                terminal_observed: false,
            })
        }
        _ => Err(ApiError::not_available(
            "this recorded producer does not yet expose cooperative managed cancellation",
        )),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    const LAUNCH: &str = "352b0b5b-8851-4c1c-9c91-5c347bdc2f18";

    struct NoLaunch;
    #[async_trait::async_trait]
    impl crate::launcher::RunLauncher for NoLaunch {
        fn supports_managed_admission(&self) -> bool {
            true
        }
        async fn launch(
            &self,
            _: crate::launcher::LaunchRequest,
        ) -> Result<String, crate::launcher::LaunchError> {
            panic!("managed drain must never launch work")
        }
    }

    fn fixture() -> (tempfile::TempDir, AppState, Context) {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        let mut state = AppState::new(temp.path().to_path_buf(), Default::default());
        state.bind = "127.0.0.1:12345".into();
        state.token_set = true;
        state.managed_runtime =
            Some(crate::managed_runtime::ManagedProcessIdentity::from_launch_id(LAUNCH).unwrap());
        state.managed_work = Some(context.clone());
        state.launcher = Some(std::sync::Arc::new(NoLaunch));
        (temp, state, context)
    }

    fn binding(context: &Context) -> Binding {
        Binding {
            expected_instance_id: context.instance_id.clone(),
            expected_generation: context.generation,
            expected_launch_id: context.launch_id.clone(),
        }
    }

    #[tokio::test]
    async fn exact_parked_workflow_cancel_uses_archived_owner_and_refuses_replaced_sidecar() {
        let (_temp, state, context) = fixture();
        let id = "run_parked_api";
        let dir = context.global_dir.join("runs").join(id);
        let record: rupu_orchestrator::runs::RunRecord =
            serde_json::from_value(serde_json::json!({
                "id":id, "workflow_name":"parked-fixture", "status":"paused", "inputs":{},
                "workspace_id":"fixture", "workspace_path":context.global_dir,
                "transcript_dir":dir, "started_at":chrono::Utc::now(), "customer":null
            }))
            .unwrap();
        state
            .run_store
            .create(record, "name: parked-fixture\nsteps: []\n")
            .unwrap();
        let owner = {
            let mut guard = context.begin("workflow_run", id).unwrap();
            guard.record_storage_root("execution", &dir).unwrap();
            let owner = guard.stamp().clone();
            guard.terminal("completed").unwrap();
            owner
        };
        context.fence().unwrap();
        rupu_runtime::managed_execution::write_owner(&dir, None).unwrap();
        let stale = cancel(
            State(state.clone()),
            Query(StatusQuery::default()),
            Json(CancelBody {
                binding: binding(&context),
                owner: owner.clone(),
            }),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(stale.0, StatusCode::CONFLICT);
        assert_eq!(
            state.run_store.load(id).unwrap().status,
            rupu_orchestrator::runs::RunStatus::Paused
        );
        rupu_runtime::managed_execution::write_owner(&dir, Some(&owner)).unwrap();
        let Json(before) = intent(
            State(state.clone()),
            Path(owner.intent_id.clone()),
            Query(StatusQuery::default()),
        )
        .await
        .unwrap();
        assert_eq!(
            before.execution_status.unwrap().status,
            rupu_orchestrator::runs::RunStatus::Paused
        );

        let result = cancel(
            State(state.clone()),
            Query(StatusQuery::default()),
            Json(CancelBody {
                binding: binding(&context),
                owner: owner.clone(),
            }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(result.outcome, "parked_workflow_cancelled");
        assert!(result.terminal_observed);
        assert_eq!(
            state.run_store.load(id).unwrap().status,
            rupu_orchestrator::runs::RunStatus::Cancelled
        );
        // Model a lost POST response: read the current record without sending
        // another cancellation. The archived execution was already terminal.
        let Json(after) = intent(
            State(state.clone()),
            Path(owner.intent_id.clone()),
            Query(StatusQuery::default()),
        )
        .await
        .unwrap();
        let status = after.execution_status.unwrap();
        assert!(status.owner_matches);
        assert_eq!(status.status, rupu_orchestrator::runs::RunStatus::Cancelled);
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            serde_json::json!({"status":"cancelled","owner_matches":true})
        );
        rupu_runtime::managed_execution::write_owner(&dir, None).unwrap();
        let stale_read = intent(
            State(state.clone()),
            Path(owner.intent_id.clone()),
            Query(StatusQuery::default()),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(stale_read.0, StatusCode::CONFLICT);
        rupu_runtime::managed_execution::write_owner(&dir, Some(&owner)).unwrap();
        let repeated = cancel_exact(&context, owner).unwrap();
        assert_eq!(repeated.outcome, "parked_workflow_already_cancelled");
        assert!(repeated.terminal_observed);
    }

    #[test]
    fn process_identity_alone_and_remote_selection_never_grant_drain() {
        let (_temp, mut state, _) = fixture();
        assert!(context(&state, Some("remote")).is_err());
        state.managed_work = None;
        assert!(context(&state, None).is_err());
    }

    #[tokio::test]
    async fn installed_untracked_launcher_is_visible_but_cannot_fence() {
        struct LegacyLauncher;
        #[async_trait::async_trait]
        impl crate::launcher::RunLauncher for LegacyLauncher {
            async fn launch(
                &self,
                _: crate::launcher::LaunchRequest,
            ) -> Result<String, crate::launcher::LaunchError> {
                unreachable!()
            }
        }
        let (_temp, mut state, context) = fixture();
        state.launcher = Some(std::sync::Arc::new(LegacyLauncher));
        let before = context.snapshot(10).unwrap();
        let Json(review) = status(State(state.clone()), Query(StatusQuery::default()))
            .await
            .unwrap();
        assert!(review.uncovered_producers.contains(&"workflow_launcher"));
        assert!(!review.producer_coverage_complete);
        assert!(!review.safe_to_stop);
        assert!(!enabled(&state));
        let error = fence(
            State(state),
            Query(StatusQuery::default()),
            Json(FenceBody {
                binding: binding(&context),
                expected_revision: before.revision,
            }),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(error.0, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(context.snapshot(10).unwrap().revision, before.revision);
    }

    #[test]
    fn different_process_launch_cannot_borrow_admission_authority() {
        let (_temp, mut state, _) = fixture();
        state.managed_runtime = Some(
            crate::managed_runtime::ManagedProcessIdentity::from_launch_id(
                "452b0b5b-8851-4c1c-9c91-5c347bdc2f18",
            )
            .unwrap(),
        );
        assert!(context(&state, None).is_err());
        assert!(!enabled(&state));
    }

    #[test]
    fn unauthenticated_or_externally_listening_runtime_is_refused() {
        let (_temp, mut state, _) = fixture();
        state.token_set = false;
        assert!(context(&state, None).is_err());
        state.token_set = true;
        state.bind = "0.0.0.0:12345".into();
        assert!(context(&state, None).is_err());
    }

    #[tokio::test]
    async fn stale_runtime_binding_cannot_fence_current_generation() {
        let (_temp, state, context) = fixture();
        let before = context.snapshot(10).unwrap();
        let mut stale = binding(&context);
        stale.expected_generation += 1;
        let error = fence(
            State(state),
            Query(StatusQuery::default()),
            Json(FenceBody {
                binding: stale,
                expected_revision: before.revision,
            }),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(error.0, StatusCode::CONFLICT);
        let after = context.snapshot(10).unwrap();
        assert!(!after.fenced);
        assert_eq!(before.revision, after.revision);
    }

    #[tokio::test]
    async fn read_only_deployment_cannot_fence_or_cancel() {
        let (_temp, mut state, context) = fixture();
        state.launcher = None;
        let owner = {
            let guard = context.begin("agent_run", "run_one").unwrap();
            guard.stamp().clone()
        };
        let before = context.snapshot(10).unwrap();
        let error = fence(
            State(state.clone()),
            Query(StatusQuery::default()),
            Json(FenceBody {
                binding: binding(&context),
                expected_revision: before.revision,
            }),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(error.0, StatusCode::NOT_IMPLEMENTED);
        let error = cancel(
            State(state),
            Query(StatusQuery::default()),
            Json(CancelBody {
                binding: binding(&context),
                owner: owner.clone(),
            }),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(error.0, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(context.snapshot(10).unwrap().revision, before.revision);
        assert!(!context.cancel_requested(&owner).unwrap());
    }

    #[tokio::test]
    async fn exact_terminal_receipt_survives_disappearance_from_inventory() {
        let (_temp, state, context) = fixture();
        let owner = {
            let guard = context.begin("agent_run", "run_receipt").unwrap();
            guard.stamp().clone()
        };
        context.finish(&owner, "completed").unwrap();
        assert!(context.snapshot(10).unwrap().entries.is_empty());
        let Json(receipt) = intent(
            State(state.clone()),
            Path(owner.intent_id.clone()),
            Query(StatusQuery::default()),
        )
        .await
        .unwrap();
        assert_eq!(receipt.record.owner, owner);
        assert_eq!(
            receipt.record.state,
            rupu_runtime::managed_work::IntentState::Terminal
        );
        assert_eq!(receipt.record.outcome.as_deref(), Some("completed"));
        let error = intent(
            State(state),
            Path("intent_missing".into()),
            Query(StatusQuery::default()),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(error.0, StatusCode::NOT_FOUND);
    }

    #[test]
    fn only_current_complete_qualification_requests_process_shutdown() {
        let (_temp, _state, context) = fixture();
        let cache = Cache::default();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let snapshot = context.fence().unwrap();
        assert!(request_shutdown(&context, snapshot.revision, &cache, true, &shutdown).is_err());
        assert!(!shutdown.is_cancelled());
        for _ in 0..100 {
            let review = view(&context, snapshot.clone(), &cache, Vec::new());
            if review.safe_to_stop {
                break;
            }
        }
        assert!(cache.completed_receipt(&context, &snapshot).is_some());
        assert!(
            request_shutdown(&context, snapshot.revision + 1, &cache, true, &shutdown).is_err()
        );
        assert!(request_shutdown(&context, snapshot.revision, &cache, false, &shutdown).is_err());
        assert!(!shutdown.is_cancelled());
        request_shutdown(&context, snapshot.revision, &cache, true, &shutdown).unwrap();
        assert!(shutdown.is_cancelled());
        let another = tokio_util::sync::CancellationToken::new();
        cache.invalidate();
        assert!(request_shutdown(&context, snapshot.revision, &cache, true, &another).is_err());
        assert!(!another.is_cancelled());
    }

    #[tokio::test]
    async fn incomplete_scope_never_signals_process_local_shutdown() {
        let (_temp, mut state, context) = fixture();
        let shutdown = tokio_util::sync::CancellationToken::new();
        state.managed_shutdown = Some(shutdown.clone());
        let fenced = context.fence().unwrap();
        let error = stop(
            State(state),
            Query(StatusQuery::default()),
            Json(FenceBody {
                binding: binding(&context),
                expected_revision: fenced.revision,
            }),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(error.0, StatusCode::CONFLICT);
        assert!(!shutdown.is_cancelled());
    }

    #[tokio::test]
    async fn router_requires_authentication_before_managed_work_is_visible() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let (_temp, state, _context) = fixture();
        let app = crate::server::router(state, Some("managed-test-token".into()));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/managed-runtime/drain")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn superseded_control_plane_cannot_review_a_new_launch_as_its_own() {
        let (temp, state, _context) = fixture();
        let next = Context::activate(temp.path(), "452b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let error = status(State(state), Query(StatusQuery::default()))
            .await
            .err()
            .unwrap();
        assert_eq!(error.0, StatusCode::CONFLICT);
        assert!(!next.snapshot(10).unwrap().fenced);
    }

    #[tokio::test]
    async fn fence_stops_admission_but_empty_journal_does_not_authorize_service_stop() {
        let (_temp, state, context) = fixture();
        let transcripts = context.global_dir.join("transcripts");
        std::fs::create_dir_all(&transcripts).unwrap();
        std::fs::write(
            transcripts.join("run_unknown.meta.json"),
            br#"{"run_id":"run_unknown"}"#,
        )
        .unwrap();
        let before = context.snapshot(10).unwrap();
        let Json(result) = fence(
            State(state),
            Query(StatusQuery::default()),
            Json(FenceBody {
                binding: binding(&context),
                expected_revision: before.revision,
            }),
        )
        .await
        .unwrap();
        assert!(result.inventory.fenced);
        assert!(!result.safe_to_stop);
        assert!(result.producer_coverage_complete);
        assert!(context.begin("agent_process", "run_late").is_err());
    }

    #[test]
    fn only_instrumented_authenticated_local_runtime_advertises_drain() {
        let (_temp, mut state, _context) = fixture();
        assert!(!enabled(&state));
        state.managed_shutdown = Some(tokio_util::sync::CancellationToken::new());
        assert!(enabled(&state));
        state.managed_mcp_catalog = Some(false);
        assert!(!enabled(&state));
        state.managed_mcp_catalog = Some(true);
        assert!(enabled(&state));
        state.token_set = false;
        assert!(!enabled(&state));
        state.token_set = true;
        state.bind = "0.0.0.0:12345".into();
        assert!(!enabled(&state));
        state.bind = "127.0.0.1:12345".into();
        state.launcher = None;
        assert!(!enabled(&state));
    }

    #[tokio::test]
    async fn authenticated_fence_cancel_and_fresh_proof_requests_only_this_shutdown() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use serde_json::{json, Value};
        use tower::ServiceExt;
        async fn request(
            app: &Router,
            method: &str,
            uri: &str,
            body: Value,
        ) -> (StatusCode, Value) {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("Authorization", "Bearer managed-test-token")
                        .header("Content-Type", "application/json")
                        .body(if method == "GET" {
                            Body::empty()
                        } else {
                            Body::from(serde_json::to_vec(&body).unwrap())
                        })
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }
        let (_temp, mut state, context) = fixture();
        let shutdown = tokio_util::sync::CancellationToken::new();
        state.managed_shutdown = Some(shutdown.clone());
        assert!(enabled(&state));
        let app = crate::server::router(state, Some("managed-test-token".into()));
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let signal = entered.clone();
        let task = tokio::spawn(rupu_runtime::managed_work::scope(
            Some(context.clone()),
            rupu_runtime::managed_operation::run_bounded("mcp_call", async move {
                signal.notify_one();
                std::future::pending::<()>().await;
            }),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        let snapshot = context.snapshot(256).unwrap();
        let owner = snapshot.entries[0].owner.clone();
        let binding = json!({"expected_instance_id":context.instance_id,
            "expected_generation":context.generation,"expected_launch_id":context.launch_id});
        let (code, fenced) = request(
            &app,
            "POST",
            "/api/managed-runtime/drain/fence",
            json!({"binding":binding,"expected_revision":snapshot.revision}),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(fenced["safe_to_stop"], false);
        assert!(context.begin("agent_run", "run_after_fence").is_err());
        let (code, _) = request(
            &app,
            "POST",
            "/api/managed-runtime/drain/cancel",
            json!({"binding":binding,"owner":owner}),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(ended.kind(), std::io::ErrorKind::Interrupted);
        let ready = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let (code, value) =
                    request(&app, "GET", "/api/managed-runtime/drain", Value::Null).await;
                assert_eq!(code, StatusCode::OK);
                if value["safe_to_stop"] == true {
                    break value;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!shutdown.is_cancelled());
        let (code, _) = request(
            &app,
            "POST",
            "/api/managed-runtime/drain/stop",
            json!({"binding":binding,"expected_revision":snapshot.revision}),
        )
        .await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert!(!shutdown.is_cancelled());
        let (code, stopped) = request(
            &app,
            "POST",
            "/api/managed-runtime/drain/stop",
            json!({"binding":binding,"expected_revision":ready["inventory"]["revision"]}),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(stopped["shutdown_requested"], true);
        assert_eq!(stopped["scope"], "recorded_local_managed_work");
        assert!(shutdown.is_cancelled());
    }

    #[test]
    fn cancellation_before_active_control_is_still_durably_acknowledged() {
        let (_temp, _state, context) = fixture();
        let owner = {
            let mut guard = context
                .begin("session_turn", "session_one/run_one")
                .unwrap();
            guard.set_running(Some(std::process::id())).unwrap();
            guard.stamp().clone()
        };
        context.fence().unwrap();
        let response = cancel_exact(&context, owner.clone()).unwrap();
        assert_eq!(response.outcome, "durable_cancel_requested");
        assert!(!response.terminal_observed);
        assert!(context.cancel_requested(&owner).unwrap());
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
    }

    #[test]
    fn tampered_owner_never_targets_arbitrary_run() {
        let (_temp, _state, context) = fixture();
        let mut owner = {
            let guard = context
                .begin("session_turn", "session_one/run_one")
                .unwrap();
            guard.stamp().clone()
        };
        context.fence().unwrap();
        owner.target = "session_two/run_two".into();
        assert!(cancel_exact(&context, owner).is_err());
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
    }
}
