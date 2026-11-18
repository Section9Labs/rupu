pub(crate) mod observation;
use crate::{
    api::local_only::LocalOnlyQuery,
    error::{ApiError, ApiResult},
    state::AppState,
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use rupu_coverage::report::ReportSummary;
use rupu_coverage::{
    builtin_names, coverage_status, discover_targets, file_views, find_manifest, list_runs,
    plan_rerun, read_declared_findings, read_file_events, read_findings, read_snapshot,
    resolve_builtin, run_audit, run_diff, CoveragePaths, CoverageStatusInput, DiffError,
    FindingRecord, RerunError, RunSelector,
};
use rupu_workspace::WorkspaceStore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/coverage", get(list_coverage))
        .route("/api/coverage/templates", get(list_templates))
        .route("/api/coverage/templates/:name", get(get_template))
        .route("/api/coverage/:target", get(get_coverage))
        .route("/api/coverage/:target/observation", get(observation::get))
        .route("/api/coverage/:target/catalog", get(get_catalog))
        .route("/api/coverage/:target/audit", get(get_audit))
        .route("/api/coverage/:target/runs", get(get_runs))
        .route("/api/coverage/:target/diff", get(get_diff))
        .route("/api/coverage/:target/gap", get(get_gap))
        .route("/api/coverage/:target/rerun", post(rerun))
        .route("/api/coverage/:target/rerun-preview", get(rerun_preview))
}

#[derive(Serialize)]
struct CoverageSummary {
    /// Owning workspace id — target_ids can collide across workspaces, so the
    /// frontend uses this to disambiguate (and to scope the detail fetch).
    ws_id: String,
    /// Workspace path basename — display attribution / grouping key.
    project: String,
    target_id: String,
    assertion_lines: usize,
    has_catalog: bool,
    findings: usize,
}

fn store(s: &AppState) -> WorkspaceStore {
    WorkspaceStore {
        root: s.global_dir.join("workspaces"),
    }
}

/// Workspace path basename, falling back to the full path.
fn project_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// The workspaces to search for a target: the single named one, or all.
fn scoped_workspaces(s: &AppState, ws_id: &Option<String>) -> Vec<rupu_workspace::Workspace> {
    let workspaces = store(s).list().unwrap_or_default();
    match ws_id {
        Some(id) => workspaces.into_iter().filter(|w| &w.id == id).collect(),
        None => workspaces,
    }
}

/// Coverage lives per-PROJECT under each registered workspace's
/// `<path>/.rupu/coverage/`. The firehose page aggregates every target across
/// every registered workspace (NOT the CP launch dir). A missing registry
/// yields `[]`.
async fn list_coverage(State(s): State<AppState>) -> ApiResult<Json<Vec<CoverageSummary>>> {
    let workspaces = store(&s).list().unwrap_or_default();

    let mut summaries = Vec::new();
    for w in &workspaces {
        let wp = std::path::Path::new(&w.path);
        // Tolerate workspaces whose path is gone / unreadable → skip.
        let targets = match discover_targets(wp) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(ws_id = %w.id, path = %w.path, error = %e, "discover_targets failed; skipping workspace");
                continue;
            }
        };
        let project = project_name(&w.path);
        for t in targets {
            let paths = CoveragePaths::new(wp, &t.target_id);
            let findings = match read_declared_findings(&paths) {
                Ok(f) => f.len(),
                Err(ref e) => {
                    tracing::warn!(ws_id = %w.id, target_id = %t.target_id, error = %e, "failed to read findings; using 0");
                    0
                }
            };
            summaries.push(CoverageSummary {
                ws_id: w.id.clone(),
                project: project.clone(),
                target_id: t.target_id,
                assertion_lines: t.assertion_lines,
                has_catalog: t.has_catalog,
                findings,
            });
        }
    }
    Ok(Json(summaries))
}

