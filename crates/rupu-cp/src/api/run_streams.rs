// NOTE(multi-host slice 1.5): /api/runs/agents, /api/runs/autoflows, and
// /api/runs/autoflows/events are now host-aware — they fan out across all
// registered hosts when ?host= is absent or "all", tag every row with
// `host_id`, and tolerate per-host failures gracefully (warn + skip).
// Autoflow CLAIMS (/api/autoflows/claims) remain local-only.
// /api/runs and /api/runs/workflows are host-aware via Slice 1's fan_out_list_runs.

use crate::{
    error::{ApiError, ApiResult},
    state::AppState,
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use rupu_runtime::{
    AutoflowCycleEventKind, AutoflowCycleRecord, AutoflowHistoryStore, AutoflowHistoryStoreError,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/runs/autoflows", get(list_autoflow_runs))
        .route("/api/runs/autoflows/events", get(list_autoflow_events))
        .route("/api/runs/agents", get(list_agent_runs))
        .route("/api/runs/agents/:id/continue", post(continue_agent_run))
        .route(
            "/api/runs/agents/:id/continue-options",
            post(continue_agent_run_options),
        )
}

// ---------------------------------------------------------------------------
// POST /api/runs/agents/:id/continue
// ---------------------------------------------------------------------------

/// Body of `POST /api/runs/agents/:id/continue`. Every field is optional:
/// the continued run restores every flag the original was launched with
/// (`RunStart.launch_args`), and a field set here replaces only its own (an
/// empty list leaves the original's).
#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct ContinueAgentRunBody {
    /// What to tell the run next (`rupu run --continue <id> --prompt=…`). With
    /// a prompt any ended run carries on: an interrupted one is told it was
    /// interrupted and then the prompt, a finished one gets the prompt as a
    /// new turn (a real model call), and a failed one continues on the same
    /// model. Without one, an interrupted run carries on, a finished run
    /// answers with its recorded answer, and a failed run continues only on
    /// another `model` / `provider`. Never carried into later continues: it
    /// is in the new run's conversation. Must not be blank.
    #[serde(default)]
    prompt: Option<String>,
    /// Model to continue on, over the one the run was launched with. A run
    /// that failed on a provider-side outcome (a refusal, say) is continued
    /// on it too.
    #[serde(default)]
    model: Option<String>,
    /// Provider to continue on, over the one the run was launched with.
    #[serde(default)]
    provider: Option<String>,
    /// Permission mode (`ask` | `bypass` | `readonly`) to continue in, over
    /// the one the run was launched with. A run started without one runs
    /// `ask`, which a detached continuation can't answer.
    #[serde(default)]
    mode: Option<String>,
    /// Findings contract (`full` | `summary`) to continue under, over the
    /// launch's own (`rupu run --findings-profile`).
    #[serde(default)]
    findings_profile: Option<String>,
    /// Engagement profile ids to continue under, replacing the launch's
    /// (`rupu run --engagement-profile`, one per id). Empty keeps the
    /// launch's.
    #[serde(default)]
    engagement_profiles: Vec<String>,
    /// Skills on top of the agent's own, replacing the launch's list
    /// (`rupu run --skill`). Empty keeps the launch's.
    #[serde(default)]
    skills: Vec<String>,
    /// Preloaded skills, replacing the launch's list (`rupu run
    /// --preload-skill`). Empty keeps the launch's.
    #[serde(default)]
    preload_skills: Vec<String>,
    /// The messaging switch, replacing the launch's: `"off"` (`rupu run
    /// --no-messaging`) or `{"tools": [...]}` (`--messaging-tool`). Absent
    /// keeps the launch's.
    #[serde(default)]
    #[schemars(with = "serde_json::Value")]
    messaging: rupu_runtime::argv::LaunchMessaging,
}

/// A new strict route keeps old servers from ignoring explicit clear semantics.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContinueAgentRunOptionsBody {
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    findings_profile: Option<String>,
    #[serde(default)]
    messaging: rupu_runtime::argv::LaunchMessaging,
    lists: rupu_runtime::continuation_options::ContinuationListOverrides,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContinueAgentRunOptionsQuery {
    host: Option<String>,
}

async fn continue_agent_run_options(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<ContinueAgentRunOptionsQuery>,
    Json(b): Json<ContinueAgentRunOptionsBody>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    let mut lists = b.lists;
    lists.validate().map_err(ApiError::bad_request)?;
    if let Some(values) = lists.engagement_profiles.take() {
        lists.engagement_profiles = Some(crate::api::agents::parse_engagement_profiles(values)?);
    }
    let legacy = ContinueAgentRunBody {
        prompt: b.prompt,
        model: b.model,
        provider: b.provider,
        mode: b.mode,
        findings_profile: b.findings_profile,
        messaging: b.messaging,
        ..Default::default()
    };
    continue_agent_run_with(
        s,
        id,
        q.host.as_deref().filter(|h| *h != "local"),
        legacy,
        Some(lists),
    )
    .await
}

/// What continuing an agent run needs from the run it continues.
#[derive(Debug)]
struct ContinuedRun {
    agent: String,
    /// The directory the run was launched from: its project layer, agents
    /// and transcripts dir are found from there, and a repo target's
    /// checkout is reused from there, as `rupu run --continue` expects.
    working_dir: std::path::PathBuf,
    /// Why the run can't be continued now: it is still running.
    running: Option<String>,
}

/// The standalone run `id`'s metadata (`<transcripts>/<id>.meta.json`, next
/// to its transcript): the pid of the process running it, and its project
/// root.
fn standalone_meta(
    transcript: &std::path::Path,
    id: &str,
) -> Option<(Option<u32>, Option<std::path::PathBuf>)> {
    #[derive(Deserialize)]
    struct Meta {
        #[serde(default)]
        pid: Option<u32>,
        #[serde(default)]
        project_root: Option<std::path::PathBuf>,
    }
    let path = transcript.with_file_name(format!("{id}.meta.json"));
    let m: Meta = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    Some((m.pid, m.project_root))
}

/// Whether sub-run `id` is still running, from the children ledger of the
/// run that dispatched it (`<runs>/<parent>/children.jsonl`, W7): it is
/// while its record there has no end and the process running it is alive.
/// `None` when that ledger doesn't record it (a sub-run from before the
/// ledger).
fn sub_run_running(runs: &std::path::Path, parent: &str, id: &str) -> Option<bool> {
    let entry = rupu_launch::ledger::read(&runs.join(parent))
        .into_iter()
        .rev()
        .find(|e| e.started.run_id == id)?;
    Some(
        entry.finished.is_none()
            && entry.continued_by.is_none()
            && rupu_launch::proc::process_alive(
                entry.started.parent_pid,
                entry.started.parent_start,
            ),
    )
}

/// Whether a pre-ledger sub-run under `parent` (or a standalone run, when
/// `parent` is the run itself) is still running: the workflow run's runner,
/// or the standalone run's own process, is alive.
fn run_process_running(
    global: &std::path::Path,
    runs: &rupu_orchestrator::RunStore,
    parent: &str,
) -> bool {
    let live = |pid: Option<u32>| pid.is_some_and(rupu_orchestrator::runs::pid_is_running);
    match runs.load(parent) {
        Ok(rec)
            if !rec
                .workflow_name
                .starts_with(rupu_orchestrator::AGENT_RUN_PREFIX) =>
        {
            matches!(
                rec.status,
                rupu_orchestrator::RunStatus::Running | rupu_orchestrator::RunStatus::Pending
            ) && live(rec.runner_pid)
        }
        _ => agent_run_transcript(global, parent)
            .and_then(|t| standalone_meta(&t, parent))
            .is_some_and(|(pid, _)| live(pid)),
    }
}

/// Locate agent run `id` (a standalone `run_…` or a sub-agent's `sub_…`)
/// and what continuing it needs. Reads the disk.
fn continued_run(global: &std::path::Path, id: &str) -> ApiResult<ContinuedRun> {
    let runs = rupu_orchestrator::RunStore::new(global.join("runs"));
    let not_found = || ApiError::not_found(format!("agent run {id} not found"));
    let (transcript, running) = if id.starts_with("sub_") {
        let transcript = runs.find_sub_run(id).ok_or_else(not_found)?;
        // `<runs>/<parent>/sub/<id>/transcript.jsonl`: the parent is the run
        // that dispatched it — a step's agent run, a standalone run, or
        // another sub-agent (`<runs>/sub_…/sub/…`).
        let parent = transcript
            .ancestors()
            .nth(3)
            .and_then(|d| d.file_name())
            .and_then(|n| n.to_str())
            .ok_or_else(not_found)?
            .to_string();
        let running = sub_run_running(&global.join("runs"), &parent, id)
            .unwrap_or_else(|| run_process_running(global, &runs, &parent));
        (
            transcript,
            running.then(|| format!("the run that dispatched it, {parent}, is still running it")),
        )
    } else if crate::host::connector::valid_run_id(id) {
        let transcript = agent_run_transcript(global, id).ok_or_else(not_found)?;
        let running =
            run_process_running(global, &runs, id).then(|| "it is still running".to_string());
        (transcript, running)
    } else {
        return Err(ApiError::bad_request(format!(
            "invalid agent run id: {id:?}"
        )));
    };
    let head = rupu_transcript::JsonlReader::head(&transcript)
        .map_err(|e| ApiError::bad_request(format!("agent run {id}: {e}")))?;
    // Where it was launched from: the workspace its run recorded, which
    // `rupu run` / `rupu workflow run` registers at its working directory
    // (never a repo target's clone). A standalone run whose workspace record
    // is gone falls back to its project root.
    let workspace = rupu_workspace::WorkspaceStore {
        root: global.join("workspaces"),
    }
    .load(&head.workspace_id)
    .ok()
    .flatten()
    .map(|w| std::path::PathBuf::from(w.path));
    let fallback = || {
        agent_run_transcript(global, id)
            .and_then(|t| standalone_meta(&t, id))
            .and_then(|(_, root)| root)
    };
    let working_dir = workspace
        .or_else(fallback)
        .filter(|d| d.is_dir())
        .ok_or_else(|| {
            ApiError::conflict(format!(
                "agent run {id} can't be continued here: the directory it was launched from \
                 (workspace {}) is not known or no longer exists",
                head.workspace_id
            ))
        })?;
    Ok(ContinuedRun {
        agent: head.agent,
        working_dir,
        running,
    })
}

/// `POST /api/runs/agents/:id/continue` — continue an agent run (a
/// standalone `run_…` or a sub-agent's `sub_…`) from its transcript: a
/// detached `rupu run <agent> --continue <id>` in the directory the run was
/// launched from (its recorded workspace, never a repo target's clone, so
/// the child reuses the original checkout), under a new run id. The child
/// restores every flag the run was launched with; the body's fields replace
/// their own. A `prompt` is what the run is told next (any ended run carries
/// on with one); without one, a run that had finished answers with its
/// recorded answer and calls no model. 202 with the new run's id: the
/// continuation is spawned, not done.
///
/// 409 while the run is still running (a sub-agent's record in its
/// dispatcher's children ledger has no end and that process lives) or when
/// the directory it was launched from is gone; 404 for an unknown run; 400
/// for a blank `prompt` / `model` / `provider`, a bad `mode` or
/// `findings_profile`, a blank engagement id, a malformed skill entry or an
/// unknown messaging tool. Local-only: `?host=<remote>` is a 501.
async fn continue_agent_run(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<crate::api::runs::RunControlQuery>,
    body: Option<Json<ContinueAgentRunBody>>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    continue_agent_run_with(
        s,
        id,
        q.remote_host(),
        body.map(|b| b.0).unwrap_or_default(),
        None,
    )
    .await
}

async fn continue_agent_run_with(
    s: AppState,
    id: String,
    remote: Option<&str>,
    b: ContinueAgentRunBody,
    lists: Option<rupu_runtime::continuation_options::ContinuationListOverrides>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    if let Some(host) = remote {
        return Err(ApiError::not_available(format!(
            "continuing an agent run is local-only: host `{host}` has no transport for it"
        )));
    }
    crate::agent_launcher::parse_mode(b.mode.as_deref()).map_err(ApiError::bad_request)?;
    for (field, value) in [
        ("prompt", &b.prompt),
        ("model", &b.model),
        ("provider", &b.provider),
    ] {
        if value.as_deref().is_some_and(|v| v.trim().is_empty()) {
            return Err(ApiError::bad_request(format!("{field}: must not be blank")));
        }
    }
    use crate::api::agents::{
        parse_engagement_profiles, parse_findings_profile, parse_messaging, parse_skill_entries,
    };
    let findings_profile = parse_findings_profile(b.findings_profile.as_deref())?;
    let engagement_profiles = parse_engagement_profiles(b.engagement_profiles)?;
    let skills = parse_skill_entries("skills", b.skills)?;
    let preload_skills = parse_skill_entries("preload_skills", b.preload_skills)?;
    let messaging = parse_messaging(b.messaging)?;
    let launcher = s
        .agent_launcher
        .clone()
        .ok_or_else(|| ApiError::not_available("continuing a run requires `rupu cp serve`"))?;
    if lists.is_some() && !launcher.supports_continuation_options() {
        return Err(ApiError::not_available(
            "explicit continuation lists are unsupported by this launcher",
        ));
    }
    let (global, rid) = (s.global_dir.clone(), id.clone());
    let run = tokio::task::spawn_blocking(move || continued_run(&global, &rid))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    if let Some(why) = run.running {
        return Err(ApiError::conflict(format!(
            "agent run {id} can't be continued: {why}"
        )));
    }
    let req = crate::agent_launcher::AgentLaunchRequest {
        model: b.model,
        provider: b.provider,
        continue_from: Some(id.clone()),
        agent: run.agent,
        prompt: b.prompt,
        mode: b.mode,
        target: None,
        working_dir: Some(run.working_dir.display().to_string()),
        run_id: None,
        findings_profile,
        engagement_profiles,
        skills,
        preload_skills,
        skill_bundle: None,
        messaging,
        codename: None,
    };
    let launched = match lists {
        Some(lists) => launcher.launch_continuation_options(req, lists).await,
        None => launcher.launch(req).await,
    };
    let run_id = launched.map_err(|e| match e {
        crate::agent_launcher::AgentLaunchError::Invalid(m) => ApiError::bad_request(m),
        crate::agent_launcher::AgentLaunchError::Spawn(m) => ApiError::internal(m),
    })?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "run_id": run_id, "continues": id, "host_id": "local" })),
    ))
}

