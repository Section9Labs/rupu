//! `LocalHostConnector` — local (host[0]) implementation of [`HostConnector`].
//!
//! Delegates control operations to the per-capability port traits
//! (`RunLauncher`, `AgentLauncher`, `SessionStarter`, `SessionSender`) and
//! reads run state from the in-process `RunStore`. List / detail methods call
//! the shared builders in `crate::api::runs` so the JSON shape is identical to
//! what the HTTP API serves.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use rupu_orchestrator::{
    runs::{CancelError, PauseError, RunStore},
    ApprovalError, RunStoreError,
};
use rupu_runtime::services::operator::{MessagesView, OperatorSendReply, ViewQuery};
use rupu_runtime::{AutoflowHistoryStore, AutoflowHistoryStoreError};

use crate::{
    agent_launcher::{AgentLaunchRequest, AgentLauncher},
    api::runs::{query_run_detail, query_run_rows},
    host::connector::{
        blocking_host, open_run_events_tail, read_transcript_file, EventByteStream,
        HostCapabilities, HostConnector, HostConnectorError, HostInfo, OperatorMessageRequest,
        RunKind, RunListQuery, RunStartEvidence,
    },
    host::messages,
    host::skill_ship::{ShipOutcome, SkillBundle},
    host::workspace_stage::{collect_from_dir, discard_from_dir, stage_to_dir},
    launcher::{LaunchRequest, RunLauncher},
    session_sender::{SendMessageRequest, SessionSender},
    session_starter::{SessionStartRequest, SessionStarter},
};

// ── Struct ────────────────────────────────────────────────────────────────────

/// Host[0] connector — backed entirely by in-process ports and the local
/// `RunStore`. No network calls; always reachable.
pub struct LocalHostConnector {
    launcher: Option<Arc<dyn RunLauncher>>,
    agent_launcher: Option<Arc<dyn AgentLauncher>>,
    session_starter: Option<Arc<dyn SessionStarter>>,
    session_sender: Option<Arc<dyn SessionSender>>,
    run_store: Arc<RunStore>,
    /// Global rupu directory (e.g. `~/.rupu` or the project-level dir). Workspace
    /// staging scratch dirs live under `<global_dir>/workspace-sync/`.
    global_dir: PathBuf,
    pricing: rupu_config::PricingConfig,
    /// Pricing per customer (global + that customer's layer; work with no
    /// customer at the global pricing, re-read when `config.toml` changes) —
    /// what run-list rows are priced with. `pricing` is its fallback for a
    /// global file that does not parse.
    customer_pricing: Arc<crate::customers::CustomerPricing>,
    /// Optional fleet-inventory port. `None` in a read-only `rupu cp` (no
    /// adapter is installed without `cp serve`), which is why every field it
    /// feeds is `Option` — absent means unreported, not zero.
    inventory: Option<Arc<dyn crate::fleet_inventory::FleetInventory>>,
}

impl LocalHostConnector {
    /// Create a new local connector. Pass `None` for any capability that is not
    /// available; the corresponding `HostConnector` methods will return
    /// `HostConnectorError::Invalid` when called.
    pub fn new(
        launcher: Option<Arc<dyn RunLauncher>>,
        agent_launcher: Option<Arc<dyn AgentLauncher>>,
        session_starter: Option<Arc<dyn SessionStarter>>,
        session_sender: Option<Arc<dyn SessionSender>>,
        run_store: Arc<RunStore>,
        global_dir: PathBuf,
    ) -> Self {
        Self {
            launcher,
            agent_launcher,
            session_starter,
            session_sender,
            run_store,
            customer_pricing: Arc::new(crate::customers::CustomerPricing::new(
                global_dir.clone(),
                rupu_config::PricingConfig::default(),
            )),
            global_dir,
            pricing: rupu_config::PricingConfig::default(),
            inventory: None,
        }
    }

    /// Override the pricing configuration used for usage summaries.
    pub fn with_pricing(mut self, pricing: rupu_config::PricingConfig) -> Self {
        self.customer_pricing = Arc::new(crate::customers::CustomerPricing::new(
            self.global_dir.clone(),
            pricing.clone(),
        ));
        self.pricing = pricing;
        self
    }

    /// Install the fleet-inventory port (or clear it with `None`). `cp serve`
    /// calls this; a read-only `rupu cp` does not, and then the provider- and
    /// SCM-backed strip segments correctly report nothing.
    pub fn with_inventory(
        mut self,
        inventory: Option<Arc<dyn crate::fleet_inventory::FleetInventory>>,
    ) -> Self {
        self.inventory = inventory;
        self
    }
}

// ── Error mapping helpers ─────────────────────────────────────────────────────

fn map_approval_err(run_id: &str, e: ApprovalError) -> HostConnectorError {
    match e {
        ApprovalError::NotFound(_) => HostConnectorError::NotFound(run_id.to_string()),
        other => HostConnectorError::Invalid(other.to_string()),
    }
}

fn map_store_err(run_id: &str, e: RunStoreError) -> HostConnectorError {
    match e {
        RunStoreError::NotFound(_) => HostConnectorError::NotFound(run_id.to_string()),
        other => HostConnectorError::Invalid(other.to_string()),
    }
}

fn map_cancel_err(run_id: &str, e: CancelError) -> HostConnectorError {
    match e {
        CancelError::NotFound(_) => HostConnectorError::NotFound(run_id.to_string()),
        other => HostConnectorError::Invalid(other.to_string()),
    }
}

fn map_pause_err(run_id: &str, e: PauseError) -> HostConnectorError {
    match e {
        PauseError::NotFound(_) => HostConnectorError::NotFound(run_id.to_string()),
        other => HostConnectorError::Invalid(other.to_string()),
    }
}

// ── Trait impl ────────────────────────────────────────────────────────────────

#[async_trait::async_trait]
impl HostConnector for LocalHostConnector {
    fn managed_local_execution_is_independent(&self) -> bool {
        self.agent_launcher
            .as_ref()
            .is_some_and(|launcher| launcher.independently_admits_managed_execution())
    }

    async fn info(&self) -> Result<HostInfo, HostConnectorError> {
        Ok(HostInfo {
            reachable: true,
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            capabilities: HostCapabilities::default(),
        })
    }

    /// When the agent launcher does (`cp serve`'s subprocess launcher).
    fn honours_supplied_run_id(&self) -> bool {
        self.agent_launcher
            .as_ref()
            .is_some_and(|l| l.honours_supplied_run_id())
    }

    async fn launch_run(&self, req: LaunchRequest) -> Result<String, HostConnectorError> {
        let launcher = self.launcher.as_ref().ok_or_else(|| {
            HostConnectorError::Invalid("no run launcher configured for this host".to_string())
        })?;
        launcher
            .launch(req)
            .await
            .map_err(|e| HostConnectorError::Invalid(e.to_string()))
    }

    async fn launch_agent(&self, req: AgentLaunchRequest) -> Result<String, HostConnectorError> {
        let launcher = self.agent_launcher.as_ref().ok_or_else(|| {
            HostConnectorError::Invalid("no agent launcher configured for this host".to_string())
        })?;
        launcher
            .launch(req)
            .await
            .map_err(|e| HostConnectorError::Invalid(e.to_string()))
    }

