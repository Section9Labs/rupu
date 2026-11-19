use crate::{
    agent_launcher::{AgentLaunchError, AgentLaunchRequest, AgentLauncher},
    api::fs_safety::{
        validate_name, validate_new_name, validate_stem, validate_within, write_atomic,
    },
    api::repo_scope::{distinct_repo_workspaces, scope_name, ScopeKind, ScopeQuery},
    error::{ApiError, ApiResult},
    host::connector::HostConnectorError,
    session_starter::{SessionStartError, SessionStartRequest, SessionStarter},
    state::AppState,
};
use axum::{
    extract::{Path, Query, State},
    routing::{get, post},
    Json, Router,
};
use rupu_agent::loader::{find_agent, load_agents, AgentLoadError};
use rupu_runtime::argv::LaunchMessaging;
use rupu_skills::ship::SkillBundleManifest;
use rupu_workspace::{RepoRegistryStore, WorkspaceStore};
use serde::{Deserialize, Serialize};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

#[cfg(unix)]
mod exact_run;
#[cfg(unix)]
mod exact_session;
#[cfg(unix)]
pub(crate) mod source;

fn source_routes() -> Router<AppState> {
    #[cfg(unix)]
    {
        source::routes()
            .merge(exact_run::routes())
            .merge(exact_session::routes())
    }
    #[cfg(not(unix))]
    {
        Router::new()
    }
}

async fn agent_writer_lock(dir: &FsPath) -> ApiResult<Option<std::fs::File>> {
    #[cfg(unix)]
    {
        let dir = dir.to_path_buf();
        crate::api::runs::blocking(move || source::legacy_lock(&dir).map(Some)).await
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(None)
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(source_routes())
        .route("/api/agents", get(list_agents).post(create_agent))
        .route(
            "/api/agents/:name",
            get(get_agent).put(write_agent).delete(delete_agent),
        )
        .route("/api/agents/:name/run", post(run_agent))
        .route("/api/agents/:name/session", post(start_session))
        .route("/api/agents/generate", post(generate_agent))
        .route(
            "/api/agents/validate",
            get(validate_all_agents).post(validate_agent),
        )
}

/// Body of `POST /api/agents/validate`.
#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct ValidateAgentBody {
    /// The agent file's full text (YAML frontmatter + system prompt).
    raw: String,
    /// The project (workspace id) whose skills layer the agent's skills are
    /// checked against, beside the global one. Absent: global only.
    #[serde(default)]
    ws_id: Option<String>,
}

/// Query of `GET /api/agents/validate`.
#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct ValidateAgentsQuery {
    /// Check only this project's agent files beside the global ones.
    /// Absent: every registered project's (one workspace per repo).
    #[serde(default)]
    ws_id: Option<String>,
}

/// One agent file's check (`GET /api/agents/validate`): what `rupu agent
/// validate` prints for it.
#[derive(Serialize)]
struct AgentValidateRow {
    /// The frontmatter `name`, when the file parsed.
    name: Option<String>,
    layer: &'static str,
    /// The project's workspace id, for a project file.
    #[serde(skip_serializing_if = "Option::is_none")]
    scope_id: Option<String>,
    path: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn validate_rows(
    checks: Vec<rupu_agent::AgentFileCheck>,
    scope_id: Option<&str>,
    keep: rupu_agent::AgentLayer,
) -> impl Iterator<Item = AgentValidateRow> + '_ {
    checks
        .into_iter()
        .filter(move |c| c.layer == keep)
        .map(move |c| AgentValidateRow {
            name: c.name,
            layer: match c.layer {
                rupu_agent::AgentLayer::Global => "global",
                rupu_agent::AgentLayer::Project => "project",
            },
            scope_id: scope_id.map(str::to_string),
            path: c.path.display().to_string(),
            ok: c.error.is_none(),
            error: c.error.map(|e| e.to_string()),
        })
}

/// Every agent file `GET /api/agents/validate` checks, through
/// `rupu_agent::check_agent_files` (what `rupu agent validate --all` runs):
/// the global layer's against the global skills, then each project's against
/// the global and its own. Reads the disk.
fn agent_validate_rows(s: &AppState, ws_id: Option<&str>) -> ApiResult<Vec<AgentValidateRow>> {
    use rupu_agent::AgentLayer;
    let mut rows: Vec<AgentValidateRow> = validate_rows(
        rupu_agent::check_agent_files(&s.global_dir, None),
        None,
        AgentLayer::Global,
    )
    .collect();
    let projects: Vec<(String, String)> = match ws_id {
        Some(id) => {
            let w = crate::api::code::load_workspace(s, id)?;
            vec![(w.id, w.path)]
        }
        None => distinct_repo_workspaces(store(s).list().unwrap_or_default(), &repo_store(s))
            .into_iter()
            .map(|r| (r.workspace.id, r.workspace.path))
            .collect(),
    };
    for (id, path) in projects {
        let Some(project) =
            rupu_workspace::project_layer_dir(&s.global_dir, Some(FsPath::new(&path)))
        else {
            continue;
        };
        rows.extend(validate_rows(
            rupu_agent::check_agent_files(&s.global_dir, Some(&project)),
            Some(&id),
            AgentLayer::Project,
        ));
    }
    Ok(rows)
}

/// `GET /api/agents/validate[?ws_id=]` — check every agent file, global and
/// project, as `rupu agent validate --all` does: each must parse, its
/// `tools:` must name known tools and its skills must resolve. Answers
/// `{ok, rows}`, `ok` false when any file failed; a failing file is a row,
/// never an error status.
async fn validate_all_agents(
    State(s): State<AppState>,
    Query(q): Query<ValidateAgentsQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let rows = tokio::task::spawn_blocking(move || agent_validate_rows(&s, q.ws_id.as_deref()))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    Ok(Json(serde_json::json!({
        "ok": rows.iter().all(|r| r.ok),
        "rows": rows,
    })))
}