/// A finding as `GET /api/coverage/:target` lists it: the report body is left
/// to `GET /api/findings/:id`; full-profile findings carry a `report_summary`.
#[derive(Serialize)]
struct CoverageFindingOut {
    #[serde(flatten)]
    record: FindingRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    report_summary: Option<ReportSummary>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct GetCoverageQuery {
    /// Workspace id the target lives under. Required to disambiguate colliding
    /// target_ids; the frontend threads it from the list row.
    ws_id: Option<String>,
}

/// `GET /api/coverage/:target?ws_id=…` — per-target detail.
///
/// The target is resolved under the workspace named by `ws_id`. If `ws_id` is
/// absent we fall back to scanning every registered workspace for the first
/// matching target (best-effort, for hand-typed URLs).
async fn get_coverage(
    State(s): State<AppState>,
    Path(target): Path<String>,
    Query(q): Query<GetCoverageQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    for w in scoped_workspaces(&s, &q.ws_id) {
        let wp = std::path::Path::new(&w.path);
        let targets = discover_targets(wp).unwrap_or_default();
        if let Some(discovered) = targets.into_iter().find(|t| t.target_id == target) {
            let paths = CoveragePaths::new(wp, &target);
            let assertions = coverage_status(&paths, CoverageStatusInput::default())
                .map_err(|e| ApiError::internal(e.to_string()))?;
            let findings: Vec<CoverageFindingOut> = read_findings(&paths)
                .map_err(|e| ApiError::internal(e.to_string()))?
                .into_iter()
                .map(|r| {
                    let (record, report_summary) = crate::api::findings::slim(r);
                    CoverageFindingOut {
                        record,
                        report_summary,
                    }
                })
                .collect();
            // Per-file heatmap. Tolerate a missing files.jsonl → empty vec so the
            // detail still renders for targets that predate the file ledger.
            let files = file_views(&read_file_events(&paths).unwrap_or_default());

            return Ok(Json(serde_json::json!({
                "ws_id": w.id,
                "project": project_name(&w.path),
                "target_id": discovered.target_id,
                "assertion_lines": discovered.assertion_lines,
                "has_catalog": discovered.has_catalog,
                "assertions": assertions,
                "findings": findings,
                "files": files,
            })));
        }
    }

    Err(ApiError::not_found(format!(
        "coverage target {target} not found"
    )))
}

// ── Templates (global, target-independent) ────────────────────────────────

#[derive(Serialize)]
struct TemplateSummary {
    name: String,
    version: u32,
    description: String,
    concern_count: usize,
    /// Lowercase severity → count, e.g. {"high": 3, "medium": 5}.
    severity_breakdown: BTreeMap<String, usize>,
}

/// Resolve every bundled concern template into a list summary. Unparseable
/// builtins are skipped with a warning (should never happen for bundled YAML).
fn builtin_template_summaries() -> Vec<TemplateSummary> {
    let mut out = Vec::new();
    for name in builtin_names() {
        let tpl = match resolve_builtin(name) {
            Some(Ok(t)) => t,
            Some(Err(e)) => {
                tracing::warn!(template = name, error = %e, "skipping unparseable builtin template");
                continue;
            }
            None => continue,
        };
        let mut severity_breakdown: BTreeMap<String, usize> = BTreeMap::new();
        for c in &tpl.concerns {
            // Severity serializes lowercase; reuse that vocabulary for the key.
            let key = serde_json::to_value(c.severity)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "medium".to_string());
            *severity_breakdown.entry(key).or_default() += 1;
        }
        out.push(TemplateSummary {
            name: tpl.name,
            version: tpl.version,
            description: tpl.description,
            concern_count: tpl.concerns.len(),
            severity_breakdown,
        });
    }
    out
}

async fn list_templates() -> Json<Vec<TemplateSummary>> {
    Json(builtin_template_summaries())
}

/// Resolve one bundled template by name. `None` for unknown names; an
/// unparseable builtin is also treated as absent (logged).
fn resolve_template_by_name(name: &str) -> Option<rupu_coverage::Template> {
    match resolve_builtin(name) {
        Some(Ok(t)) => Some(t),
        Some(Err(e)) => {
            tracing::warn!(template = name, error = %e, "unparseable builtin template");
            None
        }
        None => None,
    }
}