    /// `host: local` runs where its skills are installed; nothing is packed.
    async fn ship_skills(&self, _: &SkillBundle) -> Result<ShipOutcome, HostConnectorError> {
        Ok(ShipOutcome::NotNeeded)
    }

    async fn start_session(&self, req: SessionStartRequest) -> Result<String, HostConnectorError> {
        let starter = self.session_starter.as_ref().ok_or_else(|| {
            HostConnectorError::Invalid("no session starter configured for this host".to_string())
        })?;
        if req.project_notes.is_some() && !starter.supports_initial_project_notes() {
            return Err(HostConnectorError::Unsupported(
                "initial project notes are unsupported by this starter".into(),
            ));
        }
        starter
            .start(req)
            .await
            .map_err(|e| HostConnectorError::Invalid(e.to_string()))
    }

    async fn send_session_turn(
        &self,
        req: SendMessageRequest,
    ) -> Result<String, HostConnectorError> {
        let sender = self.session_sender.as_ref().ok_or_else(|| {
            HostConnectorError::Invalid("no session sender configured for this host".to_string())
        })?;
        sender
            .send(req)
            .await
            .map_err(|e| HostConnectorError::Invalid(e.to_string()))
    }

    async fn list_runs(
        &self,
        params: RunListQuery,
    ) -> Result<Vec<serde_json::Value>, HostConnectorError> {
        let workflow_only = params.kind == RunKind::Workflow;
        let store = Arc::clone(&self.run_store);
        let customer_pricing = Arc::clone(&self.customer_pricing);
        let global = self.global_dir.clone();
        // Store reads + the usage fold run on the blocking pool.
        let rows = blocking_host(move || {
            // Each row carries its customer (recorded, else — a legacy run —
            // derived from the workspace's current assignment) and is priced
            // per customer. Unfiltered: an unreadable assignment omits that
            // row's customer keys rather than failing the listing.
            let mut lookup =
                crate::customers::CustomerLookup::new(rupu_workspace::CustomerStore::new(&global));
            let mut prices = crate::customers::PricingMemo::new(&customer_pricing);
            let mut rows = query_run_rows(
                &store,
                params.offset,
                params.limit,
                params.lifecycle.as_deref(),
                workflow_only,
                None, // local host shows all runs regardless of worker_id
                &mut prices,
                // `RunListQuery` (the cross-host connector protocol) carries no
                // since/until — a remote-per-gate style contract extension is
                // out of scope for this task (perf & interaction arc, Plan 5
                // Task 5); the CP's own `/api/runs/workflows` handler applies
                // date-range filtering directly for its "host=local" fast path
                // instead of routing through this trait method at all (see
                // `api::runs::list_workflow_runs`).
                &crate::pagination::DateRangeQuery::default(),
                crate::api::runs::RowCustomers {
                    lookup: Some(&mut lookup),
                    filter: None,
                    unreportable: None,
                },
            )
            .map_err(crate::api::runs::RunRowsError::into_host)?;
            // An autoflow row's issue link and PR come from this host's
            // claim store, read once per listing.
            let claims = crate::api::autoflow_claims::ClaimIndex::load(&global);
            for r in &mut rows {
                claims.apply(r);
            }
            Ok(rows)
        })
        .await?;
        // Convert typed rows to Value so the trait's return type is uniform
        // across local and HTTP connectors.
        rows.iter()
            .map(|r| {
                serde_json::to_value(r).map_err(|e| HostConnectorError::Invalid(e.to_string()))
            })
            .collect()
    }

    async fn get_run(&self, run_id: &str) -> Result<serde_json::Value, HostConnectorError> {
        let store = Arc::clone(&self.run_store);
        let customer_pricing = Arc::clone(&self.customer_pricing);
        let global = self.global_dir.clone();
        let run_id = run_id.to_string();
        blocking_host(move || {
            let mut lookup =
                crate::customers::CustomerLookup::new(rupu_workspace::CustomerStore::new(&global));
            let mut prices = crate::customers::PricingMemo::new(&customer_pricing);
            query_run_detail(&store, &run_id, &mut prices, Some(&mut lookup))
                .map_err(|e| map_store_err(&run_id, e))
        })
        .await
    }

    /// Local evidence that a launched run's process started: its transcript.
    ///
    /// `run_start_evidence` exists precisely because `get_run` above cannot
    /// answer this — it reads `run.json`, which a `rupu run <agent>` writes
    /// only after the agent has finished. `run_agent` creates the transcript
    /// and writes `RunStart` into it as its FIRST act, so the file is the
    /// early signal. A pure `stat`; no process is spawned.
    ///
    /// Honest about its own blind spot: when the transcripts directory itself
    /// is absent the answer is [`RunStartEvidence::Unknown`], not `NoTrace` —
    /// a run launched with a project-local `.rupu/transcripts/` writes
    /// somewhere this connector does not look, and reporting "no trace" for it
    /// would let a caller blame a launch that was fine.
    async fn run_start_evidence(&self, run_id: &str) -> RunStartEvidence {
        let dir = self.global_dir.join("transcripts");
        if !dir.is_dir() {
            return RunStartEvidence::Unknown;
        }
        match std::fs::metadata(dir.join(format!("{run_id}.jsonl"))) {
            Ok(m) if m.len() > 0 => RunStartEvidence::Started,
            _ => RunStartEvidence::NoTrace,
        }
    }

    // Task 5b-2b (spec §7): unlike the CP HTTP handlers (`api/runs.rs`),
    // this trait's `approve_run`/`reject_run` signature carries no gate id
    // — every `HostConnector` (SSH/HTTP/Tunnel too, not just this local
    // one) would need a matching wire-protocol change to thread one
    // through, and no remote per-gate approval protocol exists yet. This
    // connector's own body has never had independent gate-targeting logic
    // (it just forwards to the sole-gate `RunStore` calls), so it isn't
    // "independently" rejecting/approving a gate — it inherits the exact
    // same `gate_id: None` back-compat behavior
    // `RunStore::request_resume_approval`/`reject_gate` already guarantee.
    // Deliberately out of scope here; a cross-host per-gate protocol is a
    // separate, larger design (T5b-2b handoff).
    async fn approve_run(&self, run_id: &str, mode: &str) -> Result<(), HostConnectorError> {
        let mode_opt = (!mode.is_empty()).then(|| mode.to_string());
        let now = chrono::Utc::now();
        // TODO(task-5): replace hardcoded "connector" actor with identity from AppState
        // On the blocking pool: the gate methods take the run lock.
        let id = run_id.to_string();
        self.run_store
            .blocking(move |store| {
                store.request_resume_approval(&id, "connector", mode_opt.as_deref(), now, None)
            })
            .await
            .map(|_| ())
            .map_err(|e| map_approval_err(run_id, e))
    }

    async fn reject_run(
        &self,
        run_id: &str,
        reason: Option<&str>,
    ) -> Result<(), HostConnectorError> {
        let now = chrono::Utc::now();
        // A path-scoped rejection is a decision a runner applies (spec §7);
        // this asks the resume worker for one, as `approve_run` does. On the
        // blocking pool: the gate methods take the run lock.
        let (id, reason) = (run_id.to_string(), reason.unwrap_or("").to_string());
        self.run_store
            .blocking(move |store| {
                store.request_resume_rejection(&id, "connector", &reason, now, None)
            })
            .await
            .map(|_| ())
            .map_err(|e| map_approval_err(run_id, e))
    }