/// Slim DTO returned for each autoflow cycle.
///
/// A *cycle* is a single batch tick of the autoflow worker — it may have
/// dispatched zero or more workflow runs. `run_ids` collects every `run_id`
/// found inside the cycle's embedded events (those that carry one).
#[derive(serde::Serialize)]
struct AutoflowCycleRow {
    cycle_id: String,
    mode: String,
    worker_name: Option<String>,
    started_at: String,
    finished_at: String,
    workflow_count: usize,
    ran_cycles: usize,
    skipped_cycles: usize,
    failed_cycles: usize,
    run_ids: Vec<String>,
    usage: crate::usage::UsageSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    host_id: Option<String>,
}

/// Harvest every distinct `run_id` embedded in a cycle record's events,
/// sorted. Shared by `AutoflowCycleRow::from` and
/// `LocalHostConnector::dashboard_summary`'s cycle-rollup builder
/// (`host/local.rs`) so there is exactly one place that reads run ids out of
/// an `AutoflowCycleRecord`.
pub(crate) fn harvest_run_ids(r: &AutoflowCycleRecord) -> Vec<String> {
    let mut run_ids: Vec<String> = r
        .events
        .iter()
        .filter_map(|e| e.run_id.clone())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    run_ids.sort();
    run_ids
}

impl From<AutoflowCycleRecord> for AutoflowCycleRow {
    fn from(r: AutoflowCycleRecord) -> Self {
        let run_ids = harvest_run_ids(&r);

        // Stringify the mode enum via serde's snake_case tag.
        let mode = serde_json::to_value(r.mode)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("{:?}", r.mode).to_lowercase());

        Self {
            cycle_id: r.cycle_id,
            mode,
            worker_name: r.worker_name,
            started_at: r.started_at,
            finished_at: r.finished_at,
            workflow_count: r.workflow_count,
            ran_cycles: r.ran_cycles,
            skipped_cycles: r.skipped_cycles,
            failed_cycles: r.failed_cycles,
            run_ids,
            usage: crate::usage::UsageSummary::default(),
            host_id: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Agent runs — /api/runs/agents
// ---------------------------------------------------------------------------

/// Minimal CP-side projection of a standalone `<run_id>.meta.json`.
///
/// All fields use `#[serde(default)]` so that partial / evolving files still
/// parse. We deliberately avoid depending on `rupu-cli`'s full struct.
#[derive(Debug, Deserialize)]
pub(crate) struct StandaloneMetaDto {
    #[serde(default)]
    pub(crate) run_id: String,
    #[serde(default)]
    pub(crate) session_id: Option<String>,
    #[serde(default)]
    pub(crate) trigger_source: Option<String>,
    /// The OS pid of the `rupu run`/`rupu session` process that owns this
    /// transcript (`StandaloneRunMetadata::pid`,
    /// `crates/rupu-cli/src/standalone_run_metadata.rs`), written BEFORE the
    /// agent loop starts. `#[serde(default)]` so metadata predating this
    /// field (no `pid` key at all) still deserializes to `None` instead of
    /// erroring the row. `None` here means "no liveness signal" — treated
    /// exactly like today (falls into the completed group), never guessed at.
    #[serde(default)]
    pid: Option<u32>,
}

/// Minimal CP-side projection of one entry in `session.json`'s `runs` array.
#[derive(Debug, Deserialize)]
pub(crate) struct SessionRunRecordDto {
    #[serde(default)]
    pub(crate) run_id: String,
    #[serde(default)]
    pub(crate) transcript_path: Option<String>,
    #[serde(default)]
    pub(crate) started_at: Option<String>,
    /// `status` is serialised as `"ok"` / `"error"` / `"aborted"` by the CLI.
    #[serde(default)]
    status: Option<serde_json::Value>,
}

/// Minimal CP-side projection of `session.json`, capturing only what we need
/// for the runs list. `message_history` is not included (can be very large).
#[derive(Debug, Deserialize)]
pub(crate) struct SessionForRunsDto {
    #[serde(default)]
    pub(crate) agent_name: Option<String>,
    #[serde(default)]
    pub(crate) session_id: Option<String>,
    /// Stored session codename; absent on legacy sessions (derived on read).
    #[serde(default)]
    codename: Option<String>,
    /// Provider + model the session's turns run on (`session.json`).
    #[serde(default)]
    provider_name: Option<String>,
    #[serde(default)]
    model: Option<String>,
    /// The customer the session's directory was assigned to as of its latest
    /// turn, tri-state ([`crate::customers::RecordedField`]); the fallback
    /// for a turn whose transcript predates customers.
    #[serde(default, deserialize_with = "rupu_transcript::recorded::deserialize")]
    pub(crate) customer: crate::customers::RecordedField,
    /// The workspace the session runs in — derives a legacy session turn's
    /// customer from the workspace's current assignment.
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    pub(crate) runs: Vec<SessionRunRecordDto>,
}

/// Wire row returned by `GET /api/runs/agents`.
#[derive(Serialize)]
struct AgentRunRow {
    run_id: String,
    source: &'static str, // "standalone" | "session"
    agent: Option<String>,
    session_id: Option<String>,
    trigger_source: Option<String>,
    status: Option<String>,
    started_at: Option<String>,
    transcript_path: Option<String>,
    usage: crate::usage::UsageSummary,
    turns: u64,
    duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    host_id: Option<String>,
    /// Stored codename (standalone: `RunStart.codename`; session turn: the
    /// session's), or derived for a legacy record (`codename_derived`).
    codename: String,
    codename_derived: bool,
    /// Provider + model the run used (standalone: `RunStart`; session turn:
    /// the session's). `None` when neither source could be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    /// The customer the run is attributed to — `customer` + `customer_derived`
    /// — see [`attribute_agent_runs`]: the one its transcript's `RunStart`
    /// recorded (a slug, or `null` = none); for a legacy transcript, a
    /// session turn's session customer (derived), else its workspace's
    /// CURRENT assignment (derived). Serialized whenever known (`null` = no
    /// customer) so a coordinator can tell "no customer" from a peer too old
    /// to say; `None` (an unfiltered list whose workspace assignment could
    /// not be read) carries neither key.
    #[serde(flatten)]
    customer: Option<crate::customers::RowCustomer>,
    /// The run's workspace (`RunStart`, else the session's) — what a legacy
    /// run's customer is derived from. Not on the wire.
    #[serde(skip)]
    workspace_id: Option<String>,
    /// The customer the turn's own `RunStart` recorded (tri-state). Not on
    /// the wire.
    #[serde(skip)]
    recorded_customer: crate::customers::RecordedField,
    /// The session record's customer (tri-state), for a session row — what a
    /// legacy turn inherits. Not on the wire.
    #[serde(skip)]
    session_customer: crate::customers::RecordedField,
}

/// One actionable autoflow *event* — a single launched run or awaiting/failed
/// signal, as opposed to a batch cycle tick.
///
/// This is the per-launch surface the Autoflows page leads with: each row maps
/// to a concrete `RunLaunched` / `AwaitingHuman` / `AwaitingExternal` /
/// `CycleFailed` event, carrying the workflow name, issue, and (when present)
/// the `run_id` that links straight to the run graph.
#[derive(Serialize)]
struct AutoflowEventRow {
    event_id: String,
    cycle_id: String,
    at: String,
    kind: String,
    workflow: Option<String>,
    issue_display_ref: Option<String>,
    run_id: Option<String>,
    status: Option<String>,
    worker_name: Option<String>,
    usage: crate::usage::UsageSummary,
    /// LLM turn count for the row's linked run (see
    /// `crate::usage::run_metrics`), when `run_id` is present and its
    /// transcripts are readable. `None` — NOT a fabricated `0` — when there
    /// is no linked run to measure (e.g. `awaiting_human` / `cycle_failed`
    /// events carry no `run_id`). Additive/optional, same as `detail` below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turns: Option<u64>,
    /// Wall-clock duration in ms from the linked run's `RunComplete` event.
    /// `None` when there's no linked run, or the run hasn't reached
    /// `RunComplete` yet (still in flight). Additive/optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    /// The on-disk event's `detail` field (the failure/error text for
    /// `cycle_failed` events). Additive/optional — omitted from the wire
    /// payload when absent so older clients see no shape change.
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    /// The event's `repo_ref` — a `cycle_failed` that names the repo whose
    /// config failed to load — so a coordinator can name the repo in a
    /// remote host's autoflow problems (`GET /api/runs/autoflows/problems`).
    /// Additive/optional: omitted when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    repo_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    host_id: Option<String>,
}

/// Stringify whatever serde_json::Value the status field carries.
fn stringify_status(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Null => None,
        other => Some(other.to_string()),
    }
}

/// Read only the FIRST event line of a transcript `.jsonl` file and, if it is
/// a `run_start` event, return its `(agent, started_at)`. Deliberately does
/// NOT walk the rest of the file (that's `rupu_transcript::aggregate`'s job,
/// for usage rollups) — this is a cheap peek used purely to backfill the
/// standalone-run row's `agent`/`started_at` columns.
///
/// Tolerant by design: a missing file, an IO error, an empty file, a corrupt
/// first line, or a first line that isn't `run_start` all fall through to
/// `(None, None)` rather than erroring the row.
///
/// `started_at` MUST be formatted with a `Z` suffix, NOT `.to_rfc3339()`'s
/// `+00:00` — see `83c3494c` ("serialize run list timestamps with serde, not
/// to_rfc3339()"). `AgentRunRow.started_at` mixes this transcript-derived
/// value with session-branch rows whose `started_at` was serde-serialized
/// from a `chrono::DateTime<Utc>` (which emits `Z`), and both
/// `list_agent_runs`'s local sort and `host_fanout::sort_values_newest_first`
/// merge them with a plain LEXICOGRAPHIC string compare. `'+'` (0x2B) sorts
/// before `'Z'` (0x5A), so a `+00:00`-suffixed row silently sorts as older
/// than it is. Do not "tidy" this back into `.to_rfc3339()`.
fn read_transcript_run_start(path: &std::path::Path) -> TranscriptRunStart {
    let mut iter = match rupu_transcript::JsonlReader::iter(path) {
        Ok(it) => it,
        Err(_) => return TranscriptRunStart::default(),
    };
    match iter.next() {
        Some(Ok(rupu_transcript::Event::RunStart {
            agent,
            provider,
            model,
            started_at,
            codename,
            workspace_id,
            customer,
            ..
        })) => TranscriptRunStart {
            agent: Some(agent),
            started_at: Some(started_at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)),
            codename,
            provider: Some(provider).filter(|p| !p.is_empty()),
            model: Some(model).filter(|m| !m.is_empty()),
            workspace_id: Some(workspace_id).filter(|w| !w.is_empty()),
            customer,
        },
        _ => TranscriptRunStart::default(),
    }
}

/// What `read_transcript_run_start` recovers from a transcript's first line.
#[derive(Default)]
struct TranscriptRunStart {
    agent: Option<String>,
    started_at: Option<String>,
    codename: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    workspace_id: Option<String>,
    customer: crate::customers::RecordedField,
}

/// Resolve `session_id`'s `agent_name` by loading its `session.json` from
/// either `<global>/sessions/<id>/` or `<global>/sessions-archive/<id>/`,
/// caching the (possibly-absent) result so a session shared by multiple
/// standalone rows is only read from disk once per request.
fn lookup_session_agent_name(
    global_dir: &std::path::Path,
    session_id: &str,
    cache: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    if let Some(cached) = cache.get(session_id) {
        return cached.clone();
    }
    let agent = [
        global_dir.join("sessions").join(session_id),
        global_dir.join("sessions-archive").join(session_id),
    ]
    .iter()
    .find_map(|dir| try_load_session_for_runs(&dir.join("session.json")))
    .and_then(|dto| dto.agent_name);
    cache.insert(session_id.to_string(), agent.clone());
    agent
}

/// The transcript of standalone agent run `run`: `<global>/transcripts/<run>.jsonl`,
/// else `<project>/.rupu/transcripts/<run>.jsonl` of a registered workspace.
/// `run` must be a safe path segment.
pub(crate) fn agent_run_transcript(
    global: &std::path::Path,
    run: &str,
) -> Option<std::path::PathBuf> {
    if crate::path_guard::unsafe_segment(run).is_some() {
        return None;
    }
    let file = format!("{run}.jsonl");
    let at = global.join("transcripts").join(&file);
    if at.is_file() {
        return Some(at);
    }
    let workspaces = rupu_workspace::WorkspaceStore {
        root: global.join("workspaces"),
    }
    .list()
    .unwrap_or_default();
    workspaces
        .into_iter()
        .map(|w| {
            std::path::PathBuf::from(&w.path)
                .join(".rupu")
                .join("transcripts")
                .join(&file)
        })
        .find(|p| p.is_file())
}

