//! Project-owned entry point for the bundled coding harness. No definition
//! lookup, remote proxy, or caller-supplied execution directory is involved.
use crate::{
    error::{ApiError, ApiResult},
    session_starter::{SessionStartError, SessionStartRequest},
    state::AppState,
};
use axum::{
    extract::{
        rejection::{JsonRejection, QueryRejection},
        Path, Query, State,
    },
    Json,
};
use rupu_agent::builtin::SESSION_AGENT_NAME;
use rupu_runtime::{provider_factory, session_settings::SessionSettings};
use serde::{Deserialize, Serialize};
#[path = "project_session_receipt.rs"]
mod receipt;
use serde_json::{json, Value};

pub const CAP_INITIAL_PROJECT_NOTES: &str = "session.project_notes.start.v1";

pub const CAP_BUILTIN_HARNESS: &str = "session.builtin_harness";
pub const CAP_TOOL_SELECTION: &str = "session.tool_selection.v1";
pub const CAP_IDLE_HARNESS: &str = "session.idle_harness";

#[derive(Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StartBody {
    creation_id: Option<String>,
    project_notes: Option<rupu_runtime::session_notes::ProjectNotesInput>,
    prompt: Option<String>,
    #[serde(default)]
    idle: bool,
    provider: Option<String>,
    model: Option<String>,
    /// Runtime tool grants for the first and later turns. Absent/null inherits
    /// the builtin baseline; [] leaves ambient/origin grants in place.
    tools: Option<Vec<String>>,
    tool_ceiling: Option<Vec<String>>,
    mcp_tools: Option<Vec<super::session_mcp::ToolChoice>>,
    mcp_catalog_revision: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    skill_preset: Option<String>,
    #[serde(default)]
    skills: Vec<String>,
    #[serde(default)]
    preload_skills: Vec<String>,
}

#[derive(Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StartQuery {
    host: Option<String>,
}

pub(crate) fn available(s: &AppState) -> bool {
    s.launcher.is_some()
        && s.session_starter
            .as_ref()
            .is_some_and(|s| s.supports_builtin_harness())
}

pub(crate) fn idle_available(s: &AppState) -> bool {
    available(s)
        && s.session_starter
            .as_ref()
            .is_some_and(|s| s.supports_idle_harness())
}

pub(crate) fn tool_selection_available(s: &AppState) -> bool {
    available(s)
        && s.session_starter
            .as_ref()
            .is_some_and(|s| s.supports_session_tool_selection())
}