    async fn cancel_run(&self, run_id: &str) -> Result<(), HostConnectorError> {
        let now = chrono::Utc::now();
        // On the blocking pool: `cancel` waits (bounded) for the run lock.
        let id = run_id.to_string();
        self.run_store
            .blocking(move |store| store.cancel(&id, "connector", "Cancelled via connector", now))
            .await
            .map(|_| ())
            .map_err(|e| map_cancel_err(run_id, e))
    }

    /// Cooperatively pause a `Pending`/`Running` run.
    ///
    /// Flips the persisted status to `Paused` AND writes the pause marker so
    /// a *detached* `rupu workflow run <id>` subprocess (the shape `cp serve`
    /// launches) genuinely pauses: its marker poller trips the run's pause
    /// token, and the T2/T3 machinery stops at the next safe boundary. The
    /// status flip is done first (it validates the transition — a terminal or
    /// already-paused run is refused); the marker is only written once the
    /// flip succeeds.
    async fn pause_run(&self, run_id: &str) -> Result<(), HostConnectorError> {
        let now = chrono::Utc::now();
        // Under the run lock, on the blocking pool (its wait blocks the
        // thread): a cancel that lands meanwhile is refused, never
        // overwritten.
        let id = run_id.to_string();
        self.run_store
            .blocking(move |store| store.pause(&id, now))
            .await
            .map_err(|e| map_pause_err(run_id, e))?;
        // Deliver the pause to a detached run process via the marker.
        self.run_store
            .set_pause_marker(run_id)
            .map_err(|e| map_store_err(run_id, e))
    }

    /// Marker-only resume request for a `Paused` run — mirrors
    /// `approve_run`'s marker-only design. The background resume worker
    /// (spawned by `rupu cp serve`) picks it up via
    /// `RunStore::list_pending_resume` and re-enters `run_workflow` via a
    /// detached `rupu workflow resume <id>` subprocess. Callers (the CP API
    /// handler) gate this on `AppState.launcher` being configured, since
    /// without `cp serve` running there is no worker to consume the marker.
    async fn resume_run(&self, run_id: &str) -> Result<(), HostConnectorError> {
        let now = chrono::Utc::now();
        // Marker-only request: the background resume worker consumes it and
        // spawns a detached `rupu workflow resume <id>`. That subprocess is
        // the *race-free* place to clear the pause marker — it does so only
        // AFTER its duplicate-execution guard confirms the original process
        // has exited (`runner_pid` no longer live), so clearing the marker
        // can't un-pause an original that hasn't yet honored the pause.
        // On the blocking pool: the gate methods take the run lock.
        let id = run_id.to_string();
        self.run_store
            .blocking(move |store| store.request_resume_approval(&id, "connector", None, now, None))
            .await
            .map(|_| ())
            .map_err(|e| map_approval_err(run_id, e))
    }

    /// Move a terminal run into the archive scope. Delegates directly to
    /// `RunStore::archive`, which already enforces the terminal-status +
    /// not-already-archived guards (`RunStoreError::NotTerminal` /
    /// `AlreadyExists`, both mapped to `HostConnectorError::Invalid` by
    /// [`map_store_err`] — matching `pause_run`'s `Invalid → 409` mapping at
    /// the API layer).
    async fn archive_run(&self, run_id: &str) -> Result<(), HostConnectorError> {
        self.run_store
            .archive(run_id)
            .map_err(|e| map_store_err(run_id, e))
    }

    /// Move an archived run back to the active scope. Delegates directly to
    /// `RunStore::restore`.
    async fn restore_run(&self, run_id: &str) -> Result<(), HostConnectorError> {
        self.run_store
            .restore(run_id)
            .map_err(|e| map_store_err(run_id, e))
    }

    /// Permanently delete a run from either scope.
    ///
    /// Reuses [`crate::api::runs::delete_run_checked`] — the SAME
    /// non-terminal-active guard the HTTP handler's local branch enforces
    /// (`RunStore::delete` itself has no such guard; see its doc comment) —
    /// so this connector's delete and the handler's local delete never
    /// diverge on which runs may be removed.
    async fn delete_run(&self, run_id: &str) -> Result<(), HostConnectorError> {
        crate::api::runs::delete_run_checked(&self.run_store, run_id)
            .map_err(|e| map_store_err(run_id, e))
    }

    /// The run's own file: once the run is terminal, every line it wrote.
    async fn land_run_netflow(
        &self,
        _run_id: &str,
        _terminal: bool,
        _runs_root: &std::path::Path,
    ) -> Result<crate::host::connector::NetflowLanding, HostConnectorError> {
        Ok(crate::host::connector::NetflowLanding::NotNeeded)
    }
    async fn unit_coverage(
        &self,
        run_id: &str,
    ) -> Result<crate::host::connector::CoverageRead, HostConnectorError> {
        let bytes = crate::host::connector::mirror_unit_coverage(&self.run_store, run_id).await?;
        Ok(crate::host::connector::CoverageRead {
            bytes,
            complete: true,
        })
    }
    async fn pull_finding_artifact(
        &self,
        sha256: &str,
        dest: &std::path::Path,
        max_bytes: u64,
    ) -> Result<(), HostConnectorError> {
        crate::host::connector::validate_sha256(sha256)?;
        let src = rupu_coverage::report::ArtifactStore::new(
            self.global_dir.join("findings").join("artifacts"),
        )
        .blob_path(sha256);
        crate::host::connector::copy_blob_capped(&src, dest, max_bytes).await
    }

    async fn list_messages(
        &self,
        id: &str,
        q: ViewQuery,
    ) -> Result<MessagesView, HostConnectorError> {
        let global = self.global_dir.clone();
        let id = id.to_string();
        blocking_host(move || {
            messages::view(&global, &id, &q)
                .map_err(|e| messages::connector_error(e, HostConnectorError::Internal))
        })
        .await
    }

    /// Under the `[messaging]` caps of the global config as it is on disk
    /// now.
    async fn send_operator_message(
        &self,
        id: &str,
        msg: OperatorMessageRequest,
    ) -> Result<OperatorSendReply, HostConnectorError> {
        let global = self.global_dir.clone();
        let id = id.to_string();
        blocking_host(move || {
            let caps = rupu_runtime::services::messaging::caps(
                &crate::state::AppState::resolve_global_config(&global),
            );
            messages::send(&global, &id, msg, caps)
                .map_err(|e| messages::connector_error(e, HostConnectorError::Internal))
        })
        .await
    }

    async fn run_board(
        &self,
        id: &str,
    ) -> Result<rupu_runtime::services::board::BoardView, HostConnectorError> {
        let global = self.global_dir.clone();
        let id = id.to_string();
        blocking_host(move || {
            crate::api::board::local_run_board(&global, &id)
                .map_err(|e| messages::connector_error(e, HostConnectorError::Internal))
        })
        .await
    }

    async fn stream_run_events(&self, run_id: &str) -> Result<EventByteStream, HostConnectorError> {
        self.stream_run_events_after(run_id, 0).await
    }