/// `POST /api/agents/validate` — check one agent file's text without saving
/// it, as `rupu agent validate` checks a saved one: it parses, its `tools:`
/// name known tools, and its skills resolve in the global layer (plus
/// `ws_id`'s project layer). `{ok: true, name}`, or a 400 naming what's
/// wrong — the shape of `POST /api/workflows/validate`.
async fn validate_agent(
    State(s): State<AppState>,
    Json(b): Json<ValidateAgentBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let project = match b.ws_id.as_deref() {
        None => None,
        Some(id) => {
            let w = crate::api::code::load_workspace(&s, id)?;
            rupu_workspace::project_layer_dir(&s.global_dir, Some(FsPath::new(&w.path)))
        }
    };
    let global = s.global_dir.clone();
    let name = tokio::task::spawn_blocking(move || {
        let spec = parse_agent_for_write(&b.raw)?;
        let dirs = rupu_skills::LayerDirs::for_layers(&global, project.as_deref());
        rupu_agent::check_agent_skills(&spec, &dirs, &mut None)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        Ok::<_, ApiError>(spec.name)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;
    Ok(Json(serde_json::json!({ "ok": true, "name": name })))
}

/// Directory where global agent `.md` definitions live.
fn agents_dir(s: &AppState) -> PathBuf {
    s.global_dir.join("agents")
}

fn store(s: &AppState) -> WorkspaceStore {
    WorkspaceStore {
        root: s.global_dir.join("workspaces"),
    }
}

fn repo_store(s: &AppState) -> RepoRegistryStore {
    RepoRegistryStore {
        root: s.global_dir.join("repos"),
    }
}

/// Resolve agent file-STEM `slug` to its on-disk path, the directory that
/// contains it, and the scope layer it resolved from: one representative
/// workspace per distinct repo among the registered projects FIRST (see
/// [`distinct_repo_workspaces`] — many registered workspaces are autoflow
/// run-worktrees of the very same repo, each carrying an identical copy of
/// `.rupu/agents/`, so this avoids resolving against a stale
/// non-representative worktree), falling back to the global agents dir only
/// when no registered project defines `slug`. First match wins; `None` when
/// `slug` resolves in neither layer.
///
/// PROJECT-FIRST is deliberate: every list this resolver backs
/// ([`list_agents`]) shadows a same-named GLOBAL row WITH the project row,
/// and the CLI runtime resolves the same way. A global-first resolver — the
/// prior implementation — silently disagreed with what the list showed the
/// operator: for a slug present in BOTH layers, Delete would remove the
/// hidden global file while the visible project row survived. See
/// `workflows::resolve_workflow_scoped`'s doc comment for the identical
/// reasoning (and the data-loss bug this fixes).
///
/// Backs `DELETE /api/agents/:name` ([`delete_agent`]) and, as of this
/// change, [`load_detail`]'s fast path too — keyed by file STEM rather than
/// frontmatter `name` (a hand- or CLI-authored `.md` file's stem can differ
/// from its own frontmatter `name`, and resolving "by name" in that case
/// would 404 or remove an unrelated file that happens to share a name — see
/// [`AgentDto::slug`]'s doc comment).
///
/// Two DIFFERENT repos can each define an agent with the same `slug`; this
/// resolver can only ever return the first it finds (deterministic —
/// `distinct_repo_workspaces` sorts by `scope`). A caller that needs to pin
/// down one specific repo's row unambiguously should use
/// [`resolve_agent_scoped_explicit`] instead, which every mutating web-UI
/// caller now does (see [`delete_agent`]) by threading the row's `scope_id`.
///
/// No `host`/remote concept here, unlike `run_agent`/`start_session` below:
/// `s.global_dir` and every registered workspace's `path` are local
/// filesystem paths on THIS `rupu cp` process's own host — agent
/// definitions are never fetched from or proxied to a remote host, so this
/// resolver (and therefore [`delete_agent`]) is correctly host-unaware.
pub(crate) fn resolve_agent_scoped(
    s: &AppState,
    slug: &str,
) -> Option<(PathBuf, PathBuf, String, ScopeKind, Option<String>)> {
    let workspaces = store(s).list().unwrap_or_default();
    for r in distinct_repo_workspaces(workspaces, &repo_store(s)) {
        let proj_dir = std::path::Path::new(&r.workspace.path)
            .join(".rupu")
            .join("agents");
        let candidate = proj_dir.join(format!("{slug}.md"));
        if candidate.exists() {
            return Some((
                candidate,
                proj_dir,
                r.scope,
                ScopeKind::Project,
                Some(r.workspace.id),
            ));
        }
    }
    let dir = agents_dir(s);
    let global = dir.join(format!("{slug}.md"));
    if global.exists() {
        return Some((global, dir, "global".to_string(), ScopeKind::Global, None));
    }
    None
}

/// Resolve agent file-STEM `slug` restricted to an EXPLICIT scope — the
/// disambiguating counterpart to [`resolve_agent_scoped`]'s implicit
/// (project-first, then global) walk. Mirrors
/// `workflows::resolve_workflow_scoped_explicit` exactly, INCLUDING its
/// `ScopeKind::Project` match against the FULL registered-workspace list
/// (not just [`distinct_repo_workspaces`]'s representatives) — see that
/// function's doc comment for the full contract (global-only vs. one
/// workspace pinned by `scope_id`, `None` on any mismatch rather than a
/// fallback).
pub(crate) fn resolve_agent_scoped_explicit(
    s: &AppState,
    slug: &str,
    scope_kind: ScopeKind,
    scope_id: Option<&str>,
) -> Option<(PathBuf, PathBuf, String, ScopeKind)> {
    match scope_kind {
        ScopeKind::Global => {
            let dir = agents_dir(s);
            let global = dir.join(format!("{slug}.md"));
            if global.exists() {
                Some((global, dir, "global".to_string(), ScopeKind::Global))
            } else {
                None
            }
        }
        ScopeKind::Project => {
            let scope_id = scope_id?;
            let workspaces = store(s).list().unwrap_or_default();
            let w = workspaces.into_iter().find(|w| w.id == scope_id)?;
            let proj_dir = std::path::Path::new(&w.path).join(".rupu").join("agents");
            let candidate = proj_dir.join(format!("{slug}.md"));
            if candidate.exists() {
                Some((candidate, proj_dir, scope_name(&w), ScopeKind::Project))
            } else {
                None
            }
        }
    }
}

/// Pure core of the LEGACY (global-only) `PUT /api/agents/:name` path: validate
/// the url name, parse + validate the raw `.md` (no write on parse failure),
/// enforce frontmatter-name == url-name, then atomically write to
/// `<global_dir>/agents/<name>.md`. Returns the written path.
///
/// Scope-aware writes (an explicit `?scope_kind=&scope_id=` selector, or an
/// implicit resolution to an existing PROJECT file) go through
/// [`save_agent_file_at`] instead — see [`write_agent`].
fn save_agent_file(global_dir: &FsPath, url_name: &str, raw: &str) -> Result<PathBuf, ApiError> {
    save_agent_file_at(url_name, raw, &global_dir.join("agents"))
}

/// Core of `PUT /api/agents/:name`, parameterized on the TARGET directory
/// (global agents dir, or one project's `.rupu/agents`) rather than always
/// `<global_dir>/agents`. Validates the url name, parses + validates the raw
/// `.md` (no write on parse failure), enforces frontmatter-name == url-name,
/// then atomically writes `<dir>/<url_name>.md`. Returns the written path.
fn save_agent_file_at(url_name: &str, raw: &str, dir: &FsPath) -> Result<PathBuf, ApiError> {
    validate_new_name("agent", url_name)?;
    let spec = parse_agent_for_write(raw)?;
    if spec.name != url_name {
        return Err(ApiError::bad_request(
            "frontmatter name must equal the agent name",
        ));
    }
    std::fs::create_dir_all(dir).map_err(|e| ApiError::internal(e.to_string()))?;
    let target = dir.join(format!("{url_name}.md"));
    write_atomic(&target, raw.as_bytes()).map_err(|e| ApiError::internal(e.to_string()))?;
    // Defense in depth, mirroring `delete_agent`'s `validate_within` — run
    // AFTER the write here (rather than before, as delete does) because
    // `target` may not exist yet on disk when this is a genuine create.
    // `target`/`dir` are always constructed from a `validate_name`-checked
    // identifier joined onto a trusted directory, so this can never actually
    // fire today; see `validate_within`'s doc comment.
    validate_within(&target, dir)?;
    Ok(target)
}

/// Parse a raw `.md` about to be written, refusing (400) one that doesn't
/// parse, whose `tools:` names an unknown tool — a file the runner would
/// refuse to launch is never written (D8; the message carries the
/// did-you-mean) — or whose `skills:` / `preloadSkills:` hold a malformed
/// entry. A skill that isn't installed is not refused: an agent may be
/// saved before its skill is, and the name shows in its `load_error`.
fn parse_agent_for_write(raw: &str) -> Result<rupu_agent::AgentSpec, ApiError> {
    let spec =
        rupu_agent::AgentSpec::parse(raw).map_err(|e| ApiError::bad_request(e.to_string()))?;
    spec.validate_tools()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    for (key, entries) in [
        ("skills", &spec.skills),
        ("preloadSkills", &spec.preload_skills),
    ] {
        if let Some(entries) = entries {
            rupu_skills::parse_grants(entries)
                .map_err(|e| ApiError::bad_request(format!("{key}: {e}")))?;
        }
    }
    Ok(spec)
}

/// Pure core of `POST /api/agents`: parse the raw `.md` to derive the name,
/// validate it, refuse to clobber an existing file, then atomically write.
fn create_agent_file(global_dir: &FsPath, raw: &str) -> Result<PathBuf, ApiError> {
    let spec = parse_agent_for_write(raw)?;
    let name = spec.name.clone();
    validate_new_name("agent", &name)?;
    let dir = global_dir.join("agents");
    let target = dir.join(format!("{name}.md"));
    if target.exists() {
        return Err(ApiError::conflict("agent already exists"));
    }
    std::fs::create_dir_all(&dir).map_err(|e| ApiError::internal(e.to_string()))?;
    write_atomic(&target, raw.as_bytes()).map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(target)
}

/// Map each agent's parsed frontmatter `name` to the FILE STEM it was loaded
/// from, by scanning `<dir>/agents/*.md` directly. `delete_agent` removes
/// `<slug>.md` by file stem, not by frontmatter `name` — when the two differ
/// (hand- or CLI-authored files), a row keyed only by `name` would 404 or
/// delete an unrelated file that happens to share that stem. Mirrors
/// `AutoflowDefRow.slug`'s identical fix in
/// `api::autoflows::scan_autoflow_defs`.
///
/// A file that fails to parse, or a missing/unreadable directory, is simply
/// absent from the map rather than erroring — this is a supplementary
/// name→slug lookup alongside the authoritative `AgentSpec` list
/// `load_agents`/`load_agent` already produced; a scan hiccup here should
/// not break the DTO the caller already has in hand (the caller falls back
/// to `name` when a lookup misses).
pub(crate) fn agent_slug_map(dir: &FsPath) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let agents_dir = dir.join("agents");
    let Ok(entries) = std::fs::read_dir(&agents_dir) else {
        return out;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        let Some(slug) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Ok(spec) = rupu_agent::AgentSpec::parse_file(&path) {
            out.insert(spec.name, slug.to_string());
        }
    }
    out
}

/// Build the detail DTO from a loaded spec, tagged with `scope`/`scope_kind`/
/// `scope_id` and `slug`.
fn detail_from_spec(
    spec: rupu_agent::spec::AgentSpec,
    scope: impl Into<String>,
    scope_kind: ScopeKind,
    slug: impl Into<String>,
    scope_id: Option<String>,
    skills: &mut SkillLayers,
) -> AgentDetailDto {
    let system_prompt = spec.system_prompt.clone();
    let raw = spec.raw.clone();
    AgentDetailDto {
        system_prompt,
        raw,
        summary: AgentDto::from_spec(spec, scope, scope_kind, slug, scope_id, skills),
    }
}

/// Load agent `name` and build the full detail DTO. Shared by GET / PUT / POST.
///
/// Resolution has two tiers:
///
/// 1. **Fast/common path** — `name` is checked as a file STEM via
///    [`resolve_agent_scoped`], the EXACT resolver `DELETE /api/agents/:name`
///    uses (project-first, then global — see its doc comment). This covers
///    the overwhelming common case, since every agent created or saved
///    through this API enforces `frontmatter name == url name == file stem`
///    (see [`save_agent_file`]/[`create_agent_file`]).
/// 2. **Fallback** — only when NO file's stem is `name` does this fall back
///    to matching by parsed FRONTMATTER `name` instead, for hand- or
///    CLI-authored files whose stem legitimately differs from their `name:`
///    (see [`AgentDto::slug`]'s doc comment). Also project-first: one
///    representative workspace per distinct repo (via
///    [`distinct_repo_workspaces`] — the SAME representative-selection
///    [`resolve_agent_scoped`] uses), THEN the global layer.
///
/// This used to be two independently-implemented resolvers with a doc
/// comment incorrectly claiming they resolved "the same way": this function
/// matched frontmatter name across EVERY raw registered workspace in
/// whatever order the store listed them, while `resolve_agent_scoped`
/// matched file stem against one deterministic representative per repo —
/// neither the matching key nor the workspace-selection axis actually
/// agreed. Routing the common (name == stem) case through the real
/// `resolve_agent_scoped` resolver, and putting the fallback path onto the
/// same deterministic per-repo selection, unifies both axes except where
/// they must differ by design: `DELETE` always keys on file stem, while
/// `GET`/detail prefers file-stem but still finds a stem-mismatched file by
/// frontmatter name, because switching `GET` to stem-only would break
/// existing `/agents/:name` links built from frontmatter `name`
/// (`Agents.tsx`'s row links, `NewAgentModal`'s post-create navigation) for
/// that rare hand-authored-mismatch case.
///
/// The resolved layer is carried on the returned DTO's `scope`/`scope_kind`/
/// `scope_id`, which the CP detail page shows (scope chip + naming the layer
/// in the delete confirmation) and threads back on its own Delete call when
/// no explicit scope is otherwise available.
fn load_detail(s: &AppState, name: &str) -> ApiResult<AgentDetailDto> {
    if let Some((path, dir, scope, scope_kind, scope_id)) = resolve_agent_scoped(s, name) {
        let spec = rupu_agent::AgentSpec::parse_file(&path)
            .map_err(|e| ApiError::internal(e.to_string()))?;
        // A project agent lives in `<project>/.rupu/agents`.
        let project = match scope_kind {
            ScopeKind::Project => dir.parent(),
            ScopeKind::Global => None,
        };
        return Ok(detail_from_spec(
            spec,
            scope,
            scope_kind,
            name.to_string(),
            scope_id,
            &mut SkillLayers::new(&s.global_dir, project),
        ));
    }

    let workspaces = store(s).list().unwrap_or_default();
    for r in distinct_repo_workspaces(workspaces, &repo_store(s)) {
        let rupu_dir = std::path::Path::new(&r.workspace.path).join(".rupu");
        if let Ok(spec) = find_agent(&rupu_dir, None, name) {
            let slug = agent_slug_map(&rupu_dir)
                .remove(name)
                .unwrap_or_else(|| name.to_string());
            return Ok(detail_from_spec(
                spec,
                r.scope,
                ScopeKind::Project,
                slug,
                Some(r.workspace.id),
                &mut SkillLayers::new(&s.global_dir, Some(&rupu_dir)),
            ));
        }
    }
    match find_agent(&s.global_dir, None, name) {
        Ok(spec) => {
            let slug = agent_slug_map(&s.global_dir)
                .remove(name)
                .unwrap_or_else(|| name.to_string());
            Ok(detail_from_spec(
                spec,
                "global",
                ScopeKind::Global,
                slug,
                None,
                &mut SkillLayers::new(&s.global_dir, None),
            ))
        }
        Err(AgentLoadError::NotFound(_)) => {
            Err(ApiError::not_found(format!("agent {name} not found")))
        }
        Err(other) => Err(ApiError::internal(other.to_string())),
    }
}

/// [`load_detail`] on the blocking pool: it reads agent files and checks
/// the agent's skills.
async fn detail_off_runtime(s: &AppState, name: String) -> ApiResult<AgentDetailDto> {
    let s = s.clone();
    tokio::task::spawn_blocking(move || load_detail(&s, &name))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
}

#[derive(Serialize)]
pub(crate) struct AgentDto {
    pub(crate) name: String,
    /// File stem — the identifier `delete_agent` operates on (see
    /// [`agent_slug_map`]'s doc comment for why this can differ from `name`).
    /// Always present on the wire; the row's Delete action must pass THIS,
    /// never `name`.
    pub(crate) slug: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_tokens: Option<u32>,
    /// The agent's frontmatter `permissionMode:` (`AgentSpec::permission_mode`)
    /// verbatim — `"ask"` / `"bypass"` / `"readonly"`, or absent when the
    /// frontmatter omits it entirely (the effective mode then falls back to
    /// CLI flag / project config / global config / the runtime default of
    /// `ask`, per `rupu_agent::permission::resolve_mode`'s precedence chain
    /// — none of those other layers are visible from a single agent
    /// definition, so this DTO deliberately does not attempt to resolve or
    /// guess an effective mode). Not validated against the three known
    /// values here — an unrecognized string round-trips as-is, the same
    /// "unknown → treat as absent" tolerance the runtime's mode resolution
    /// gives it (`PermissionMode::parse(..).ok()`). Added for the macOS Library
    /// screen's permission-tone badge (Phase 5A, Task 7): `read-only` =
    /// done, `ask` = await, `bypass` = fail (always loud) — see
    /// `docs/macOS_design/HANDOFF.md`'s Library line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) permission_mode: Option<String>,
    /// The agent's frontmatter `tools:` allowlist — the runtime grant a step's
    /// `actions:` narrows (never extends) per the step-`actions:`-enforcement
    /// design. An agent whose frontmatter omits `tools:` (unrestricted — every
    /// catalog tool is available) serializes this as an empty array; the wire
    /// shape doesn't distinguish "no tools" from "unrestricted", but that's
    /// unambiguous for authoring: the workflow-editor picker treats an empty
    /// list here the same as "nothing to flag against" (every step `actions:`
    /// entry is shown, none of them get the "not granted" flag).
    pub(crate) tools: Vec<String>,
    /// The agent's frontmatter `skills:` grants, verbatim; absent when it
    /// declares none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) skills: Vec<String>,
    /// The agent's frontmatter `preloadSkills:`, verbatim; absent when it
    /// declares none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) preload_skills: Vec<String>,
    /// `"project"` when the spec was loaded from `<project>/.rupu/agents`,
    /// else `"global"`. Defaults to `"global"` for the global-only endpoints.
    /// DISPLAY ONLY for a project row — it's a workspace path's basename and
    /// can legally collide with the literal string `"global"`. Destructive
    /// gates must key off `scope_kind`, never this field — see
    /// [`ScopeKind`]'s doc comment.
    pub(crate) scope: String,
    /// Structured scope discriminator backing every Delete gate. See
    /// [`ScopeKind`].
    pub(crate) scope_kind: ScopeKind,
    /// The underlying registered workspace's unique `id` for a Project row
    /// (`None` for a Global row). Unlike `scope` (a path basename, which can
    /// collide between two different repos), this is the genuinely unique
    /// identifier for "which repo" — pass it back as the `scope_id` query
    /// param on `DELETE` to pin the action to THIS row's file when another
    /// repo defines the same `name`/`slug`. See `repo_scope::ScopeQuery`'s
    /// doc comment.
    pub(crate) scope_id: Option<String>,
    /// Aggregate token + cost usage across every run attributed to this agent.
    /// Defaults to empty; populated only by the list handler. Usage is
    /// grouped by agent NAME alone (the transcript rows the breakdown is
    /// computed from don't record which scope's definition ran), so only ONE
    /// canonical row per name (the `scope == "global"` row if one exists,
    /// else the first row for that name in sorted order) carries the
    /// aggregate — other same-named rows across different repos are left
    /// zeroed rather than showing duplicated combined usage. Per-scope usage
    /// attribution is a follow-up.
    pub(crate) usage: crate::usage::UsageSummary,
    /// Distinct runs attributed to this agent. Defaults to `0`.
    pub(crate) run_count: u64,
    /// Most-recent run timestamp (ISO-8601) attributed to this agent, or
    /// `None` if it has never run. Same NAME, same wire shape, and same role
    /// as `WorkflowDto::last_run` — the "last activity" signal the list
    /// tables use in place of a non-existent intrinsic status for
    /// definitions (agents/workflows have no status of their own; only their
    /// runs do) — but the two are derived differently, and that difference
    /// is user-visible:
    ///
    /// - `WorkflowDto::last_run` is STRUCTURAL: `rollup_by` keys every
    ///   `RunRecord` by its `workflow_name` field directly, so every run
    ///   counts regardless of whether its transcripts are readable.
    /// - This field is TRANSCRIPT-DERIVED: a `RunRecord` carries no "agent(s)
    ///   this run used" field, so a run only counts here if at least one of
    ///   its transcripts is readable AND contains a `Usage` event naming this
    ///   agent (see the per-run loop in `list_agents`).
    ///
    /// Consequence: an agent whose run died before the first LLM call, or
    /// whose transcripts were pruned or live on an unreachable remote host,
    /// shows `None` here (reading as "never ran") even though an equivalent
    /// workflow with the same run would show a timestamp. Populated by the
    /// same canonical-row rule as `usage` / `run_count` above: only ONE row
    /// per agent name carries it. No `skip_serializing_if` — matches
    /// `WorkflowDto::last_run`, which always serializes (as `null` when
    /// absent) rather than omitting the key.
    #[serde(default)]
    pub(crate) last_run: Option<String>,
    /// Why this agent can't be launched, when it can't: its `tools:` names
    /// a tool no catalog tool answers to (W2's load-time check, the same one
    /// `rupu agent validate` runs), or its `skills:` / `preloadSkills:` name
    /// a skill that isn't installed in the layers of the scope it was listed
    /// for (the check `rupu run` makes at load, with the install hint).
    /// Listed and shown anyway, so the operator can see and fix it. Absent
    /// for a loadable agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) load_error: Option<String>,
}

/// The installed skills of one layer set (global, or global plus one
/// project's), for checking agents' skills: discovered on the first agent
/// that declares skills, then reused for the rest of a listing, a failed
/// discovery and each skill's load included. Its checks read the disk:
/// call them off the async runtime.
pub(crate) struct SkillLayers {
    dirs: rupu_skills::LayerDirs,
    catalog: rupu_agent::SkillCatalogCache,
}

impl SkillLayers {
    /// `project` is the project's `.rupu` directory.
    pub(crate) fn new(global: &FsPath, project: Option<&FsPath>) -> Self {
        Self {
            dirs: rupu_skills::LayerDirs::for_layers(global, project),
            catalog: None,
        }
    }

    /// Why `spec` can't be launched in these layers, if it can't: its
    /// `tools:` first, then its skills, checked as `rupu agent validate`
    /// checks them (each granted skill loads and binds once).
    fn load_error(&mut self, spec: &rupu_agent::spec::AgentSpec) -> Option<String> {
        if let Err(e) = spec.validate_tools() {
            return Some(e.to_string());
        }
        rupu_agent::check_agent_skills(spec, &self.dirs, &mut self.catalog)
            .err()
            .map(|e| e.to_string())
    }
}

impl AgentDto {
    /// Map a loaded [`rupu_agent::spec::AgentSpec`] to the wire DTO, tagging
    /// it with the given scope, file-stem slug, and (for a Project row) the
    /// underlying workspace's unique id. `skills` are the layers of the
    /// scope the agent is listed for.
    pub(crate) fn from_spec(
        spec: rupu_agent::spec::AgentSpec,
        scope: impl Into<String>,
        scope_kind: ScopeKind,
        slug: impl Into<String>,
        scope_id: Option<String>,
        skills: &mut SkillLayers,
    ) -> Self {
        let load_error = skills.load_error(&spec);
        AgentDto {
            load_error,
            name: spec.name,
            slug: slug.into(),
            description: spec.description,
            provider: spec.provider,
            model: spec.model,
            effort: spec.effort.map(|e| format!("{e:?}")),
            max_tokens: spec.max_tokens,
            permission_mode: spec.permission_mode,
            tools: spec.tools.unwrap_or_default(),
            skills: spec.skills.unwrap_or_default(),
            preload_skills: spec.preload_skills.unwrap_or_default(),
            scope: scope.into(),
            scope_kind,
            scope_id,
            usage: crate::usage::UsageSummary::default(),
            run_count: 0,
            last_run: None,
        }
    }
}

#[derive(Serialize)]
struct AgentDetailDto {
    #[serde(flatten)]
    summary: AgentDto,
    system_prompt: String,
    /// Full raw agent definition file (`.md` frontmatter + body), served so the
    /// CP can render it with syntax highlighting.
    raw: String,
}

/// Every local spend source's usage rows, for the per-agent rollup, grouped
/// by what prices them — each source's attributed customer
/// ([`crate::customers::PriceKey`]), the same attribution its list row and
/// `/api/usage` use — plus each agent's most recent contributing start
/// (RFC-3339). Blocking IO.
///
/// Workflow runs come from the one fold (`crate::usage::run_usage` —
/// ledger-first, cached process-wide); standalone agent runs and session
/// turns from [`crate::usage_sources::unclaimed_extra_sources`] (each
/// transcript once: a transcript a workflow run claims is never also a
/// standalone source). Each `UsageRow` (one per `(provider, model, agent)`)
/// names the agent its transcript ran — for a standalone run, its own
/// agent, and each dispatched child's agent for the child's share. `last_run`
/// is folded from the SAME rows, the run's start as the candidate time. A
/// source whose customer can't be read is `Unknown` (global rates, flagged)
/// — this list does not fail on it.
fn agent_usage_rows(
    store: &rupu_orchestrator::runs::RunStore,
    global: &std::path::Path,
) -> (
    crate::api::usage::RowsByCustomer,
    std::collections::BTreeMap<String, String>,
) {
    use crate::customers::PriceKey;
    let mut lookup =
        crate::customers::CustomerLookup::new(rupu_workspace::CustomerStore::new(global));
    let mut groups = crate::api::usage::RowsByCustomer::new();
    let mut last_runs: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut add = |key: PriceKey, rows: Vec<rupu_transcript::UsageRow>, at: Option<String>| {
        if let Some(at) = at {
            for row in rows.iter().filter(|r| !r.agent.is_empty()) {
                last_runs
                    .entry(row.agent.clone())
                    .and_modify(|cur| {
                        if *cur < at {
                            *cur = at.clone();
                        }
                    })
                    .or_insert_with(|| at.clone());
            }
        }
        groups.entry(key).or_default().extend(rows);
    };
    for r in store.list().unwrap_or_default() {
        let key = crate::usage::run_price_key(&r, &mut lookup);
        let rows = crate::usage::run_usage(store, &r.id).rows.clone();
        add(key, rows, Some(r.started_at.to_rfc3339()));
    }
    for src in crate::usage_sources::unclaimed_extra_sources(global, store) {
        let key = match src.attribute(&mut lookup) {
            Ok(who) => PriceKey::Customer(who.slug),
            Err(_) => PriceKey::Unknown,
        };
        let rows = crate::usage::transcripts_usage(&src.paths).rows.clone();
        add(key, rows, src.started_at.map(|t| t.to_rfc3339()));
    }
    (groups, last_runs)
}

/// Every agent row `list_agents` shows, before usage: global agents, then
/// one representative workspace per repo, each checked against its scope's
/// skill layers. Reads the disk.
fn agent_rows(s: &AppState) -> ApiResult<Vec<AgentDto>> {
    let specs = load_agents(&s.global_dir, None).map_err(|e| ApiError::internal(e.to_string()))?;
    let global_slugs = agent_slug_map(&s.global_dir);
    let mut global_skills = SkillLayers::new(&s.global_dir, None);
    let mut dtos: Vec<AgentDto> = specs
        .into_iter()
        .map(|spec| {
            let slug = global_slugs
                .get(&spec.name)
                .cloned()
                .unwrap_or_else(|| spec.name.clone());
            AgentDto::from_spec(
                spec,
                "global",
                ScopeKind::Global,
                slug,
                None,
                &mut global_skills,
            )
        })
        .collect();

    let workspaces = store(s).list().unwrap_or_default();
    let repos = distinct_repo_workspaces(workspaces, &repo_store(s));
    let mut project_dtos: Vec<AgentDto> = Vec::new();
    for r in repos {
        let scope = r.scope;
        let scope_id = r.workspace.id.clone();
        let rupu_dir = std::path::Path::new(&r.workspace.path).join(".rupu");
        match load_agents(&rupu_dir, None) {
            Ok(specs) => {
                let slugs = agent_slug_map(&rupu_dir);
                let mut skills = SkillLayers::new(&s.global_dir, Some(&rupu_dir));
                project_dtos.extend(specs.into_iter().map(|spec| {
                    let slug = slugs
                        .get(&spec.name)
                        .cloned()
                        .unwrap_or_else(|| spec.name.clone());
                    AgentDto::from_spec(
                        spec,
                        scope.clone(),
                        ScopeKind::Project,
                        slug,
                        Some(scope_id.clone()),
                        &mut skills,
                    )
                }));
            }
            Err(err) => {
                tracing::warn!("agents: skipping project {scope}: {err}");
            }
        }
    }
    let project_names: std::collections::BTreeSet<&str> =
        project_dtos.iter().map(|d| d.name.as_str()).collect();
    dtos.retain(|d| !project_names.contains(d.name.as_str()));
    dtos.extend(project_dtos);
    dtos.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.scope.cmp(&b.scope)));
    Ok(dtos)
}

