//! Capability-gated exact source selection for the native Automation workspace.
use super::*;
use rupu_autoflow::{
    scoped::{revision, SourcePin},
    VisibleAutoflowWorkflow,
};
use std::path::PathBuf;
mod write;

pub(crate) const FEATURE: &str = "autoflow.scoped_operations.v1";
#[derive(Debug, Default, Deserialize)]
pub(super) struct QueryParams {
    pub host: Option<String>,
    pub repo: Option<String>,
    pub scope_kind: Option<ScopeKind>,
    pub scope_id: Option<String>,
    pub issue_ref: Option<String>,
    pub expected_revision: Option<String>,
    pub mode: Option<String>,
}

pub(super) struct Selected {
    pin: SourcePin,
    cwd: PathBuf,
    item: VisibleAutoflowWorkflow,
    raw: String,
    slug: String,
    scope_id: Option<String>,
    registered_project_root: Option<PathBuf>,
}

fn selected(s: &AppState, slug: &str, q: &QueryParams) -> ApiResult<Selected> {
    admin_ops::local_only(q.host.as_deref(), "selected autoflow operations")?;
    fs_safety::validate_name(slug)?;
    let kind = q
        .scope_kind
        .ok_or_else(|| ApiError::bad_request("exact autoflow source requires scope_kind"))?;
    if (kind == ScopeKind::Global && q.scope_id.is_some())
        || (kind == ScopeKind::Project && q.scope_id.as_deref().is_none_or(str::is_empty))
    {
        return Err(ApiError::bad_request(
            "scope_id must name exactly the selected project",
        ));
    }
    let (path, dir, _, _) = crate::api::workflows::resolve_workflow_scoped_explicit(
        s,
        slug,
        kind,
        q.scope_id.as_deref(),
    )
    .ok_or_else(|| ApiError::not_found("autoflow source not found in selected scope"))?;
    let scope = if kind == ScopeKind::Project {
        "project"
    } else {
        "global"
    };
    let registered_project_root = (kind == ScopeKind::Project)
        .then(|| dir.parent().and_then(|p| p.parent()).map(PathBuf::from))
        .flatten();
    let project = if kind == ScopeKind::Project {
        let root = dir
            .parent()
            .and_then(|p| p.parent())
            .ok_or_else(|| ApiError::bad_request("invalid project layer"))?
            .canonicalize()
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        if rupu_workspace::project_layer_dir(&s.global_dir, Some(&root)).is_none() {
            return Err(ApiError::bad_request(
                "selected project has no separate project layer",
            ));
        }
        if !dir
            .canonicalize()
            .map_err(|e| ApiError::bad_request(e.to_string()))?
            .starts_with(&root)
        {
            return Err(ApiError::bad_request(
                "definition directory escapes project",
            ));
        }
        Some(root)
    } else {
        None
    };
    fs_safety::validate_within(&path, &dir)?;
    let raw = rupu_autoflow::scoped::read_source(&path)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    // Keep the canonical owner selected after the original no-follow read.
    // The save path compares this owner again after acquiring its writer lock.
    let pinned_root = dir
        .canonicalize()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let pinned_path = path
        .canonicalize()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    if pinned_path.parent() != Some(pinned_root.as_path())
        || project
            .as_ref()
            .is_some_and(|root| !pinned_root.starts_with(root))
    {
        return Err(ApiError::bad_request("selected source location changed"));
    }
    let workflow = Workflow::parse(&raw).map_err(|e| ApiError::bad_request(e.to_string()))?;
    if workflow.autoflow.is_none() {
        return Err(ApiError::bad_request(
            "selected workflow has no autoflow definition",
        ));
    }
    let rev = revision(&raw);
    if q.expected_revision.as_ref().is_some_and(|v| v != &rev) {
        return Err(ApiError::conflict(
            "autoflow revision changed; review again",
        ));
    }
    let cwd = project
        .clone()
        .unwrap_or_else(|| s.global_dir.parent().unwrap_or(&s.global_dir).to_path_buf());
    let cfg = rupu_autoflow::visible::resolve_config_in(&s.global_dir, project.as_deref(), &cwd)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let repo = q
        .repo
        .clone()
        .or_else(|| cfg.autoflow.repo.clone())
        .or_else(|| {
            project
                .as_ref()
                .and_then(|p| rupu_scm::checkout::repo_of_checkout(p).ok())
                .map(|r| rupu_scm::checkout::canonical_repo_ref(&r))
        });
    let item = VisibleAutoflowWorkflow {
        scope: scope.into(),
        name: workflow.name.clone(),
        workflow,
        workflow_path: pinned_path.clone(),
        project_root: project.clone(),
        repo_ref: repo,
        preferred_checkout: project,
    };
    Ok(Selected {
        pin: SourcePin {
            path: pinned_path,
            root: pinned_root,
            scope: scope.into(),
            revision: rev,
        },
        cwd,
        item,
        raw,
        slug: slug.into(),
        scope_id: q.scope_id.clone(),
        registered_project_root,
    })
}

fn identity(sel: &Selected) -> serde_json::Value {
    serde_json::json!({"slug":sel.slug,"name":sel.item.name,"scope_kind":sel.pin.scope,"scope_id":sel.scope_id,"revision":sel.pin.revision,"source_path":sel.pin.path,"registered_project_root":sel.registered_project_root})
}

pub(super) fn show(s: &AppState, slug: &str, q: &QueryParams) -> ApiResult<serde_json::Value> {
    let sel = selected(s, slug, q)?;
    let report = rupu_autoflow::reports::build_autoflow_show_report(&sel.item, sel.raw.clone())
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let mut value = serde_json::to_value(report).map_err(|e| ApiError::internal(e.to_string()))?;
    value
        .as_object_mut()
        .unwrap()
        .extend(identity(&sel).as_object().unwrap().clone());
    Ok(value)
}