    async fn stream_run_events_after(
        &self,
        run_id: &str,
        after: u64,
    ) -> Result<EventByteStream, HostConnectorError> {
        // Verify the run exists before opening the tail.
        self.run_store
            .load(run_id)
            .map_err(|e| map_store_err(run_id, e))?;

        open_run_events_tail(&self.run_store, run_id, after).await
    }

    async fn proxy_get_json(
        &self,
        _path_and_query: &str,
    ) -> Result<serde_json::Value, HostConnectorError> {
        Err(HostConnectorError::Invalid(
            "local host is served in-process".into(),
        ))
    }

    // SAFETY/CAVEAT: must not be called with untrusted paths — the HTTP
    // transcript handler enforces allowed_roots before reaching a connector;
    // this method does NOT. Do not resolve("local") + get_transcript with
    // user input.
    async fn get_transcript(&self, path: &str) -> Result<serde_json::Value, HostConnectorError> {
        read_transcript_file(path).await
    }

    /// Stage a packed workspace into a fresh scratch dir under the CP cache.
    ///
    /// Layout: `<global_dir>/workspace-sync/<ulid>/work` is the working dir; the
    /// stage-time baseline is persisted to a `baseline.json` sidecar one level up
    /// (OUTSIDE `work`, so `collect_workspace_delta`'s tree hash never sees it).
    async fn stage_workspace(&self, payload: Vec<u8>) -> Result<String, HostConnectorError> {
        stage_to_dir(&payload, &self.global_dir)
    }

    /// Reload the staged baseline, diff the working dir, and return the encoded
    /// delta. The scratch tree is removed (best-effort) before returning.
    async fn collect_workspace_delta(
        &self,
        working_dir: &str,
    ) -> Result<Vec<u8>, HostConnectorError> {
        collect_from_dir(working_dir, &self.global_dir)
    }

    /// Best-effort discard of a staged workspace scratch dir — called when the
    /// unit that consumed it failed between stage and collect (launch failure
    /// or poll timeout), so `collect_workspace_delta` never ran.
    async fn discard_workspace(&self, working_dir: &str) -> Result<(), HostConnectorError> {
        discard_from_dir(working_dir, &self.global_dir)
    }

    /// Build this host's dashboard contribution from the local `RunStore`,
    /// the autoflow cycle history, and the findings ledger — one round-trip,
    /// no per-panel calls (see `dashboard_summary.rs` module docs).
    async fn dashboard_summary(
        &self,
        range: crate::host::dashboard_summary::DashboardRange,
    ) -> Result<crate::host::dashboard_summary::DashboardSummary, HostConnectorError> {
        self.summary(range, None)
    }

    async fn dashboard_summary_for_customer(
        &self,
        range: crate::host::dashboard_summary::DashboardRange,
        customer: &crate::customers::CustomerFilter,
    ) -> Result<crate::host::dashboard_summary::DashboardSummary, HostConnectorError> {
        self.summary(range, Some(customer))
    }
}

impl LocalHostConnector {
    /// This host's dashboard summary, optionally narrowed to one customer's
    /// work: runs by attribution (recorded, else — a legacy run — the
    /// workspace's current assignment), open findings by their project's current assignment,
    /// and autoflow cycles by the customers of the projects whose repos they
    /// touched (a cycle no project resolves for is left out under a filter).
    /// The fleet counts are not run-scoped and stay unfiltered. An
    /// assignment that cannot be read fails the summary (`Internal`).
    fn summary(
        &self,
        range: crate::host::dashboard_summary::DashboardRange,
        customer: Option<&crate::customers::CustomerFilter>,
    ) -> Result<crate::host::dashboard_summary::DashboardSummary, HostConnectorError> {
        let mut runs = self
            .run_store
            .list()
            .map_err(|e| HostConnectorError::Invalid(format!("run store list failed: {e}")))?;
        let mut lookup = crate::customers::CustomerLookup::new(rupu_workspace::CustomerStore::new(
            &self.global_dir,
        ));
        let internal = |e: crate::error::ApiError| HostConnectorError::Internal(e.1);
        let mut unreportable: Vec<String> = Vec::new();
        if let Some(f) = customer {
            let mut kept = Vec::with_capacity(runs.len());
            for r in runs {
                // A mirrored worker run counts by what it recorded only; a
                // legacy one is left out and its host named, never "none".
                match lookup.attribute_run(&r, true).map_err(internal)? {
                    Some(who) if f.matches(who.slug.as_deref()) => kept.push(r),
                    Some(_) => {}
                    None => crate::customers::note_unreportable(&mut unreportable, &r),
                }
            }
            runs = kept;
        }
        let cycles = match collect_cycle_rollups(&self.global_dir, customer, &mut lookup) {
            Ok(c) => c,
            Err(HostConnectorError::Internal(e)) => return Err(HostConnectorError::Internal(e)),
            Err(e) => {
                // Degrade to empty, but never silently: an IO failure must not
                // be indistinguishable from "this host has no cycles" (spec
                // §4.1).
                tracing::warn!(host_id = "local", error = %e, "dashboard_summary: collect_cycle_rollups failed; reporting no cycles");
                Vec::new()
            }
        };
        // This host DOES report findings — `Some`, never the bare `None` a
        // host that cannot report findings (e.g. SSH) sets. `count_open_findings`
        // is infallible (see its doc comment) — bar an unreadable assignment
        // under a customer filter.
        let findings_open = Some(match customer {
            None => count_open_findings(&self.global_dir),
            Some(f) => {
                count_open_findings_of(&self.global_dir, f, &mut lookup).map_err(internal)?
            }
        });
        // This host reads its own stores, so it reports the `<global_dir>`
        // fleet counts directly, then folds the inventory port's snapshot on
        // top for the provider- and SCM-backed fields. `snapshot()` reads an
        // already-refreshed cache — no network here, so a dead provider can
        // never slow the dashboard down.
        let mut fleet = crate::host::fleet_counts::collect_fleet_counts(&self.global_dir);
        if let Some(inv) = &self.inventory {
            fleet = crate::host::fleet_counts::apply_inventory(fleet, &inv.snapshot());
        }
        let mut summary = crate::host::summary_build::build_summary(
            &runs,
            &cycles,
            findings_open,
            fleet,
            range,
            chrono::Utc::now(),
        );
        summary.hosts_without_customer = unreportable;
        Ok(summary)
    }
}

// ── Dashboard summary helpers ────────────────────────────────────────────────