/// `GET /api/agents` — global agent definitions plus one representative
/// workspace per distinct repo among the registered projects'
/// `<path>/.rupu/agents/*.md` (see [`distinct_repo_workspaces`]), sorted by
/// name then scope. Many registered workspaces are autoflow run-worktrees of
/// the same repo; scanning every registered workspace would otherwise emit
/// one duplicate row per worktree.
///
/// Each row is tagged `scope: "global"` or the representative workspace's
/// path basename. A project def shadows a same-named GLOBAL row; two
/// different repos defining the same name both appear (distinguished by
/// `scope`). With no registered projects this is byte-for-byte the prior
/// global-only behavior.
///
/// A malformed project agent file only drops that project's rows (logged via
/// `tracing::warn!`) rather than failing the whole list; the global scan's
/// error behavior is unchanged.
pub(crate) async fn list_agents(State(s): State<AppState>) -> ApiResult<Json<Vec<AgentDto>>> {
    let mut dtos = {
        let s = s.clone();
        tokio::task::spawn_blocking(move || agent_rows(&s))
            .await
            .map_err(|e| ApiError::internal(e.to_string()))??
    };

    // Aggregate every run's transcript, grouped by agent, to attach usage.
    // The breakdown is keyed by agent NAME alone (transcript rows don't
    // record which scope's definition ran), so — same as the workflows list
    // — attach it to only ONE canonical row per name (preferring
    // `scope == "global"`, else the first row for that name in the
    // already-sorted order) rather than duplicating it onto every same-named
    // row. See the doc comment on `AgentDto::usage`.
    //
    // Every local spend source feeds `breakdown` (see `agent_usage_rows`),
    // which re-groups by agent name — the same rows `/api/usage` groups, so
    // an agent's usage here matches `/api/usage?group_by=agent`.
    let (groups, last_runs) = {
        let store = Arc::clone(&s.run_store);
        let global = s.global_dir.clone();
        tokio::task::spawn_blocking(move || agent_usage_rows(&store, &global))
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
    };
    // Each source's rows priced at its customer's pricing (spec §1), as
    // `/api/usage?group_by=agent` prices them; an agent any of whose work was
    // priced with a fallback carries that `pricing_error`.
    let mut prices = crate::customers::PricingMemo::new(&s.customer_pricing);
    let (_, breakdown, _) =
        crate::api::usage::priced_usage(&groups, &mut prices, crate::usage::GroupBy::Agent);
    let mut agent_errors: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for (key, rows) in &groups {
        if let Some(e) = key.pricing_error(&mut prices) {
            for row in rows {
                agent_errors
                    .entry(row.agent.clone())
                    .or_insert_with(|| e.clone());
            }
        }
    }

    let mut canonical_dto_for_name: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for (i, dto) in dtos.iter().enumerate() {
        canonical_dto_for_name
            .entry(dto.name.clone())
            .and_modify(|idx| {
                if dto.scope == "global" {
                    *idx = i;
                }
            })
            .or_insert(i);
    }
    for (name, idx) in canonical_dto_for_name {
        if let Some(b) = breakdown.iter().find(|b| b.agent == name) {
            let dto = &mut dtos[idx];
            dto.usage = crate::usage::UsageSummary {
                input_tokens: b.input_tokens,
                output_tokens: b.output_tokens,
                cached_tokens: b.cached_tokens,
                cache_write_tokens: b.cache_write_tokens,
                total_tokens: b.total_tokens,
                cost_usd: b.cost_usd,
                priced: b.priced,
                runs: b.runs,
                partial: false,
                pricing_error: agent_errors.get(&name).cloned(),
            };
            dto.run_count = b.runs;
            dto.last_run = last_runs.get(&name).cloned();
        }
    }

    Ok(Json(dtos))
}

async fn get_agent(
    State(s): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<AgentDetailDto>> {
    validate_stem(&name)?;
    Ok(Json(detail_off_runtime(&s, name).await?))
}

/// Request body for `PUT /api/agents/:name` and `POST /api/agents`: the full
/// raw `.md` (frontmatter + body) to validate and persist.
#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct AgentWriteBody {
    raw: String,
}

/// `PUT /api/agents/:name` — overwrite (or create) the agent definition
/// `:name` (a file STEM — see [`AgentDto::slug`]). The raw `.md` is validated
/// by [`rupu_agent::AgentSpec::parse`] before any write; the frontmatter
/// `name:` must equal `:name`.
///
/// Accepts optional `?scope_kind=global|project&scope_id=<workspace id>`
/// query params (see [`ScopeQuery`]'s doc comment) — the SAME selector
/// [`delete_agent`] takes.
///
/// - An explicit selector resolves STRICTLY via
///   [`resolve_agent_scoped_explicit`] and writes to that ONE layer; 404 on
///   any mismatch (wrong layer, absent file, unknown `scope_id`) rather than
///   a silent fallback to another layer — exactly like `DELETE`, and nothing
///   is written when it 404s.
/// - No selector (older clients, or a name not yet known to resolve
///   anywhere): resolves via the implicit project-first walk
///   [`resolve_agent_scoped`] — the SAME resolver `DELETE` uses (by file
///   stem). A name that already resolves (in EITHER layer) is overwritten IN
///   PLACE there; a name that resolves NOWHERE is created fresh in the
///   global layer (unchanged behavior for a genuinely new definition).
///
/// This closes the operator-visible bug where the old global-only PUT wrote
/// an edit to a HIDDEN new global file while a same-named PROJECT file (the
/// one the editor was actually showing) was left untouched — reading as
/// "Save did nothing" while quietly leaving a shadow copy the list would
/// never surface. See `workflows::resolve_workflow_scoped`'s doc comment for
/// the identical reasoning `DELETE` already applies.
///
/// Returns the reloaded detail DTO — [`load_detail`] resolves the SAME
/// project-first way, so the response always echoes the file this handler
/// actually just wrote.
async fn write_agent(
    State(s): State<AppState>,
    Path(name): Path<String>,
    Query(q): Query<ScopeQuery>,
    Json(body): Json<AgentWriteBody>,
) -> ApiResult<Json<AgentDetailDto>> {
    match q.scope_kind {
        Some(kind) => {
            let (_path, dir, _scope, _kind) =
                resolve_agent_scoped_explicit(&s, &name, kind, q.scope_id.as_deref()).ok_or_else(
                    || {
                        ApiError::not_found(format!(
                            "agent {name} not found in the requested scope"
                        ))
                    },
                )?;
            let _lock = agent_writer_lock(&dir).await?;
            save_agent_file_at(&name, &body.raw, &dir)?;
        }
        None => match resolve_agent_scoped(&s, &name) {
            Some((_path, dir, _scope, _kind, _scope_id)) => {
                let _lock = agent_writer_lock(&dir).await?;
                save_agent_file_at(&name, &body.raw, &dir)?;
            }
            None => {
                let _lock = agent_writer_lock(&agents_dir(&s)).await?;
                save_agent_file(&s.global_dir, &name, &body.raw)?;
            }
        },
    }
    Ok(Json(detail_off_runtime(&s, name).await?))
}

/// `POST /api/agents` — create a new agent. The name is taken from the parsed
/// frontmatter; fails with 409 if a definition with that name already
/// resolves ANYWHERE (project-first, then global — the SAME resolver
/// `DELETE`/`PUT` use, by file stem), not just the global layer, so create
/// can never silently shadow an existing PROJECT definition with a brand-new
/// global file of the same name. Always writes into the global layer
/// (creating directly into a specific project via this endpoint is not
/// supported). Returns the reloaded detail DTO.
async fn create_agent(
    State(s): State<AppState>,
    Json(body): Json<AgentWriteBody>,
) -> ApiResult<Json<AgentDetailDto>> {
    let spec = parse_agent_for_write(&body.raw)?;
    validate_new_name("agent", &spec.name)?;
    if resolve_agent_scoped(&s, &spec.name).is_some() {
        return Err(ApiError::conflict("agent already exists"));
    }
    let _lock = agent_writer_lock(&agents_dir(&s)).await?;
    if resolve_agent_scoped(&s, &spec.name).is_some() {
        return Err(ApiError::conflict("agent already exists"));
    }
    create_agent_file(&s.global_dir, &body.raw)?;
    Ok(Json(detail_off_runtime(&s, spec.name).await?))
}

/// `DELETE /api/agents/:name` — remove the agent definition whose file STEM
/// is `:name` (see [`AgentDto::slug`]).
///
/// Accepts optional `?scope_kind=global|project&scope_id=<workspace id>`
/// query params (see [`ScopeQuery`]'s doc comment). When present, resolution
/// is EXPLICIT via [`resolve_agent_scoped_explicit`] — restricted to exactly
/// that layer/workspace, 404 on any mismatch rather than falling back to
/// another layer. When absent (older clients), falls back to the implicit
/// project-first resolver [`resolve_agent_scoped`] — a project-scoped
/// agent's Delete row-action therefore removes the actual project file the
/// row/detail page displays, not a same-named global file it shadows — the
/// data-loss bug PR #536 worked around by hiding Delete on non-global rows
/// entirely, and a LATER bug this fixes: the implicit resolver briefly
/// resolved global-first, backwards from what the list/CLI runtime prefer —
/// see [`resolve_agent_scoped`]'s doc comment.
///
/// Returns the resolved `scope`/`scope_kind` alongside `deleted: true` so the
/// caller can confirm which layer's file was actually removed. Local-only,
/// no `?host=` — see [`resolve_agent_scoped`]'s doc comment.
async fn delete_agent(
    State(s): State<AppState>,
    Path(name): Path<String>,
    Query(q): Query<ScopeQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    validate_name(&name)?;
    let (target, dir, scope, scope_kind) = match q.scope_kind {
        Some(kind) => resolve_agent_scoped_explicit(&s, &name, kind, q.scope_id.as_deref())
            .ok_or_else(|| {
                ApiError::not_found(format!("agent {name} not found in the requested scope"))
            })?,
        None => {
            let (target, dir, scope, scope_kind, _scope_id) = resolve_agent_scoped(&s, &name)
                .ok_or_else(|| ApiError::not_found(format!("agent {name} not found")))?;
            (target, dir, scope, scope_kind)
        }
    };
    let _lock = agent_writer_lock(&dir).await?;
    // Defense in depth — see `validate_within`'s doc comment.
    validate_within(&target, &dir)?;
    std::fs::remove_file(&target).map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(serde_json::json!({
        "deleted": true,
        "scope": scope,
        "scope_kind": scope_kind,
    })))
}

/// Request body for `POST /api/agents/:name/run`. All fields optional; a
/// bodyless POST launches the agent with no prompt in its default mode.
#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct AgentRunBody {
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    working_dir: Option<String>,
    /// Optional host id. Absent or `"local"` → local path (including the
    /// existing 501 when no launcher is installed). A remote id proxies via
    /// [`HostConnector::launch_agent`] and returns `{ "run_id", "host_id" }`.
    #[serde(default)]
    host: Option<String>,
    /// Optional scope selector pinning `:name` to ONE definition — see
    /// [`resolve_launch_scope`]'s doc comment. `String`, not [`ScopeKind`]
    /// directly: an unrecognized value must surface as a handler-controlled
    /// 400, not a generic JSON-extraction rejection. Both absent (the common
    /// case, and every pre-existing caller) is fully back-compatible: launch
    /// resolution stays exactly what it always was.
    #[serde(default)]
    scope_kind: Option<String>,
    #[serde(default)]
    scope_id: Option<String>,
    /// Optional `full` | `summary` — `rupu run --findings-profile`, overriding
    /// the agent's `findingsProfile`. Honoured on both the local and the
    /// remote-proxy path. `String` for the same reason as `scope_kind`: an
    /// unknown value is a handler-controlled 400.
    #[serde(default)]
    findings_profile: Option<String>,
    /// Optional engagement profile ids — `rupu run --engagement-profile`,
    /// one flag per id; absent/empty = the `code` path. The launched `rupu
    /// run` resolves them (an unknown id fails that run). Honoured on both
    /// the local and the remote-proxy path, where a peer that does not
    /// advertise `agent.engagement_profile` refuses the launch.
    #[serde(default)]
    engagement_profiles: Vec<String>,
    /// Optional skills on top of the agent's own — `rupu run --skill`, one
    /// flag per entry (a placed unit's workflow-step `skills:`). A malformed
    /// entry is a 400; one the host doesn't have fails the launched run.
    /// Honoured on both paths; on the remote-proxy path a peer that does not
    /// advertise `agent.skills` refuses the launch.
    #[serde(default)]
    skills: Vec<String>,
    /// Optional preloaded skills — `rupu run --preload-skill`, as `skills`.
    #[serde(default)]
    preload_skills: Vec<String>,
    /// The skills a coordinator shipped for a placed unit (`rupu run
    /// --skill-bundle`). Validated; a malformed manifest is a 400.
    #[serde(default)]
    #[schemars(with = "Option<serde_json::Value>")]
    skill_bundle: Option<SkillBundleManifest>,
    /// Optional placed unit's workflow `messaging:` switch: `"off"` (the
    /// run and everything it launches gets no messaging tools, `rupu run
    /// --no-messaging`) or `{"tools": [...]}` (only these, `rupu run
    /// --messaging-tool`; a name that isn't a messaging tool is a 400 on the
    /// local path). Absent: the agent file decides. Honoured on both paths;
    /// on the remote-proxy path a peer that does not advertise
    /// `agent.no_messaging` / `agent.messaging_tools` refuses the launch.
    #[serde(default)]
    #[schemars(with = "serde_json::Value")]
    messaging: LaunchMessaging,
    /// Optional run id to execute under (`run_<…>`), minted by a
    /// coordinator that needs to know it before the run starts — honoured
    /// because `/api/host/info` advertises `run.supplied_run_id`. A malformed
    /// one is a 400. Absent: the launcher mints one.
    #[serde(default)]
    run_id: Option<String>,
    /// Optional codename for the run (`rupu run --codename`), minted by a
    /// coordinator — honoured because `/api/host/info` advertises
    /// `run.codename`. A malformed one is a 400.
    #[serde(default)]
    codename: Option<String>,
    /// Optional model for the run — `rupu run --model`, over the agent's
    /// `model:`. Local launches only: a remote host gets a 501.
    #[serde(default)]
    model: Option<String>,
    /// Optional provider for the run — `rupu run --provider`, over the
    /// agent's `provider:`. Local launches only, as `model`.
    #[serde(default)]
    provider: Option<String>,
}

/// A body's `model` / `provider`: absent or non-blank.
fn parse_override(field: &str, raw: Option<String>) -> Result<Option<String>, ApiError> {
    match raw {
        Some(v) if v.trim().is_empty() => {
            Err(ApiError::bad_request(format!("{field}: must not be blank")))
        }
        other => Ok(other),
    }
}

/// A body's `run_id` / `codename`: well-formed or a 400. The run id names a
/// run-store directory; the codename lands on the child's command line.
fn parse_supplied_identity(
    run_id: Option<String>,
    codename: Option<String>,
) -> Result<(Option<String>, Option<String>), ApiError> {
    if let Some(id) = &run_id {
        if !crate::host::connector::valid_run_id(id) {
            return Err(ApiError::bad_request(format!(
                "run_id: {id:?} is not a valid run id"
            )));
        }
    }
    if let Some(c) = &codename {
        let parsed = c
            .parse::<rupu_codename::Codename>()
            .map_err(|e| ApiError::bad_request(format!("codename: {e}")))?;
        if parsed.segments.is_empty() {
            return Err(ApiError::bad_request(format!(
                "codename: `{c}` names a crew, not a run"
            )));
        }
    }
    Ok((run_id, codename))
}

/// Trim an engagement selection; a blank id is a 400, never a silent
/// `code`-path fallback.
pub(crate) fn parse_engagement_profiles(raw: Vec<String>) -> Result<Vec<String>, ApiError> {
    raw.into_iter()
        .map(|id| {
            let id = id.trim().to_string();
            if id.is_empty() {
                Err(ApiError::bad_request(
                    "engagement_profiles: a profile id must not be blank",
                ))
            } else {
                Ok(id)
            }
        })
        .collect()
}

/// A body's skill entries: well-formed (`name`, `global:name`,
/// `project:name`, `*`) or a 400 naming the field. They land on the
/// child's command line.
pub(crate) fn parse_skill_entries(field: &str, raw: Vec<String>) -> Result<Vec<String>, ApiError> {
    rupu_skills::parse_grants(&raw).map_err(|e| ApiError::bad_request(format!("{field}: {e}")))?;
    Ok(raw)
}

pub(crate) fn parse_findings_profile(
    raw: Option<&str>,
) -> Result<Option<rupu_coverage::FindingProfile>, ApiError> {
    raw.map(|s| s.parse().map_err(ApiError::bad_request))
        .transpose()
}

/// A body's `messaging`: its tool names are messaging tools this host
/// knows, or a 400. They land on the child's command line, whose own check
/// would otherwise fail the detached run.
pub(crate) fn parse_messaging(raw: LaunchMessaging) -> Result<LaunchMessaging, ApiError> {
    raw.resolve()
        .map_err(|e| ApiError::bad_request(format!("messaging: {e}")))?;
    Ok(raw)
}

fn parse_skill_bundle(
    bundle: Option<SkillBundleManifest>,
) -> Result<Option<SkillBundleManifest>, ApiError> {
    if let Some(m) = &bundle {
        m.validate()
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
    }
    Ok(bundle)
}

/// Testable core: map the body + a concrete launcher to a run id.
async fn run_agent_with(
    name: &str,
    body: AgentRunBody,
    launcher: Arc<dyn AgentLauncher>,
) -> Result<String, ApiError> {
    let findings_profile = parse_findings_profile(body.findings_profile.as_deref())?;
    let engagement_profiles = parse_engagement_profiles(body.engagement_profiles)?;
    let skills = parse_skill_entries("skills", body.skills)?;
    let preload_skills = parse_skill_entries("preload_skills", body.preload_skills)?;
    let skill_bundle = parse_skill_bundle(body.skill_bundle)?;
    let messaging = parse_messaging(body.messaging)?;
    let (run_id, codename) = parse_supplied_identity(body.run_id, body.codename)?;
    let req = AgentLaunchRequest {
        model: parse_override("model", body.model)?,
        provider: parse_override("provider", body.provider)?,
        continue_from: None,
        codename,
        agent: name.to_string(),
        prompt: body.prompt,
        mode: body.mode,
        target: body.target,
        working_dir: body.working_dir,
        run_id,
        findings_profile,
        engagement_profiles,
        skills,
        preload_skills,
        skill_bundle,
        messaging,
    };
    launcher.launch(req).await.map_err(|e| match e {
        AgentLaunchError::Invalid(m) => ApiError::bad_request(m),
        AgentLaunchError::Spawn(m) => ApiError::internal(m),
    })
}