async fn get_template(Path(name): Path<String>) -> ApiResult<Json<rupu_coverage::Template>> {
    resolve_template_by_name(&name)
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("template {name} not found")))
}

// ── Catalog (per-target) ──────────────────────────────────────────────────

/// Read the effective catalog snapshot for a target under one workspace path.
/// `Ok(None)` when the catalog file is absent; `Err` only on a corrupt file.
fn read_target_catalog(
    wp: &std::path::Path,
    target: &str,
) -> Result<Option<rupu_coverage::FlatCatalog>, String> {
    let paths = CoveragePaths::new(wp, target);
    if !paths.catalog.exists() {
        return Ok(None);
    }
    read_snapshot(&paths.catalog)
        .map(Some)
        .map_err(|e| e.to_string())
}

async fn get_catalog(
    State(s): State<AppState>,
    Path(target): Path<String>,
    Query(q): Query<GetCoverageQuery>,
) -> ApiResult<Json<rupu_coverage::FlatCatalog>> {
    for w in scoped_workspaces(&s, &q.ws_id) {
        let wp = std::path::Path::new(&w.path);
        match read_target_catalog(wp, &target) {
            Ok(Some(cat)) => return Ok(Json(cat)),
            Ok(None) => continue,
            Err(e) => return Err(ApiError::internal(e)),
        }
    }
    Err(ApiError::not_found(format!(
        "coverage catalog for target {target} not found"
    )))
}

// ── Audit (per-target; the Gap tab also consumes this) ────────────────────

/// Run the audit for a target under one workspace path. `Ok(None)` when the
/// target isn't present under this workspace.
fn run_target_audit(
    wp: &std::path::Path,
    target: &str,
) -> Result<Option<rupu_coverage::AuditReport>, String> {
    let exists = discover_targets(wp)
        .unwrap_or_default()
        .into_iter()
        .any(|t| t.target_id == target);
    if !exists {
        return Ok(None);
    }
    let paths = CoveragePaths::new(wp, target);
    run_audit(&paths).map(Some).map_err(|e| e.to_string())
}

async fn get_audit(
    State(s): State<AppState>,
    Path(target): Path<String>,
    Query(q): Query<GetCoverageQuery>,
) -> ApiResult<Json<rupu_coverage::AuditReport>> {
    for w in scoped_workspaces(&s, &q.ws_id) {
        let wp = std::path::Path::new(&w.path);
        match run_target_audit(wp, &target) {
            Ok(Some(report)) => return Ok(Json(report)),
            Ok(None) => continue,
            Err(e) => return Err(ApiError::internal(e)),
        }
    }
    Err(ApiError::not_found(format!(
        "coverage target {target} not found"
    )))
}

// ── Runs + Diff (per-target) ──────────────────────────────────────────────

/// List runs for a target under one workspace path. `Ok(None)` when the target
/// isn't present under this workspace.
fn list_target_runs(
    wp: &std::path::Path,
    target: &str,
) -> Result<Option<Vec<rupu_coverage::RunListEntry>>, String> {
    let exists = discover_targets(wp)
        .unwrap_or_default()
        .into_iter()
        .any(|t| t.target_id == target);
    if !exists {
        return Ok(None);
    }
    let paths = CoveragePaths::new(wp, target);
    list_runs(&paths).map(Some).map_err(|e| e.to_string())
}