/// Read this host's autoflow cycle history and reduce each cycle to a
/// [`summary_build::CycleRollup`](crate::host::summary_build::CycleRollup) —
/// just `started_at` (range filtering) and `failed` (the clean/with-failures
/// split), which is all `build_summary` needs for [`CycleCounts`]
/// (`dashboard_summary.rs`). Reads through `AutoflowHistoryStore` exactly as
/// `list_autoflow_runs` (`api/run_streams.rs`) does — one place that parses
/// `AutoflowCycleRecord`.
///
/// Under a `customer` filter a cycle is kept when the projects of the repos
/// it touched (its events' `repo_ref`s and its `repo_filter`, matched to
/// registered workspaces by their `repo_remote`) include one of that
/// customer's; a cycle no registered project resolves for is left out. An
/// assignment that cannot be read is `Internal`.
fn collect_cycle_rollups(
    global_dir: &std::path::Path,
    customer: Option<&crate::customers::CustomerFilter>,
    lookup: &mut crate::customers::CustomerLookup,
) -> Result<Vec<crate::host::summary_build::CycleRollup>, HostConnectorError> {
    use crate::host::summary_build::CycleRollup;

    let store_root = global_dir.join("autoflows").join("history");
    let store = AutoflowHistoryStore::new(store_root);
    let records = match store.list_recent(100) {
        Ok(r) => r,
        Err(AutoflowHistoryStoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            Vec::new()
        }
        Err(e) => return Err(HostConnectorError::Invalid(e.to_string())),
    };

    let records: Vec<_> = match customer {
        None => records,
        Some(f) => {
            let projects = repo_projects(global_dir);
            let mut kept = Vec::with_capacity(records.len());
            for r in records {
                if cycle_matches(&r, f, &projects, lookup)? {
                    kept.push(r);
                }
            }
            kept
        }
    };

    Ok(records
        .iter()
        .map(|r| CycleRollup {
            started_at: parse_rfc3339_or_now(&r.started_at),
            failed: r.failed_cycles as u64,
        })
        .collect())
}

/// `<platform>:<owner>/<repo>` — the `repo_ref` form autoflow events carry —
/// for a git remote URL github/gitlab can be parsed from.
fn repo_ref_of_remote(remote: &str) -> Option<String> {
    let web = rupu_scm::weburl::parse_repo_remote(remote)?;
    let platform = match web.platform {
        rupu_scm::Platform::Github => "github",
        rupu_scm::Platform::Gitlab => "gitlab",
    };
    Some(format!("{platform}:{}/{}", web.owner, web.repo))
}

/// Registered workspace ids by the repo ref of their remote.
fn repo_projects(global_dir: &std::path::Path) -> HashMap<String, Vec<String>> {
    let store = rupu_workspace::WorkspaceStore {
        root: global_dir.join("workspaces"),
    };
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for w in store.list().unwrap_or_default() {
        if let Some(r) = w.repo_remote.as_deref().and_then(repo_ref_of_remote) {
            out.entry(r).or_default().push(w.id);
        }
    }
    out
}