/// Resolve and pin the selection before the subprocess starts. Configuration
/// comes from the selected instance and exact project, including its customer.
fn prepare(s: &AppState, id: &str, body: StartBody) -> ApiResult<SessionStartRequest> {
    if let Some(notes) = &body.project_notes {
        notes.validate().map_err(ApiError::bad_request)?;
        if body.idle || notes.project_id != id || body.creation_id.is_none() {
            return Err(ApiError::bad_request(
                "Initial notes require this exact project, a prompt, and creation_id",
            ));
        }
    } else if body.creation_id.is_some() {
        return Err(ApiError::bad_request(
            "creation_id currently requires an explicit project_notes selection",
        ));
    }
    if body.idle {
        if body.prompt.is_some() {
            return Err(ApiError::bad_request(
                "idle session creation cannot include a prompt",
            ));
        }
    } else if body
        .prompt
        .as_deref()
        .is_none_or(|prompt| prompt.trim().is_empty())
    {
        return Err(ApiError::bad_request(
            "prompt must contain a message unless idle is true",
        ));
    }
    if let Some(preset) = body.skill_preset.as_deref() {
        if !rupu_runtime::session_skill_preset::valid_preset(preset) {
            return Err(ApiError::bad_request(
                "skill_preset must be rupu-session-v1, rupu-session-full-v1 or none",
            ));
        }
    }
    for entry in body.skills.iter().chain(&body.preload_skills) {
        if !matches!(
            entry.parse::<rupu_skills::SkillGrant>(),
            Ok(rupu_skills::SkillGrant::Qualified(..))
        ) {
            return Err(ApiError::bad_request("session skills require exact global:name or project:name entries; wildcards are not accepted"));
        }
    }
    let settings = SessionSettings {
        provider: body.provider,
        model: body.model,
        tools: body.tools,
        effort: body.effort,
        ..Default::default()
    };
    // Identifiers and grants can be checked before project lookup. Effort
    // needs the exact configured account kind, resolved below from this owner.
    SessionSettings {
        effort: None,
        ..settings.clone()
    }
    .validate()
    .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let mode = rupu_tools::PermissionMode::parse(body.mode.as_deref().unwrap_or("readonly"))
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    #[cfg(unix)]
    let approvals = super::session_approvals::available(s);
    #[cfg(not(unix))]
    let approvals = false;
    if mode == rupu_tools::PermissionMode::Ask && !approvals {
        return Err(ApiError::bad_request(
            "ask mode is unavailable: detached session workers have no interactive approval channel; choose readonly or explicitly choose bypass",
        ));
    }
    let workspace = super::projects::load_workspace(s, id)?;
    let path = std::path::Path::new(&workspace.path)
        .canonicalize()
        .map_err(|_| {
            ApiError::bad_request("registered project directory is missing; reload the project")
        })?;
    if !path.is_dir() {
        return Err(ApiError::bad_request(
            "registered project path must name a directory",
        ));
    }
    if let Some(notes) = &body.project_notes {
        // Preflight before claiming a durable launch or invoking the adapter.
        // The CLI repeats this exact revision check and owns the frozen bytes.
        let store = rupu_project_notes::ProjectNotesStore::new(&s.global_dir, id, &path)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        let frozen = notes.freeze(&store).map_err(ApiError::bad_request)?;
        rupu_agent::project_notes::PreparedProjectNotes::new(
            "ses_preflight",
            "run_preflight",
            frozen,
        )
        .map_err(ApiError::bad_request)?;
    }
    let config_paths = rupu_workspace::config_paths(&s.global_dir, Some(&path), &path)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let config = rupu_config::layer_files_locked(config_paths.layers())
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    settings
        .validate_with_config(&config)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let provider = provider_factory::resolve_provider_name(
        settings.provider.as_deref(),
        config.default_provider.as_deref(),
    );
    if !provider_factory::is_dispatchable_provider(&provider, &config.providers) {
        return Err(ApiError::bad_request(format!(
            "provider {provider} is not configured on this Rupu instance"
        )));
    }
    let model = provider_factory::resolve_model(
        settings.model.as_deref(),
        config.default_model.as_deref(),
        provider_factory::openai_compatible_params(&provider, &config.providers)
            .as_ref()
            .map(|p| p.default_model.as_str()),
    );
    let mcp_tools: Option<Vec<rupu_runtime::session_mcp::ToolRef>> = body
        .mcp_tools
        .map(|tools| tools.into_iter().map(Into::into).collect());
    rupu_runtime::session_mcp::validate_request(
        mcp_tools.as_deref(),
        body.mcp_catalog_revision.as_deref(),
    )
    .map_err(super::session_mcp::error)?;
    if let Some(ceiling) = &body.tool_ceiling {
        rupu_tools::tool_ceiling::validate_names(
            ceiling,
            &rupu_tools::ToolCatalog::builtin(),
            mcp_tools.iter().flatten().map(|tool| tool.local_name()),
        )
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    }
    Ok(SessionStartRequest {
        project_notes: body.project_notes,
        effort: settings.effort.clone(),
        skill_preset: body.skill_preset,
        agent: SESSION_AGENT_NAME.into(),
        provider: Some(provider),
        model: Some(model),
        tools: settings.tools,
        tool_ceiling: body.tool_ceiling,
        mcp_tools,
        mcp_catalog_revision: body.mcp_catalog_revision,
        workspace_id: Some(id.into()),
        idle: body.idle,
        prompt: body.prompt,
        mode: Some(mode.as_str().into()),
        target: None,
        working_dir: Some(path.to_string_lossy().into_owned()),
        skills: body.skills,
        preload_skills: body.preload_skills,
    })
}