async fn get_runs(
    State(s): State<AppState>,
    Path(target): Path<String>,
    Query(q): Query<GetCoverageQuery>,
) -> ApiResult<Json<Vec<rupu_coverage::RunListEntry>>> {
    for w in scoped_workspaces(&s, &q.ws_id) {
        let wp = std::path::Path::new(&w.path);
        match list_target_runs(wp, &target) {
            Ok(Some(runs)) => return Ok(Json(runs)),
            Ok(None) => continue,
            Err(e) => return Err(ApiError::internal(e)),
        }
    }
    Err(ApiError::not_found(format!(
        "coverage target {target} not found"
    )))
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct DiffQuery {
    ws_id: Option<String>,
    base: Option<String>,
    compare: Option<String>,
}

/// Parse an optional selector string, falling back to `default` when absent.
/// `RunSelector::from_str` is infallible (`latest`/`previous`/explicit id).
fn parse_selector(raw: &Option<String>, default: RunSelector) -> RunSelector {
    match raw {
        Some(s) => s.parse().unwrap_or(default),
        None => default,
    }
}

/// Run a diff for a target under one workspace path. `Ok(None)` when the target
/// isn't present; `Err(DiffError)` when selectors can't resolve.
fn run_target_diff(
    wp: &std::path::Path,
    target: &str,
    base: &RunSelector,
    compare: &RunSelector,
) -> Result<Option<rupu_coverage::RunDiff>, DiffError> {
    let exists = discover_targets(wp)
        .unwrap_or_default()
        .into_iter()
        .any(|t| t.target_id == target);
    if !exists {
        return Ok(None);
    }
    let paths = CoveragePaths::new(wp, target);
    run_diff(&paths, base, compare).map(Some)
}

async fn get_diff(
    State(s): State<AppState>,
    Path(target): Path<String>,
    Query(q): Query<DiffQuery>,
) -> ApiResult<Json<rupu_coverage::RunDiff>> {
    let base = parse_selector(&q.base, RunSelector::Previous);
    let compare = parse_selector(&q.compare, RunSelector::Latest);
    for w in scoped_workspaces(&s, &q.ws_id) {
        let wp = std::path::Path::new(&w.path);
        match run_target_diff(wp, &target, &base, &compare) {
            Ok(Some(diff)) => return Ok(Json(diff)),
            Ok(None) => continue,
            // A selector that can't resolve (too few runs / bad id) is a client
            // condition, not a server fault.
            Err(DiffError::Io(e)) => return Err(ApiError::internal(e.to_string())),
            Err(e @ (DiffError::UnknownRun(_) | DiffError::NoRunMatches(_))) => {
                return Err(ApiError::bad_request(e.to_string()))
            }
        }
    }
    Err(ApiError::not_found(format!(
        "coverage target {target} not found"
    )))
}

// ── Gap + Rerun (per-target; local-only) ─────────────────────────────────

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct GapQuery {
    ws_id: Option<String>,
    /// Must be absent or `local`: coverage is read from this control plane's
    /// registered workspaces.
    host: Option<String>,
}

/// `GET /api/coverage/:target/gap` — the in-scope files each concern has no
/// assertion for: [`rupu_coverage::AuditReport::gaps`], what `rupu coverage
/// gap` prints.
async fn get_gap(
    State(s): State<AppState>,
    Path(target): Path<String>,
    Query(q): Query<GapQuery>,
) -> ApiResult<Json<rupu_coverage::CoverageGaps>> {
    LocalOnlyQuery { host: q.host }.require_local("coverage gap")?;
    for w in scoped_workspaces(&s, &q.ws_id) {
        let wp = std::path::Path::new(&w.path);
        match run_target_audit(wp, &target) {
            Ok(Some(report)) => return Ok(Json(report.gaps())),
            Ok(None) => continue,
            Err(e) => return Err(ApiError::internal(e)),
        }
    }
    Err(ApiError::not_found(format!(
        "coverage target {target} not found"
    )))
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct RerunQuery {
    ws_id: Option<String>,
    /// Must be absent or `local`: the replay runs in the target's workspace
    /// on this control plane's host.
    host: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RerunBody {
    /// The run to replay: its full id, as `GET /api/coverage/:target/runs`
    /// lists it.
    run: String,
    /// Opaque token from rerun-preview. A changed manifest returns 409 before
    /// dispatch; absent preserves the existing replay behavior.
    expected_manifest_fingerprint: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct RerunPreviewQuery {
    /// Exact workspace owning the target; required for an unambiguous preview.
    ws_id: String,
    /// Must be absent or `local`.
    host: Option<String>,
    /// Full original run id from the target's runs list.
    run: String,
}

/// Recorded inputs only: no provider resolution, agent loading or launch.
async fn rerun_preview(
    State(s): State<AppState>,
    Path(target): Path<String>,
    Query(q): Query<RerunPreviewQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    LocalOnlyQuery { host: q.host }.require_local("coverage rerun preview")?;
    let (ws, manifest, _) = resolve_rerun(&s, &target, &Some(q.ws_id), q.run.trim())?;
    let fingerprint = manifest_fingerprint(&manifest)?;
    Ok(Json(serde_json::json!({
        "target_id": target,
        "ws_id": ws.id,
        "host_id": "local",
        "replays": manifest.run_id,
        "manifest_fingerprint": fingerprint,
        "recorded": {
            "agent_name": manifest.agent_name,
            "user_prompt": manifest.user_prompt,
            "permission_mode": manifest.permission_mode,
            "workspace_path": manifest.workspace_path,
            "skills": manifest.skills,
            "preload_skills": manifest.preload_skills,
            "provider": manifest.provider,
            "model": manifest.model,
        },
    })))
}

/// Fingerprint the complete parsed manifest, not filesystem metadata or the
/// mutable agent definition. The token is an opaque optimistic precondition;
/// the launch uses the same manifest snapshot that was checked.
fn manifest_fingerprint(manifest: &rupu_coverage::RunManifest) -> ApiResult<String> {
    let bytes = serde_json::to_vec(manifest)
        .map_err(|e| ApiError::internal(format!("serializing manifest: {e}")))?;
    rupu_coverage::report::sha256_reader(&mut bytes.as_slice())
        .map_err(|e| ApiError::internal(format!("fingerprinting manifest: {e}")))
}

/// Shared authoritative target lookup and replay validation for read and write.
fn resolve_rerun(
    s: &AppState,
    target: &str,
    ws_id: &Option<String>,
    run: &str,
) -> ApiResult<(
    rupu_workspace::Workspace,
    rupu_coverage::RunManifest,
    rupu_coverage::RerunInvocation,
)> {
    let Some((ws, paths)) = scoped_workspaces(s, ws_id).into_iter().find_map(|w| {
        let wp = std::path::Path::new(&w.path);
        discover_targets(wp)
            .unwrap_or_default()
            .into_iter()
            .any(|t| t.target_id == target)
            .then(|| (w.clone(), CoveragePaths::new(wp, target)))
    }) else {
        return Err(ApiError::not_found(format!(
            "coverage target {target} not found"
        )));
    };
    let manifest = find_manifest(&paths, run)
        .map_err(|e| ApiError::internal(format!("reading manifests: {e}")))?
        .ok_or_else(|| {
            ApiError::not_found(format!(
                "no manifest for run '{run}' on target '{target}' \
                 (runs before Slice B are not replayable)"
            ))
        })?;
    let invocation = plan_rerun(&manifest).map_err(|e| match e {
        RerunError::UnsupportedSurface(_) => ApiError::not_available(e.to_string()),
        RerunError::ContinuedRun { .. } => ApiError::conflict(e.to_string()),
    })?;
    // The replay derives its target from its working directory, so it must
    // run where the original did for the new run to land on this target.
    let recorded = &invocation.workspace_path;
    let here = std::path::Path::new(&ws.path);
    let same = recorded == here
        || matches!(
            (std::fs::canonicalize(recorded), std::fs::canonicalize(here)),
            (Ok(a), Ok(b)) if a == b
        );
    if !same {
        return Err(ApiError::conflict(format!(
            "run '{run}' was recorded in workspace {}, not in {}, where target {target} is",
            recorded.display(),
            ws.path
        )));
    }
    Ok((ws, manifest, invocation))
}

/// `POST /api/coverage/:target/rerun` — replay a recorded agent run on its
/// target, what `rupu coverage rerun` launches: the run's agent, prompt,
/// permission mode and launch skills, in the workspace it was recorded in,
/// started detached through the agent launcher. `202 {run_id, host_id,
/// agent, target_id, ws_id, replays}` once it is started; `404` for an
/// unknown target or a run with no manifest; `409` for a run that continued
/// another (rerun that one), was recorded in another workspace, or whose
/// manifest no longer matches `expected_manifest_fingerprint`; `501` for
/// a session/workflow/autoflow run, a remote `host`, or a control plane that
/// is not `rupu cp serve`.
async fn rerun(
    State(s): State<AppState>,
    Path(target): Path<String>,
    Query(q): Query<RerunQuery>,
    Json(body): Json<RerunBody>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    LocalOnlyQuery { host: q.host }.require_local("coverage rerun")?;
    crate::api::config::require_writable_to(&s, "rerunning coverage")?;
    let launcher = s
        .agent_launcher
        .clone()
        .ok_or_else(|| ApiError::not_available("rerunning coverage requires `rupu cp serve`"))?;
    let run = body.run.trim();
    let (ws, manifest, invocation) = resolve_rerun(&s, &target, &q.ws_id, run)?;
    if let Some(expected) = &body.expected_manifest_fingerprint {
        if expected != &manifest_fingerprint(&manifest)? {
            return Err(ApiError::conflict(
                "coverage run manifest changed; refresh the rerun preview before launching",
            ));
        }
    }
    let recorded = &invocation.workspace_path;
    let req = crate::agent_launcher::AgentLaunchRequest {
        agent: invocation.agent_name.clone(),
        prompt: Some(invocation.user_prompt),
        mode: Some(invocation.permission_mode),
        target: None,
        working_dir: Some(recorded.display().to_string()),
        run_id: None,
        findings_profile: None,
        // As `rupu coverage rerun`: the manifest records no engagement
        // selection, so the replay never guesses one.
        engagement_profiles: Vec::new(),
        skills: invocation.skills,
        preload_skills: invocation.preload_skills,
        skill_bundle: None,
        messaging: Default::default(),
        codename: None,
        // As `rupu coverage rerun`: the agent's own model and provider, a
        // fresh run.
        model: None,
        provider: None,
        continue_from: None,
    };
    let run_id = launcher.launch(req).await.map_err(|e| match e {
        crate::agent_launcher::AgentLaunchError::Invalid(m) => ApiError::bad_request(m),
        crate::agent_launcher::AgentLaunchError::Spawn(m) => ApiError::internal(m),
    })?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "run_id": run_id,
            "host_id": "local",
            "agent": invocation.agent_name,
            "target_id": target,
            "ws_id": ws.id,
            "replays": run,
        })),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_summaries_include_known_builtins_with_counts() {
        let summaries = builtin_template_summaries();
        let stride = summaries
            .iter()
            .find(|t| t.name == "stride")
            .expect("stride template present");
        assert!(stride.concern_count > 0, "stride should have concerns");
        let sum: usize = stride.severity_breakdown.values().copied().sum();
        assert_eq!(sum, stride.concern_count);
    }

    #[test]
    fn resolve_template_returns_known_and_rejects_unknown() {
        assert!(resolve_template_by_name("stride").is_some());
        assert!(resolve_template_by_name("does-not-exist").is_none());
    }

    #[test]
    fn catalog_reads_back_written_snapshot() {
        use rupu_coverage::{write_snapshot, FlatCatalog};
        let dir = tempfile::tempdir().expect("tempdir");
        let wp = dir.path();
        let paths = CoveragePaths::new(wp, "tgt-1");
        std::fs::create_dir_all(paths.catalog.parent().unwrap()).unwrap();
        let cat = FlatCatalog {
            concerns: vec![],
            sources: Default::default(),
            render_modes: Default::default(),
        };
        write_snapshot(&cat, &paths.catalog).expect("write snapshot");

        let got = read_target_catalog(wp, "tgt-1").expect("ok").expect("some");
        assert_eq!(got.concerns.len(), 0);
        assert!(read_target_catalog(wp, "missing").unwrap().is_none());
    }

    #[test]
    fn audit_runs_for_existing_target_only() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tempdir");
        let wp = dir.path();
        let paths = CoveragePaths::new(wp, "tgt-9");
        std::fs::create_dir_all(&paths.root).unwrap();
        let mut f = std::fs::File::create(&paths.concerns).unwrap();
        f.write_all(b"").unwrap();

        assert!(run_target_audit(wp, "tgt-9").expect("ok").is_some());
        assert!(run_target_audit(wp, "nope").expect("ok").is_none());
    }

    #[test]
    fn list_runs_for_existing_target_only() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tempdir");
        let wp = dir.path();
        let paths = CoveragePaths::new(wp, "tgt-runs");
        std::fs::create_dir_all(&paths.root).unwrap();
        // Empty concerns ledger → target discovered, zero runs.
        std::fs::File::create(&paths.concerns)
            .unwrap()
            .write_all(b"")
            .unwrap();

        let got = list_target_runs(wp, "tgt-runs").expect("ok");
        assert!(got.is_some(), "existing target resolves");
        assert_eq!(got.unwrap().len(), 0, "no runs recorded");
        assert!(list_target_runs(wp, "missing").unwrap().is_none());
    }

    #[test]
    fn diff_query_selectors_default_and_parse() {
        assert_eq!(
            parse_selector(&None, RunSelector::Latest),
            RunSelector::Latest
        );
        assert_eq!(
            parse_selector(&Some("previous".to_string()), RunSelector::Latest),
            RunSelector::Previous
        );
        assert_eq!(
            parse_selector(&Some("run_123".to_string()), RunSelector::Latest),
            RunSelector::RunId("run_123".to_string())
        );
    }

    #[tokio::test]
    async fn coverage_detail_slims_full_profile_findings() {
        use rupu_coverage::{
            Attribution, FindingEvidence, FindingProfile, FindingScope, Severity, Surface,
        };
        use tower::ServiceExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let global = tmp.path();
        let repo = global.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let ws = rupu_workspace::Workspace {
            id: "ws1".to_string(),
            path: repo.to_str().unwrap().to_string(),
            repo_remote: None,
            initial_branch: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            last_run_at: None,
        };
        std::fs::create_dir_all(global.join("workspaces")).unwrap();
        std::fs::write(
            global.join("workspaces/ws1.toml"),
            toml::to_string(&ws).unwrap(),
        )
        .unwrap();

        let report: rupu_coverage::FindingReport = serde_json::from_str(include_str!(
            "../../../rupu-coverage/tests/fixtures/finding_report/valid_full.json"
        ))
        .unwrap();
        let base = FindingRecord {
            id: "fnd_summary".into(),
            file_path: Some("src/a.rs".into()),
            line_range: Some([1, 10]),
            target_ref: None,
            scope: FindingScope::Line,
            summary: "summary".into(),
            severity: Severity::High,
            concern_id: None,
            evidence: FindingEvidence {
                code_excerpt: None,
                rationale: "why".into(),
                references: vec![],
            },
            declared_by: Attribution {
                run_id: "run_1".into(),
                model: "claude-sonnet-4-6".into(),
                surface: Surface::Workflow,
                codename: None,
                agent: None,
                provider: None,
            },
            declared_at: chrono::Utc::now(),
            profile: FindingProfile::Summary,
            report: None,
            tags: Vec::new(),
        };
        let mut full = base.clone();
        full.id = "fnd_full".into();
        full.profile = FindingProfile::Full;
        full.summary = report.title.clone();
        full.report = Some(report);

        let paths = CoveragePaths::new(&repo, "tgt1");
        paths.ensure_dir().unwrap();
        let jsonl: String = [&base, &full]
            .iter()
            .map(|r| serde_json::to_string(r).unwrap() + "\n")
            .collect();
        std::fs::write(&paths.findings, jsonl).unwrap();

        let state = AppState::new(global.to_path_buf(), rupu_config::PricingConfig::default());
        let req = axum::http::Request::builder()
            .uri("/api/coverage/tgt1?ws_id=ws1")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = routes().with_state(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let rows = json["findings"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        let by_id = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap();

        let full_row = by_id("fnd_full");
        assert!(
            full_row.get("report").is_none(),
            "report body must be slimmed"
        );
        assert!(full_row["report_summary"]["root_cause"].is_string());
        let summary_row = by_id("fnd_summary");
        assert!(summary_row.get("report").is_none());
        assert!(summary_row.get("report_summary").is_none());
    }
}