/// Resolve an optional `scope_kind`/`scope_id` selector on a launch body
/// (`AgentRunBody`/`SessionStartBody`) to a working-dir override — the
/// server-side half of the umbrella spec's tracked Phase 3 gap where a
/// scope-ambiguous agent name (defined both globally AND in a project) could
/// launch the WRONG one: `run_agent`/`start_session` resolve `:name` to a
/// definition purely as a SIDE EFFECT of the spawned subprocess's cwd (see
/// `cp_agent_launcher::SubprocessAgentLauncher::launch`, which just does
/// `cmd.current_dir(working_dir)` and lets `rupu run <agent>` discover
/// `.rupu/agents/<name>.md` by walking up from there, via
/// `paths::project_root_for` in `rupu-cli`) — completely independent of
/// whatever scope a picker resolved when it showed the operator this row.
///
/// LOCAL-ONLY (ruled): only called from each handler's local branch. A
/// remote-targeted launch (`host != "local"`) skips this entirely — see
/// `run_agent`/`start_session`'s doc comments.
///
/// - Both fields absent → `Ok(None)`: no behavior change whatsoever. This is
///   the back-compat contract every existing caller relies on.
/// - `scope_kind` present but not `"global"`/`"project"` → 400.
/// - Both present: resolved via [`resolve_agent_scoped_explicit`] — the SAME
///   explicit resolver `GET`/`PUT`/`DELETE` already use — 404 naming the
///   scope on any mismatch (wrong layer, absent file, unknown `scope_id`),
///   never a silent fallback to another layer.
/// - A resolved `Project` match returns that workspace's ROOT path: NOT
///   [`resolve_agent_scoped_explicit`]'s `dir` element (which points at the
///   `.rupu/agents` subdirectory two segments down), but its grandparent —
///   the directory `rupu run`/`rupu session` walks UP FROM to (re)discover
///   `.rupu/agents/<name>.md`. The caller applies this as the launch
///   `working_dir` (the caller enforces it never coexists with a
///   body-supplied `working_dir` — see the mutual-exclusion 400 in
///   `run_agent`/`start_session`), so the spawned subprocess's cwd
///   reproduces exactly the resolution this function (and the picker that
///   sent `scope_kind`/`scope_id`) just computed — closing the "the
///   definition the picker showed is the definition that runs" invariant
///   for the project-scoped case.
/// - A resolved `Global` match applies the SAME trick one level higher:
///   [`resolve_agent_scoped_explicit`]'s `dir` for `Global` is
///   `<global_dir>/agents`, so `dir.parent()` is `AppState::global_dir`
///   itself (`rupu-cli::paths::global_dir()`'s result — `~/.rupu` by
///   default, or `$RUPU_HOME` verbatim when set) and `dir.parent().parent()`
///   is ITS parent. `project_root_for` discovers a project by walking UP
///   from cwd looking for the FIRST directory literally named `.rupu`; when
///   `global_dir` IS named `.rupu` (true by default, and true for any
///   `$RUPU_HOME` an operator happens to point at a directory named
///   `.rupu`), pointing cwd at `global_dir`'s PARENT makes that walk's very
///   FIRST check succeed against the GLOBAL dir itself — before it can ever
///   reach a real project's `.rupu` further up the tree — forcing global
///   resolution exactly the way the `Project` arm forces project resolution
///   one level down. When `global_dir` is NOT named `.rupu` (a `$RUPU_HOME`
///   override pointed at some other directory name), this trick cannot pin
///   global resolution — loud beats wrong, so this returns a 400 explaining
///   that global-scope pinning isn't available under that `$RUPU_HOME`
///   rather than silently proceeding without an override (which could still
///   let a colliding project shadow it).
pub(crate) fn resolve_launch_scope(
    s: &AppState,
    name: &str,
    scope_kind: Option<&str>,
    scope_id: Option<&str>,
) -> Result<Option<PathBuf>, ApiError> {
    let Some(raw_kind) = scope_kind else {
        return Ok(None);
    };
    let kind: ScopeKind = raw_kind.parse().map_err(|_| {
        ApiError::bad_request(format!(
            "unknown scope_kind {raw_kind:?}; expected \"global\" or \"project\""
        ))
    })?;
    let (_path, dir, _scope, resolved_kind) =
        resolve_agent_scoped_explicit(s, name, kind, scope_id).ok_or_else(|| {
            ApiError::not_found(format!("agent {name} not found in the requested scope"))
        })?;
    match resolved_kind {
        // dir == <workspace root>/.rupu/agents; strip both segments to reach
        // the workspace root the picker's Project row targets.
        ScopeKind::Project => Ok(dir.parent().and_then(|p| p.parent()).map(PathBuf::from)),
        // dir == <global_dir>/agents; dir.parent() == global_dir itself.
        ScopeKind::Global => {
            let global_dir = dir
                .parent()
                .ok_or_else(|| ApiError::internal("resolved global agents dir has no parent"))?;
            if global_dir.file_name() != Some(std::ffi::OsStr::new(".rupu")) {
                return Err(ApiError::bad_request(
                    "global-scope launch pinning isn't available: RUPU_HOME is set to a \
                     directory not named \".rupu\", so the cwd-based trick that forces \
                     global-only resolution can't be applied here",
                ));
            }
            let global_parent = global_dir
                .parent()
                .ok_or_else(|| ApiError::internal("global dir has no parent"))?;
            Ok(Some(global_parent.to_path_buf()))
        }
    }
}

/// Start a fresh run of agent `:name` via the configured [`AgentLauncher`]
/// (local) or by proxying to a remote host. Returns the new run id plus the
/// owning `host_id`. 501 when no launcher is installed and the target is local.
///
/// Scope (`scope_kind`/`scope_id`) is a LOCAL-ONLY affordance (ruled): a
/// remote-targeted launch (`host` set to a non-`"local"` id) skips scope
/// validation and the working_dir override ENTIRELY and behaves exactly as
/// it did before this field pair existed — [`resolve_launch_scope`] only
/// ever inspects THIS process's own local workspace registry/filesystem, so
/// running it against a remote-targeted request could 404 a perfectly good
/// remote launch whose project simply isn't registered locally. Remote scope
/// semantics (validating/resolving against the REMOTE host's own registry)
/// are future host-connector work, not implemented here.
///
/// [`AgentLauncher`]: crate::agent_launcher::AgentLauncher
async fn run_agent(
    State(s): State<AppState>,
    Path(name): Path<String>,
    body: Option<Json<AgentRunBody>>,
) -> ApiResult<Json<serde_json::Value>> {
    validate_stem(&name)?;
    let mut b = body.map(|b| b.0).unwrap_or_default();
    let host = b.host.as_deref().unwrap_or("local").to_string();

    if host != "local" {
        // Remote: scope fields, if present, are silently ignored — see this
        // function's doc comment. The request proceeds exactly as it would
        // with no scope fields at all. A model or provider is refused: no
        // host transport carries one.
        if b.model.is_some() || b.provider.is_some() {
            return Err(ApiError::not_available(format!(
                "model and provider overrides are local-only: host `{host}` has no transport for them"
            )));
        }
        let findings_profile = parse_findings_profile(b.findings_profile.as_deref())?;
        let engagement_profiles = parse_engagement_profiles(b.engagement_profiles)?;
        let skills = parse_skill_entries("skills", b.skills)?;
        let preload_skills = parse_skill_entries("preload_skills", b.preload_skills)?;
        let skill_bundle = parse_skill_bundle(b.skill_bundle)?;
        let (run_id, codename) = parse_supplied_identity(b.run_id, b.codename)?;
        let conn = crate::api::runs::resolve_host(&s, &host)?;
        let req = AgentLaunchRequest {
            model: None,
            provider: None,
            continue_from: None,
            codename,
            agent: name.clone(),
            prompt: b.prompt,
            mode: b.mode,
            target: b.target,
            working_dir: b.working_dir,
            run_id,
            findings_profile,
            engagement_profiles,
            skills,
            preload_skills,
            skill_bundle,
            messaging: b.messaging,
        };
        let run_id = conn.launch_agent(req).await.map_err(|e| match e {
            HostConnectorError::NotFound(m) => ApiError::not_found(m),
            HostConnectorError::Invalid(m) => ApiError::bad_request(m),
            // e.g. the host can't honour `findings_profile`,
            // `engagement_profiles`, `skills` or `messaging` — refused,
            // not failed.
            HostConnectorError::Unsupported(m) => ApiError::not_available(m),
            other => ApiError::internal(other.to_string()),
        })?;
        return Ok(Json(
            serde_json::json!({ "run_id": run_id, "host_id": host }),
        ));
    }

    // Local path from here. `scope_kind` and a body-supplied `working_dir`
    // are mutually exclusive: accepting both would create a silent
    // precedence question (which one actually wins?) — the scope selector,
    // when present, IS what determines the working directory, so reject
    // rather than guess. No existing caller sends both (every prior test
    // sends one or the other), so this is safe.
    if b.scope_kind.is_some() && b.working_dir.is_some() {
        return Err(ApiError::bad_request(
            "scope_kind and working_dir are mutually exclusive — the scope selector determines the working directory",
        ));
    }
    let scope_working_dir =
        resolve_launch_scope(&s, &name, b.scope_kind.as_deref(), b.scope_id.as_deref())?;
    // Unchanged local behavior (including the 501 when no launcher is
    // installed) except for the scope-driven working_dir override computed
    // above, which only ever fills in a working_dir the body left unset —
    // guaranteed `None` here whenever `scope_kind` was `Some` by the
    // mutual-exclusion check just above.
    if b.working_dir.is_none() {
        b.working_dir = scope_working_dir.map(|p| p.display().to_string());
    }
    let launcher = s
        .agent_launcher
        .clone()
        .ok_or_else(|| ApiError::not_available("launching agents requires `rupu cp serve`"))?;
    let run_id = run_agent_with(&name, b, launcher).await?;
    Ok(Json(
        serde_json::json!({ "run_id": run_id, "host_id": "local" }),
    ))
}

/// Request body for `POST /api/agents/:name/session`. All fields optional; a
/// bodyless POST starts the agent session with no prompt in its default mode.
#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct SessionStartBody {
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    working_dir: Option<String>,
    /// Optional host id. Absent or `"local"` → local path (including the
    /// existing 501 when no starter is installed). A remote id proxies via
    /// [`HostConnector::start_session`] and returns `{ "session_id", "host_id" }`.
    #[serde(default)]
    host: Option<String>,
    /// Optional scope selector — same shape and semantics as
    /// [`AgentRunBody::scope_kind`]/`scope_id`; see [`resolve_launch_scope`].
    #[serde(default)]
    scope_kind: Option<String>,
    #[serde(default)]
    scope_id: Option<String>,
    /// Optional skills the session is given beside its agent's —
    /// `rupu session start --skill`, one flag per entry. A malformed entry
    /// is a 400; one the host doesn't have fails the start. On the
    /// remote-proxy path a peer that does not advertise `session.skills`
    /// refuses the start.
    #[serde(default)]
    skills: Vec<String>,
    /// Optional preloaded skills — `rupu session start --preload-skill`.
    #[serde(default)]
    preload_skills: Vec<String>,
}

impl SessionStartBody {
    /// The request for agent `name`, its skill entries checked.
    fn into_request(self, name: &str) -> Result<SessionStartRequest, ApiError> {
        Ok(SessionStartRequest {
            project_notes: None,
            tool_ceiling: None,
            mcp_tools: None,
            mcp_catalog_revision: None,
            effort: None,
            skill_preset: None,
            tools: None,
            agent: name.to_string(),
            provider: None,
            model: None,
            workspace_id: None,
            idle: false,
            prompt: self.prompt,
            mode: self.mode,
            target: self.target,
            working_dir: self.working_dir,
            skills: parse_skill_entries("skills", self.skills)?,
            preload_skills: parse_skill_entries("preload_skills", self.preload_skills)?,
        })
    }
}

/// Testable core: map the body + a concrete starter to a session id.
async fn start_session_with(
    name: &str,
    body: SessionStartBody,
    starter: Arc<dyn SessionStarter>,
) -> Result<String, ApiError> {
    let req = body.into_request(name)?;
    starter.start(req).await.map_err(|e| match e {
        SessionStartError::Invalid(m) => ApiError::bad_request(m),
        SessionStartError::Conflict(m) => ApiError::conflict(m),
        SessionStartError::Spawn(m) => ApiError::internal(m),
    })
}

/// Start a fresh session of agent `:name` via the configured [`SessionStarter`]
/// (local) or by proxying to a remote host. Returns the new session id plus the
/// owning `host_id`. 501 when no starter is installed and the target is local.
///
/// Scope is LOCAL-ONLY — see `run_agent`'s identical doc comment. A
/// remote-targeted session start skips scope validation/override entirely.
///
/// [`SessionStarter`]: crate::session_starter::SessionStarter
async fn start_session(
    State(s): State<AppState>,
    Path(name): Path<String>,
    body: Option<Json<SessionStartBody>>,
) -> ApiResult<Json<serde_json::Value>> {
    validate_stem(&name)?;
    let mut b = body.map(|b| b.0).unwrap_or_default();
    let host = b.host.as_deref().unwrap_or("local").to_string();

    if host != "local" {
        // Remote: scope fields, if present, are silently ignored — see
        // `run_agent`'s doc comment.
        let req = b.into_request(&name)?;
        let conn = crate::api::runs::resolve_host(&s, &host)?;
        let session_id = conn.start_session(req).await.map_err(|e| {
            crate::api::runs::host_session_request_error(e, |other| match other {
                HostConnectorError::NotFound(m) => ApiError::not_found(m),
                // e.g. the host can't take the session's `skills` — refused,
                // not failed.
                HostConnectorError::Unsupported(m) => ApiError::not_available(m),
                other => ApiError::internal(other.to_string()),
            })
        })?;
        return Ok(Json(
            serde_json::json!({ "session_id": session_id, "host_id": host }),
        ));
    }

    // Local path from here. See `run_agent`'s identical comment: `scope_kind`
    // and a body-supplied `working_dir` are mutually exclusive.
    if b.scope_kind.is_some() && b.working_dir.is_some() {
        return Err(ApiError::bad_request(
            "scope_kind and working_dir are mutually exclusive — the scope selector determines the working directory",
        ));
    }
    let scope_working_dir =
        resolve_launch_scope(&s, &name, b.scope_kind.as_deref(), b.scope_id.as_deref())?;
    // Unchanged local behavior (including the 501 when no starter is
    // installed) except for the scope-driven working_dir override computed
    // above.
    if b.working_dir.is_none() {
        b.working_dir = scope_working_dir.map(|p| p.display().to_string());
    }
    let starter = s
        .session_starter
        .clone()
        .ok_or_else(|| ApiError::not_available("starting sessions requires `rupu cp serve`"))?;
    let session_id = start_session_with(&name, b, starter).await?;
    Ok(Json(
        serde_json::json!({ "session_id": session_id, "host_id": "local" }),
    ))
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct GenerateAgentBody {
    description: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Debug, Serialize)]
struct GeneratedDefDto {
    raw: String,
    provider: String,
    model: String,
    attempts: u8,
}