pub(crate) async fn start(
    State(s): State<AppState>,
    Path(id): Path<String>,
    query: Result<Query<StartQuery>, QueryRejection>,
    body: Result<Json<StartBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Query(query) = query.map_err(|e| ApiError::bad_request(e.body_text()))?;
    let Json(body) = body.map_err(|e| ApiError::bad_request(e.body_text()))?;
    super::fleet::require_local(query.host.as_deref(), "project-owned session creation")?;
    super::config::require_writable_to(&s, "starting project-owned sessions")?;
    let starter = s
        .session_starter
        .clone()
        .filter(|s| s.supports_builtin_harness())
        .ok_or_else(|| {
            ApiError::not_available(
                "the bundled session harness requires an updated `rupu cp serve` session starter",
            )
        })?;
    if body.project_notes.is_some() && !starter.supports_initial_project_notes() {
        return Err(ApiError::not_available(
            "this session starter cannot freeze notes for the first turn",
        ));
    }
    if (body.mcp_tools.is_some() || body.mcp_catalog_revision.is_some())
        && !starter.supports_session_mcp()
    {
        return Err(ApiError::not_available(
            "this session starter cannot apply configured MCP selections",
        ));
    }
    if body.tool_ceiling.is_some() && !starter.supports_session_tool_ceiling() {
        return Err(ApiError::not_available(
            "this session starter cannot enforce immutable tool ceilings",
        ));
    }
    if body.tools.is_some() && !starter.supports_session_tool_selection() {
        return Err(ApiError::not_available(
            "this session starter cannot apply first-turn tool selections",
        ));
    }
    if body.effort.is_some() && !starter.supports_reasoning_effort() {
        return Err(ApiError::not_available(
            "this session starter cannot apply reasoning effort",
        ));
    }
    if body.idle && !starter.supports_idle_harness() {
        return Err(ApiError::not_available(
            "this session starter cannot create idle sessions",
        ));
    }
    if body.skill_preset.as_deref() == Some(rupu_runtime::session_skill_preset::FULL_PRESET_ID)
        && !starter.supports_full_skill_preset()
    {
        return Err(ApiError::not_available(
            "this session starter cannot apply the full Rupu skill preset",
        ));
    }
    if (body.skill_preset.is_some() || !body.skills.is_empty() || !body.preload_skills.is_empty())
        && !starter.supports_session_capabilities()
    {
        return Err(ApiError::not_available(
            "this session starter cannot apply session skill selections",
        ));
    }
    let receipt = body
        .creation_id
        .as_deref()
        .map(|key| {
            let value =
                serde_json::to_value(&body).map_err(|e| ApiError::bad_request(e.to_string()))?;
            receipt::Receipt::new(&s.global_dir, &id, key, &value)
        })
        .transpose()?;
    if let Some(receipt) = &receipt {
        if let Some(response) = receipt.existing()? {
            return Ok(Json(response));
        }
    }
    let request = super::runs::blocking(move || prepare(&s, &id, body)).await?;
    if let Some(receipt) = &receipt {
        if let Some(response) = receipt.claim()? {
            return Ok(Json(response));
        }
    }
    let (provider, model) = (request.provider.clone(), request.model.clone());
    let session_id = starter.start(request).await.map_err(|e| {
        if receipt.is_some() {
            // Once invoked, the adapter may have published a session or turn.
            // Preserve the claim even if its error resembles a local refusal.
            return ApiError::conflict(format!("Session creation has an uncertain outcome: {e}. Check delivery before starting another session."));
        }
        match e {
        SessionStartError::Invalid(message) => ApiError::bad_request(message),
        SessionStartError::Conflict(message) => ApiError::conflict(message),
        SessionStartError::Spawn(message) => ApiError::internal(message),
        }
    })?;
    let response = json!({ "session_id": session_id, "host_id": "local", "agent": SESSION_AGENT_NAME, "provider": provider, "model": model });
    if let Some(receipt) = &receipt {
        receipt.complete(&response)?;
    }
    Ok(Json(response))
}

#[cfg(test)]
#[path = "project_session_start_tests.rs"]
mod tests;

/// Read-only recovery; never invokes a starter, worker, or provider.
pub(crate) async fn creation_receipt(
    State(s): State<AppState>,
    Path((id, creation_id)): Path<(String, String)>,
    query: Result<Query<StartQuery>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    let Query(query) = query.map_err(|e| ApiError::bad_request(e.body_text()))?;
    super::fleet::require_local(query.host.as_deref(), "project session creation receipt")?;
    super::runs::blocking(move || {
        super::projects::load_workspace(&s, &id)?;
        receipt::Receipt::lookup(&s.global_dir, &id, &creation_id).map(Json)
    })
    .await
}