/// Load all `*.meta.json` files from `<global>/transcripts/` and convert to
/// `AgentRunRow`s with `source = "standalone"`.
///
/// Liveness is resolved for EVERY pid-bearing row. This used to be capped
/// at the newest 50 distinct pids because the probe shelled out to
/// `/bin/kill -0` — a fork+exec per pid on an unpaginated, polled endpoint
/// — and the cap bought that bound by lying about older rows: a genuinely
/// live long-running run that had fallen out of the newest slice was
/// displayed as completed. `rupu_orchestrator::runs::pid_is_running` is
/// now a `kill(2)` syscall, so the bound is unnecessary and the lie is
/// gone with it.
fn collect_standalone_runs(global_dir: &std::path::Path) -> Vec<AgentRunRow> {
    let transcripts_dir = global_dir.join("transcripts");
    if !transcripts_dir.is_dir() {
        return Vec::new();
    }

    let entries = match std::fs::read_dir(&transcripts_dir) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(
                dir = %transcripts_dir.display(),
                error = %e,
                "failed to read transcripts directory"
            );
            return Vec::new();
        }
    };

    // Per-request cache so a session.json shared by multiple standalone rows
    // (all `trigger_source == "session_turn"` runs from the same session) is
    // only read from disk once.
    let mut session_cache: HashMap<String, Option<String>> = HashMap::new();

    // Rows paired with their raw `pid`, BEFORE liveness is resolved.
    let mut drafts: Vec<(AgentRunRow, Option<u32>)> = Vec::new();
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !name.ends_with(".meta.json") {
            continue;
        }

        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "skipping unreadable meta.json");
                continue;
            }
        };
        let dto = match serde_json::from_str::<StandaloneMetaDto>(&text) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "skipping unparseable meta.json");
                continue;
            }
        };

        // Derive the companion .jsonl path from the run_id.
        let transcript_path = if dto.run_id.is_empty() {
            None
        } else {
            Some(
                transcripts_dir
                    .join(format!("{}.jsonl", dto.run_id))
                    .to_string_lossy()
                    .into_owned(),
            )
        };

        // The standalone meta.json genuinely has no `agent`/`started_at`
        // fields — recover them from the transcript's first line.
        let TranscriptRunStart {
            mut agent,
            started_at,
            codename: stored_codename,
            provider,
            model,
            workspace_id,
            customer,
        } = match &transcript_path {
            Some(tp) => read_transcript_run_start(std::path::Path::new(tp)),
            None => TranscriptRunStart::default(),
        };

        // For session-turn runs whose transcript didn't yield an agent
        // (missing/corrupt transcript), fall back to the session's
        // `agent_name`.
        if agent.is_none() && dto.trigger_source.as_deref() == Some("session_turn") {
            if let Some(session_id) = &dto.session_id {
                agent = lookup_session_agent_name(global_dir, session_id, &mut session_cache);
            }
        }

        let (codename, codename_derived) =
            crate::codename::named(stored_codename.as_deref(), &dto.run_id, agent.as_deref());
        drafts.push((
            AgentRunRow {
                codename,
                codename_derived,
                run_id: dto.run_id,
                source: "standalone",
                agent,
                session_id: dto.session_id,
                trigger_source: dto.trigger_source,
                status: None, // resolved below, after the newest-first sort
                started_at,
                transcript_path,
                usage: crate::usage::UsageSummary::default(),
                turns: 0,
                duration_ms: None,
                host_id: None,
                provider,
                model,
                customer: None,
                workspace_id,
                recorded_customer: customer,
                session_customer: None,
            },
            dto.pid,
        ));
    }

    // Sort newest-first — mirrors `collect_and_sort_local_agent_runs`'s
    // final comparator, so this endpoint's rows arrive in the same order
    // as every other run list rather than in `read_dir` order.
    drafts.sort_by(|a, b| match (&b.0.started_at, &a.0.started_at) {
        (Some(bt), Some(at)) => bt.cmp(at),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });

    // Standalone meta.json carries no `status` field by design (see the
    // struct doc comment above) — `rupu run` writes it BEFORE the agent
    // loop starts. The `pid` field (added alongside the CLI's
    // duplicate-execution guard) is the one liveness signal we DO have:
    // when it's present and the process is still alive, the run is
    // running right now, no matter how stale the on-disk metadata looks.
    // No pid at all (legacy metadata, or the process has already
    // exited) falls through to the run's record below, else `None` —
    // never guessed at.
    //
    // `pid_is_running` is a `kill(2)` syscall, so every pid-bearing row is
    // resolved. A pid repeated across multiple rows (e.g. two session-turn
    // runs from the same still-running session) is still probed once and
    // the answer reused — the cache is now about not repeating a syscall
    // rather than about rationing subprocesses.
    //
    // Known caveat: pid reuse. If the owning process exited and the OS
    // later hands the same pid to an unrelated process, this reports the
    // long-finished run as `running`. That fails safe, not silent: the
    // pill shows Running (a stale-but-recoverable false positive, not a
    // false "safe to delete"), and the archive/delete guard this pid
    // field was added for (`crates/rupu-cli/src/cmd/transcript.rs`)
    // already refuses to touch a run with a live-looking pid — an
    // operator who knows better can override it with `--ignore-liveness`
    // on the CLI. We accept the rare false positive in exchange for never
    // fabricating a status for a run that might genuinely still be going.
    let mut pid_liveness: HashMap<u32, bool> = HashMap::new();
    for (row, pid) in &mut drafts {
        let Some(pid) = *pid else { continue };
        let live = match pid_liveness.get(&pid) {
            Some(&live) => live,
            None => {
                let live = rupu_orchestrator::runs::pid_is_running(pid);
                pid_liveness.insert(pid, live);
                live
            }
        };
        if live {
            row.status = Some("running".to_string());
        }
    }

    // A `rupu run` that is not running records how it ended in its
    // `runs/<id>/run.json` (written at its end — a failed one too, including
    // a `--run-id` launch whose provider never built). Read through the
    // stat-validated record cache; a run with no finished record (legacy, a
    // session turn, a crashed run) keeps `None`.
    let store = rupu_orchestrator::RunStore::new(global_dir.join("runs"));
    for (row, _) in &mut drafts {
        if row.status.is_some() || row.trigger_source.as_deref() == Some("session_turn") {
            continue;
        }
        if let Ok(rec) = store.load(&row.run_id) {
            if rec.finished_at.is_some() {
                row.status = Some(rec.status.as_str().to_string());
            }
        }
    }

    drafts.into_iter().map(|(row, _)| row).collect()
}

/// Try to load and parse `session.json` at `path` as a `SessionForRunsDto`.
/// Returns `None` with a warning on any failure.
pub(crate) fn try_load_session_for_runs(path: &std::path::Path) -> Option<SessionForRunsDto> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "skipping unreadable session.json");
            return None;
        }
    };
    match serde_json::from_str::<SessionForRunsDto>(&text) {
        Ok(d) => Some(d),
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "skipping unparseable session.json");
            None
        }
    }
}

/// Scan `root` for `<id>/session.json` entries and yield `AgentRunRow`s with
/// `source = "session"` for every run embedded in each session.
fn collect_session_runs_from_dir(root: &std::path::Path, out: &mut Vec<AgentRunRow>) {
    if !root.is_dir() {
        return;
    }
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(dir = %root.display(), error = %e, "failed to read session directory");
            return;
        }
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let session_file = dir.join("session.json");
        if let Some(dto) = try_load_session_for_runs(&session_file) {
            let (codename, codename_derived) = crate::codename::named(
                dto.codename.as_deref(),
                dto.session_id.as_deref().unwrap_or_default(),
                dto.agent_name.as_deref(),
            );
            for run in dto.runs {
                // The turn's own `RunStart` (cached process-wide): what it
                // recorded decides its customer before the session's does.
                let head = run
                    .transcript_path
                    .as_deref()
                    .filter(|t| !t.is_empty())
                    .map(|t| crate::usage_sources::head_of(std::path::Path::new(t)))
                    .unwrap_or_default();
                out.push(AgentRunRow {
                    codename: codename.clone(),
                    codename_derived,
                    run_id: run.run_id,
                    source: "session",
                    agent: dto.agent_name.clone(),
                    session_id: dto.session_id.clone(),
                    trigger_source: None,
                    status: run.status.as_ref().and_then(stringify_status),
                    started_at: run.started_at,
                    transcript_path: run.transcript_path,
                    usage: crate::usage::UsageSummary::default(),
                    turns: 0,
                    duration_ms: None,
                    host_id: None,
                    provider: dto.provider_name.clone().filter(|p| !p.is_empty()),
                    model: dto.model.clone().filter(|m| !m.is_empty()),
                    customer: None,
                    workspace_id: Some(head.workspace_id)
                        .filter(|w| !w.is_empty())
                        .or_else(|| dto.workspace_id.clone().filter(|w| !w.is_empty())),
                    recorded_customer: head.customer,
                    session_customer: dto.customer.clone(),
                });
            }
        }
    }
}

/// Dedupe `rows` by `run_id`, merging any row that was collected from BOTH
/// `collect_standalone_runs` (`<global>/transcripts/*.meta.json`) and
/// `collect_session_runs_from_dir` (`session.json`'s `runs[]` array).
///
/// A `trigger_source == "session_turn"` run is recorded on disk in BOTH
/// places, so before this pass every such run_id appears twice in the
/// concatenated list — 55 duplicate rows on the operator's data (2026-07-23
/// feedback round). Merge rule:
///   - Every field prefers whichever side has a non-`None` value.
///   - When BOTH sides carry a value, the SESSION-derived value wins by
///     default (sessions carry the real end-state, e.g. `status`) — EXCEPT
///     `trigger_source`, where the STANDALONE value wins, because
///     `collect_session_runs_from_dir` never sets it (there being no real
///     conflict, standalone's value must simply survive the merge).
///   - `source` is recomputed on the merged row rather than kept from
///     whichever side happened to be seen first: `"session"` when the
///     merged row carries a `session_id` (the run belongs to a session),
///     else `"standalone"` — preserving the DTO's existing meaning of
///     `source` for the one row that now represents both origins.
///
/// Rows are matched by `run_id`, EXCEPT an empty `run_id` (a defensively
/// tolerated but never-expected shape from a corrupt `.meta.json` — see
/// `StandaloneMetaDto`'s `#[serde(default)]`) never collides with anything,
/// even another empty `run_id` row — merging those would silently fuse two
/// unrelated broken records into one.
///
/// Preserves the first-seen order of non-colliding rows (stable).
fn dedupe_agent_runs_by_run_id(rows: Vec<AgentRunRow>) -> Vec<AgentRunRow> {
    let mut order: Vec<String> = Vec::with_capacity(rows.len());
    let mut by_key: HashMap<String, AgentRunRow> = HashMap::with_capacity(rows.len());

    for (idx, row) in rows.into_iter().enumerate() {
        let key = if row.run_id.is_empty() {
            format!("\u{0}empty#{idx}")
        } else {
            row.run_id.clone()
        };
        match by_key.remove(&key) {
            Some(existing) => {
                by_key.insert(key, merge_agent_run_rows(existing, row));
                // `key` is already present in `order` from its first insertion.
            }
            None => {
                order.push(key.clone());
                by_key.insert(key, row);
            }
        }
    }

    order
        .into_iter()
        .filter_map(|k| by_key.remove(&k))
        .collect()
}

/// Merge two `AgentRunRow`s that collided on the same `run_id` — see
/// `dedupe_agent_runs_by_run_id`'s doc comment for the merge rule.
fn merge_agent_run_rows(a: AgentRunRow, b: AgentRunRow) -> AgentRunRow {
    // Identify the session-sourced side for the field-level tie-breaks
    // below. In the realistic case exactly one of `a`/`b` is
    // `source == "session"` (the other `"standalone"`) — a session-turn run
    // colliding across the two collectors. If BOTH (or neither) happen to be
    // tagged the same way (e.g. the same session recorded under both
    // `sessions/` and `sessions-archive/`), there is no real
    // session-vs-standalone distinction to make; `a` is treated as the
    // "session" side arbitrarily so the merge stays deterministic.
    let (session, standalone) = if b.source == "session" && a.source != "session" {
        (b, a)
    } else {
        (a, b)
    };

    let session_id = session.session_id.or(standalone.session_id);
    let source: &'static str = if session_id.is_some() {
        "session"
    } else {
        "standalone"
    };

    AgentRunRow {
        run_id: session.run_id, // == standalone.run_id (the dedupe key)
        source,
        agent: session.agent.or(standalone.agent),
        session_id,
        // Sessions never set `trigger_source` (see
        // `collect_session_runs_from_dir`) — standalone's value must win or
        // it's lost entirely on merge.
        trigger_source: standalone.trigger_source.or(session.trigger_source),
        // Standalone meta.json never sets `status` — session's real
        // end-state wins whenever present.
        status: session.status.or(standalone.status),
        // When both exist these are two genuinely different (sub-second-apart)
        // instants for the same run — session records enqueue time, standalone
        // reads the transcript's actual `run_start`. Preferring session here
        // means the enqueue timestamp wins; the drift never changes sort order,
        // and both sides already emit `Z`-suffixed UTC so the merge is safe
        // against the `+00:00`-vs-`Z` lexicographic-sort hazard.
        started_at: session.started_at.or(standalone.started_at),
        transcript_path: session.transcript_path.or(standalone.transcript_path),
        // Usage/turns/duration are filled in AFTER this merge (by
        // `list_agent_runs`, keyed off the merged `transcript_path`) — the
        // defaults carried by both operands here are inert.
        usage: crate::usage::UsageSummary::default(),
        turns: 0,
        duration_ms: session.duration_ms.or(standalone.duration_ms),
        host_id: session.host_id.or(standalone.host_id),
        // The session's codename is the row's identity when the run is a
        // session turn; a plain merge collision keeps the session side too.
        codename: session.codename,
        codename_derived: session.codename_derived,
        // Standalone's comes from the turn's own `RunStart` — the provider /
        // model that actually served it — so it wins over the session's.
        provider: standalone.provider.or(session.provider),
        model: standalone.model.or(session.model),
        // The turn's own `RunStart` records the customer it ran under; the
        // session's is only its latest turn's, inherited by a legacy turn.
        customer: None,
        recorded_customer: standalone.recorded_customer.or(session.recorded_customer),
        session_customer: session.session_customer.or(standalone.session_customer),
        workspace_id: standalone.workspace_id.or(session.workspace_id),
    }
}

/// Attribute each local agent run to its customer: the one its own
/// `RunStart` recorded (a slug, or `null` = none — a recorded none stays none
/// whatever its project is assigned to now); for a LEGACY transcript only,
/// the customer inherited from its session (`customer_derived`), else its
/// workspace's CURRENT assignment (`customer_derived`); a legacy run with no
/// workspace has none. `fail_closed` (a customer filter): an assignment that
/// cannot be read fails the request; otherwise (an unfiltered list) that
/// row carries no customer keys and its workspace is warned about once.
fn attribute_agent_runs(
    lookup: &mut crate::customers::CustomerLookup,
    rows: &mut [AgentRunRow],
    fail_closed: bool,
) -> Result<(), crate::error::ApiError> {
    use crate::customers::{Attribution, Recorded};
    for row in rows {
        let (field, inherited) =
            crate::customers::session_turn_customer(&row.recorded_customer, &row.session_customer);
        let recorded = Recorded::of(&field);
        let who = match (recorded, row.workspace_id.as_deref()) {
            (Recorded::Legacy, None) => Some(Attribution {
                slug: None,
                derived: false,
            }),
            (_, ws) => {
                let ws = ws.unwrap_or_default();
                if fail_closed {
                    Some(lookup.attribute(recorded, ws)?)
                } else {
                    lookup.attribute_for_listing(recorded, ws)
                }
            }
        };
        row.customer = who.map(|w| w.inherited(inherited).into());
    }
    Ok(())
}