/// Does `cycle` belong to `filter`'s customer, through the projects of the
/// repos it touched? A cycle whose repos resolve to no registered project
/// matches nothing.
fn cycle_matches(
    cycle: &rupu_runtime::AutoflowCycleRecord,
    filter: &crate::customers::CustomerFilter,
    projects: &HashMap<String, Vec<String>>,
    lookup: &mut crate::customers::CustomerLookup,
) -> Result<bool, HostConnectorError> {
    let repos = cycle
        .events
        .iter()
        .filter_map(|e| e.repo_ref.as_deref())
        .chain(cycle.repo_filter.as_deref());
    for repo in repos {
        for ws in projects.get(repo).into_iter().flatten() {
            let slug = lookup
                .assigned(ws)
                .map_err(|e| HostConnectorError::Internal(e.1))?;
            if filter.matches(slug.as_deref()) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Best-effort RFC-3339 parse; falls back to `now()` on a malformed
/// timestamp rather than failing the whole dashboard summary over one bad
/// history record.
fn parse_rfc3339_or_now(s: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .unwrap_or_else(|e| {
            tracing::warn!(value = %s, error = %e, "failed to parse cycle timestamp; using now()");
            chrono::Utc::now()
        })
}

/// Total open findings across every registered workspace, via the same
/// collect-then-summarize path `GET /api/findings` uses (`api::findings`) —
/// never a second workspace/target walk.
///
/// Infallible: `collect_all_findings` degrades per-workspace failures to a
/// `tracing::warn!` + skip internally (see its doc comment) and always
/// returns a bare `Vec`, so there is no error path for this to propagate.
/// This host DOES report findings (unlike SSH), so the caller wraps the
/// result in `Some`.
fn count_open_findings(global_dir: &std::path::Path) -> u64 {
    let findings = crate::api::findings::collect_all_findings(global_dir);
    crate::api::findings::build_response(findings).summary.total as u64
}

/// [`count_open_findings`] over the projects CURRENTLY assigned to the
/// filter's customer (findings record none; plan ruling 6).
fn count_open_findings_of(
    global_dir: &std::path::Path,
    filter: &crate::customers::CustomerFilter,
    lookup: &mut crate::customers::CustomerLookup,
) -> Result<u64, crate::error::ApiError> {
    let mut kept = Vec::new();
    for f in crate::api::findings::collect_all_findings(global_dir) {
        if filter.matches(lookup.assigned(&f.ws_id)?.as_deref()) {
            kept.push(f);
        }
    }
    Ok(crate::api::findings::build_response(kept).summary.total as u64)
}

#[cfg(test)]
mod dashboard_summary_tests {
    use super::*;
    use rupu_runtime::{
        AutoflowCycleEvent, AutoflowCycleEventKind, AutoflowCycleMode, AutoflowCycleRecord,
        AutoflowHistoryStore,
    };

    /// Fixture-backed: written through the real `AutoflowHistoryStore` API
    /// (never hand-written JSON) so the fixture cannot drift from the
    /// serializer `collect_cycle_rollups` reads back.
    #[test]
    fn collect_cycle_rollups_reads_a_fixture_written_by_the_real_store() {
        let global = tempfile::tempdir().unwrap();
        let store = AutoflowHistoryStore::new(global.path().join("autoflows").join("history"));

        let started = chrono::Utc::now() - chrono::Duration::minutes(5);
        let mut record = AutoflowCycleRecord::new(AutoflowCycleMode::Serve, started);
        record.worker_name = Some("nightly".to_string());
        record.ran_cycles = 1;
        record.failed_cycles = 2;
        record.events.push(AutoflowCycleEvent {
            kind: AutoflowCycleEventKind::RunLaunched,
            run_id: Some("run_abc".to_string()),
            ..Default::default()
        });
        store.save(&record).unwrap();

        let mut lookup = crate::customers::CustomerLookup::new(rupu_workspace::CustomerStore::new(
            global.path(),
        ));
        let rollups = collect_cycle_rollups(global.path(), None, &mut lookup).unwrap();
        assert_eq!(rollups.len(), 1);
        let rollup = &rollups[0];
        assert_eq!(
            rollup.failed, 2,
            "the failed-cycle count must be read back verbatim"
        );
        assert!(
            (rollup.started_at - started).num_seconds().abs() < 2,
            "started_at must round-trip through the real store"
        );
    }

    /// Under a customer filter a cycle counts for the customer of the project
    /// whose repo it touched (`repo_ref` ↔ the workspace's `repo_remote`); a
    /// cycle no registered project resolves for counts for nobody.
    #[test]
    fn cycles_are_attributed_through_their_repos_project() {
        let global = tempfile::tempdir().unwrap();
        let g = global.path();
        let proj = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(g.join("workspaces")).unwrap();
        std::fs::write(
            g.join("workspaces/ws_acme.toml"),
            format!(
                "id = \"ws_acme\"\npath = \"{}\"\nrepo_remote = \"git@github.com:acme/app.git\"\n\
                 created_at = \"2026-01-01T00:00:00Z\"\n",
                proj.path().display()
            ),
        )
        .unwrap();
        let customers = rupu_workspace::CustomerStore::new(g);
        customers
            .create(
                "acme",
                &rupu_workspace::NewCustomer {
                    name: "Acme".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        customers
            .assign("acme", rupu_workspace::ProjectRef::Id("ws_acme"))
            .unwrap();

        let store = AutoflowHistoryStore::new(g.join("autoflows").join("history"));
        let at = chrono::Utc::now() - chrono::Duration::minutes(5);
        let mut touched = AutoflowCycleRecord::new(AutoflowCycleMode::Serve, at);
        touched.events.push(AutoflowCycleEvent {
            kind: AutoflowCycleEventKind::RunLaunched,
            repo_ref: Some("github:acme/app".into()),
            ..Default::default()
        });
        store.save(&touched).unwrap();
        let mut elsewhere = AutoflowCycleRecord::new(AutoflowCycleMode::Serve, at);
        elsewhere.repo_filter = Some("github:other/repo".into());
        store.save(&elsewhere).unwrap();

        let count = |filter: Option<&str>| {
            let f = crate::customers::CustomerFilter::parse(filter).unwrap();
            let mut lookup =
                crate::customers::CustomerLookup::new(rupu_workspace::CustomerStore::new(g));
            collect_cycle_rollups(g, f.as_ref(), &mut lookup)
                .unwrap()
                .len()
        };
        assert_eq!(count(None), 2);
        assert_eq!(count(Some("acme")), 1);
        assert_eq!(count(Some("globex")), 0);
        // Unresolvable cycles are not "unassigned" — they are left out.
        assert_eq!(count(Some("none")), 0);
    }
}

#[cfg(test)]
mod workspace_sync_tests {
    use super::*;
    use crate::host::connector::{decode_delta, encode_payload};
    use std::path::Path;

    fn local(global_dir: PathBuf) -> LocalHostConnector {
        let run_store = Arc::new(RunStore::new(global_dir.join("runs")));
        LocalHostConnector::new(None, None, None, None, run_store, global_dir)
    }

    /// The Local override stages a packed payload, lets the "agent" mutate the
    /// staged tree, then collects a delta that round-trips through the wire
    /// codec — and cleans up its scratch dir afterwards.
    #[tokio::test]
    async fn local_stage_collect_round_trip() {
        // Coordinator workspace (non-git temp dir → tar mode).
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("keep.txt"), "keep").unwrap();
        std::fs::write(ws.path().join("mod.txt"), "before").unwrap();

        let payload = rupu_workspace::pack(ws.path()).unwrap();
        assert_eq!(payload.mode, rupu_workspace::SyncMode::Tar);

        let global = tempfile::tempdir().unwrap();
        let conn = local(global.path().to_path_buf());

        let working_dir = conn
            .stage_workspace(encode_payload(&payload))
            .await
            .unwrap();
        let work = Path::new(&working_dir);
        assert!(work.join("keep.txt").exists());

        // "remote agent" edits + creates files in the staged tree.
        std::fs::write(work.join("mod.txt"), "after").unwrap();
        std::fs::write(work.join("new.txt"), "created").unwrap();

        let base = work.parent().unwrap().to_path_buf();
        let delta_bytes = conn.collect_workspace_delta(&working_dir).await.unwrap();
        let delta = decode_delta(&delta_bytes).unwrap();
        assert!(delta.changed.contains(&"mod.txt".to_string()));
        assert!(delta.changed.contains(&"new.txt".to_string()));
        assert!(!delta.changed.contains(&"keep.txt".to_string()));

        // Scratch base dir is removed after collect.
        assert!(!base.exists(), "scratch dir should be cleaned up");
    }
}

#[cfg(test)]
mod pause_resume_tests {
    use super::*;
    use rupu_orchestrator::{RunRecord, RunStatus};
    use std::collections::BTreeMap;

    fn local(global_dir: PathBuf) -> (LocalHostConnector, Arc<RunStore>) {
        let run_store = Arc::new(RunStore::new(global_dir.join("runs")));
        let conn =
            LocalHostConnector::new(None, None, None, None, Arc::clone(&run_store), global_dir);
        (conn, run_store)
    }

    fn record(id: &str, status: RunStatus) -> RunRecord {
        RunRecord {
            customer: None,
            id: id.into(),
            workflow_name: "wf".into(),
            status,
            inputs: BTreeMap::new(),
            event: None,
            workspace_id: "ws_1".into(),
            workspace_path: PathBuf::from("/tmp/proj"),
            transcript_dir: PathBuf::from("/tmp/proj/.rupu/transcripts"),
            started_at: chrono::Utc::now(),
            finished_at: None,
            error_message: None,
            awaiting: Vec::new(),
            awaiting_step_id: None,
            approval_prompt: None,
            awaiting_since: None,
            expires_at: None,
            issue_ref: None,
            issue: None,
            parent_run_id: None,
            backend_id: None,
            worker_id: None,
            artifact_manifest_path: None,
            runner_pid: None,
            source_wake_id: None,
            active_step_id: None,
            active_step_kind: None,
            active_step_agent: None,
            active_step_transcript_path: None,
            resume_requested_at: None,
            resume_claimed_at: None,
            resume_claimed_by: None,
            resume_mode: None,
            resume_gate_id: None,
            resume_approver: None,
            resume_rerequested_at: None,
            reject_cleanup_pending: None,
            engagement_profiles: Vec::new(),
            permission_mode: None,
            final_output: None,
            loop_progress: Default::default(),
            gate_decisions: Vec::new(),
            system_prompt_suffix: None,
            codename: None,
            cause: None,
        }
    }

    #[tokio::test]
    async fn pause_run_marks_running_as_paused() {
        let tmp = tempfile::tempdir().unwrap();
        let (conn, store) = local(tmp.path().to_path_buf());
        store
            .create(record("run_local_pause", RunStatus::Running), "name: x\n")
            .unwrap();

        conn.pause_run("run_local_pause").await.unwrap();

        let loaded = store.load("run_local_pause").unwrap();
        assert_eq!(loaded.status, RunStatus::Paused);
    }

    #[tokio::test]
    async fn pause_run_rejects_terminal_run() {
        let tmp = tempfile::tempdir().unwrap();
        let (conn, store) = local(tmp.path().to_path_buf());
        store
            .create(
                record("run_local_pause_done", RunStatus::Completed),
                "name: x\n",
            )
            .unwrap();

        let err = conn
            .pause_run("run_local_pause_done")
            .await
            .expect_err("pausing a completed run should fail");
        assert!(matches!(err, HostConnectorError::Invalid(_)));
    }

    #[tokio::test]
    async fn resume_run_sets_pending_resume_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let (conn, store) = local(tmp.path().to_path_buf());
        store
            .create(record("run_local_resume", RunStatus::Paused), "name: x\n")
            .unwrap();

        conn.resume_run("run_local_resume").await.unwrap();

        let loaded = store.load("run_local_resume").unwrap();
        // Marker-only, same shape as `approve_run`: status is unchanged
        // (still `Paused`) and a background worker consumes the marker.
        assert_eq!(loaded.status, RunStatus::Paused);
        assert!(loaded.resume_requested_at.is_some());
    }

    #[tokio::test]
    async fn resume_run_rejects_non_paused_run() {
        let tmp = tempfile::tempdir().unwrap();
        let (conn, store) = local(tmp.path().to_path_buf());
        store
            .create(
                record("run_local_resume_running", RunStatus::Running),
                "name: x\n",
            )
            .unwrap();

        let err = conn
            .resume_run("run_local_resume_running")
            .await
            .expect_err("resuming a running (non-paused) run should fail");
        assert!(matches!(err, HostConnectorError::Invalid(_)));
    }

    #[tokio::test]
    async fn archive_run_moves_terminal_run_and_restore_brings_it_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (conn, store) = local(tmp.path().to_path_buf());
        store
            .create(
                record("run_local_archive", RunStatus::Completed),
                "name: x\n",
            )
            .unwrap();

        conn.archive_run("run_local_archive").await.unwrap();
        assert_eq!(store.list().unwrap().len(), 0);
        assert_eq!(store.list_archived().unwrap().len(), 1);

        conn.restore_run("run_local_archive").await.unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(store.list_archived().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn archive_run_rejects_non_terminal_run() {
        let tmp = tempfile::tempdir().unwrap();
        let (conn, store) = local(tmp.path().to_path_buf());
        store
            .create(
                record("run_local_archive_running", RunStatus::Running),
                "name: x\n",
            )
            .unwrap();

        let err = conn
            .archive_run("run_local_archive_running")
            .await
            .expect_err("archiving a non-terminal run should fail");
        assert!(matches!(err, HostConnectorError::Invalid(_)));
    }

    #[tokio::test]
    async fn delete_run_removes_terminal_run() {
        let tmp = tempfile::tempdir().unwrap();
        let (conn, store) = local(tmp.path().to_path_buf());
        store
            .create(
                record("run_local_delete", RunStatus::Completed),
                "name: x\n",
            )
            .unwrap();

        conn.delete_run("run_local_delete").await.unwrap();
        assert_eq!(store.list().unwrap().len(), 0);
        assert!(matches!(
            store.load("run_local_delete"),
            Err(RunStoreError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn delete_run_rejects_non_terminal_active_run() {
        let tmp = tempfile::tempdir().unwrap();
        let (conn, store) = local(tmp.path().to_path_buf());
        store
            .create(
                record("run_local_delete_running", RunStatus::Running),
                "name: x\n",
            )
            .unwrap();

        let err = conn
            .delete_run("run_local_delete_running")
            .await
            .expect_err("deleting a non-terminal active run should fail");
        assert!(matches!(err, HostConnectorError::Invalid(_)));
        // Guard fired BEFORE any filesystem mutation.
        assert_eq!(store.list().unwrap().len(), 1);
    }
}

#[cfg(test)]
mod inventory_fold_tests {
    use super::*;
    use crate::fleet_inventory::{FleetInventory, InventorySnapshot, ProbeState, ProviderProbeRow};

    fn local(global_dir: PathBuf) -> LocalHostConnector {
        let run_store = Arc::new(RunStore::new(global_dir.join("runs")));
        LocalHostConnector::new(None, None, None, None, run_store, global_dir)
    }

    struct Fake;
    impl FleetInventory for Fake {
        fn snapshot(&self) -> InventorySnapshot {
            InventorySnapshot {
                providers: vec![
                    ProviderProbeRow {
                        provider: "anthropic".into(),
                        state: ProbeState::Ok,
                        probed_at: None,
                    },
                    ProviderProbeRow {
                        provider: "google".into(),
                        state: ProbeState::Unreachable {
                            detail: "dns".into(),
                        },
                        probed_at: None,
                    },
                ],
                ..InventorySnapshot::default()
            }
        }
    }

    /// With an inventory installed, its provider counts reach the summary.
    #[tokio::test]
    async fn dashboard_summary_folds_in_the_inventory_when_installed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let conn = local(tmp.path().to_path_buf()).with_inventory(Some(Arc::new(Fake)));

        let sum = conn
            .dashboard_summary(crate::host::dashboard_summary::DashboardRange::All)
            .await
            .expect("summary");

        assert_eq!(sum.fleet.providers_configured, Some(2));
        assert_eq!(sum.fleet.providers_unhealthy, Some(1));
        // The disk-sourced counts must still be there alongside.
        assert_eq!(sum.fleet.workers, Some(0));
    }

    /// Without one — a read-only `rupu cp`, where `cp serve` never installed an
    /// adapter — the strip must claim nothing about providers rather than
    /// reporting a fabricated zero.
    #[tokio::test]
    async fn dashboard_summary_reports_no_provider_counts_without_an_inventory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let conn = local(tmp.path().to_path_buf());

        let sum = conn
            .dashboard_summary(crate::host::dashboard_summary::DashboardRange::All)
            .await
            .expect("summary");

        assert_eq!(sum.fleet.providers_configured, None);
        assert_eq!(
            sum.fleet.providers_unhealthy, None,
            "no adapter means no probe has run; the strip must claim nothing"
        );
    }
}

#[cfg(test)]
mod launch_agent_tests {
    use super::*;
    use crate::agent_launcher::AgentLaunchError;
    use std::sync::Mutex;

    struct Capture(Mutex<Option<AgentLaunchRequest>>);

    #[async_trait::async_trait]
    impl AgentLauncher for Capture {
        async fn launch(&self, req: AgentLaunchRequest) -> Result<String, AgentLaunchError> {
            *self.0.lock().unwrap() = Some(req);
            Ok("run_LOCAL".into())
        }
    }

    /// The local connector hands the request to `cp serve`'s launcher intact —
    /// that launcher puts `findings_profile` on the `rupu run` argv
    /// (`rupu-cli`'s `cp_agent_launcher` tests cover that hop).
    #[tokio::test]
    async fn launch_agent_forwards_the_findings_profile_to_the_launcher() {
        let tmp = tempfile::tempdir().unwrap();
        let capture = Arc::new(Capture(Mutex::new(None)));
        let conn = LocalHostConnector::new(
            None,
            Some(capture.clone()),
            None,
            None,
            Arc::new(RunStore::new(tmp.path().join("runs"))),
            tmp.path().to_path_buf(),
        );
        let id = conn
            .launch_agent(AgentLaunchRequest {
                model: None,
                provider: None,
                continue_from: None,
                agent: "sec".into(),
                prompt: None,
                mode: None,
                target: None,
                working_dir: None,
                run_id: None,
                findings_profile: Some(rupu_coverage::FindingProfile::Summary),
                engagement_profiles: Vec::new(),
                skills: Vec::new(),
                preload_skills: Vec::new(),
                skill_bundle: None,
                messaging: Default::default(),
                codename: None,
            })
            .await
            .unwrap();
        assert_eq!(id, "run_LOCAL");
        assert_eq!(
            capture.0.lock().unwrap().as_ref().unwrap().findings_profile,
            Some(rupu_coverage::FindingProfile::Summary)
        );
    }

    /// Same hop for a placed unit's engagement.
    #[tokio::test]
    async fn launch_agent_forwards_the_engagement_to_the_launcher() {
        let tmp = tempfile::tempdir().unwrap();
        let capture = Arc::new(Capture(Mutex::new(None)));
        let conn = LocalHostConnector::new(
            None,
            Some(capture.clone()),
            None,
            None,
            Arc::new(RunStore::new(tmp.path().join("runs"))),
            tmp.path().to_path_buf(),
        );
        conn.launch_agent(AgentLaunchRequest {
            model: None,
            provider: None,
            continue_from: None,
            agent: "recon".into(),
            prompt: None,
            mode: None,
            target: None,
            working_dir: None,
            run_id: None,
            findings_profile: None,
            engagement_profiles: vec!["network".into()],
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
            codename: None,
        })
        .await
        .unwrap();
        assert_eq!(
            capture
                .0
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .engagement_profiles,
            ["network"]
        );
    }

    /// Same hop for a placed unit's workflow-step skills.
    #[tokio::test]
    async fn launch_agent_forwards_the_skills_to_the_launcher() {
        let tmp = tempfile::tempdir().unwrap();
        let capture = Arc::new(Capture(Mutex::new(None)));
        let conn = LocalHostConnector::new(
            None,
            Some(capture.clone()),
            None,
            None,
            Arc::new(RunStore::new(tmp.path().join("runs"))),
            tmp.path().to_path_buf(),
        );
        conn.launch_agent(AgentLaunchRequest {
            model: None,
            provider: None,
            continue_from: None,
            agent: "recon".into(),
            prompt: None,
            mode: None,
            target: None,
            working_dir: None,
            run_id: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: vec!["pdf".into()],
            preload_skills: vec!["house-style".into()],
            skill_bundle: None,
            messaging: Default::default(),
            codename: None,
        })
        .await
        .unwrap();
        let got = capture.0.lock().unwrap().clone().unwrap();
        assert_eq!(got.skills, ["pdf"]);
        assert_eq!(got.preload_skills, ["house-style"]);
    }

    /// Same hop for a placed unit's workflow `messaging:` switch: the
    /// launcher renders `--no-messaging` / `--messaging-tool` from the
    /// request's `agent_run`.
    #[tokio::test]
    async fn launch_agent_forwards_messaging_to_the_launcher() {
        for (messaging, flags) in [
            (
                rupu_runtime::argv::LaunchMessaging::Off,
                vec!["--no-messaging"],
            ),
            (
                rupu_runtime::argv::LaunchMessaging::Tools(vec!["msg.send".into()]),
                vec!["--messaging-tool", "msg.send"],
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let capture = Arc::new(Capture(Mutex::new(None)));
            let conn = LocalHostConnector::new(
                None,
                Some(capture.clone()),
                None,
                None,
                Arc::new(RunStore::new(tmp.path().join("runs"))),
                tmp.path().to_path_buf(),
            );
            conn.launch_agent(AgentLaunchRequest {
                model: None,
                provider: None,
                continue_from: None,
                agent: "recon".into(),
                prompt: None,
                mode: None,
                target: None,
                working_dir: None,
                run_id: None,
                findings_profile: None,
                engagement_profiles: Vec::new(),
                skills: Vec::new(),
                preload_skills: Vec::new(),
                skill_bundle: None,
                messaging: messaging.clone(),
                codename: None,
            })
            .await
            .unwrap();
            let got = capture.0.lock().unwrap().clone().unwrap();
            assert_eq!(got.messaging, messaging);
            let args =
                rupu_runtime::argv::RunArgv::Agent(got.agent_run("run_1").unwrap()).to_args();
            let want: Vec<&str> = ["run", "recon", "--run-id", "run_1"]
                .into_iter()
                .chain(flags)
                .collect();
            assert_eq!(args, want);
        }
    }

    /// `host: local` ships nothing, but a bundle a launch carries anyway
    /// reaches the launcher, which renders it.
    #[tokio::test]
    async fn ships_nothing_and_forwards_a_skill_bundle_to_the_launcher() {
        let tmp = tempfile::tempdir().unwrap();
        let capture = Arc::new(Capture(Mutex::new(None)));
        let conn = LocalHostConnector::new(
            None,
            Some(capture.clone()),
            None,
            None,
            Arc::new(RunStore::new(tmp.path().join("runs"))),
            tmp.path().to_path_buf(),
        );
        // A skill that can't be walked: a pack would fail, so this proves
        // nothing is packed.
        let missing = rupu_skills::Skill {
            name: "pdf".parse().unwrap(),
            layer: rupu_skills::Layer::Global,
            root: tmp.path().join("gone"),
            dir: tmp.path().join("gone"),
            frontmatter: Default::default(),
            body: String::new(),
            entries: Vec::new(),
            stamp: rupu_skills::Stamp([0; 32]),
            shipped: false,
        };
        assert_eq!(
            conn.ship_skills(&SkillBundle::new(vec![Arc::new(missing)]))
                .await
                .unwrap(),
            ShipOutcome::NotNeeded
        );
        let manifest = rupu_skills::ship::SkillBundleManifest {
            version: 1,
            skills: vec![rupu_skills::ship::ShippedSkillRef {
                layer: rupu_skills::Layer::Global,
                name: "pdf".into(),
                content_hash: "a".repeat(64),
            }],
        };
        conn.launch_agent(AgentLaunchRequest {
            model: None,
            provider: None,
            continue_from: None,
            agent: "recon".into(),
            prompt: None,
            mode: None,
            target: None,
            working_dir: None,
            run_id: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: Some(manifest.clone()),
            messaging: Default::default(),
            codename: None,
        })
        .await
        .unwrap();
        let got = capture.0.lock().unwrap().clone().unwrap();
        assert_eq!(got.skill_bundle, Some(manifest));
    }
}

#[cfg(test)]
mod finding_artifact_tests {
    use super::*;

    fn local(global_dir: PathBuf) -> LocalHostConnector {
        let run_store = Arc::new(RunStore::new(global_dir.join("runs")));
        LocalHostConnector::new(None, None, None, None, run_store, global_dir)
    }

    #[tokio::test]
    async fn pull_finding_artifact_copies_from_the_global_artifact_store() {
        let global = tempfile::tempdir().unwrap();
        let sha = "cd".repeat(32);
        let store = rupu_coverage::report::ArtifactStore::new(
            global.path().join("findings").join("artifacts"),
        );
        let blob = store.blob_path(&sha);
        std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
        std::fs::write(&blob, b"evidence").unwrap();

        let conn = local(global.path().to_path_buf());
        let dest = global.path().join("pulled");
        conn.pull_finding_artifact(&sha, &dest, 8).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"evidence");

        // Bigger than the recorded size: refused.
        assert!(matches!(
            conn.pull_finding_artifact(&sha, &dest, 7).await,
            Err(HostConnectorError::Invalid(_))
        ));
        // A well-formed digest the store doesn't hold.
        assert!(matches!(
            conn.pull_finding_artifact(&"ef".repeat(32), &dest, 8).await,
            Err(HostConnectorError::NotFound(_))
        ));
        // Not a digest at all: refused before it touches a path.
        assert!(matches!(
            conn.pull_finding_artifact("../../etc/passwd", &dest, 8)
                .await,
            Err(HostConnectorError::Invalid(_))
        ));
    }
}