async fn generate_agent(
    State(s): State<AppState>,
    Json(body): Json<GenerateAgentBody>,
) -> ApiResult<Json<GeneratedDefDto>> {
    use crate::definition_generator::{DefKind, GenDefError, GenerateDefRequest};
    let gen = s
        .generator
        .clone()
        .ok_or_else(|| ApiError::not_available("AI generation requires `rupu cp serve`"))?;
    let out = gen
        .generate(GenerateDefRequest {
            kind: DefKind::Agent,
            description: body.description,
            provider: body.provider,
            model: body.model,
        })
        .await
        .map_err(|e| match e {
            GenDefError::NoCredentials => ApiError::bad_request(e.to_string()),
            GenDefError::Failed(m) => ApiError::internal(m),
        })?;
    Ok(Json(GeneratedDefDto {
        raw: out.raw,
        provider: out.provider,
        model: out.model,
        attempts: out.attempts,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_launcher::{AgentLaunchError, AgentLaunchRequest, AgentLauncher};
    use crate::session_starter::{SessionStartError, SessionStartRequest, SessionStarter};
    use std::sync::{Arc, Mutex};

    struct MockAgent {
        last: Mutex<Option<AgentLaunchRequest>>,
    }

    #[async_trait::async_trait]
    impl AgentLauncher for MockAgent {
        async fn launch(&self, req: AgentLaunchRequest) -> Result<String, AgentLaunchError> {
            *self.last.lock().unwrap() = Some(req);
            Ok("run_A".into())
        }
    }

    fn test_state(tmp: &tempfile::TempDir) -> AppState {
        AppState::new(
            tmp.path().to_path_buf(),
            rupu_config::PricingConfig::default(),
        )
        .with_workspace_dir(tmp.path().to_path_buf())
    }

    #[tokio::test]
    async fn run_agent_forwards_request() {
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let body = AgentRunBody {
            model: None,
            provider: None,
            prompt: Some("do it".into()),
            mode: Some("bypass".into()),
            target: None,
            working_dir: Some("/tmp/p".into()),
            host: None,
            scope_kind: None,
            scope_id: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
            run_id: None,
            codename: None,
        };
        let run_id = run_agent_with("triage", body, mock.clone())
            .await
            .expect("ok");
        assert_eq!(run_id, "run_A");
        let got = mock.last.lock().unwrap().clone().unwrap();
        assert_eq!(got.agent, "triage");
        assert_eq!(got.prompt.as_deref(), Some("do it"));
        assert_eq!(got.working_dir.as_deref(), Some("/tmp/p"));
    }

    #[tokio::test]
    async fn run_agent_forwards_the_findings_profile() {
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let body = AgentRunBody {
            model: None,
            provider: None,
            findings_profile: Some("summary".into()),
            ..AgentRunBody::default()
        };
        run_agent_with("sec", body, mock.clone()).await.expect("ok");
        let got = mock.last.lock().unwrap().clone().unwrap();
        assert_eq!(
            got.findings_profile,
            Some(rupu_coverage::FindingProfile::Summary)
        );
    }

    #[tokio::test]
    async fn run_agent_rejects_an_unknown_findings_profile_before_launching() {
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let body = AgentRunBody {
            model: None,
            provider: None,
            findings_profile: Some("verbose".into()),
            ..AgentRunBody::default()
        };
        let err = run_agent_with("sec", body, mock.clone())
            .await
            .expect_err("unknown profile must be refused");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(err.1.contains("`full` or `summary`"), "{}", err.1);
        assert!(mock.last.lock().unwrap().is_none(), "nothing launched");
    }

    #[tokio::test]
    async fn run_agent_forwards_the_engagement_profiles() {
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let body: AgentRunBody = serde_json::from_value(
            serde_json::json!({ "engagement_profiles": [" network ", "web"] }),
        )
        .unwrap();
        run_agent_with("recon", body, mock.clone())
            .await
            .expect("ok");
        let got = mock.last.lock().unwrap().clone().unwrap();
        assert_eq!(got.engagement_profiles, ["network", "web"]);
    }

    #[tokio::test]
    async fn run_agent_rejects_a_blank_engagement_profile_before_launching() {
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let body = AgentRunBody {
            model: None,
            provider: None,
            engagement_profiles: vec!["network".into(), "  ".into()],
            ..AgentRunBody::default()
        };
        let err = run_agent_with("recon", body, mock.clone())
            .await
            .expect_err("a blank id must be refused");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(mock.last.lock().unwrap().is_none(), "nothing launched");
    }

    #[tokio::test]
    async fn run_agent_forwards_a_valid_skill_bundle() {
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let hash = "a".repeat(64);
        let body: AgentRunBody = serde_json::from_value(serde_json::json!({
            "skill_bundle": {
                "version": 1,
                "skills": [{ "layer": "global", "name": "pdf", "content_hash": hash }]
            }
        }))
        .unwrap();
        run_agent_with("recon", body, mock.clone())
            .await
            .expect("ok");
        let got = mock.last.lock().unwrap().take().unwrap();
        let m = got.skill_bundle.clone().expect("forwarded");
        assert_eq!(m.skills[0].name, "pdf");
        let run = got.agent_run("run_X").unwrap();
        let rendered: SkillBundleManifest =
            serde_json::from_str(&run.skill_bundle.expect("rendered")).unwrap();
        assert_eq!(rendered, m);
    }

    #[tokio::test]
    async fn run_agent_forwards_messaging() {
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        for (json, want) in [
            (
                serde_json::json!({ "messaging": "off" }),
                LaunchMessaging::Off,
            ),
            (
                serde_json::json!({ "messaging": { "tools": ["msg.send"] } }),
                LaunchMessaging::Tools(vec!["msg.send".into()]),
            ),
            (serde_json::json!({}), LaunchMessaging::Default),
        ] {
            let body: AgentRunBody = serde_json::from_value(json).unwrap();
            run_agent_with("recon", body, mock.clone())
                .await
                .expect("ok");
            let got = mock.last.lock().unwrap().take().unwrap();
            assert_eq!(got.messaging, want);
            assert_eq!(got.agent_run("run_X").unwrap().messaging, want);
        }
    }

    #[tokio::test]
    async fn run_agent_rejects_a_tool_that_is_not_a_messaging_tool() {
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let body: AgentRunBody =
            serde_json::from_value(serde_json::json!({ "messaging": { "tools": ["read_file"] } }))
                .unwrap();
        let err = run_agent_with("recon", body, mock.clone())
            .await
            .unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(mock.last.lock().unwrap().is_none(), "nothing launched");
    }

    #[tokio::test]
    async fn run_agent_rejects_a_bad_skill_bundle_before_launching() {
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let body: AgentRunBody = serde_json::from_value(serde_json::json!({
            "skill_bundle": {
                "version": 1,
                "skills": [{ "layer": "global", "name": "pdf", "content_hash": "xyz" }]
            }
        }))
        .unwrap();
        let err = run_agent_with("recon", body, mock.clone())
            .await
            .expect_err("a bad hash must be refused");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(mock.last.lock().unwrap().is_none(), "nothing launched");
    }

    #[tokio::test]
    async fn run_agent_forwards_the_skills() {
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let body: AgentRunBody = serde_json::from_value(serde_json::json!({
            "skills": ["pdf", "project:notes"],
            "preload_skills": ["house-style"]
        }))
        .unwrap();
        run_agent_with("recon", body, mock.clone())
            .await
            .expect("ok");
        let got = mock.last.lock().unwrap().clone().unwrap();
        assert_eq!(got.skills, ["pdf", "project:notes"]);
        assert_eq!(got.preload_skills, ["house-style"]);
    }

    /// A launch on a remote host (`host` set) hands the host's connector the
    /// skills, not only a local launcher.
    #[tokio::test]
    async fn run_agent_forwards_the_skills_to_a_remote_host() {
        let tmp = tempfile::tempdir().unwrap();
        let stub = Arc::new(crate::host::connector::testing::StubConnector {
            launched: Some(Mutex::new(Vec::new())),
            ..Default::default()
        });
        let s = crate::host::connector::testing::state_with_host(&tmp, "host_ssh", stub.clone());
        let body: AgentRunBody = serde_json::from_value(serde_json::json!({
            "host": "host_ssh",
            "skills": ["pdf", "project:notes"],
            "preload_skills": ["house-style"]
        }))
        .unwrap();
        let Json(reply) = run_agent(State(s), Path("recon".into()), Some(Json(body)))
            .await
            .expect("ok");
        assert_eq!(
            reply,
            serde_json::json!({ "run_id": "run_STUB", "host_id": "host_ssh" })
        );
        let launched = stub.launched.as_ref().unwrap().lock().unwrap();
        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0].agent, "recon");
        assert_eq!(launched[0].skills, ["pdf", "project:notes"]);
        assert_eq!(launched[0].preload_skills, ["house-style"]);
    }

    #[tokio::test]
    async fn run_agent_rejects_a_malformed_skill_before_launching() {
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let body = AgentRunBody {
            model: None,
            provider: None,
            preload_skills: vec!["--mode".into()],
            ..AgentRunBody::default()
        };
        let err = run_agent_with("recon", body, mock.clone())
            .await
            .expect_err("a malformed skill must be refused");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(err.1.starts_with("preload_skills: "), "{}", err.1);
        assert!(mock.last.lock().unwrap().is_none(), "nothing launched");
    }

    #[tokio::test]
    async fn run_agent_forwards_a_supplied_run_id_and_codename() {
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let body: AgentRunBody = serde_json::from_value(serde_json::json!({
            "run_id": "run_01COORD",
            "codename": "cobalt-harbor/heron#412",
        }))
        .unwrap();
        run_agent_with("recon", body, mock.clone())
            .await
            .expect("ok");
        let got = mock.last.lock().unwrap().clone().unwrap();
        assert_eq!(got.run_id.as_deref(), Some("run_01COORD"));
        assert_eq!(got.codename.as_deref(), Some("cobalt-harbor/heron#412"));
    }

    #[tokio::test]
    async fn run_agent_rejects_a_malformed_run_id_or_codename_before_launching() {
        for body in [
            serde_json::json!({ "run_id": "../../etc" }),
            serde_json::json!({ "codename": "not a codename" }),
            serde_json::json!({ "codename": "cobalt-harbor" }),
        ] {
            let mock = Arc::new(MockAgent {
                last: Mutex::new(None),
            });
            let b: AgentRunBody = serde_json::from_value(body.clone()).unwrap();
            let err = run_agent_with("recon", b, mock.clone())
                .await
                .expect_err("must be refused");
            assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST, "{body}");
            assert!(
                mock.last.lock().unwrap().is_none(),
                "nothing launched: {body}"
            );
        }
    }

    #[tokio::test]
    async fn missing_launcher_is_not_available() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp); // agent_launcher: None

        let err = run_agent(State(s), Path("triage".into()), None)
            .await
            .expect_err("no launcher should error");
        assert_eq!(err.0, axum::http::StatusCode::NOT_IMPLEMENTED);
    }

    const VALID_MD: &str = "---\nname: code-reviewer\nmodel: opus\n---\nReview code carefully.\n";
    const VALID_TRIAGE_MD: &str = "---\nname: triage\nmodel: opus\n---\nTriage the issue.\n";

    // ── Scope-aware launch (Phase 5A Task 2) ────────────────────────────────
    //
    // `run_agent`/`start_session` used to resolve `:name` purely as a side
    // effect of the spawned subprocess's cwd — completely independent of any
    // scope a picker resolved. For a name defined BOTH globally AND in a
    // project, that meant the WRONG definition could launch. An explicit
    // `scope_kind`/`scope_id` on the launch body now pins the launch to the
    // SAME definition `resolve_agent_scoped_explicit` (the GET/PUT/DELETE
    // resolver) picked, via a working_dir override — see
    // [`resolve_launch_scope`]'s doc comment for the full contract.

    /// A global `triage` AND a project `triage` both exist (the exact
    /// scope-ambiguous collision the umbrella spec's Phase 3 gap names).
    /// Passing the project's explicit scope resolves to that ONE
    /// definition: proven here by the launcher receiving the PROJECT ROOT
    /// as `working_dir` (not the global dir, not `.rupu/agents` itself —
    /// `rupu run` discovers `.rupu/agents/<name>.md` by walking UP from
    /// cwd, so the root is what forces project resolution).
    #[tokio::test]
    async fn run_agent_scope_kind_project_resolves_project_definition_over_global_collision() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let s = test_state(&tmp).with_agent_launcher(Some(mock.clone()));

        std::fs::create_dir_all(agents_dir(&s)).unwrap();
        std::fs::write(agents_dir(&s).join("triage.md"), VALID_TRIAGE_MD).unwrap();

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        std::fs::write(proj_agents.join("triage.md"), VALID_TRIAGE_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let body = AgentRunBody {
            model: None,
            provider: None,
            prompt: None,
            mode: None,
            target: None,
            working_dir: None, // NOT set — the scope override must fill this in.
            host: None,
            scope_kind: Some("project".into()),
            scope_id: Some("ws_a".into()),
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
            run_id: None,
            codename: None,
        };
        let _ = run_agent(State(s), Path("triage".into()), Some(Json(body)))
            .await
            .expect("project-scoped launch should resolve");

        let got = mock.last.lock().unwrap().clone().expect("request captured");
        assert_eq!(
            got.working_dir.as_deref(),
            Some(proj.path().display().to_string().as_str())
        );
    }

    /// No `scope_kind`/`scope_id` on the body → byte-for-byte unchanged
    /// behavior: no working_dir is synthesized, even though a project
    /// definition of the same name exists and could have been resolved.
    #[tokio::test]
    async fn run_agent_absent_scope_leaves_working_dir_untouched_back_compat() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let s = test_state(&tmp).with_agent_launcher(Some(mock.clone()));

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        std::fs::write(proj_agents.join("triage.md"), VALID_TRIAGE_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let body = AgentRunBody {
            model: None,
            provider: None,
            prompt: Some("go".into()),
            mode: None,
            target: None,
            working_dir: None,
            host: None,
            scope_kind: None,
            scope_id: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
            run_id: None,
            codename: None,
        };
        let _ = run_agent(State(s), Path("triage".into()), Some(Json(body)))
            .await
            .expect("no-scope launch should proceed exactly as before");

        let got = mock.last.lock().unwrap().clone().unwrap();
        assert_eq!(
            got.working_dir, None,
            "absent scope must not synthesize a working_dir"
        );
    }

    /// `scope_kind` and a body-supplied `working_dir` are mutually
    /// exclusive: accepting both would create a silent precedence question
    /// (which one actually wins?), so the handler rejects rather than
    /// guesses. Nothing launches.
    #[tokio::test]
    async fn run_agent_scope_kind_with_explicit_working_dir_is_bad_request() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let s = test_state(&tmp).with_agent_launcher(Some(mock.clone()));

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        std::fs::write(proj_agents.join("triage.md"), VALID_TRIAGE_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let body = AgentRunBody {
            model: None,
            provider: None,
            prompt: None,
            mode: None,
            target: None,
            working_dir: Some("/explicit/caller/dir".into()),
            host: None,
            scope_kind: Some("project".into()),
            scope_id: Some("ws_a".into()),
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
            run_id: None,
            codename: None,
        };
        let err = run_agent(State(s), Path("triage".into()), Some(Json(body)))
            .await
            .expect_err("scope_kind + working_dir together must 400");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(
            mock.last.lock().unwrap().is_none(),
            "must not launch when scope_kind and working_dir conflict"
        );
    }

    /// A REMOTE-targeted launch ignores scope fields entirely — scope is a
    /// LOCAL-ONLY affordance (ruled). A project unknown to THIS process's
    /// local workspace registry must not 404 a remote launch; the request
    /// proxies through exactly as it would with no scope fields at all.
    #[tokio::test]
    async fn run_agent_remote_host_ignores_scope_fields_and_proxies_unmodified() {
        let remote = httpmock::MockServer::start_async().await;
        let m = remote.mock(|when, then| {
            when.method("POST").path("/api/agents/triage/run");
            then.status(200)
                .json_body(serde_json::json!({ "run_id": "remote_1", "host_id": "local" }));
        });

        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        let host = s
            .hosts
            .add_host("test-remote", &remote.base_url(), None)
            .expect("add_host should succeed");

        // No local workspace named "ws_unknown_locally" is registered at
        // all — a local scope resolution would 404. The remote path must
        // never even attempt it.
        let body = AgentRunBody {
            model: None,
            provider: None,
            prompt: None,
            mode: None,
            target: None,
            working_dir: None,
            host: Some(host.id.clone()),
            scope_kind: Some("project".into()),
            scope_id: Some("ws_unknown_locally".into()),
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
            run_id: None,
            codename: None,
        };
        let resp = run_agent(State(s), Path("triage".into()), Some(Json(body)))
            .await
            .expect("remote launch must succeed exactly like a scope-less remote launch");
        assert_eq!(resp.0["run_id"], "remote_1");
        assert_eq!(resp.0["host_id"], host.id);
        m.assert();
    }

    /// The default global dir (named `.rupu`) can be pinned exactly like a
    /// project: `scope_kind: global` launches the GLOBAL definition even
    /// when the spawned subprocess's cwd (absent an override) would
    /// otherwise sit inside a SHADOWING project of the same name — proven
    /// by asserting the launcher receives `global_dir`'s PARENT as
    /// `working_dir` (the cwd `project_root_for` would resolve to the
    /// global dir itself from, per `resolve_launch_scope`'s doc comment).
    #[tokio::test]
    async fn run_agent_scope_kind_global_resolves_global_definition_over_project_collision() {
        let tmp = tempfile::TempDir::new().unwrap();
        // global_dir MUST be literally named `.rupu` for the cwd trick to
        // apply — test_state's tmp.path() is an arbitrary tempdir name, so
        // build AppState directly on a `.rupu`-named child instead.
        let global_dir = tmp.path().join(".rupu");
        std::fs::create_dir_all(&global_dir).unwrap();
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let s = AppState::new(global_dir.clone(), rupu_config::PricingConfig::default())
            .with_workspace_dir(global_dir.clone())
            .with_agent_launcher(Some(mock.clone()));

        std::fs::create_dir_all(agents_dir(&s)).unwrap();
        std::fs::write(agents_dir(&s).join("triage.md"), VALID_TRIAGE_MD).unwrap();

        // A same-named PROJECT definition exists too — the exact collision
        // a naive cwd-only resolution could shadow the global one with.
        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        std::fs::write(proj_agents.join("triage.md"), VALID_TRIAGE_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let body = AgentRunBody {
            model: None,
            provider: None,
            prompt: None,
            mode: None,
            target: None,
            working_dir: None,
            host: None,
            scope_kind: Some("global".into()),
            scope_id: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
            run_id: None,
            codename: None,
        };
        let _ = run_agent(State(s), Path("triage".into()), Some(Json(body)))
            .await
            .expect("global-scoped launch should resolve");

        let got = mock.last.lock().unwrap().clone().expect("request captured");
        assert_eq!(
            got.working_dir.as_deref(),
            Some(global_dir.parent().unwrap().display().to_string().as_str()),
            "working_dir must be global_dir's PARENT, not global_dir itself"
        );
    }

    /// `scope_kind: global` under a `$RUPU_HOME`-style global dir NOT named
    /// `.rupu` can't be pinned by the cwd trick — loud beats wrong: 400,
    /// never a silent no-op that could still let a colliding project shadow
    /// the intended global definition.
    #[tokio::test]
    async fn run_agent_scope_kind_global_under_non_dot_rupu_home_is_bad_request() {
        let tmp = tempfile::TempDir::new().unwrap();
        // global_dir named "custom-home", not ".rupu".
        let global_dir = tmp.path().join("custom-home");
        std::fs::create_dir_all(&global_dir).unwrap();
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let s = AppState::new(global_dir.clone(), rupu_config::PricingConfig::default())
            .with_workspace_dir(global_dir.clone())
            .with_agent_launcher(Some(mock.clone()));

        std::fs::create_dir_all(agents_dir(&s)).unwrap();
        std::fs::write(agents_dir(&s).join("triage.md"), VALID_TRIAGE_MD).unwrap();

        let body = AgentRunBody {
            model: None,
            provider: None,
            prompt: None,
            mode: None,
            target: None,
            working_dir: None,
            host: None,
            scope_kind: Some("global".into()),
            scope_id: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
            run_id: None,
            codename: None,
        };
        let err = run_agent(State(s), Path("triage".into()), Some(Json(body)))
            .await
            .expect_err("global pinning under a non-\".rupu\" RUPU_HOME must 400");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(
            mock.last.lock().unwrap().is_none(),
            "must not launch when global-scope pinning isn't available"
        );
    }

    /// An unrecognized `scope_kind` string is a 400 the handler controls
    /// (not a generic JSON-extraction rejection), and nothing launches.
    #[tokio::test]
    async fn run_agent_scope_kind_unrecognized_value_is_bad_request() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let s = test_state(&tmp).with_agent_launcher(Some(mock.clone()));

        let body = AgentRunBody {
            model: None,
            provider: None,
            prompt: None,
            mode: None,
            target: None,
            working_dir: None,
            host: None,
            scope_kind: Some("bogus".into()),
            scope_id: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
            run_id: None,
            codename: None,
        };
        let err = run_agent(State(s), Path("triage".into()), Some(Json(body)))
            .await
            .expect_err("unrecognized scope_kind must 400");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(
            mock.last.lock().unwrap().is_none(),
            "must not launch on an invalid scope selector"
        );
    }

    /// `scope_kind: project` with a `scope_id` naming no registered
    /// workspace resolves to nothing → 404, never a silent fallback to
    /// another layer, and nothing launches.
    #[tokio::test]
    async fn run_agent_scope_project_unresolvable_combo_is_not_found() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mock = Arc::new(MockAgent {
            last: Mutex::new(None),
        });
        let s = test_state(&tmp).with_agent_launcher(Some(mock.clone()));

        let body = AgentRunBody {
            model: None,
            provider: None,
            prompt: None,
            mode: None,
            target: None,
            working_dir: None,
            host: None,
            scope_kind: Some("project".into()),
            scope_id: Some("ws_missing".into()),
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
            run_id: None,
            codename: None,
        };
        let err = run_agent(State(s), Path("triage".into()), Some(Json(body)))
            .await
            .expect_err("unresolvable scope must 404");
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
        assert!(mock.last.lock().unwrap().is_none());
    }

    /// The same scope-aware resolution applies to `start_session` — proven
    /// with its own launcher wiring rather than assuming `run_agent`'s
    /// coverage of the shared `resolve_launch_scope` helper is enough.
    #[tokio::test]
    async fn start_session_scope_kind_project_resolves_project_definition_over_global_collision() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mock = Arc::new(MockStarter {
            last: Mutex::new(None),
        });
        let s = test_state(&tmp).with_session_starter(Some(mock.clone()));

        std::fs::create_dir_all(agents_dir(&s)).unwrap();
        std::fs::write(agents_dir(&s).join("triage.md"), VALID_TRIAGE_MD).unwrap();

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        std::fs::write(proj_agents.join("triage.md"), VALID_TRIAGE_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let body = SessionStartBody {
            prompt: None,
            mode: None,
            target: None,
            working_dir: None,
            host: None,
            scope_kind: Some("project".into()),
            scope_id: Some("ws_a".into()),
            skills: Vec::new(),
            preload_skills: Vec::new(),
        };
        let _ = start_session(State(s), Path("triage".into()), Some(Json(body)))
            .await
            .expect("project-scoped session start should resolve");

        let got = mock.last.lock().unwrap().clone().expect("request captured");
        assert_eq!(
            got.working_dir.as_deref(),
            Some(proj.path().display().to_string().as_str())
        );
    }

    /// `scope_kind: global` resolves the global definition for
    /// `start_session` too — same mechanism as `run_agent`'s identical test.
    #[tokio::test]
    async fn start_session_scope_kind_global_resolves_global_definition_over_project_collision() {
        let tmp = tempfile::TempDir::new().unwrap();
        let global_dir = tmp.path().join(".rupu");
        std::fs::create_dir_all(&global_dir).unwrap();
        let mock = Arc::new(MockStarter {
            last: Mutex::new(None),
        });
        let s = AppState::new(global_dir.clone(), rupu_config::PricingConfig::default())
            .with_workspace_dir(global_dir.clone())
            .with_session_starter(Some(mock.clone()));

        std::fs::create_dir_all(agents_dir(&s)).unwrap();
        std::fs::write(agents_dir(&s).join("triage.md"), VALID_TRIAGE_MD).unwrap();

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        std::fs::write(proj_agents.join("triage.md"), VALID_TRIAGE_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let body = SessionStartBody {
            prompt: None,
            mode: None,
            target: None,
            working_dir: None,
            host: None,
            scope_kind: Some("global".into()),
            scope_id: None,
            skills: Vec::new(),
            preload_skills: Vec::new(),
        };
        let _ = start_session(State(s), Path("triage".into()), Some(Json(body)))
            .await
            .expect("global-scoped session start should resolve");

        let got = mock.last.lock().unwrap().clone().expect("request captured");
        assert_eq!(
            got.working_dir.as_deref(),
            Some(global_dir.parent().unwrap().display().to_string().as_str())
        );
    }

    /// `scope_kind` + a body-supplied `working_dir` is a 400 for
    /// `start_session` too.
    #[tokio::test]
    async fn start_session_scope_kind_with_explicit_working_dir_is_bad_request() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mock = Arc::new(MockStarter {
            last: Mutex::new(None),
        });
        let s = test_state(&tmp).with_session_starter(Some(mock.clone()));

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        std::fs::write(proj_agents.join("triage.md"), VALID_TRIAGE_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let body = SessionStartBody {
            prompt: None,
            mode: None,
            target: None,
            working_dir: Some("/explicit/caller/dir".into()),
            host: None,
            scope_kind: Some("project".into()),
            scope_id: Some("ws_a".into()),
            skills: Vec::new(),
            preload_skills: Vec::new(),
        };
        let err = start_session(State(s), Path("triage".into()), Some(Json(body)))
            .await
            .expect_err("scope_kind + working_dir together must 400");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(mock.last.lock().unwrap().is_none());
    }

    /// A remote-targeted session start ignores scope fields entirely.
    #[tokio::test]
    async fn start_session_remote_host_ignores_scope_fields_and_proxies_unmodified() {
        let remote = httpmock::MockServer::start_async().await;
        let m = remote.mock(|when, then| {
            when.method("POST").path("/api/agents/triage/session");
            then.status(200)
                .json_body(serde_json::json!({ "session_id": "remote_ses_1", "host_id": "local" }));
        });

        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        let host = s
            .hosts
            .add_host("test-remote", &remote.base_url(), None)
            .expect("add_host should succeed");

        let body = SessionStartBody {
            prompt: None,
            mode: None,
            target: None,
            working_dir: None,
            host: Some(host.id.clone()),
            scope_kind: Some("project".into()),
            scope_id: Some("ws_unknown_locally".into()),
            skills: Vec::new(),
            preload_skills: Vec::new(),
        };
        let resp = start_session(State(s), Path("triage".into()), Some(Json(body)))
            .await
            .expect("remote session start must succeed exactly like a scope-less remote request");
        assert_eq!(resp.0["session_id"], "remote_ses_1");
        assert_eq!(resp.0["host_id"], host.id);
        m.assert();
    }

    #[test]
    fn save_writes_exact_bytes_at_named_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = save_agent_file(tmp.path(), "code-reviewer", VALID_MD).expect("save ok");
        assert_eq!(path, tmp.path().join("agents").join("code-reviewer.md"));
        let back = std::fs::read_to_string(&path).unwrap();
        assert_eq!(back, VALID_MD);
        // No leftover temp file.
        assert!(!path.with_extension("md.tmp").exists());
    }

    #[test]
    fn save_unparseable_is_bad_request_and_writes_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let err = save_agent_file(tmp.path(), "code-reviewer", "no frontmatter here")
            .expect_err("should reject");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(!tmp.path().join("agents").join("code-reviewer.md").exists());
    }

    #[test]
    fn save_name_mismatch_is_bad_request() {
        let tmp = tempfile::TempDir::new().unwrap();
        let err = save_agent_file(tmp.path(), "other-name", VALID_MD).expect_err("mismatch");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(!tmp.path().join("agents").join("other-name.md").exists());
    }

    #[test]
    fn create_conflicts_then_writes_using_frontmatter_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Absent → writes at the frontmatter-derived name.
        let path = create_agent_file(tmp.path(), VALID_MD).expect("create ok");
        assert_eq!(path, tmp.path().join("agents").join("code-reviewer.md"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), VALID_MD);
        // Present → conflict.
        let err = create_agent_file(tmp.path(), VALID_MD).expect_err("conflict");
        assert_eq!(err.0, axum::http::StatusCode::CONFLICT);
    }

    /// A slug that already resolves in a PROJECT must not be silently
    /// shadowed by a brand-new global file of the same name — `POST` must
    /// 409, project-aware, not just "absent from global."
    #[tokio::test]
    async fn post_conflicts_on_project_only_name_without_creating_a_global_shadow() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp); // no global agents

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        std::fs::write(proj_agents.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        // `AgentDetailDto` (the `Ok` payload) doesn't implement `Debug`, so
        // `expect_err` isn't usable here — match explicitly instead.
        let err = match create_agent(
            State(s.clone()),
            Json(AgentWriteBody {
                raw: VALID_MD.into(),
            }),
        )
        .await
        {
            Err(e) => e,
            Ok(_) => panic!("must conflict against the project-only definition"),
        };
        assert_eq!(err.0, axum::http::StatusCode::CONFLICT);
        assert!(
            !agents_dir(&s).join("code-reviewer.md").exists(),
            "no hidden global shadow must be created"
        );
    }

    // ── PUT scope-awareness (write-path parity with DELETE) ───────────────
    //
    // `write_agent` used to unconditionally write to the GLOBAL layer, then
    // return `load_detail`, which (like `DELETE`) resolves project-first. For
    // a project-only agent this meant: PUT silently created a HIDDEN new
    // global file holding the edit, while `load_detail` echoed back the
    // UNCHANGED project file — reading as "Save did nothing" while quietly
    // leaving a shadow copy the list would never show. These tests are the
    // seeded-collision regression suite for the fix: an explicit
    // `?scope_kind=&scope_id=` selector (the SAME shape `DELETE` takes) pins
    // the write to exactly one layer, 404ing rather than falling back, and —
    // even with NO selector — a name that already resolves somewhere is
    // edited IN PLACE there rather than shadowed.

    /// (a) Saving a PROJECT-scoped def with an explicit project selector
    /// writes the PROJECT file and creates NO global file.
    #[tokio::test]
    async fn put_explicit_project_selector_writes_project_creates_no_global() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp); // no global agents

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        std::fs::write(proj_agents.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let edited = format!("{VALID_MD}\nEdited.\n");
        let resp = write_agent(
            State(s.clone()),
            Path("code-reviewer".into()),
            Query(ScopeQuery {
                scope_kind: Some(ScopeKind::Project),
                scope_id: Some("ws_a".to_string()),
            }),
            Json(AgentWriteBody {
                raw: edited.clone(),
            }),
        )
        .await
        .expect("explicit project-scoped put should succeed");
        assert_eq!(resp.0.summary.scope_kind, ScopeKind::Project);
        assert_eq!(
            std::fs::read_to_string(proj_agents.join("code-reviewer.md")).unwrap(),
            edited,
            "the PROJECT file must hold the edit"
        );
        assert!(
            !agents_dir(&s).join("code-reviewer.md").exists(),
            "no hidden GLOBAL file must be created"
        );
    }

    /// (b) Same slug present in BOTH layers, explicit project selector → the
    /// project file changes, the global file is byte-unchanged.
    #[tokio::test]
    async fn put_explicit_project_selector_with_slug_in_both_layers_leaves_global_untouched() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        const GLOBAL_MD: &str = "---\nname: shared-name\nmodel: opus\n---\nGlobal copy.\n";
        save_agent_file(&s.global_dir, "shared-name", GLOBAL_MD).expect("seed global");

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        const PROJECT_MD: &str = "---\nname: shared-name\nmodel: opus\n---\nProject copy.\n";
        std::fs::write(proj_agents.join("shared-name.md"), PROJECT_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let edited = "---\nname: shared-name\nmodel: opus\n---\nProject copy, edited.\n";
        let resp = write_agent(
            State(s.clone()),
            Path("shared-name".into()),
            Query(ScopeQuery {
                scope_kind: Some(ScopeKind::Project),
                scope_id: Some("ws_a".to_string()),
            }),
            Json(AgentWriteBody {
                raw: edited.to_string(),
            }),
        )
        .await
        .expect("explicit project-scoped put should succeed");
        assert_eq!(resp.0.summary.scope_kind, ScopeKind::Project);
        assert_eq!(
            std::fs::read_to_string(proj_agents.join("shared-name.md")).unwrap(),
            edited,
            "the PROJECT file must hold the edit"
        );
        assert_eq!(
            std::fs::read_to_string(agents_dir(&s).join("shared-name.md")).unwrap(),
            GLOBAL_MD,
            "the GLOBAL file must be byte-unchanged"
        );
    }

    /// (c) An explicit selector pointing at a layer that doesn't hold the
    /// def → 404, and NOTHING is written anywhere.
    #[tokio::test]
    async fn put_explicit_scope_mismatch_404s_and_writes_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        const GLOBAL_MD: &str = "---\nname: shared-name\nmodel: opus\n---\nGlobal copy.\n";
        save_agent_file(&s.global_dir, "shared-name", GLOBAL_MD).expect("seed global");

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        const PROJECT_MD: &str = "---\nname: shared-name\nmodel: opus\n---\nProject copy.\n";
        std::fs::write(proj_agents.join("shared-name.md"), PROJECT_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        // `AgentDetailDto` (the `Ok` payload) doesn't implement `Debug`, so
        // `expect_err` isn't usable here — match explicitly instead.
        let err = match write_agent(
            State(s.clone()),
            Path("shared-name".into()),
            Query(ScopeQuery {
                scope_kind: Some(ScopeKind::Project),
                scope_id: Some("no-such-workspace".to_string()),
            }),
            Json(AgentWriteBody {
                raw: "---\nname: shared-name\nmodel: opus\n---\nShould not land.\n".to_string(),
            }),
        )
        .await
        {
            Err(e) => e,
            Ok(_) => panic!("mismatched explicit scope must 404, never fall back"),
        };
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(
            std::fs::read_to_string(agents_dir(&s).join("shared-name.md")).unwrap(),
            GLOBAL_MD,
            "global file untouched"
        );
        assert_eq!(
            std::fs::read_to_string(proj_agents.join("shared-name.md")).unwrap(),
            PROJECT_MD,
            "project file untouched"
        );
    }

    /// (d) No selector + slug resolves only in a project → writes the
    /// PROJECT file, still no global shadow created.
    #[tokio::test]
    async fn put_no_selector_project_only_slug_writes_project_no_global_shadow() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp); // no global agents

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        std::fs::write(proj_agents.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let edited = format!("{VALID_MD}\nEdited.\n");
        let resp = write_agent(
            State(s.clone()),
            Path("code-reviewer".into()),
            Query(ScopeQuery::default()),
            Json(AgentWriteBody {
                raw: edited.clone(),
            }),
        )
        .await
        .expect("implicit project-first put should succeed");
        assert_eq!(resp.0.summary.scope_kind, ScopeKind::Project);
        assert_eq!(
            std::fs::read_to_string(proj_agents.join("code-reviewer.md")).unwrap(),
            edited,
            "the PROJECT file must hold the edit"
        );
        assert!(
            !agents_dir(&s).join("code-reviewer.md").exists(),
            "no hidden GLOBAL shadow must be created"
        );
    }

    /// (e) No selector + slug resolves nowhere → creates in global
    /// (unchanged creation behavior).
    #[tokio::test]
    async fn put_no_selector_unresolved_slug_creates_in_global() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);

        let resp = write_agent(
            State(s.clone()),
            Path("code-reviewer".into()),
            Query(ScopeQuery::default()),
            Json(AgentWriteBody {
                raw: VALID_MD.to_string(),
            }),
        )
        .await
        .expect("put ok");
        assert_eq!(resp.0.summary.scope_kind, ScopeKind::Global);
        assert_eq!(
            std::fs::read_to_string(agents_dir(&s).join("code-reviewer.md")).unwrap(),
            VALID_MD
        );
    }

    #[test]
    fn delete_present_then_absent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        save_agent_file(&s.global_dir, "code-reviewer", VALID_MD).expect("seed");

        let body = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(delete_agent(
                State(s.clone()),
                Path("code-reviewer".into()),
                Query(ScopeQuery::default()),
            ))
            .expect("delete ok");
        assert_eq!(body.0["deleted"], serde_json::json!(true));
        assert_eq!(body.0["scope"], serde_json::json!("global"));
        assert_eq!(body.0["scope_kind"], serde_json::json!("global"));
        assert!(!agents_dir(&s).join("code-reviewer.md").exists());

        // Second delete → not found.
        let err = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(delete_agent(
                State(s.clone()),
                Path("code-reviewer".into()),
                Query(ScopeQuery::default()),
            ))
            .expect_err("absent");
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
    }

    /// Regression for the operator complaint this PR fixes: a project-scoped
    /// agent's Delete row-action must remove the actual PROJECT file, not a
    /// same-named global one (or, if there is no name collision, an
    /// unrelated global definition must be left byte-for-byte untouched).
    #[tokio::test]
    async fn delete_removes_project_file_leaves_unrelated_global_untouched() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        // An unrelated global agent — must survive the project-scoped delete.
        const KEEPER_MD: &str = "---\nname: keeper\nmodel: opus\n---\nStays put.\n";
        save_agent_file(&s.global_dir, "keeper", KEEPER_MD).expect("seed global");

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        const REVIEWER_MD: &str = "---\nname: reviewer\nmodel: opus\n---\nProject reviewer.\n";
        std::fs::write(proj_agents.join("reviewer.md"), REVIEWER_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let resp = delete_agent(
            State(s.clone()),
            Path("reviewer".into()),
            Query(ScopeQuery::default()),
        )
        .await
        .expect("project-scoped delete should succeed");
        assert_eq!(resp.0["deleted"], serde_json::json!(true));
        assert_eq!(resp.0["scope_kind"], serde_json::json!("project"));
        assert!(
            !proj_agents.join("reviewer.md").exists(),
            "the PROJECT file must be removed"
        );
        assert!(
            agents_dir(&s).join("keeper.md").exists(),
            "an unrelated GLOBAL agent must be left untouched"
        );
    }

    /// Vice-versa of the above: deleting a global agent must leave a
    /// differently-named project agent untouched.
    #[tokio::test]
    async fn delete_removes_global_file_leaves_unrelated_project_untouched() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        const REVIEWER_MD: &str = "---\nname: reviewer\nmodel: opus\n---\nGlobal reviewer.\n";
        save_agent_file(&s.global_dir, "reviewer", REVIEWER_MD).expect("seed global");

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        const OTHER_MD: &str = "---\nname: other\nmodel: opus\n---\nProject-only agent.\n";
        std::fs::write(proj_agents.join("other.md"), OTHER_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let resp = delete_agent(
            State(s.clone()),
            Path("reviewer".into()),
            Query(ScopeQuery::default()),
        )
        .await
        .expect("global delete should succeed");
        assert_eq!(resp.0["scope_kind"], serde_json::json!("global"));
        assert!(!agents_dir(&s).join("reviewer.md").exists());
        assert!(
            proj_agents.join("other.md").exists(),
            "an unrelated PROJECT agent must be left untouched"
        );
    }

    /// A traversal-y `:name` must be rejected by `validate_name` before any
    /// disk access — mirrors `api::autoflows`'s identical guard.
    #[tokio::test]
    async fn delete_rejects_traversal_name_before_any_disk_access() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        // A file a successful traversal *would* reach: sibling of the global
        // agents dir, i.e. `<global_dir>/evil.md` via `../evil` from inside
        // `<global_dir>/agents/`.
        let outside_target = tmp.path().join("evil.md");
        std::fs::write(&outside_target, VALID_MD).unwrap();

        let err = delete_agent(
            State(s),
            Path("../evil".into()),
            Query(ScopeQuery::default()),
        )
        .await
        .expect_err("traversal name must be rejected");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(
            outside_target.exists(),
            "the out-of-tree file must be byte-for-byte untouched"
        );
    }

    // ── Critical 1: project-first precedence for a slug shared by BOTH
    //    layers ─────────────────────────────────────────────────────────
    //
    // The list always shadows a same-named GLOBAL row WITH the project row,
    // so Delete on the row the operator sees must remove the PROJECT file,
    // never the hidden global one.

    #[tokio::test]
    async fn delete_with_slug_in_both_layers_removes_project_leaves_global_intact() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        const GLOBAL_MD: &str = "---\nname: shared-name\nmodel: opus\n---\nGlobal copy.\n";
        save_agent_file(&s.global_dir, "shared-name", GLOBAL_MD).expect("seed global");

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        const PROJECT_MD: &str = "---\nname: shared-name\nmodel: opus\n---\nProject copy.\n";
        std::fs::write(proj_agents.join("shared-name.md"), PROJECT_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        // The list shadows the global row with the project row.
        let Json(rows) = list_agents(State(s.clone())).await.expect("ok");
        assert_eq!(rows.len(), 1, "the project row shadows the global one");
        assert_eq!(rows[0].scope_kind, ScopeKind::Project);

        // No explicit scope query — the implicit (project-first) resolver
        // must match what the list showed.
        let resp = delete_agent(
            State(s.clone()),
            Path("shared-name".into()),
            Query(ScopeQuery::default()),
        )
        .await
        .expect("delete should succeed");
        assert_eq!(resp.0["scope_kind"], serde_json::json!("project"));
        assert!(
            !proj_agents.join("shared-name.md").exists(),
            "the PROJECT file (the one the list/operator saw) must be removed"
        );
        assert!(
            agents_dir(&s).join("shared-name.md").exists(),
            "the shadowed GLOBAL file must survive untouched"
        );
    }

    // ── Critical 2: `scope_id` disambiguates a slug shared by TWO repos ──

    #[tokio::test]
    async fn delete_with_explicit_scope_id_targets_one_repo_of_two_with_the_same_slug() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp); // no global agents

        let proj_x = tmp.path().join("proj-x");
        let agents_x = proj_x.join(".rupu").join("agents");
        std::fs::create_dir_all(&agents_x).unwrap();
        std::fs::write(agents_x.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace_with_remote(&tmp, "ws_x", &proj_x, Some("git@github.com:acme/x.git"));

        let proj_y = tmp.path().join("proj-y");
        let agents_y = proj_y.join(".rupu").join("agents");
        std::fs::create_dir_all(&agents_y).unwrap();
        std::fs::write(agents_y.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace_with_remote(&tmp, "ws_y", &proj_y, Some("git@github.com:acme/y.git"));

        // Both rows appear — confirm the ambiguity is real before resolving
        // it with an explicit scope_id.
        let Json(rows) = list_agents(State(s.clone())).await.expect("ok");
        assert_eq!(rows.len(), 2);

        let resp = delete_agent(
            State(s.clone()),
            Path("code-reviewer".into()),
            Query(ScopeQuery {
                scope_kind: Some(ScopeKind::Project),
                scope_id: Some("ws_y".to_string()),
            }),
        )
        .await
        .expect("explicit-scope delete should succeed");
        assert_eq!(resp.0["scope"], serde_json::json!("proj-y"));
        assert!(
            !agents_y.join("code-reviewer.md").exists(),
            "repo Y's file must be removed"
        );
        assert!(
            agents_x.join("code-reviewer.md").exists(),
            "repo X's same-named file must survive untouched"
        );
    }

    #[tokio::test]
    async fn delete_explicit_scope_mismatch_404s_and_leaves_every_file_untouched() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        const GLOBAL_MD: &str = "---\nname: shared-name\nmodel: opus\n---\nGlobal copy.\n";
        save_agent_file(&s.global_dir, "shared-name", GLOBAL_MD).expect("seed global");

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        const PROJECT_MD: &str = "---\nname: shared-name\nmodel: opus\n---\nProject copy.\n";
        std::fs::write(proj_agents.join("shared-name.md"), PROJECT_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let err = delete_agent(
            State(s.clone()),
            Path("shared-name".into()),
            Query(ScopeQuery {
                scope_kind: Some(ScopeKind::Project),
                scope_id: Some("no-such-workspace".to_string()),
            }),
        )
        .await
        .expect_err("mismatched explicit scope must 404, never fall back");
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
        assert!(
            agents_dir(&s).join("shared-name.md").exists(),
            "global file untouched"
        );
        assert!(
            proj_agents.join("shared-name.md").exists(),
            "project file untouched"
        );
    }

    // ── resolve_agent_scoped_explicit: any registered workspace id, not
    // just a distinct_repo_workspaces representative ─────────────────────
    //
    // Mirrors the workflows-side suite in `workflows.rs` exactly — see its
    // doc comments for the full rationale (`/api/projects/:ws_id/*` reports
    // the caller's REQUESTED `ws_id`, which for a multi-worktree repo is
    // often not the representative `distinct_repo_workspaces` would pick).

    /// (a) An explicit `scope_id` naming a NON-representative worktree of a
    /// multi-worktree repo resolves to THAT worktree's own file.
    #[tokio::test]
    async fn explicit_project_scope_resolves_non_representative_worktree_id() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);

        // proj-a sorts first -> distinct_repo_workspaces picks it as the
        // representative when there's no tracked-repo preferred_path.
        let proj_a = tmp.path().join("proj-a");
        std::fs::create_dir_all(proj_a.join(".rupu").join("agents")).unwrap();
        register_workspace_with_remote(&tmp, "ws_a", &proj_a, Some("git@github.com:acme/x.git"));

        let proj_b = tmp.path().join("proj-b");
        let agents_b = proj_b.join(".rupu").join("agents");
        std::fs::create_dir_all(&agents_b).unwrap();
        std::fs::write(agents_b.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace_with_remote(&tmp, "ws_b", &proj_b, Some("git@github.com:acme/x.git"));

        // Confirm proj-a really is the representative.
        let workspaces = store(&s).list().unwrap();
        let reps = distinct_repo_workspaces(workspaces, &repo_store(&s));
        assert_eq!(reps.len(), 1);
        assert_eq!(reps[0].workspace.id, "ws_a");

        let resolved =
            resolve_agent_scoped_explicit(&s, "code-reviewer", ScopeKind::Project, Some("ws_b"))
                .expect("must resolve against the non-representative worktree");
        assert_eq!(resolved.0, agents_b.join("code-reviewer.md"));
        assert_eq!(resolved.2, "proj-b");
        assert_eq!(resolved.3, ScopeKind::Project);
    }

    /// (b) A representative's own id still resolves exactly as before.
    #[tokio::test]
    async fn explicit_project_scope_representative_id_still_resolves() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);

        let proj_a = tmp.path().join("proj-a");
        let agents_a = proj_a.join(".rupu").join("agents");
        std::fs::create_dir_all(&agents_a).unwrap();
        std::fs::write(agents_a.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace_with_remote(&tmp, "ws_a", &proj_a, Some("git@github.com:acme/x.git"));

        let proj_b = tmp.path().join("proj-b");
        std::fs::create_dir_all(proj_b.join(".rupu").join("agents")).unwrap();
        register_workspace_with_remote(&tmp, "ws_b", &proj_b, Some("git@github.com:acme/x.git"));

        let resolved =
            resolve_agent_scoped_explicit(&s, "code-reviewer", ScopeKind::Project, Some("ws_a"))
                .expect("representative id must still resolve");
        assert_eq!(resolved.0, agents_a.join("code-reviewer.md"));
        assert_eq!(resolved.2, "proj-a");
    }

    /// (c) An id matching no registered workspace at all still returns
    /// `None` (⇒ the existing 404 path).
    #[tokio::test]
    async fn explicit_project_scope_unknown_id_returns_none() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        std::fs::create_dir_all(agents_dir(&s)).unwrap();

        assert!(resolve_agent_scoped_explicit(
            &s,
            "code-reviewer",
            ScopeKind::Project,
            Some("no-such-workspace"),
        )
        .is_none());
    }

    /// (d) A KNOWN id whose own workspace does not contain the definition
    /// returns `None` — no fallback to another workspace that does.
    #[tokio::test]
    async fn explicit_project_scope_known_id_without_def_returns_none_no_fallback() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);

        let proj_a = tmp.path().join("proj-a");
        let agents_a = proj_a.join(".rupu").join("agents");
        std::fs::create_dir_all(&agents_a).unwrap();
        std::fs::write(agents_a.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace_with_remote(&tmp, "ws_a", &proj_a, Some("git@github.com:acme/x.git"));

        // ws_b is a registered worktree of the SAME repo but has no
        // `code-reviewer.md` of its own.
        let proj_b = tmp.path().join("proj-b");
        std::fs::create_dir_all(proj_b.join(".rupu").join("agents")).unwrap();
        register_workspace_with_remote(&tmp, "ws_b", &proj_b, Some("git@github.com:acme/x.git"));

        assert!(
            resolve_agent_scoped_explicit(&s, "code-reviewer", ScopeKind::Project, Some("ws_b"))
                .is_none(),
            "must not fall back to ws_a's copy of the same-named def"
        );
        assert!(
            agents_a.join("code-reviewer.md").exists(),
            "ws_a's file must be untouched (never even inspected as a fallback target)"
        );
    }

    /// (e) The `scope` string an explicit representative-id lookup returns
    /// matches exactly what the aggregate list endpoint shows for that same
    /// project row (both ultimately derive from `repo_scope::scope_name`).
    #[tokio::test]
    async fn explicit_project_scope_display_string_matches_list_endpoint() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp); // no global agents

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        std::fs::write(proj_agents.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let Json(rows) = list_agents(State(s.clone())).await.expect("ok");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].scope_id.as_deref(), Some("ws_a"));

        let resolved =
            resolve_agent_scoped_explicit(&s, "code-reviewer", ScopeKind::Project, Some("ws_a"))
                .expect("must resolve");
        assert_eq!(resolved.2, rows[0].scope);
    }

    struct MockStarter {
        last: Mutex<Option<SessionStartRequest>>,
    }

    #[async_trait::async_trait]
    impl SessionStarter for MockStarter {
        async fn start(&self, req: SessionStartRequest) -> Result<String, SessionStartError> {
            *self.last.lock().unwrap() = Some(req);
            Ok("ses_TEST".into())
        }
    }

    #[tokio::test]
    async fn start_session_forwards_request() {
        let mock = Arc::new(MockStarter {
            last: Mutex::new(None),
        });
        let body = SessionStartBody {
            prompt: Some("hi".into()),
            mode: Some("ask".into()),
            target: None,
            working_dir: Some("/tmp/p".into()),
            host: None,
            scope_kind: None,
            scope_id: None,
            skills: Vec::new(),
            preload_skills: Vec::new(),
        };
        let id = start_session_with("triage", body, mock.clone())
            .await
            .expect("ok");
        assert_eq!(id, "ses_TEST");
        let got = mock.last.lock().unwrap().clone().unwrap();
        assert_eq!(got.agent, "triage");
        assert_eq!(got.prompt.as_deref(), Some("hi"));
        assert_eq!(got.working_dir.as_deref(), Some("/tmp/p"));
    }

    #[tokio::test]
    async fn start_session_forwards_the_skills() {
        let mock = Arc::new(MockStarter {
            last: Mutex::new(None),
        });
        let body: SessionStartBody = serde_json::from_value(serde_json::json!({
            "prompt": "hi",
            "skills": ["pdf", "project:notes"],
            "preload_skills": ["house-style"]
        }))
        .unwrap();
        start_session_with("triage", body, mock.clone())
            .await
            .expect("ok");
        let got = mock.last.lock().unwrap().clone().unwrap();
        assert_eq!(got.skills, ["pdf", "project:notes"]);
        assert_eq!(got.preload_skills, ["house-style"]);
    }

    #[tokio::test]
    async fn start_session_rejects_a_malformed_skill_before_starting() {
        let mock = Arc::new(MockStarter {
            last: Mutex::new(None),
        });
        let body: SessionStartBody = serde_json::from_value(serde_json::json!({
            "skills": ["--mode"]
        }))
        .unwrap();
        let err = start_session_with("triage", body, mock.clone())
            .await
            .expect_err("a malformed skill must be refused");
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(err.1.starts_with("skills: "), "{}", err.1);
        assert!(mock.last.lock().unwrap().is_none(), "nothing started");
    }

    #[tokio::test]
    async fn start_session_without_starter_is_not_available() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp); // session_starter: None
        let err = start_session(State(s), Path("triage".into()), None)
            .await
            .expect_err("no starter");
        assert_eq!(err.0, axum::http::StatusCode::NOT_IMPLEMENTED);
    }

    use crate::definition_generator::{
        DefKind, DefinitionGenerator, GenDefError, GenerateDefRequest, GeneratedDef, ProviderModels,
    };

    struct StubGen;
    #[async_trait::async_trait]
    impl DefinitionGenerator for StubGen {
        async fn generate(&self, req: GenerateDefRequest) -> Result<GeneratedDef, GenDefError> {
            assert_eq!(req.kind, DefKind::Agent);
            Ok(GeneratedDef {
                raw: VALID_MD.to_string(),
                provider: "anthropic".into(),
                model: "claude-sonnet-4-6".into(),
                attempts: 1,
            })
        }
        async fn available_models(&self) -> Vec<ProviderModels> {
            vec![ProviderModels {
                provider: "anthropic".into(),
                models: vec!["claude-sonnet-4-6".into()],
                is_default: true,
            }]
        }
    }

    #[tokio::test]
    async fn generate_agent_returns_content_without_writing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state = test_state(&tmp).with_generator(Some(std::sync::Arc::new(StubGen)));
        let body = GenerateAgentBody {
            description: "x".into(),
            provider: None,
            model: None,
        };
        let Json(out) = generate_agent(State(state), Json(body)).await.expect("ok");
        assert!(out.raw.contains("name:"));
        // Nothing persisted by generate.
        assert!(
            !tmp.path().join("agents").exists()
                || std::fs::read_dir(tmp.path().join("agents"))
                    .unwrap()
                    .next()
                    .is_none()
        );
    }

    #[tokio::test]
    async fn generate_agent_without_adapter_is_not_available() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state = test_state(&tmp); // generator = None
        let body = GenerateAgentBody {
            description: "x".into(),
            provider: None,
            model: None,
        };
        let err = generate_agent(State(state), Json(body)).await.unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::NOT_IMPLEMENTED);
    }

    /// Register a workspace record `<global_dir>/workspaces/<id>.toml` whose
    /// `path` points at `project_root`.
    fn register_workspace(tmp: &tempfile::TempDir, id: &str, project_root: &std::path::Path) {
        register_workspace_with_remote(tmp, id, project_root, None);
    }

    /// Same as [`register_workspace`], optionally tagging the record with a
    /// `repo_remote` (simulating autoflow run-worktrees of the same repo).
    fn register_workspace_with_remote(
        tmp: &tempfile::TempDir,
        id: &str,
        project_root: &std::path::Path,
        repo_remote: Option<&str>,
    ) {
        std::fs::create_dir_all(tmp.path().join("workspaces")).unwrap();
        let remote_line = repo_remote
            .map(|u| format!("repo_remote = \"{u}\"\n"))
            .unwrap_or_default();
        std::fs::write(
            tmp.path().join("workspaces").join(format!("{id}.toml")),
            format!(
                "id = \"{id}\"\npath = \"{}\"\n{remote_line}created_at = \"2026-01-01T00:00:00Z\"\n",
                project_root.display()
            ),
        )
        .unwrap();
    }

    /// `GET /api/agents` exposes the agent's frontmatter `tools:` allowlist —
    /// additive DTO field consumed by the workflow-editor `actions:` picker
    /// (step-actions-enforcement design §3d) to flag a step action the
    /// selected agent doesn't grant.
    #[tokio::test]
    async fn list_agents_exposes_frontmatter_tools() {
        const WITH_TOOLS_MD: &str = "---\nname: issue-reporter\ntools: [issues.list, issues.comment, issues.create]\n---\nTriage issues.\n";
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        save_agent_file(&s.global_dir, "issue-reporter", WITH_TOOLS_MD).expect("seed");

        let Json(rows) = list_agents(State(s)).await.expect("ok");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].tools,
            vec![
                "issues.list".to_string(),
                "issues.comment".to_string(),
                "issues.create".to_string()
            ]
        );
    }

    /// W2 (D8): writing an agent whose `tools:` names an unknown tool is a
    /// 400 with the did-you-mean, and nothing is written.
    #[test]
    fn writing_an_unknown_tool_is_refused() {
        let tmp = tempfile::TempDir::new().unwrap();
        let raw = "---\nname: typo\ntools: [read_file, repot_finding]\n---\nhi\n";
        let err = save_agent_file(tmp.path(), "typo", raw).unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(
            err.1.contains("did you mean \"report_finding\""),
            "{}",
            err.1
        );
        assert!(create_agent_file(tmp.path(), raw).is_err());
        assert!(!tmp.path().join("agents/typo.md").exists());
    }

    /// An agent file that is already on disk with an unknown tool is still
    /// listed and shown — with the reason it can't be launched.
    #[tokio::test]
    async fn an_agent_with_an_unknown_tool_lists_with_its_load_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        let agents = s.global_dir.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("typo.md"),
            "---\nname: typo\ntools: [repot_finding]\n---\nhi\n",
        )
        .unwrap();
        save_agent_file(
            &s.global_dir,
            "fine",
            "---\nname: fine\ntools: [read_file]\n---\nhi\n",
        )
        .unwrap();

        let Json(rows) = list_agents(State(s.clone())).await.expect("ok");
        let by_name = |n: &str| rows.iter().find(|r| r.name == n).unwrap();
        assert!(by_name("fine").load_error.is_none());
        let e = by_name("typo").load_error.as_deref().unwrap();
        assert!(
            e.contains("repot_finding") && e.contains("report_finding"),
            "{e}"
        );

        let detail = load_detail(&s, "typo").expect("a broken agent's detail still loads");
        assert!(detail.summary.load_error.is_some());
    }

    fn install_skill(rupu_dir: &FsPath, name: &str) {
        let d = rupu_dir.join("skills").join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: The {name} skill.\n---\nbody\n"),
        )
        .unwrap();
    }

    /// A malformed skill entry is refused on write, naming its key; nothing
    /// is written.
    #[test]
    fn writing_an_agent_with_a_malformed_skill_is_refused() {
        let tmp = tempfile::TempDir::new().unwrap();
        let raw = "---\nname: a\nskills: [\"team:pdf\"]\n---\nhi\n";
        let err = save_agent_file(tmp.path(), "a", raw).unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(
            err.1,
            "skills: entry \"team:pdf\": unknown layer \"team\" (use global: or project:)"
        );
        let raw = "---\nname: b\npreloadSkills: [\"Bad Name\"]\n---\nhi\n";
        let err = create_agent_file(tmp.path(), raw).unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
        assert!(
            err.1.starts_with("preloadSkills: entry \"Bad Name\": "),
            "{}",
            err.1
        );
        assert!(!tmp.path().join("agents/a.md").exists());
        assert!(!tmp.path().join("agents/b.md").exists());
    }

    /// An agent may be saved before its skill is installed; the unresolved
    /// name then shows as its load error, with the install hint.
    #[tokio::test]
    async fn writing_an_agent_with_an_unknown_skill_is_accepted_and_lists_its_load_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        install_skill(&s.global_dir, "pdf");
        save_agent_file(
            &s.global_dir,
            "a",
            "---\nname: a\nskills: [pdf, nope]\n---\nhi\n",
        )
        .expect("an unknown skill name is not refused on write");

        let Json(rows) = list_agents(State(s.clone())).await.expect("ok");
        let e = rows[0].load_error.as_deref().expect("a load error");
        assert!(e.contains("unknown skill \"nope\""), "{e}");
        assert!(e.contains("rupu skill install"), "{e}");
        assert!(!e.contains("\"pdf\""), "{e}");

        let detail = load_detail(&s, "a").expect("detail");
        assert_eq!(detail.summary.load_error.as_deref(), Some(e));
    }

    /// A granted skill that is installed but doesn't load is a load error,
    /// as `rupu agent validate` reports it and the launch fails on it.
    #[tokio::test]
    async fn an_agent_granted_an_invalid_skill_lists_its_load_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        let d = s.global_dir.join("skills/broken");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            "---\nname: other\ndescription: Misnamed.\n---\nbody\n",
        )
        .unwrap();
        save_agent_file(
            &s.global_dir,
            "a",
            "---\nname: a\nskills: [broken]\n---\nhi\n",
        )
        .unwrap();

        let Json(rows) = list_agents(State(s.clone())).await.expect("ok");
        assert_eq!(
            rows[0].load_error.as_deref(),
            Some(
                "agent `a`: skills: skill \"broken\" (global) is invalid: \
                 name \"other\" does not match its directory \"broken\""
            )
        );
        let check = rupu_agent::check_agent_files(&s.global_dir, None);
        assert_eq!(
            check[0].error.as_ref().map(ToString::to_string).as_deref(),
            rows[0].load_error.as_deref(),
            "the same message `rupu agent validate` prints"
        );
    }

    #[tokio::test]
    async fn an_agent_with_installed_skills_lists_them() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        install_skill(&s.global_dir, "pdf");
        install_skill(&s.global_dir, "house-style");
        save_agent_file(
            &s.global_dir,
            "a",
            "---\nname: a\nskills: [pdf, \"global:*\"]\npreloadSkills: [house-style]\n---\nhi\n",
        )
        .unwrap();
        save_agent_file(&s.global_dir, "plain", "---\nname: plain\n---\nhi\n").unwrap();

        let Json(rows) = list_agents(State(s)).await.expect("ok");
        let json = serde_json::to_value(&rows).unwrap();
        assert_eq!(json[0]["name"], "a");
        assert_eq!(json[0]["skills"], serde_json::json!(["pdf", "global:*"]));
        assert_eq!(
            json[0]["preload_skills"],
            serde_json::json!(["house-style"])
        );
        assert!(json[0].get("load_error").is_none(), "{}", json[0]);
        assert_eq!(json[1]["name"], "plain");
        assert!(json[1].get("skills").is_none(), "{}", json[1]);
        assert!(json[1].get("preload_skills").is_none(), "{}", json[1]);
    }

    /// A project agent's skills resolve against the global and the project
    /// layer; a global agent in the global listing, against global only.
    #[tokio::test]
    async fn list_agents_checks_project_agents_against_the_project_layer() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        let repo = tempfile::TempDir::new().unwrap();
        let rupu_dir = repo.path().join(".rupu");
        install_skill(&rupu_dir, "notes");
        register_workspace(&tmp, "ws1", repo.path());
        save_agent_file_at(
            "local",
            "---\nname: local\nskills: [notes]\n---\nhi\n",
            &rupu_dir.join("agents"),
        )
        .unwrap();
        save_agent_file(
            &s.global_dir,
            "global-one",
            "---\nname: global-one\nskills: [notes]\n---\nhi\n",
        )
        .unwrap();

        let Json(rows) = list_agents(State(s.clone())).await.expect("ok");
        let by_name = |n: &str| rows.iter().find(|r| r.name == n).unwrap();
        assert_eq!(by_name("local").load_error, None);
        let e = by_name("global-one").load_error.as_deref().unwrap();
        assert!(e.contains("unknown skill \"notes\""), "{e}");

        let detail = load_detail(&s, "local").expect("detail");
        assert_eq!(detail.summary.load_error, None);
    }

    /// An agent whose frontmatter omits `tools:` entirely (unrestricted) still
    /// serializes a (empty) `tools` array rather than erroring or omitting the
    /// field — the DTO field is unconditional, not `Option`.
    #[tokio::test]
    async fn list_agents_without_tools_frontmatter_is_empty_array() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        save_agent_file(&s.global_dir, "code-reviewer", VALID_MD).expect("seed");

        let Json(rows) = list_agents(State(s)).await.expect("ok");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tools, Vec::<String>::new());
    }

    #[tokio::test]
    async fn list_no_projects_is_global_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        save_agent_file(&s.global_dir, "code-reviewer", VALID_MD).expect("seed");

        let Json(rows) = list_agents(State(s)).await.expect("ok");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "code-reviewer");
        assert_eq!(rows[0].scope, "global");
        assert_eq!(
            rows[0].scope_kind,
            crate::api::repo_scope::ScopeKind::Global
        );
    }

    #[tokio::test]
    async fn list_includes_project_defs_tagged_with_project_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp); // no global agents

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        std::fs::write(proj_agents.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        let Json(rows) = list_agents(State(s)).await.expect("ok");
        assert_eq!(rows.len(), 1);
        let expected_scope = proj
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(rows[0].name, "code-reviewer");
        assert_eq!(rows[0].scope, expected_scope);
        assert_eq!(
            rows[0].scope_kind,
            crate::api::repo_scope::ScopeKind::Project
        );
    }

    #[tokio::test]
    async fn agent_detail_resolves_project_def() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp); // no global agents

        let proj = tempfile::TempDir::new().unwrap();
        let proj_agents = proj.path().join(".rupu").join("agents");
        std::fs::create_dir_all(&proj_agents).unwrap();
        std::fs::write(proj_agents.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace(&tmp, "ws_a", proj.path());

        // Absent from global, present only in the project — must resolve, not 404.
        let resp = get_agent(State(s), Path("code-reviewer".into()))
            .await
            .expect("project-only agent should resolve via detail");
        assert_eq!(resp.0.summary.name, "code-reviewer");
        let expected_scope = proj
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(resp.0.summary.scope, expected_scope);
        // Project-only detail must be tagged `scope_kind: Project` — the CP
        // detail page's Delete gate keys off this, never the display `scope`.
        assert_eq!(
            resp.0.summary.scope_kind,
            crate::api::repo_scope::ScopeKind::Project
        );
    }

    /// A GLOBAL agent's detail DTO is tagged `scope_kind: Global` — the
    /// counterpart to `agent_detail_resolves_project_def`'s Project case.
    /// The CP detail page's Delete gate keys off this field.
    #[tokio::test]
    async fn agent_detail_global_is_scope_kind_global() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        save_agent_file(&s.global_dir, "code-reviewer", VALID_MD).expect("seed");

        let resp = get_agent(State(s), Path("code-reviewer".into()))
            .await
            .expect("global agent should resolve");
        assert_eq!(resp.0.summary.scope, "global");
        assert_eq!(
            resp.0.summary.scope_kind,
            crate::api::repo_scope::ScopeKind::Global
        );
    }

    #[tokio::test]
    async fn same_repo_worktrees_dedupe_to_one_row() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp); // no global agents

        // Three registered workspaces = run-worktrees of the SAME repo, each
        // carrying its own copy of `.rupu/agents/code-reviewer.md`.
        let remote = "git@github.com:acme/widgets.git";
        for (id, name) in [
            ("ws_a", "worktree-a"),
            ("ws_b", "worktree-b"),
            ("ws_c", "worktree-c"),
        ] {
            let root = tmp.path().join(name);
            let proj_agents = root.join(".rupu").join("agents");
            std::fs::create_dir_all(&proj_agents).unwrap();
            std::fs::write(proj_agents.join("code-reviewer.md"), VALID_MD).unwrap();
            register_workspace_with_remote(&tmp, id, &root, Some(remote));
        }

        let Json(rows) = list_agents(State(s)).await.expect("ok");
        assert_eq!(
            rows.len(),
            1,
            "code-reviewer must appear exactly once despite 3 worktrees of the same repo"
        );
        assert_eq!(rows[0].name, "code-reviewer");
        // No tracked-repo record was seeded, so the tie-break is the
        // deterministic path sort: "worktree-a" sorts first.
        assert_eq!(rows[0].scope, "worktree-a");
    }

    #[tokio::test]
    async fn different_repos_same_def_name_both_appear() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp); // no global agents

        let proj_x = tmp.path().join("proj-x");
        let agents_x = proj_x.join(".rupu").join("agents");
        std::fs::create_dir_all(&agents_x).unwrap();
        std::fs::write(agents_x.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace_with_remote(&tmp, "ws_x", &proj_x, Some("git@github.com:acme/x.git"));

        let proj_y = tmp.path().join("proj-y");
        let agents_y = proj_y.join(".rupu").join("agents");
        std::fs::create_dir_all(&agents_y).unwrap();
        std::fs::write(agents_y.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace_with_remote(&tmp, "ws_y", &proj_y, Some("git@github.com:acme/y.git"));

        let Json(rows) = list_agents(State(s)).await.expect("ok");
        assert_eq!(rows.len(), 2, "different repos are distinct groups");
        let scopes: std::collections::BTreeSet<&str> =
            rows.iter().map(|r| r.scope.as_str()).collect();
        assert_eq!(
            scopes,
            std::collections::BTreeSet::from(["proj-x", "proj-y"])
        );
        assert!(rows.iter().all(|r| r.name == "code-reviewer"));
    }

    #[tokio::test]
    async fn no_repo_remote_scans_every_standalone_workspace() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp); // no global agents

        const OTHER_MD: &str = "---\nname: doc-writer\nmodel: opus\n---\nWrite docs.\n";

        let proj_a = tmp.path().join("standalone-a");
        let agents_a = proj_a.join(".rupu").join("agents");
        std::fs::create_dir_all(&agents_a).unwrap();
        std::fs::write(agents_a.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace(&tmp, "ws_a", &proj_a);

        let proj_b = tmp.path().join("standalone-b");
        let agents_b = proj_b.join(".rupu").join("agents");
        std::fs::create_dir_all(&agents_b).unwrap();
        std::fs::write(agents_b.join("doc-writer.md"), OTHER_MD).unwrap();
        register_workspace(&tmp, "ws_b", &proj_b);

        let Json(rows) = list_agents(State(s)).await.expect("ok");
        assert_eq!(
            rows.len(),
            2,
            "both standalone (no repo_remote) dirs are scanned"
        );
        let names: std::collections::BTreeSet<&str> =
            rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            std::collections::BTreeSet::from(["code-reviewer", "doc-writer"])
        );
    }

    /// Write a single-event transcript (`RunStart` only, no `Usage` events) so
    /// the usage fold emits exactly one zero-token row for `agent`, bumping
    /// that row's `runs` by 1.
    fn write_agent_transcript(path: &std::path::Path, agent: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let ev = rupu_transcript::Event::RunStart {
            run_id: "r1".into(),
            workspace_id: "ws1".into(),
            agent: agent.into(),
            provider: "anthropic".into(),
            model: "claude-opus-4-8".into(),
            started_at: chrono::Utc::now(),
            mode: rupu_transcript::RunMode::Ask,
            schema: None,
            system_prompt: None,
            codename: None,
            customer: None,
            launch_skills: Vec::new(),
            launch_preload_skills: Vec::new(),
            launch_args: Vec::new(),
        };
        let mut line = serde_json::to_vec(&ev).unwrap();
        line.push(b'\n');
        std::fs::write(path, &line).unwrap();
    }

    /// Register a run of `workflow_name` bound to `workspace_id`, with one
    /// completed step whose transcript attributes usage to `agent`.
    fn seed_run_with_agent_usage(
        s: &AppState,
        run_id: &str,
        workspace_id: &str,
        agent: &str,
        transcript_path: &std::path::Path,
    ) {
        let record = rupu_orchestrator::RunRecord {
            customer: None,
            id: run_id.into(),
            workflow_name: "wf".into(),
            status: rupu_orchestrator::RunStatus::Completed,
            inputs: std::collections::BTreeMap::new(),
            event: None,
            workspace_id: workspace_id.into(),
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
        };
        s.run_store.create(record, "name: wf\n").unwrap();
        write_agent_transcript(transcript_path, agent);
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
                    finished_at: chrono::Utc::now(),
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

    #[tokio::test]
    async fn same_named_rows_from_different_repos_do_not_both_show_combined_usage() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp); // no global agents

        let proj_x = tmp.path().join("proj-x");
        let agents_x = proj_x.join(".rupu").join("agents");
        std::fs::create_dir_all(&agents_x).unwrap();
        std::fs::write(agents_x.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace_with_remote(&tmp, "ws_x", &proj_x, Some("git@github.com:acme/x.git"));

        let proj_y = tmp.path().join("proj-y");
        let agents_y = proj_y.join(".rupu").join("agents");
        std::fs::create_dir_all(&agents_y).unwrap();
        std::fs::write(agents_y.join("code-reviewer.md"), VALID_MD).unwrap();
        register_workspace_with_remote(&tmp, "ws_y", &proj_y, Some("git@github.com:acme/y.git"));

        // Two runs, both attributing usage to agent "code-reviewer" — as far
        // as the transcript breakdown is concerned they're indistinguishable
        // by scope (grouped by agent name alone).
        seed_run_with_agent_usage(
            &s,
            "run_1",
            "ws_x",
            "code-reviewer",
            &tmp.path().join("t1.jsonl"),
        );
        seed_run_with_agent_usage(
            &s,
            "run_2",
            "ws_y",
            "code-reviewer",
            &tmp.path().join("t2.jsonl"),
        );

        let Json(rows) = list_agents(State(s)).await.expect("ok");
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.name == "code-reviewer"));

        let run_counts: Vec<u64> = rows.iter().map(|r| r.run_count).collect();
        assert_eq!(
            run_counts.iter().sum::<u64>(),
            2,
            "the 2 runs are counted exactly once between the two rows combined"
        );
        assert_eq!(
            run_counts.iter().filter(|&&c| c == 2).count(),
            1,
            "exactly one row carries the combined run_count"
        );
        assert_eq!(
            run_counts.iter().filter(|&&c| c == 0).count(),
            1,
            "the other same-named row stays zeroed rather than duplicating usage"
        );

        // The canonical-row rule must hold for `last_run` too: exactly one of
        // the two same-named rows carries a timestamp, the other stays `None`
        // rather than both showing the same (duplicated) last-run signal.
        let last_runs: Vec<Option<String>> = rows.iter().map(|r| r.last_run.clone()).collect();
        assert_eq!(
            last_runs.iter().filter(|r| r.is_some()).count(),
            1,
            "exactly one row carries last_run"
        );
        assert_eq!(
            last_runs.iter().filter(|r| r.is_none()).count(),
            1,
            "the other same-named row stays None rather than duplicating last_run"
        );
    }

    #[tokio::test]
    async fn list_agents_last_run_reflects_run_and_none_when_never_run() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        save_agent_file(&s.global_dir, "code-reviewer", VALID_MD).expect("seed");
        const GHOST_MD: &str = "---\nname: ghost\nmodel: opus\n---\nNever runs.\n";
        save_agent_file(&s.global_dir, "ghost", GHOST_MD).expect("seed");

        seed_run_with_agent_usage(
            &s,
            "run_1",
            "ws_x",
            "code-reviewer",
            &tmp.path().join("t1.jsonl"),
        );

        let Json(rows) = list_agents(State(s)).await.expect("ok");

        let reviewer = rows
            .iter()
            .find(|r| r.name == "code-reviewer")
            .expect("code-reviewer present");
        assert!(
            reviewer.last_run.is_some(),
            "an agent that ran must carry a last_run timestamp"
        );

        let ghost = rows
            .iter()
            .find(|r| r.name == "ghost")
            .expect("ghost present");
        assert_eq!(
            ghost.last_run, None,
            "an agent that never ran must have last_run == None"
        );
    }

    /// The Delete row-action must key off the file STEM, not the
    /// frontmatter `name` — `delete_agent` removes `<slug>.md` by file
    /// stem. When a `.md` file's stem differs from its frontmatter `name`
    /// (hand- or CLI-authored files), the DTO must still report the
    /// correct `slug` rather than falling back to `name`. Mirrors
    /// `api::autoflows`'s `slug_is_file_stem_distinct_from_parsed_name`.
    #[tokio::test]
    async fn list_agents_slug_reflects_file_stem_when_it_differs_from_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = test_state(&tmp);
        let dir = agents_dir(&s);
        std::fs::create_dir_all(&dir).unwrap();
        // File stem ("my-file-stem") deliberately differs from the parsed
        // frontmatter `name` ("code-reviewer") in VALID_MD.
        std::fs::write(dir.join("my-file-stem.md"), VALID_MD).unwrap();

        let Json(rows) = list_agents(State(s)).await.expect("ok");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "code-reviewer");
        assert_eq!(rows[0].slug, "my-file-stem");
    }
}