/// Collect every local agent-run row (standalone transcripts + active and
/// archived session runs), dedupe by `run_id` (see
/// `dedupe_agent_runs_by_run_id`), and sort newest-first by `started_at`.
///
/// Extracted out of `list_agent_runs` so it's directly unit-testable: the
/// standalone and session branches populate `started_at` from two different
/// sources (a transcript's `run_start` line vs. a session.json field
/// deserialized as a plain `String`), and both this sort AND
/// `host_fanout::sort_values_newest_first`'s fan-out merge compare those
/// strings LEXICOGRAPHICALLY. If the two sources ever disagree on timestamp
/// format (e.g. one emits `+00:00`, the other `Z`), rows silently mis-order —
/// see `read_transcript_run_start`'s doc comment and `83c3494c`.
fn collect_and_sort_local_agent_runs(global_dir: &std::path::Path) -> Vec<AgentRunRow> {
    let mut local_rows = collect_standalone_runs(global_dir);
    collect_session_runs_from_dir(&global_dir.join("sessions"), &mut local_rows);
    collect_session_runs_from_dir(&global_dir.join("sessions-archive"), &mut local_rows);

    let mut local_rows = dedupe_agent_runs_by_run_id(local_rows);

    // Sort newest-first: rows with a timestamp sort before those without;
    // ISO-8601 strings sort lexicographically.
    local_rows.sort_by(|a, b| match (&b.started_at, &a.started_at) {
        (Some(bt), Some(at)) => bt.cmp(at),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    local_rows
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct AgentRunsQuery {
    // Flat fields, NOT `#[serde(flatten)] PageQuery` — serde_urlencoded (axum
    // `Query`) cannot deserialize integers through a flattened struct.
    offset: Option<usize>,
    limit: Option<usize>,
    lifecycle: Option<String>,
    /// Absent or `"all"` → fan-out across all hosts.
    /// `"local"` → local only.
    /// Any other value → proxy to that remote host.
    #[serde(default)]
    host: Option<String>,
    /// Optional RFC-3339 date-range bounds on `started_at` (perf &
    /// interaction arc, Plan 5 Task 5) — see `pagination::DateRangeQuery`'s
    /// doc comment for the closed-boundary / lenient-parse contract. Flat,
    /// same reason as every other field here — `#[serde(flatten)]` can't
    /// deserialize through `axum::Query`.
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    until: Option<String>,
    /// `?customer=<slug>|none` — see `list_agent_runs`.
    #[serde(default)]
    customer: Option<String>,
    /// `?q=` — the list query ([`crate::query::agent_runs::FIELDS`]).
    #[serde(default)]
    q: Option<String>,
    /// `?facets=1` — answer `{rows, facets, facets_partial}`.
    #[serde(default)]
    facets: Option<String>,
}

impl AgentRunsQuery {
    fn page(&self) -> crate::pagination::PageQuery {
        crate::pagination::PageQuery {
            offset: self.offset,
            limit: self.limit,
        }
    }

    fn range(&self) -> crate::pagination::DateRangeQuery {
        crate::pagination::DateRangeQuery {
            since: self.since.clone(),
            until: self.until.clone(),
        }
    }
}

/// Classify an agent-run status string into a lifecycle group.
/// `active`: still in progress. `failed`: errored/aborted/rejected.
/// `completed`: everything else (ok/completed/None standalone runs).
fn agent_in_lifecycle(status: Option<&str>, group: Option<&str>) -> bool {
    match group {
        None => true,
        Some("active") => matches!(
            status,
            Some("running") | Some("awaiting_approval") | Some("pending")
        ),
        Some("failed") => matches!(
            status,
            Some("error") | Some("failed") | Some("rejected") | Some("aborted")
        ),
        Some("completed") => !matches!(
            status,
            Some("running")
                | Some("awaiting_approval")
                | Some("pending")
                | Some("error")
                | Some("failed")
                | Some("rejected")
                | Some("aborted")
        ),
        _ => true, // unknown group → no filter
    }
}

// ---------------------------------------------------------------------------
// Shared fan-out helpers (re-exported from host_fanout)
// ---------------------------------------------------------------------------

use crate::api::host_fanout::{fan_out_via, sort_values_newest_first};

// ---------------------------------------------------------------------------
// `GET /api/runs/agents`
// ---------------------------------------------------------------------------

/// Usage + turns + duration of one local agent run — its own transcript plus
/// its recursive dispatch sub-runs (`<runs>/<run_id>/sub/…`), through the
/// shared usage fold. A missing transcript reads as `partial`, never an
/// error.
fn agent_run_metrics(
    store: &rupu_orchestrator::runs::RunStore,
    pricing: &rupu_config::PricingConfig,
    run_id: &str,
    transcript_path: &str,
) -> crate::usage::RunMetrics {
    let labeled = crate::usage_sources::with_dispatch_children(
        store,
        run_id,
        std::path::Path::new(transcript_path),
    );
    let u = crate::usage::transcripts_usage(&labeled);
    crate::usage::RunMetrics {
        usage: crate::usage::summarize_run_usage(&u, pricing),
        turns: u.turns,
        duration_ms: u.duration_ms,
    }
}

/// [`agent_run_metrics`] for each `(run_id, transcript_path, price key)`, in
/// order, off the async executor, each priced with its customer's pricing
/// (work with no customer, or an `Unknown` one — flagged — at the global
/// pricing).
/// Never fails: a panicked fold reports every run as an empty, `partial`
/// result.
async fn agent_runs_metrics(
    s: &AppState,
    runs: Vec<(String, String, crate::customers::PriceKey)>,
) -> Vec<crate::usage::RunMetrics> {
    let store = std::sync::Arc::clone(&s.run_store);
    let customer_pricing = std::sync::Arc::clone(&s.customer_pricing);
    let fallback_pricing = s.pricing.clone();
    let n = runs.len();
    crate::usage::usage_blocking(
        "agent_run_metrics",
        move || {
            let mut prices = crate::customers::PricingMemo::new(&customer_pricing);
            runs.iter()
                .map(|(id, tp, key)| {
                    let mut m = agent_run_metrics(&store, prices.get(key.slug()), id, tp);
                    m.usage.pricing_error = key.pricing_error(&mut prices);
                    m
                })
                .collect()
        },
        move || {
            let usage = crate::usage::summarize_run_usage(
                &crate::usage::unknown_usage(),
                &fallback_pricing,
            );
            vec![
                crate::usage::RunMetrics {
                    usage,
                    ..Default::default()
                };
                n
            ]
        },
    )
    .await
}

/// `GET /api/runs/agents[?host=<id>]` — returns agent runs from both standalone
/// transcripts and session invocations, merged and sorted newest-first by
/// `started_at`.
///
/// `?host=local`: returns only local runs.
/// `?host=all` or absent: fans out across all registered hosts and tags
/// every row with `host_id`.
/// `?host=<remote-id>`: proxies to that host and tags rows.
///
/// Missing directories return `[]` (no 500). Offline hosts contribute nothing
/// (warn + skip) and do not cause 500.
///
/// `?customer=` keeps the runs attributed to that customer (recorded on the
/// transcript's `RunStart`, a session turn falling back to its session's,
/// else the workspace's current assignment; `none` = no customer), and
/// `?q=` ([`crate::query::agent_runs::FIELDS`]) the runs it matches, AND-ed
/// with `lifecycle` / `since` / `until`, all before anything is paged. A
/// remote host's rows are filtered on the coordinator; a remote whose rows
/// can't report a field the filter reads (no `customer` key: too old to
/// say) is a 501 on `?host=<it>`, and skipped on the fan-out, named in
/// `X-Rupu-Hosts-Without-Customer` (or `X-Rupu-Hosts-Unfilterable`). A bad
/// slug is a 400; a `q` that doesn't parse a 400 `{error, token, code,
/// start, end}`. `?facets=1` answers `{rows, facets, facets_partial}`.
async fn list_agent_runs(
    State(s): State<AppState>,
    Query(q): Query<AgentRunsQuery>,
) -> Result<crate::query::ListResponse, crate::query::ListError> {
    let host = q.host.as_deref().unwrap_or("all");
    let filter = crate::query::RowFilter::new(
        crate::customers::CustomerFilter::parse(q.customer.as_deref())?,
        crate::query::ListQuery::parse(q.q.as_deref(), crate::query::agent_runs::FIELDS)?,
    );
    let facets = crate::query::wants_facets(q.facets.as_deref());
    let lifecycle = q.lifecycle.clone();
    let range = q.range();
    let scope = move |row: &serde_json::Value| {
        agent_in_lifecycle(row["status"].as_str(), lifecycle.as_deref())
            && range.contains_str(row["started_at"].as_str())
    };

    let rows = if host != "local" && host != "all" {
        // ── Single remote host ────────────────────────────────────────────
        let conn = crate::api::runs::resolve_host(&s, host)?;
        // Structured agent-run listing — works for SSH hosts (which can't
        // serve the generic proxy) by shelling `rupu transcript list`.
        let mut rows = conn
            .list_agent_runs()
            .await
            .map_err(crate::api::runs::host_list_error)?;
        for row in &mut rows {
            row["host_id"] = serde_json::json!(host);
        }
        rows
    } else {
        // ── Local runs: attributed (each workspace's assignment read once;
        // fail-closed when the filter reads a customer) ────────────────────
        let mut local_rows = collect_and_sort_local_agent_runs(&s.global_dir);
        let mut lookup = crate::customers::CustomerLookup::new(rupu_workspace::CustomerStore::new(
            &s.global_dir,
        ));
        attribute_agent_runs(&mut lookup, &mut local_rows, filter.reads_customer())?;
        let local_values: Vec<serde_json::Value> = local_rows
            .into_iter()
            .map(|mut r| {
                r.host_id = Some("local".to_string());
                serde_json::to_value(r).unwrap()
            })
            .collect();
        if host == "local" {
            local_values
        } else {
            fan_out_via(&s.hosts, local_values, "agent_runs", |c| async move {
                c.list_agent_runs().await
            })
            .await
        }
    };
    let mut rows = rows;
    // Rows from older remotes carry no codename; local rows already do (a
    // no-op for them, flag preserved). Before the filter: `codename:` reads it.
    for row in &mut rows {
        crate::codename::inject_codename_row(row, "run_id", Some("agent"));
    }
    // Newest-first before paging: a connector returns the host's whole list
    // in CLI / mirror order, and the web's per-host merge relies on each
    // host's pages arriving ordered by `started_at`.
    sort_values_newest_first(&mut rows, "started_at");

    let merged = crate::query::filter_merged(rows, &filter, scope, facets);
    if host != "local" && host != "all" {
        if let Some((h, field)) = merged.unfilterable.first() {
            return Err(crate::query::unfilterable_error(h, field).into());
        }
    }
    let headers = merged.headers();
    let mut page_values = crate::pagination::paginate(merged.rows, &q.page());

    // Fill usage for local rows on this page only (remote rows already have it)
    let local_agent_run = |row: &serde_json::Value| {
        if row["host_id"].as_str() != Some("local") {
            return None;
        }
        let tp = row["transcript_path"].as_str()?;
        let run_id = row["run_id"].as_str().unwrap_or_default();
        // A local row without the key is one whose attribution couldn't be
        // read: priced at the global rates, flagged.
        let key = match row.get("customer") {
            None => crate::customers::PriceKey::Unknown,
            Some(c) => crate::customers::PriceKey::Customer(c.as_str().map(String::from)),
        };
        Some((run_id.to_string(), tp.to_string(), key))
    };
    let wanted: Vec<(String, String, crate::customers::PriceKey)> =
        page_values.iter().filter_map(local_agent_run).collect();
    let mut metrics = agent_runs_metrics(&s, wanted).await.into_iter();
    for row in &mut page_values {
        if local_agent_run(row).is_some() {
            let m = metrics.next().unwrap_or_default();
            row["usage"] = serde_json::to_value(m.usage).unwrap();
            row["turns"] = serde_json::json!(m.turns);
            row["duration_ms"] = serde_json::to_value(m.duration_ms).unwrap();
        }
    }

    Ok(crate::query::ListResponse {
        headers,
        facets: facets.then(|| {
            crate::query::facet_counts(&merged.scoped, crate::query::agent_runs::FIELDS, false)
        }),
        rows: page_values,
    })
}

// ---------------------------------------------------------------------------
// Autoflow runs — /api/runs/autoflows
// ---------------------------------------------------------------------------

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct AutoflowRunsQuery {
    // Flat fields, NOT `#[serde(flatten)] PageQuery` — serde_urlencoded (axum
    // `Query`) cannot deserialize integers through a flattened struct.
    offset: Option<usize>,
    limit: Option<usize>,
    /// Absent or `"all"` → fan-out across all hosts.
    /// `"local"` → local only.
    /// Any other value → proxy to that remote host.
    #[serde(default)]
    host: Option<String>,
    /// Optional RFC-3339 date-range bounds on `started_at` — see
    /// `AgentRunsQuery.since/until`'s doc comment.
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    until: Option<String>,
}

impl AutoflowRunsQuery {
    fn page(&self) -> crate::pagination::PageQuery {
        crate::pagination::PageQuery {
            offset: self.offset,
            limit: self.limit,
        }
    }

    fn range(&self) -> crate::pagination::DateRangeQuery {
        crate::pagination::DateRangeQuery {
            since: self.since.clone(),
            until: self.until.clone(),
        }
    }
}

/// `GET /api/runs/autoflows[?host=<id>]` — returns the most-recent autoflow
/// cycle records.
///
/// `?host=local` or absent-with-no-remotes: local store only.
/// `?host=all` or absent-with-remotes: fan-out across all hosts.
/// `?host=<remote-id>`: proxy to that host.
///
/// A missing store directory is treated as "no cycles yet" and returns `[]`.
/// Offline hosts contribute nothing (warn + skip) and do not cause 500.
async fn list_autoflow_runs(
    State(s): State<AppState>,
    Query(q): Query<AutoflowRunsQuery>,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    let host = q.host.as_deref().unwrap_or("all");

    // ── Single remote host ────────────────────────────────────────────────────
    if host != "local" && host != "all" {
        let conn = crate::api::runs::resolve_host(&s, host)?;
        // Structured autoflow-cycle listing — SSH hosts aggregate cycles from
        // `rupu autoflow history` instead of the generic proxy.
        let mut rows = conn
            .list_autoflow_runs()
            .await
            .map_err(crate::api::runs::host_list_error)?;
        // Newest-first before paging — see `list_agent_runs`' remote branch.
        sort_values_newest_first(&mut rows, "started_at");
        return Ok(Json(
            crate::pagination::paginate(rows, &q.page())
                .into_iter()
                .map(|mut row| {
                    row["host_id"] = serde_json::json!(host);
                    row
                })
                .collect(),
        ));
    }

    // ── Load local cycles ─────────────────────────────────────────────────────
    let store_root = s.global_dir.join("autoflows").join("history");
    let store = AutoflowHistoryStore::new(store_root);
    let local_records = match store.list_recent(100) {
        Ok(r) => r,
        Err(AutoflowHistoryStoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            Vec::new()
        }
        Err(e) => return Err(crate::error::ApiError::internal(e.to_string())),
    };
    let local_rows: Vec<AutoflowCycleRow> = local_records
        .into_iter()
        .map(AutoflowCycleRow::from)
        .collect();

    // ── Local-only path ───────────────────────────────────────────────────────
    if host == "local" {
        // list_recent already returns newest-first. Filter by date range,
        // paginate, then roll up usage across each cycle's runs on the page
        // only.
        let range = q.range();
        let local_rows: Vec<AutoflowCycleRow> = local_rows
            .into_iter()
            .filter(|r| range.contains_str(Some(&r.started_at)))
            .collect();
        let mut page_rows = crate::pagination::paginate(local_rows, &q.page());
        let run_ids: Vec<String> = page_rows
            .iter()
            .flat_map(|r| r.run_ids.iter().cloned())
            .collect();
        let mut summaries = crate::usage::summarize_runs_blocking(
            std::sync::Arc::clone(&s.run_store),
            run_ids,
            s.global_dir.clone(),
            std::sync::Arc::clone(&s.customer_pricing),
        )
        .await
        .into_iter();
        for row in &mut page_rows {
            row.host_id = Some("local".to_string());
            let n = row.run_ids.len();
            row.usage = crate::usage::rollup(summaries.by_ref().take(n));
        }
        return Ok(Json(
            page_rows
                .into_iter()
                .map(|r| serde_json::to_value(r).unwrap())
                .collect(),
        ));
    }

    // ── Fan-out path (host == "all") ──────────────────────────────────────────
    let local_values: Vec<serde_json::Value> = local_rows
        .into_iter()
        .map(|mut r| {
            r.host_id = Some("local".to_string());
            // Usage is filled after pagination for local rows on the page.
            serde_json::to_value(r).unwrap()
        })
        .collect();

    let mut all_values = fan_out_via(&s.hosts, local_values, "autoflow_runs", |c| async move {
        c.list_autoflow_runs().await
    })
    .await;

    sort_values_newest_first(&mut all_values, "started_at");

    let range = q.range();
    all_values.retain(|row| range.contains_str(row["started_at"].as_str()));

    let mut page_values = crate::pagination::paginate(all_values, &q.page());

    // Fill usage for local rows on this page (remote rows already have it)
    let local_cycle_runs = |row: &serde_json::Value| -> Option<Vec<String>> {
        if row["host_id"].as_str() != Some("local") {
            return None;
        }
        Some(
            row["run_ids"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        )
    };
    let run_ids: Vec<String> = page_values
        .iter()
        .filter_map(local_cycle_runs)
        .flatten()
        .collect();
    let mut summaries = crate::usage::summarize_runs_blocking(
        std::sync::Arc::clone(&s.run_store),
        run_ids,
        s.global_dir.clone(),
        std::sync::Arc::clone(&s.customer_pricing),
    )
    .await
    .into_iter();
    for row in &mut page_values {
        if let Some(ids) = local_cycle_runs(row) {
            row["usage"] =
                serde_json::to_value(crate::usage::rollup(summaries.by_ref().take(ids.len())))
                    .unwrap();
        }
    }

    Ok(Json(page_values))
}

// ---------------------------------------------------------------------------
// Autoflow events — /api/runs/autoflows/events
// ---------------------------------------------------------------------------

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct AutoflowEventsQuery {
    // Flat fields — same serde_urlencoded reason as above.
    offset: Option<usize>,
    limit: Option<usize>,
    /// Absent or `"all"` → fan-out across all hosts.
    /// `"local"` → local only.
    /// Any other value → proxy to that remote host.
    #[serde(default)]
    host: Option<String>,
    /// Optional RFC-3339 date-range bounds on `at` — see
    /// `AgentRunsQuery.since/until`'s doc comment.
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    until: Option<String>,
}

impl AutoflowEventsQuery {
    fn page(&self) -> crate::pagination::PageQuery {
        crate::pagination::PageQuery {
            offset: self.offset,
            limit: self.limit,
        }
    }

    fn range(&self) -> crate::pagination::DateRangeQuery {
        crate::pagination::DateRangeQuery {
            since: self.since.clone(),
            until: self.until.clone(),
        }
    }
}

/// Stringify an `AutoflowCycleEventKind` into its serde snake_case tag.
fn kind_to_snake_case(kind: AutoflowCycleEventKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{kind:?}").to_lowercase())
}

/// Only these event kinds represent actionable per-launch activity worth
/// surfacing as a row on the Autoflows page.
fn is_actionable_kind(kind: AutoflowCycleEventKind) -> bool {
    matches!(
        kind,
        AutoflowCycleEventKind::RunLaunched
            | AutoflowCycleEventKind::AwaitingHuman
            | AutoflowCycleEventKind::AwaitingExternal
            | AutoflowCycleEventKind::CycleFailed
    )
}

/// `GET /api/runs/autoflows/events[?host=<id>]` — returns the most-recent
/// actionable autoflow events (launched runs + awaiting/failed signals),
/// newest-first.
///
/// `?host=local` or absent-with-no-remotes: local store only.
/// `?host=all` or absent-with-remotes: fan-out across all hosts.
/// `?host=<remote-id>`: proxy to that host.
///
/// A missing store directory is treated as "no events yet" and returns `[]`.
/// Offline hosts contribute nothing (warn + skip) and do not cause 500.
async fn list_autoflow_events(
    State(s): State<AppState>,
    Query(q): Query<AutoflowEventsQuery>,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    let host = q.host.as_deref().unwrap_or("all");

    // ── Single remote host ────────────────────────────────────────────────────
    if host != "local" && host != "all" {
        let conn = crate::api::runs::resolve_host(&s, host)?;
        // Structured autoflow-event listing — SSH hosts source events from
        // `rupu autoflow history` instead of the generic proxy.
        let mut rows = conn
            .list_autoflow_events()
            .await
            .map_err(crate::api::runs::host_list_error)?;
        // Newest-first before paging — see `list_agent_runs`' remote branch.
        sort_values_newest_first(&mut rows, "at");
        return Ok(Json(
            crate::pagination::paginate(rows, &q.page())
                .into_iter()
                .map(|mut row| {
                    row["host_id"] = serde_json::json!(host);
                    row
                })
                .collect(),
        ));
    }

    // ── Load local events ─────────────────────────────────────────────────────
    let store_root = s.global_dir.join("autoflows").join("history");
    let store = AutoflowHistoryStore::new(store_root);
    let local_records = match store.list_recent_events(200) {
        Ok(r) => r,
        Err(AutoflowHistoryStoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            Vec::new()
        }
        Err(e) => return Err(crate::error::ApiError::internal(e.to_string())),
    };

    let local_rows: Vec<AutoflowEventRow> = local_records
        .into_iter()
        .filter(|rec| is_actionable_kind(rec.event.kind))
        .map(|rec| AutoflowEventRow {
            event_id: rec.event_id,
            cycle_id: rec.cycle_id,
            at: rec.at,
            kind: kind_to_snake_case(rec.event.kind),
            workflow: rec.event.workflow,
            // `cycle_failed` events only ever populate `issue_ref` (no
            // display-friendly variant is computed for them) — fall back so
            // the UI still gets an issue reference to show. Mirrors
            // `run_resolve.rs`'s `entity` field derivation.
            issue_display_ref: rec.event.issue_display_ref.or(rec.event.issue_ref),
            run_id: rec.event.run_id,
            status: rec.event.status,
            worker_name: rec.worker_name,
            usage: crate::usage::UsageSummary::default(),
            turns: None,
            duration_ms: None,
            detail: rec.event.detail,
            repo_ref: rec.event.repo_ref,
            host_id: None,
        })
        .collect();

    // ── Local-only path ───────────────────────────────────────────────────────
    if host == "local" {
        let range = q.range();
        let local_rows: Vec<AutoflowEventRow> = local_rows
            .into_iter()
            .filter(|r| range.contains_str(Some(&r.at)))
            .collect();
        let mut page_rows = crate::pagination::paginate(local_rows, &q.page());
        let run_ids: Vec<String> = page_rows.iter().filter_map(|r| r.run_id.clone()).collect();
        let mut all_metrics = crate::usage::run_metrics_blocking(
            std::sync::Arc::clone(&s.run_store),
            run_ids,
            s.global_dir.clone(),
            std::sync::Arc::clone(&s.customer_pricing),
        )
        .await
        .into_iter();
        for row in &mut page_rows {
            row.host_id = Some("local".to_string());
            if row.run_id.is_some() {
                let metrics = all_metrics.next().unwrap_or_default();
                row.usage = metrics.usage;
                row.turns = Some(metrics.turns);
                row.duration_ms = metrics.duration_ms;
            }
        }
        return Ok(Json(
            page_rows
                .into_iter()
                .map(|r| serde_json::to_value(r).unwrap())
                .collect(),
        ));
    }

    // ── Fan-out path (host == "all") ──────────────────────────────────────────
    let local_values: Vec<serde_json::Value> = local_rows
        .into_iter()
        .map(|mut r| {
            r.host_id = Some("local".to_string());
            // Usage filled after pagination for local rows on the page.
            serde_json::to_value(r).unwrap()
        })
        .collect();

    let mut all_values = fan_out_via(&s.hosts, local_values, "autoflow_events", |c| async move {
        c.list_autoflow_events().await
    })
    .await;

    sort_values_newest_first(&mut all_values, "at");

    let range = q.range();
    all_values.retain(|row| range.contains_str(row["at"].as_str()));

    let mut page_values = crate::pagination::paginate(all_values, &q.page());

    // Fill usage/turns/duration for local rows on this page (remote rows
    // already have them, filled by the remote host's own local branch above).
    let local_event_run = |row: &serde_json::Value| -> Option<String> {
        if row["host_id"].as_str() != Some("local") {
            return None;
        }
        row["run_id"].as_str().map(|s| s.to_string())
    };
    let run_ids: Vec<String> = page_values.iter().filter_map(local_event_run).collect();
    let mut all_metrics = crate::usage::run_metrics_blocking(
        std::sync::Arc::clone(&s.run_store),
        run_ids,
        s.global_dir.clone(),
        std::sync::Arc::clone(&s.customer_pricing),
    )
    .await
    .into_iter();
    for row in &mut page_values {
        if local_event_run(row).is_some() {
            let metrics = all_metrics.next().unwrap_or_default();
            row["usage"] = serde_json::to_value(&metrics.usage).unwrap();
            row["turns"] = serde_json::to_value(metrics.turns).unwrap();
            row["duration_ms"] = serde_json::to_value(metrics.duration_ms).unwrap();
        }
    }

    Ok(Json(page_values))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rupu_runtime::{AutoflowCycleEvent, AutoflowCycleMode, AutoflowHistoryEventRecord};
    use std::fs;

    #[test]
    fn agent_lifecycle_classifies() {
        assert!(agent_in_lifecycle(Some("running"), Some("active")));
        assert!(agent_in_lifecycle(Some("error"), Some("failed")));
        assert!(agent_in_lifecycle(Some("aborted"), Some("failed")));
        assert!(agent_in_lifecycle(Some("ok"), Some("completed")));
        assert!(agent_in_lifecycle(None, Some("completed"))); // standalone, no status → completed
        assert!(!agent_in_lifecycle(Some("running"), Some("completed")));
        assert!(agent_in_lifecycle(Some("running"), None)); // no filter → all
    }

    // ── standalone-run liveness (pid) drives status ────────────────────────────
    //
    // A `rupu run` writes `<run_id>.meta.json` BEFORE the agent loop starts,
    // and standalone metadata carries no `status` field — so a genuinely
    // live run's row used to fall straight into the "completed" lifecycle
    // group (`agent_in_lifecycle(None, Some("completed"))` == true). The
    // `pid` field added for the CLI's duplicate-execution guard is the
    // liveness signal that fixes this: when it's present and the process is
    // still alive, report the row as `running` — the exact string the
    // status pill's `RunStatusStr`/`STATUS.running` lexicon and
    // `agent_in_lifecycle`'s `"active"` group already understand. A dead or
    // absent pid must behave exactly as before.

    #[test]
    fn standalone_run_with_live_pid_reports_running_and_is_active() {
        let tmp = tempfile::tempdir().unwrap();
        // The test process's own pid is guaranteed alive for the test's
        // duration — no need to spawn a child process to get a live pid.
        let live_pid = std::process::id();
        write_standalone_meta_with_pid(tmp.path(), "run_live", live_pid);

        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status.as_deref(), Some("running"));
        assert!(agent_in_lifecycle(
            rows[0].status.as_deref(),
            Some("active")
        ));
        assert!(!agent_in_lifecycle(
            rows[0].status.as_deref(),
            Some("completed")
        ));
    }

    #[test]
    fn standalone_run_with_dead_pid_behaves_exactly_as_today() {
        let tmp = tempfile::tempdir().unwrap();
        // u32::MAX is not a valid live pid on any supported platform.
        write_standalone_meta_with_pid(tmp.path(), "run_dead", u32::MAX);

        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, None);
        assert!(agent_in_lifecycle(
            rows[0].status.as_deref(),
            Some("completed")
        ));
    }

    #[test]
    fn standalone_run_with_no_pid_behaves_exactly_as_today() {
        let tmp = tempfile::tempdir().unwrap();
        // Legacy metadata predating the `pid` field — no `pid` key at all.
        write_standalone_meta(tmp.path(), "run_legacy", None, None);

        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, None);
        assert!(agent_in_lifecycle(
            rows[0].status.as_deref(),
            Some("completed")
        ));
    }

    // ── Standalone liveness probe ─────────────────────────────────────────────
    //
    // `pid_is_running` is a `kill(2)` syscall, so every pid-bearing row is
    // resolved on every request. These tests pin that: liveness does not
    // depend on a row's position in the list, and a pid shared by several
    // rows costs one probe.

    /// Like `write_standalone_meta_with_pid`, but also writes a companion
    /// transcript `run_start` event so the row gets a real `started_at` —
    /// which is what puts these rows in a known newest-first order.
    fn write_standalone_meta_with_pid_and_started_at(
        global: &std::path::Path,
        run_id: &str,
        pid: u32,
        started_at: &str,
    ) {
        write_standalone_meta_with_pid(global, run_id, pid);
        write_transcript_run_start(global, run_id, "probe-test-agent", started_at);
    }

    #[test]
    fn standalone_probe_reports_running_for_a_live_pid() {
        let tmp = tempfile::tempdir().unwrap();
        let live_pid = std::process::id();
        write_standalone_meta_with_pid_and_started_at(
            tmp.path(),
            "run_newest",
            111_111,
            "2026-06-01T00:00:03Z",
        );
        write_standalone_meta_with_pid_and_started_at(
            tmp.path(),
            "run_live",
            live_pid,
            "2026-06-01T00:00:02Z",
        );

        let rows = collect_standalone_runs(tmp.path());
        let live_row = rows.iter().find(|r| r.run_id == "run_live").unwrap();
        assert_eq!(live_row.status.as_deref(), Some("running"));
        assert!(agent_in_lifecycle(
            live_row.status.as_deref(),
            Some("active")
        ));
    }

    /// The behavior the removed 50-pid cap used to get wrong: a live run
    /// that has fallen behind newer rows in the newest-first ordering was
    /// never probed at all and so was displayed as completed. With a
    /// syscall-backed probe there is no budget to fall outside of — the
    /// OLDEST row here is the live one, and it must read as running.
    #[test]
    fn standalone_probe_reports_running_however_old_the_row_is() {
        let tmp = tempfile::tempdir().unwrap();
        let live_pid = std::process::id();
        for (i, run_id) in ["run_a", "run_b", "run_c", "run_d"].iter().enumerate() {
            write_standalone_meta_with_pid_and_started_at(
                tmp.path(),
                run_id,
                // Distinct dead pids, so none of them dedupes with another.
                200_000 + i as u32,
                &format!("2026-06-01T00:00:{:02}Z", 10 - i),
            );
        }
        write_standalone_meta_with_pid_and_started_at(
            tmp.path(),
            "run_oldest_but_live",
            live_pid,
            "2026-06-01T00:00:01Z",
        );

        let rows = collect_standalone_runs(tmp.path());
        let oldest = rows
            .iter()
            .find(|r| r.run_id == "run_oldest_but_live")
            .unwrap();
        assert_eq!(
            oldest.status.as_deref(),
            Some("running"),
            "the oldest row's live pid must still be probed"
        );
        assert!(agent_in_lifecycle(oldest.status.as_deref(), Some("active")));
    }

    /// A pid repeated across rows is probed once and the answer reused, so
    /// probe count is bounded by DISTINCT pids rather than by row count.
    #[test]
    fn standalone_probe_dedupes_a_pid_shared_by_several_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let live_pid = std::process::id();
        write_standalone_meta_with_pid_and_started_at(
            tmp.path(),
            "run_1",
            live_pid,
            "2026-06-01T00:00:02Z",
        );
        write_standalone_meta_with_pid_and_started_at(
            tmp.path(),
            "run_2",
            live_pid,
            "2026-06-01T00:00:01Z",
        );

        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(row.status.as_deref(), Some("running"));
        }
    }

    // ── A1: collect_standalone_runs fills agent + started_at ──────────────────

    /// Write `<global>/transcripts/<run_id>.meta.json` + a matching
    /// `.jsonl` transcript whose first line is (optionally) a `run_start`
    /// event, or arbitrary text when `first_line` is `Some(garbage)`.
    fn write_standalone_meta(
        global: &std::path::Path,
        run_id: &str,
        session_id: Option<&str>,
        trigger_source: Option<&str>,
    ) {
        let dir = global.join("transcripts");
        fs::create_dir_all(&dir).unwrap();
        let meta = serde_json::json!({
            "run_id": run_id,
            "session_id": session_id,
            "trigger_source": trigger_source,
        });
        fs::write(
            dir.join(format!("{run_id}.meta.json")),
            serde_json::to_string(&meta).unwrap(),
        )
        .unwrap();
    }

    /// Like `write_standalone_meta`, but also stamps a `pid` field — the
    /// liveness signal `StandaloneRunMetadata::pid` adds on the CLI side.
    fn write_standalone_meta_with_pid(global: &std::path::Path, run_id: &str, pid: u32) {
        let dir = global.join("transcripts");
        fs::create_dir_all(&dir).unwrap();
        let meta = serde_json::json!({
            "run_id": run_id,
            "session_id": null,
            "trigger_source": null,
            "pid": pid,
        });
        fs::write(
            dir.join(format!("{run_id}.meta.json")),
            serde_json::to_string(&meta).unwrap(),
        )
        .unwrap();
    }

    fn write_transcript_run_start(
        global: &std::path::Path,
        run_id: &str,
        agent: &str,
        started_at: &str,
    ) {
        let dir = global.join("transcripts");
        fs::create_dir_all(&dir).unwrap();
        let ev = rupu_transcript::Event::RunStart {
            run_id: run_id.to_string(),
            workspace_id: "ws".into(),
            agent: agent.to_string(),
            provider: "anthropic".into(),
            model: "claude".into(),
            started_at: started_at.parse().unwrap(),
            mode: rupu_transcript::RunMode::Ask,
            schema: None,
            system_prompt: None,
            codename: None,
            customer: None,
            launch_skills: Vec::new(),
            launch_preload_skills: Vec::new(),
            launch_args: Vec::new(),
        };
        let line = serde_json::to_string(&ev).unwrap();
        fs::write(dir.join(format!("{run_id}.jsonl")), format!("{line}\n")).unwrap();
    }

    fn write_session_json(
        global: &std::path::Path,
        dirname: &str,
        session_id: &str,
        agent_name: &str,
    ) {
        let dir = global.join(dirname).join(session_id);
        fs::create_dir_all(&dir).unwrap();
        let session = serde_json::json!({
            "agent_name": agent_name,
            "session_id": session_id,
            "runs": [],
        });
        fs::write(
            dir.join("session.json"),
            serde_json::to_string(&session).unwrap(),
        )
        .unwrap();
    }

    /// Like `write_session_json`, but embeds one run entry — the shape
    /// `collect_session_runs_from_dir` actually reads `started_at` from
    /// (`SessionRunRecordDto`), for sort-order regression tests.
    fn write_session_json_with_run(
        global: &std::path::Path,
        dirname: &str,
        session_id: &str,
        run_id: &str,
        started_at: &str,
    ) {
        let dir = global.join(dirname).join(session_id);
        fs::create_dir_all(&dir).unwrap();
        let session = serde_json::json!({
            "agent_name": "session-agent",
            "session_id": session_id,
            "runs": [
                {
                    "run_id": run_id,
                    "started_at": started_at,
                    "status": "ok",
                }
            ],
        });
        fs::write(
            dir.join("session.json"),
            serde_json::to_string(&session).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn standalone_row_codename_stored_else_derived() {
        // Legacy transcript (no codename) -> derived from (run_id, agent).
        let tmp = tempfile::tempdir().unwrap();
        write_standalone_meta(tmp.path(), "run_01J9ZQ3K4M5N6P7Q8R9S0T1V2W", None, None);
        write_transcript_run_start(
            tmp.path(),
            "run_01J9ZQ3K4M5N6P7Q8R9S0T1V2W",
            "triage",
            "2026-01-01T00:00:00Z",
        );
        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows[0].codename, "jade-reef/numbat");
        assert!(rows[0].codename_derived);

        // Stored RunStart.codename wins.
        let tmp = tempfile::tempdir().unwrap();
        write_standalone_meta(tmp.path(), "run_named", None, None);
        let ev = rupu_transcript::Event::RunStart {
            run_id: "run_named".into(),
            workspace_id: "ws".into(),
            agent: "triage".into(),
            provider: "anthropic".into(),
            model: "claude".into(),
            started_at: "2026-01-01T00:00:00Z".parse().unwrap(),
            mode: rupu_transcript::RunMode::Ask,
            schema: None,
            system_prompt: None,
            codename: Some("cobalt-harbor/heron".into()),
            customer: None,
            launch_skills: Vec::new(),
            launch_preload_skills: Vec::new(),
            launch_args: Vec::new(),
        };
        let dir = tmp.path().join("transcripts");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("run_named.jsonl"),
            format!("{}\n", serde_json::to_string(&ev).unwrap()),
        )
        .unwrap();
        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows[0].codename, "cobalt-harbor/heron");
        assert!(!rows[0].codename_derived);
    }

    #[test]
    fn standalone_row_carries_run_start_provider_and_model() {
        let tmp = tempfile::tempdir().unwrap();
        write_standalone_meta(tmp.path(), "run_pm", None, None);
        write_transcript_run_start(tmp.path(), "run_pm", "triage", "2026-01-01T00:00:00Z");
        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows[0].provider.as_deref(), Some("anthropic"));
        assert_eq!(rows[0].model.as_deref(), Some("claude"));
        let v = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(v["provider"], "anthropic");
        assert_eq!(v["model"], "claude");
    }

    #[test]
    fn session_row_carries_session_provider_and_model() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions").join("ses_pm");
        fs::create_dir_all(&dir).unwrap();
        let session = serde_json::json!({
            "agent_name": "session-agent",
            "session_id": "ses_pm",
            "provider_name": "openai",
            "model": "gpt-5",
            "runs": [{ "run_id": "run_s", "started_at": "2026-03-01T10:05:00Z" }],
        });
        fs::write(dir.join("session.json"), session.to_string()).unwrap();
        let mut out = Vec::new();
        collect_session_runs_from_dir(&tmp.path().join("sessions"), &mut out);
        assert_eq!(out[0].provider.as_deref(), Some("openai"));
        assert_eq!(out[0].model.as_deref(), Some("gpt-5"));
    }

    #[test]
    fn session_row_codename_stored_else_derived() {
        let tmp = tempfile::tempdir().unwrap();
        write_session_json_with_run(
            tmp.path(),
            "sessions",
            "ses_01J9ZQ3K4M5N6P7Q8R9S0T1V2W",
            "run_s1",
            "2026-03-01T10:05:00Z",
        );
        let mut out = Vec::new();
        collect_session_runs_from_dir(&tmp.path().join("sessions"), &mut out);
        assert_eq!(
            out[0].codename,
            rupu_codename::derive_legacy("ses_01J9ZQ3K4M5N6P7Q8R9S0T1V2W", Some("session-agent"))
        );
        assert!(out[0].codename_derived);

        // Stored session codename wins.
        let dir = tmp.path().join("sessions2").join("ses_x");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("session.json"),
            serde_json::json!({
                "agent_name": "a", "session_id": "ses_x", "codename": "cobalt-harbor/heron",
                "runs": [{"run_id": "r", "started_at": "2026-03-01T10:05:00Z"}]
            })
            .to_string(),
        )
        .unwrap();
        let mut out = Vec::new();
        collect_session_runs_from_dir(&tmp.path().join("sessions2"), &mut out);
        assert_eq!(out[0].codename, "cobalt-harbor/heron");
        assert!(!out[0].codename_derived);
    }

    #[test]
    fn standalone_run_fills_agent_and_started_at_from_transcript_run_start() {
        let tmp = tempfile::tempdir().unwrap();
        write_standalone_meta(tmp.path(), "run_a", None, None);
        write_transcript_run_start(tmp.path(), "run_a", "reviewer", "2026-01-01T00:00:00Z");

        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent.as_deref(), Some("reviewer"));
        assert_eq!(rows[0].started_at.as_deref(), Some("2026-01-01T00:00:00Z"));
    }

    #[test]
    fn standalone_run_missing_transcript_leaves_fields_none_without_panic() {
        let tmp = tempfile::tempdir().unwrap();
        // meta.json present, but no companion .jsonl at all.
        write_standalone_meta(tmp.path(), "run_b", None, None);

        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent, None);
        assert_eq!(rows[0].started_at, None);
    }

    #[test]
    fn standalone_run_corrupt_first_line_leaves_fields_none_without_panic() {
        let tmp = tempfile::tempdir().unwrap();
        write_standalone_meta(tmp.path(), "run_c", None, None);
        let dir = tmp.path().join("transcripts");
        fs::write(dir.join("run_c.jsonl"), "not json at all\n").unwrap();

        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent, None);
        assert_eq!(rows[0].started_at, None);
    }

    #[test]
    fn session_turn_run_falls_back_to_session_json_agent_name() {
        let tmp = tempfile::tempdir().unwrap();
        // meta references a session but the transcript itself has no usable
        // run_start (missing entirely here) — the session_turn fallback should
        // still resolve the agent from session.json.
        write_standalone_meta(tmp.path(), "run_d", Some("sess_1"), Some("session_turn"));
        write_session_json(tmp.path(), "sessions", "sess_1", "fixer");

        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent.as_deref(), Some("fixer"));
    }

    #[test]
    fn session_turn_run_checks_sessions_archive_too() {
        let tmp = tempfile::tempdir().unwrap();
        write_standalone_meta(tmp.path(), "run_e", Some("sess_2"), Some("session_turn"));
        write_session_json(tmp.path(), "sessions-archive", "sess_2", "archived-fixer");

        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent.as_deref(), Some("archived-fixer"));
    }

    #[test]
    fn two_session_turn_rows_sharing_a_session_both_resolve_from_one_session_json() {
        let tmp = tempfile::tempdir().unwrap();
        write_standalone_meta(tmp.path(), "run_f1", Some("sess_3"), Some("session_turn"));
        write_standalone_meta(tmp.path(), "run_f2", Some("sess_3"), Some("session_turn"));
        write_session_json(tmp.path(), "sessions", "sess_3", "shared-agent");

        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(row.agent.as_deref(), Some("shared-agent"));
        }
    }

    #[test]
    fn transcript_agent_takes_priority_over_session_turn_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        write_standalone_meta(tmp.path(), "run_g", Some("sess_4"), Some("session_turn"));
        write_transcript_run_start(
            tmp.path(),
            "run_g",
            "from-transcript",
            "2026-02-02T00:00:00Z",
        );
        write_session_json(tmp.path(), "sessions", "sess_4", "from-session");

        let rows = collect_standalone_runs(tmp.path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent.as_deref(), Some("from-transcript"));
    }

    /// Regression for the timestamp-format sort bug fixed in `83c3494c`
    /// ("serialize run list timestamps with serde, not to_rfc3339()") and
    /// reintroduced here: `read_transcript_run_start` must emit a `Z` suffix,
    /// matching the `Z` that session-branch rows already carry (their
    /// `started_at` is whatever was serde-serialized to `session.json` on
    /// disk), because both `list_agent_runs`'s local sort and
    /// `host_fanout::sort_values_newest_first`'s fan-out merge order rows
    /// with a plain LEXICOGRAPHIC string compare.
    ///
    /// A standalone (transcript-derived) row and a session row at the exact
    /// SAME instant are the deterministic way to pin this: digit differences
    /// anywhere in the date/time (even a single second) always decide a
    /// lexicographic comparison before either string's offset suffix is
    /// reached, so only an exact tie ever reaches the suffix — where `'+'`
    /// (0x2B) sorting before `'Z'` (0x5A) used to make a `+00:00`-suffixed
    /// row compare as strictly GREATER than (not equal to) an otherwise
    /// identical `Z`-suffixed row. Under the old `.to_rfc3339()` output that
    /// broke the stable sort's tie: the standalone row (inserted first, by
    /// `collect_standalone_runs`) got pushed behind the session row despite
    /// sharing its timestamp. With the `Z` fix the two compare as truly
    /// equal, and the stable sort keeps the standalone row first (its
    /// original position).
    #[test]
    fn standalone_and_session_rows_at_the_same_instant_are_not_misordered_by_timestamp_notation() {
        let tmp = tempfile::tempdir().unwrap();
        // Standalone row: agent/started_at recovered from the transcript's
        // run_start line via `read_transcript_run_start` (the code path this
        // regression protects).
        write_standalone_meta(tmp.path(), "run_tie_standalone", None, None);
        write_transcript_run_start(
            tmp.path(),
            "run_tie_standalone",
            "tie-agent",
            "2026-03-01T10:05:00Z",
        );
        // Session row: started_at is whatever's on disk verbatim — the
        // realistic shape is a serde-serialized `Z` string, at the SAME
        // instant as the standalone row above.
        write_session_json_with_run(
            tmp.path(),
            "sessions",
            "sess_tie",
            "run_tie_session",
            "2026-03-01T10:05:00Z",
        );

        let rows = collect_and_sort_local_agent_runs(tmp.path());
        assert_eq!(rows.len(), 2);
        // Sanity: both rows genuinely share the same started_at string —
        // this is a tie, not a "which is chronologically later" case.
        assert_eq!(rows[0].started_at, rows[1].started_at);
        // The stable sort must not reorder a tie: the standalone row,
        // collected first, stays first. Under the old `.to_rfc3339()`
        // (`+00:00`) output this assertion fails — the session row's `Z`
        // suffix compares as greater, pushing the standalone row second.
        assert_eq!(rows[0].run_id, "run_tie_standalone");
        assert_eq!(rows[1].run_id, "run_tie_session");
    }

    // ── Amendment #2 (2026-07-23 feedback round): dedupe by run_id ─────────────

    /// A session-turn run recorded in BOTH the standalone `.meta.json` AND
    /// its session's `runs[]` array (the exact shape that produced 55
    /// duplicate rows on the operator's data) collapses to ONE row, with
    /// fields merged per `dedupe_agent_runs_by_run_id`'s documented rule.
    #[test]
    fn session_turn_run_present_in_both_sources_dedupes_to_one_merged_row() {
        let tmp = tempfile::tempdir().unwrap();
        // Standalone side: agent resolved from the transcript, carries
        // trigger_source, never sets status.
        write_standalone_meta(
            tmp.path(),
            "run_dup",
            Some("sess_dup"),
            Some("session_turn"),
        );
        write_transcript_run_start(tmp.path(), "run_dup", "dup-agent", "2026-04-01T00:00:00Z");
        // Session side: same run_id embedded in session.json's runs[], with
        // a status (session.json's runs[] always has one) and a
        // deliberately different agent name, to pin the tie-break.
        write_session_json_with_run(
            tmp.path(),
            "sessions",
            "sess_dup",
            "run_dup",
            "2026-04-01T00:00:05Z",
        );

        let rows = collect_and_sort_local_agent_runs(tmp.path());
        assert_eq!(
            rows.len(),
            1,
            "the two sources' run_dup rows must collapse to one"
        );
        let row = &rows[0];
        assert_eq!(row.run_id, "run_dup");
        // session_id present on the merged row ⇒ source recomputed as
        // "session", regardless of which side inserted first.
        assert_eq!(row.source, "session");
        assert_eq!(row.session_id.as_deref(), Some("sess_dup"));
        // trigger_source only the standalone side ever sets — it must
        // survive the merge, not get clobbered by the session side's None.
        assert_eq!(row.trigger_source.as_deref(), Some("session_turn"));
        // status: only session.json's runs[] entries carry one
        // (`write_session_json_with_run` sets `"ok"`) — session wins.
        assert_eq!(row.status.as_deref(), Some("ok"));
        // agent: both sides have a value here — session wins per the
        // documented default tie-break.
        assert_eq!(row.agent.as_deref(), Some("session-agent"));
    }

    /// Two rows from different sources with DIFFERENT run_ids are untouched
    /// by the dedupe pass — no merging, no dropped rows.
    #[test]
    fn distinct_run_ids_across_sources_are_unaffected_by_dedupe() {
        let tmp = tempfile::tempdir().unwrap();
        write_standalone_meta(tmp.path(), "run_solo_standalone", None, None);
        write_transcript_run_start(
            tmp.path(),
            "run_solo_standalone",
            "solo-agent",
            "2026-04-02T00:00:00Z",
        );
        write_session_json_with_run(
            tmp.path(),
            "sessions",
            "sess_solo",
            "run_solo_session",
            "2026-04-03T00:00:00Z",
        );

        let rows = collect_and_sort_local_agent_runs(tmp.path());
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r.run_id == "run_solo_standalone"));
        assert!(rows.iter().any(|r| r.run_id == "run_solo_session"));
    }

    /// Defensive edge case: a `run_id` that is empty (a corrupt/incomplete
    /// `.meta.json` — see `StandaloneMetaDto`'s `#[serde(default)]`) must
    /// NEVER collide with another empty-`run_id` row. Deduping those would
    /// silently fuse two unrelated broken records into one.
    #[test]
    fn dedupe_never_merges_rows_sharing_an_empty_run_id() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("transcripts");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.meta.json"), r#"{"run_id":""}"#).unwrap();
        fs::write(dir.join("b.meta.json"), r#"{"run_id":""}"#).unwrap();

        let rows = collect_and_sort_local_agent_runs(tmp.path());
        assert_eq!(rows.len(), 2);
    }

    /// Direct unit test of the merge helper itself (no filesystem), pinning
    /// the exact field-by-field precedence documented on
    /// `dedupe_agent_runs_by_run_id`.
    #[test]
    fn merge_agent_run_rows_applies_the_documented_precedence() {
        fn row(
            source: &'static str,
            session_id: Option<&str>,
            trigger_source: Option<&str>,
            status: Option<&str>,
            agent: Option<&str>,
        ) -> AgentRunRow {
            AgentRunRow {
                run_id: "run_z".to_string(),
                source,
                agent: agent.map(str::to_string),
                session_id: session_id.map(str::to_string),
                trigger_source: trigger_source.map(str::to_string),
                status: status.map(str::to_string),
                started_at: None,
                transcript_path: None,
                usage: crate::usage::UsageSummary::default(),
                turns: 0,
                duration_ms: None,
                host_id: None,
                codename: format!("{source}-name"),
                codename_derived: false,
                provider: None,
                model: None,
                customer: None,
                workspace_id: None,
                recorded_customer: None,
                session_customer: None,
            }
        }

        let standalone = row(
            "standalone",
            Some("sess_z"),
            Some("session_turn"),
            None,
            Some("standalone-agent"),
        );
        let session = row(
            "session",
            Some("sess_z"),
            None,
            Some("ok"),
            Some("session-agent"),
        );

        let merged = merge_agent_run_rows(standalone, session);
        assert_eq!(merged.source, "session"); // session_id present
        assert_eq!(merged.trigger_source.as_deref(), Some("session_turn")); // standalone wins
        assert_eq!(merged.status.as_deref(), Some("ok")); // session wins
        assert_eq!(merged.agent.as_deref(), Some("session-agent")); // session wins (default)
        assert_eq!(merged.codename, "session-name"); // session's codename is the identity
    }

    // ── A2: autoflow event DTO forwards detail + issue_ref fallback ────────────

    fn cycle_failed_record(
        detail: Option<&str>,
        issue_ref: Option<&str>,
    ) -> AutoflowHistoryEventRecord {
        let cycle = AutoflowCycleRecord::new(AutoflowCycleMode::Tick, Utc::now());
        let event = AutoflowCycleEvent {
            kind: AutoflowCycleEventKind::CycleFailed,
            issue_ref: issue_ref.map(str::to_owned),
            issue_display_ref: None,
            detail: detail.map(str::to_owned),
            ..Default::default()
        };
        AutoflowHistoryEventRecord::from_cycle_event(&cycle, event, Utc::now())
    }

    #[test]
    fn autoflow_event_row_forwards_detail_and_falls_back_issue_display_ref() {
        let rec = cycle_failed_record(
            Some("workflow validation failed: missing step"),
            Some("github:acme/widgets#7"),
        );
        let row = AutoflowEventRow {
            event_id: rec.event_id.clone(),
            cycle_id: rec.cycle_id.clone(),
            at: rec.at.clone(),
            kind: kind_to_snake_case(rec.event.kind),
            workflow: rec.event.workflow.clone(),
            issue_display_ref: rec
                .event
                .issue_display_ref
                .clone()
                .or_else(|| rec.event.issue_ref.clone()),
            run_id: rec.event.run_id.clone(),
            status: rec.event.status.clone(),
            worker_name: rec.worker_name.clone(),
            usage: crate::usage::UsageSummary::default(),
            turns: None,
            duration_ms: None,
            detail: rec.event.detail.clone(),
            repo_ref: rec.event.repo_ref.clone(),
            host_id: None,
        };
        let v = serde_json::to_value(&row).unwrap();
        assert_eq!(
            v["detail"],
            serde_json::json!("workflow validation failed: missing step")
        );
        assert_eq!(
            v["issue_display_ref"],
            serde_json::json!("github:acme/widgets#7")
        );
        assert!(v.get("repo_ref").is_none(), "no repo named: no key");
        let mut named = row;
        named.repo_ref = Some("github:acme/widgets".into());
        let v = serde_json::to_value(&named).unwrap();
        assert_eq!(v["repo_ref"], serde_json::json!("github:acme/widgets"));
    }

    #[test]
    fn autoflow_event_row_omits_detail_when_absent() {
        let cycle = AutoflowCycleRecord::new(AutoflowCycleMode::Tick, Utc::now());
        let event = AutoflowCycleEvent {
            kind: AutoflowCycleEventKind::RunLaunched,
            run_id: Some("run_x".into()),
            ..Default::default()
        };
        let rec = AutoflowHistoryEventRecord::from_cycle_event(&cycle, event, Utc::now());
        let row = AutoflowEventRow {
            event_id: rec.event_id.clone(),
            cycle_id: rec.cycle_id.clone(),
            at: rec.at.clone(),
            kind: kind_to_snake_case(rec.event.kind),
            workflow: rec.event.workflow.clone(),
            issue_display_ref: rec
                .event
                .issue_display_ref
                .clone()
                .or_else(|| rec.event.issue_ref.clone()),
            run_id: rec.event.run_id.clone(),
            status: rec.event.status.clone(),
            worker_name: rec.worker_name.clone(),
            usage: crate::usage::UsageSummary::default(),
            turns: None,
            duration_ms: None,
            detail: rec.event.detail.clone(),
            repo_ref: rec.event.repo_ref.clone(),
            host_id: None,
        };
        let s = serde_json::to_string(&row).unwrap();
        assert!(!s.contains("\"detail\""));
        assert_eq!(row.run_id.as_deref(), Some("run_x"));
    }

    // ── turns / duration_ms: real source, not fabricated ───────────────────

    /// Seed a completed `RunRecord` whose single step's transcript carries
    /// two `Usage` events (→ `turns == 2`) and a `RunComplete` event with
    /// `duration_ms`. Mirrors `api::agents::tests::seed_run_with_agent_usage`
    /// (same run-store + step-result-record wiring), extended with the extra
    /// transcript events `run_metrics` needs.
    fn seed_completed_run_with_metrics(
        s: &AppState,
        run_id: &str,
        transcript_path: &std::path::Path,
    ) {
        let record = rupu_orchestrator::RunRecord {
            customer: None,
            id: run_id.into(),
            workflow_name: "wf".into(),
            status: rupu_orchestrator::RunStatus::Completed,
            inputs: std::collections::BTreeMap::new(),
            event: None,
            workspace_id: "ws1".into(),
            workspace_path: std::path::PathBuf::from("/tmp/proj"),
            transcript_dir: std::path::PathBuf::from("/tmp/proj/.rupu/transcripts"),
            started_at: Utc::now(),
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
        };
        s.run_store.create(record, "name: wf\n").unwrap();

        std::fs::create_dir_all(transcript_path.parent().unwrap()).unwrap();
        let events = [
            rupu_transcript::Event::RunStart {
                run_id: run_id.into(),
                workspace_id: "ws1".into(),
                agent: "triage".into(),
                provider: "anthropic".into(),
                model: "claude-opus-4-8".into(),
                started_at: Utc::now(),
                mode: rupu_transcript::RunMode::Ask,
                schema: None,
                system_prompt: None,
                codename: None,
                customer: None,
                launch_skills: Vec::new(),
                launch_preload_skills: Vec::new(),
                launch_args: Vec::new(),
            },
            rupu_transcript::Event::Usage {
                provider: "anthropic".into(),
                model: "claude-opus-4-8".into(),
                served_model: None,
                input_tokens: 100,
                output_tokens: 50,
                cached_tokens: 0,
                cache_write_tokens: 0,
                cache_write_long_tokens: 0,
                cache_write_unreported: false,
                purpose: None,
            },
            rupu_transcript::Event::Usage {
                provider: "anthropic".into(),
                model: "claude-opus-4-8".into(),
                served_model: None,
                input_tokens: 20,
                output_tokens: 10,
                cached_tokens: 0,
                cache_write_tokens: 0,
                cache_write_long_tokens: 0,
                cache_write_unreported: false,
                purpose: None,
            },
            rupu_transcript::Event::RunComplete {
                run_id: run_id.into(),
                status: rupu_transcript::RunStatus::Ok,
                total_tokens: 180,
                duration_ms: 4200,
                error: None,
                outcome: None,
            },
        ];
        let mut buf = Vec::new();
        for ev in &events {
            buf.extend(serde_json::to_vec(ev).unwrap());
            buf.push(b'\n');
        }
        std::fs::write(transcript_path, &buf).unwrap();

        s.run_store
            .append_step_result(
                run_id,
                &rupu_orchestrator::runs::StepResultRecord {
                    run_outcome: None,
                    step_id: "s1".into(),
                    run_id: run_id.into(),
                    transcript_path: transcript_path.to_path_buf(),
                    output: String::new(),
                    success: true,
                    skipped: false,
                    rendered_prompt: String::new(),
                    kind: rupu_orchestrator::runs::StepKind::Linear,
                    items: vec![],
                    findings: vec![],
                    iterations: 0,
                    resolved: true,
                    finished_at: Utc::now(),
                    loop_iteration: None,
                    host: None,
                    codename: None,
                    cause: None,
                    error: None,
                    started_at: None,
                },
            )
            .unwrap();
    }

    /// `list_autoflow_events` must surface `turns`/`duration_ms` for an event
    /// that links to a real run (computed from that run's own transcripts —
    /// never fabricated), and leave both `None` for an event with no
    /// `run_id` to measure at all.
    #[tokio::test]
    async fn list_autoflow_events_surfaces_real_turns_and_duration_for_linked_run() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        );

        seed_completed_run_with_metrics(&s, "run_1", &tmp.path().join("t1.jsonl"));

        let history = AutoflowHistoryStore::new(s.global_dir.join("autoflows").join("history"));
        let cycle = AutoflowCycleRecord::new(AutoflowCycleMode::Tick, Utc::now());

        // A launched run — has a run_id, so turns/duration_ms must be real.
        history
            .append_cycle_event(
                &cycle,
                AutoflowCycleEvent {
                    kind: AutoflowCycleEventKind::RunLaunched,
                    run_id: Some("run_1".into()),
                    ..Default::default()
                },
                Utc::now(),
            )
            .unwrap();
        // An awaiting-human event — no run_id, so nothing to measure.
        history
            .append_cycle_event(
                &cycle,
                AutoflowCycleEvent {
                    kind: AutoflowCycleEventKind::AwaitingHuman,
                    ..Default::default()
                },
                Utc::now(),
            )
            .unwrap();

        let Json(rows) = list_autoflow_events(
            State(s),
            Query(AutoflowEventsQuery {
                offset: None,
                limit: None,
                host: Some("local".into()),
                since: None,
                until: None,
            }),
        )
        .await
        .expect("ok");

        let launched = rows
            .iter()
            .find(|r| r["kind"] == serde_json::json!("run_launched"))
            .expect("run_launched row present");
        assert_eq!(
            launched["turns"],
            serde_json::json!(2),
            "2 Usage events in the linked run's transcript"
        );
        assert_eq!(
            launched["duration_ms"],
            serde_json::json!(4200),
            "duration_ms comes straight from the run's RunComplete event"
        );

        let awaiting = rows
            .iter()
            .find(|r| r["kind"] == serde_json::json!("awaiting_human"))
            .expect("awaiting_human row present");
        assert_eq!(
            awaiting["turns"],
            serde_json::Value::Null,
            "no run_id to measure — must stay None, not a fabricated 0"
        );
        assert_eq!(awaiting["duration_ms"], serde_json::Value::Null);
    }

    // ── Date-range filtering (perf & interaction arc, Plan 5 Task 5) ─────────

    fn day(d: u32) -> chrono::DateTime<Utc> {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(2026, 8, d, 12, 0, 0).unwrap()
    }

    #[tokio::test]
    async fn list_autoflow_events_since_until_narrows_before_pagination() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        );
        let history = AutoflowHistoryStore::new(s.global_dir.join("autoflows").join("history"));
        let cycle = AutoflowCycleRecord::new(AutoflowCycleMode::Tick, day(1));

        for (day_num, kind) in [
            (1, AutoflowCycleEventKind::AwaitingHuman),
            (10, AutoflowCycleEventKind::AwaitingHuman),
            (20, AutoflowCycleEventKind::AwaitingHuman),
        ] {
            history
                .append_cycle_event(
                    &cycle,
                    AutoflowCycleEvent {
                        kind,
                        ..Default::default()
                    },
                    day(day_num),
                )
                .unwrap();
        }

        let Json(rows) = list_autoflow_events(
            State(s),
            Query(AutoflowEventsQuery {
                offset: None,
                limit: None,
                host: Some("local".into()),
                since: Some("2026-08-05T00:00:00Z".into()),
                until: Some("2026-08-15T00:00:00Z".into()),
            }),
        )
        .await
        .expect("ok");

        assert_eq!(rows.len(), 1, "only the Aug 10 event falls in range");
        assert_eq!(rows[0]["at"], serde_json::json!(day(10).to_rfc3339()));
    }

    #[tokio::test]
    async fn list_autoflow_events_bad_since_degrades_to_unfiltered() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        );
        let history = AutoflowHistoryStore::new(s.global_dir.join("autoflows").join("history"));
        let cycle = AutoflowCycleRecord::new(AutoflowCycleMode::Tick, day(1));
        history
            .append_cycle_event(
                &cycle,
                AutoflowCycleEvent {
                    kind: AutoflowCycleEventKind::AwaitingHuman,
                    ..Default::default()
                },
                day(1),
            )
            .unwrap();

        let Json(rows) = list_autoflow_events(
            State(s),
            Query(AutoflowEventsQuery {
                offset: None,
                limit: None,
                host: Some("local".into()),
                since: Some("garbage-not-a-date".into()),
                until: None,
            }),
        )
        .await
        .expect("a malformed since must degrade, never error");
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    async fn single_remote_host_autoflow_and_agent_lists_report_unsupported_as_501() {
        let tmp = tempfile::TempDir::new().unwrap();
        // FakeHostConnector has no autoflow overrides (trait default:
        // Unsupported) and no "agent_runs" key (its own Unsupported branch).
        let s = crate::api::runs::tests::state_with_fake_host(&tmp, serde_json::json!({}));
        let err = list_autoflow_runs(
            State(s.clone()),
            Query(AutoflowRunsQuery {
                offset: None,
                limit: None,
                host: Some("host_fake".into()),
                since: None,
                until: None,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::NOT_IMPLEMENTED);
        let err = list_autoflow_events(
            State(s.clone()),
            Query(AutoflowEventsQuery {
                offset: None,
                limit: None,
                host: Some("host_fake".into()),
                since: None,
                until: None,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::NOT_IMPLEMENTED);
        let err = list_agent_runs(
            State(s),
            Query(AgentRunsQuery {
                offset: None,
                limit: None,
                lifecycle: None,
                host: Some("host_fake".into()),
                since: None,
                until: None,
                customer: None,
                ..Default::default()
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            axum::response::IntoResponse::into_response(err).status(),
            axum::http::StatusCode::NOT_IMPLEMENTED
        );
    }

    /// The web's per-host merge relies on each host's pages arriving
    /// newest-first. A single-remote branch pages whatever the connector
    /// returned (SSH / tunnel / bucket hand back whole lists in CLI or mirror
    /// order), so it must sort first. The fake host hands each list back
    /// unsorted: `a`=Aug 3, `b`=Aug 1, `c`=Aug 5, `d`=Aug 2.
    fn state_with_unsorted_remote_lists(tmp: &tempfile::TempDir) -> AppState {
        crate::api::runs::tests::state_with_fake_host(
            tmp,
            serde_json::json!({
                "agent_runs": [
                    {"run_id": "run_a", "agent": "x", "started_at": "2026-08-03T00:00:00Z", "status": "ok"},
                    {"run_id": "run_b", "agent": "x", "started_at": "2026-08-01T00:00:00Z", "status": "ok"},
                    {"run_id": "run_c", "agent": "x", "started_at": "2026-08-05T00:00:00Z", "status": "ok"},
                    {"run_id": "run_d", "agent": "x", "started_at": "2026-08-02T00:00:00Z", "status": "ok"},
                ],
                "autoflow_runs": [
                    {"cycle_id": "afc_a", "started_at": "2026-08-03T00:00:00Z"},
                    {"cycle_id": "afc_b", "started_at": "2026-08-01T00:00:00Z"},
                    {"cycle_id": "afc_c", "started_at": "2026-08-05T00:00:00Z"},
                    {"cycle_id": "afc_d", "started_at": "2026-08-02T00:00:00Z"},
                ],
                "autoflow_events": [
                    {"event_id": "evt_a", "at": "2026-08-03T00:00:00Z"},
                    {"event_id": "evt_b", "at": "2026-08-01T00:00:00Z"},
                    {"event_id": "evt_c", "at": "2026-08-05T00:00:00Z"},
                    {"event_id": "evt_d", "at": "2026-08-02T00:00:00Z"},
                ],
            }),
        )
    }

    fn row_ids(rows: &[serde_json::Value], field: &str) -> Vec<String> {
        rows.iter()
            .map(|r| r[field].as_str().unwrap().to_string())
            .collect()
    }

    /// Sorted BEFORE paging: page 0 is the newest two, page 1 the next two.
    const NEWEST_FIRST_PAGES: [(usize, [&str; 2]); 2] = [(0, ["c", "a"]), (2, ["d", "b"])];

    fn prefixed(prefix: &str, ids: [&str; 2]) -> Vec<String> {
        ids.iter().map(|w| format!("{prefix}_{w}")).collect()
    }

    #[tokio::test]
    async fn single_remote_agent_run_list_pages_newest_first() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = state_with_unsorted_remote_lists(&tmp);
        for (offset, want) in NEWEST_FIRST_PAGES {
            let rows = list_agent_runs(
                State(s.clone()),
                Query(AgentRunsQuery {
                    offset: Some(offset),
                    limit: Some(2),
                    lifecycle: None,
                    host: Some("host_fake".into()),
                    since: None,
                    until: None,
                    customer: None,
                    ..Default::default()
                }),
            )
            .await
            .expect("ok")
            .rows;
            assert_eq!(row_ids(&rows, "run_id"), prefixed("run", want), "@{offset}");
        }
    }

    #[tokio::test]
    async fn single_remote_autoflow_cycle_list_pages_newest_first() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = state_with_unsorted_remote_lists(&tmp);
        for (offset, want) in NEWEST_FIRST_PAGES {
            let Json(rows) = list_autoflow_runs(
                State(s.clone()),
                Query(AutoflowRunsQuery {
                    offset: Some(offset),
                    limit: Some(2),
                    host: Some("host_fake".into()),
                    since: None,
                    until: None,
                }),
            )
            .await
            .expect("ok");
            assert_eq!(
                row_ids(&rows, "cycle_id"),
                prefixed("afc", want),
                "@{offset}"
            );
        }
    }

    #[tokio::test]
    async fn single_remote_autoflow_event_list_pages_newest_first() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = state_with_unsorted_remote_lists(&tmp);
        for (offset, want) in NEWEST_FIRST_PAGES {
            let Json(rows) = list_autoflow_events(
                State(s.clone()),
                Query(AutoflowEventsQuery {
                    offset: Some(offset),
                    limit: Some(2),
                    host: Some("host_fake".into()),
                    since: None,
                    until: None,
                }),
            )
            .await
            .expect("ok");
            assert_eq!(
                row_ids(&rows, "event_id"),
                prefixed("evt", want),
                "@{offset}"
            );
        }
    }

    #[tokio::test]
    async fn remote_agent_run_rows_get_derived_codename_on_single_host_and_all() {
        let tmp = tempfile::TempDir::new().unwrap();
        let host_store = rupu_workspace::HostStore {
            root: tmp.path().join("hosts"),
        };
        host_store
            .save(&rupu_workspace::Host {
                id: "host_fake".into(),
                name: "fake".into(),
                transport: rupu_workspace::HostTransport::Local,
                token_hash: None,
                created_at: chrono::Utc::now().to_rfc3339(),
                last_seen_at: None,
            })
            .unwrap();
        let registry = std::sync::Arc::new(crate::host::registry::HostRegistry::new(
            host_store,
            std::sync::Arc::new(crate::api::runs::tests::FakeHostConnector {
                run_json: serde_json::json!({ "agent_runs": [
                    {"run_id": "run_01J9ZQ3K4M5N6P7Q8R9S0T1V2W", "agent": "triage",
                     "started_at": "2026-08-01T00:00:00Z", "status": "ok"},
                    {"run_id": "run_named", "agent": "triage",
                     "started_at": "2026-08-02T00:00:00Z", "status": "ok",
                     "codename": "cobalt-harbor/heron", "codename_derived": false},
                ]}),
            }),
        ));
        for host in ["host_fake", "all"] {
            let s = crate::state::AppState::new(
                tmp.path().to_path_buf(),
                rupu_config::PricingConfig::default(),
            )
            .with_hosts(registry.clone());
            let rows = list_agent_runs(
                State(s),
                Query(AgentRunsQuery {
                    offset: None,
                    limit: None,
                    lifecycle: None,
                    host: Some(host.into()),
                    since: None,
                    until: None,
                    customer: None,
                    ..Default::default()
                }),
            )
            .await
            .expect("ok")
            .rows;
            let by = |id: &str| rows.iter().find(|r| r["run_id"] == id).cloned().unwrap();
            let legacy = by("run_01J9ZQ3K4M5N6P7Q8R9S0T1V2W");
            assert_eq!(
                legacy["codename"],
                rupu_codename::derive_legacy("run_01J9ZQ3K4M5N6P7Q8R9S0T1V2W", Some("triage")),
                "host={host}"
            );
            assert_eq!(legacy["codename_derived"], true, "host={host}");
            let named = by("run_named");
            assert_eq!(named["codename"], "cobalt-harbor/heron", "host={host}");
            assert_eq!(named["codename_derived"], false, "host={host}");
        }
    }

    #[tokio::test]
    async fn list_agent_runs_since_until_narrows_before_pagination() {
        let tmp = tempfile::TempDir::new().unwrap();
        write_session_json_with_run(
            tmp.path(),
            "sessions",
            "sess_1",
            "run_early",
            "2026-08-01T12:00:00Z",
        );
        write_session_json_with_run(
            tmp.path(),
            "sessions",
            "sess_2",
            "run_mid",
            "2026-08-10T12:00:00Z",
        );
        write_session_json_with_run(
            tmp.path(),
            "sessions",
            "sess_3",
            "run_late",
            "2026-08-20T12:00:00Z",
        );

        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        );

        let rows = list_agent_runs(
            State(s),
            Query(AgentRunsQuery {
                offset: None,
                limit: None,
                lifecycle: None,
                host: Some("local".into()),
                since: Some("2026-08-05T00:00:00Z".into()),
                until: Some("2026-08-15T00:00:00Z".into()),
                customer: None,
                ..Default::default()
            }),
        )
        .await
        .expect("ok")
        .rows;

        assert_eq!(rows.len(), 1, "only run_mid falls in [Aug 5, Aug 15]");
        assert_eq!(rows[0]["run_id"], serde_json::json!("run_mid"));
    }

    #[tokio::test]
    async fn list_autoflow_runs_cycles_since_until_narrows_before_pagination() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = crate::state::AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        );
        let history = AutoflowHistoryStore::new(s.global_dir.join("autoflows").join("history"));
        for d in [1, 10, 20] {
            history
                .save(&AutoflowCycleRecord::new(AutoflowCycleMode::Tick, day(d)))
                .unwrap();
        }

        let Json(rows) = list_autoflow_runs(
            State(s),
            Query(AutoflowRunsQuery {
                offset: None,
                limit: None,
                host: Some("local".into()),
                since: Some("2026-08-05T00:00:00Z".into()),
                until: Some("2026-08-15T00:00:00Z".into()),
            }),
        )
        .await
        .expect("ok");

        assert_eq!(rows.len(), 1, "only the Aug 10 cycle falls in range");
        assert_eq!(
            rows[0]["started_at"],
            serde_json::json!(day(10).to_rfc3339())
        );
    }
}