fn checked(
    s: &AppState,
    slug: &str,
    q: &QueryParams,
    issue: &str,
    mode: Option<&str>,
) -> ApiResult<(Selected, String, String)> {
    if q.expected_revision.is_none() {
        return Err(ApiError::bad_request(
            "reviewed expected_revision is required",
        ));
    }
    let sel = selected(s, slug, q)?;
    let resolved = sel
        .pin
        .resolve(
            &s.global_dir,
            &sel.cwd,
            &sel.item.name,
            issue,
            q.repo.as_deref(),
        )
        .map_err(|e| ApiError::conflict(e.to_string()))?;
    let mode = rupu_autoflow::visible::resolve_autoflow_permission_mode(
        mode,
        resolved.cfg.autoflow.permission_mode.as_deref(),
    )
    .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let issue_ref = rupu_autoflow::refs::parse_full_issue_target(issue)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let fetch = rupu_autoflow::visible::issue_ref_for_autoflow(&issue_ref, &resolved)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let claims = rupu_workspace::AutoflowClaimStore {
        root: rupu_autoflow::paths::autoflow_claims_dir(&s.global_dir),
    };
    rupu_autoflow::claims::ensure_manual_run_can_take_claim(
        &claims,
        &rupu_autoflow::refs::format_issue_ref(&fetch),
    )
    .map_err(|e| ApiError::conflict(e.to_string()))?;
    Ok((sel, mode, resolved.repo_ref))
}

#[derive(Deserialize)]
pub(super) struct SaveBody {
    raw: String,
    expected_revision: String,
}

pub(super) async fn save(
    State(s): State<AppState>,
    Path(slug): Path<String>,
    Query(mut q): Query<QueryParams>,
    Json(body): Json<SaveBody>,
) -> ApiResult<Json<serde_json::Value>> {
    admin_ops::local_only(q.host.as_deref(), "saving selected autoflow")?;
    crate::api::config::require_writable_to(&s, "saving selected autoflow")?;
    if body.raw.len() > 1024 * 1024 {
        return Err(ApiError::bad_request(
            "autoflow source exceeds the 1 MiB limit",
        ));
    }
    q.expected_revision = Some(body.expected_revision);
    let before = selected(&s, &slug, &q)?;
    let _lock = write::lock(&before.pin.root).await?;
    let current = selected(&s, &slug, &q)?;
    if current.pin.path != before.pin.path || current.pin.root != before.pin.root {
        return Err(ApiError::conflict("selected definition location changed"));
    }
    let workflow = Workflow::parse(&body.raw).map_err(|e| ApiError::bad_request(e.to_string()))?;
    if workflow.name != current.item.name || workflow.autoflow.is_none() {
        return Err(ApiError::bad_request(
            "keep the selected definition name and autoflow block when saving",
        ));
    }
    write::replace(
        &current.pin.root,
        &current.pin.path,
        &current.pin.revision,
        body.raw.as_bytes(),
    )?;
    q.expected_revision = Some(revision(&body.raw));
    Ok(Json(show(&s, &slug, &q)?))
}

pub(super) async fn preview(
    State(s): State<AppState>,
    Path(slug): Path<String>,
    Query(q): Query<QueryParams>,
) -> ApiResult<Json<serde_json::Value>> {
    let issue = admin_ops::full_issue_ref(
        q.issue_ref
            .as_deref()
            .ok_or_else(|| ApiError::bad_request("issue_ref required"))?,
    )?;
    let (sel, mode, repo) = checked(&s, &slug, &q, &issue, q.mode.as_deref())?;
    let mut value = identity(&sel);
    value.as_object_mut().unwrap().extend(serde_json::json!({"kind":"autoflow_scoped_preview","version":1,"issue":issue,"repo":repo,"permission_mode":mode,"ready":true,"run_supported":s.launcher.is_some() && s.admin_ops.as_ref().is_some_and(|ops|ops.supports_scoped_autoflow())}).as_object().unwrap().clone());
    Ok(Json(value))
}

pub(super) async fn run(
    s: AppState,
    slug: String,
    mut q: QueryParams,
    body: AutoflowRunBody,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    crate::api::config::require_writable_to(&s, "running selected autoflow")?;
    let ops = admin_ops::ops(&s, "running selected autoflow")?;
    if !ops.supports_scoped_autoflow() {
        return Err(ApiError::not_available(
            "launcher does not support exact autoflow sources",
        ));
    }
    let issue = admin_ops::full_issue_ref(&body.issue)?;
    q.expected_revision = body.expected_revision;
    q.repo = body.repo;
    let (sel, mode, repo) = checked(&s, &slug, &q, &issue, body.mode.as_deref())?;
    let pin = serde_json::to_string(&sel.pin).map_err(|e| ApiError::internal(e.to_string()))?;
    let receipt = ops
        .autoflow_run(admin_ops::AutoflowRunRequest {
            name: sel.item.name.clone(),
            issue,
            repo: Some(repo),
            mode: Some(mode),
            source_pin: Some(pin),
            working_directory: Some(sel.cwd.clone()),
        })
        .await?;
    let mut receipt = receipt
        .as_object()
        .cloned()
        .ok_or_else(|| ApiError::internal("invalid launch receipt"))?;
    receipt.extend(identity(&sel).as_object().unwrap().clone());
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::Value::Object(receipt)),
    ))
}

#[cfg(test)]
mod tests;
