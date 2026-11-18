use super::*;
fn setup() -> (tempfile::TempDir, AppState, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let global = tmp.path().join("custom-home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(global.join("workspaces")).unwrap();
    std::fs::create_dir_all(global.join("workflows")).unwrap();
    std::fs::create_dir_all(project.join(".rupu/workflows")).unwrap();
    std::fs::write(
        global.join("workspaces/ws_project.toml"),
        format!(
            "id = \"ws_project\"\npath = {:?}\ncreated_at = \"2026-01-01T00:00:00Z\"\n",
            project.to_str().unwrap()
        ),
    )
    .unwrap();
    std::fs::write(
        project.join(".rupu/config.toml"),
        "[autoflow]\nrepo = \"github:acme/widgets\"\n",
    )
    .unwrap();
    (
        tmp,
        AppState::new(global, rupu_config::PricingConfig::default()),
        project,
    )
}
fn yaml(name: &str, enabled: bool) -> String {
    format!("name: {name}\nautoflow:\n  enabled: {enabled}\nsteps:\n  - id: s1\n    agent: ag\n    actions: []\n    prompt: p\n")
}
fn query() -> QueryParams {
    QueryParams {
        scope_kind: Some(ScopeKind::Project),
        scope_id: Some("ws_project".into()),
        ..Default::default()
    }
}
#[test]
fn exact_project_read_uses_slug_and_does_not_require_cp_cwd_visibility() {
    let (_tmp, s, project) = setup();
    let raw = yaml("HumanName", true);
    std::fs::write(project.join(".rupu/workflows/file-stem.yaml"), &raw).unwrap();
    std::fs::write(
        s.global_dir.join("workflows/file-stem.yaml"),
        yaml("WrongGlobal", true),
    )
    .unwrap();
    let result = show(&s, "file-stem", &query()).unwrap();
    assert_eq!(result["item"]["name"], "HumanName");
    assert_eq!(result["slug"], "file-stem");
    assert_eq!(result["scope_id"], "ws_project");
    assert_eq!(result["revision"], revision(&raw));
    assert_eq!(result["item"]["body"], raw);
    assert_eq!(result["registered_project_root"], project.to_str().unwrap());
    assert_eq!(result["source_path"], result["item"]["path"]);
    assert_eq!(
        result["item"]["project_root"],
        project.canonicalize().unwrap().to_str().unwrap()
    );
}
#[test]
fn disabled_definition_remains_readable_and_missing_project_never_falls_back() {
    let (_tmp, s, project) = setup();
    std::fs::write(
        project.join(".rupu/workflows/file.yaml"),
        yaml("Disabled", false),
    )
    .unwrap();
    assert_eq!(
        show(&s, "file", &query()).unwrap()["item"]["name"],
        "Disabled"
    );
    std::fs::write(
        s.global_dir.join("workflows/other.yaml"),
        yaml("Global", true),
    )
    .unwrap();
    assert_eq!(
        show(&s, "other", &query()).unwrap_err().0,
        StatusCode::NOT_FOUND
    );
    let mut q = query();
    q.scope_id = Some("ws_missing".into());
    assert_eq!(show(&s, "file", &q).unwrap_err().0, StatusCode::NOT_FOUND);
}
#[test]
fn exact_source_refuses_revision_scope_and_escape() {
    let (_tmp, s, project) = setup();
    let raw = yaml("Selected", true);
    std::fs::write(project.join(".rupu/workflows/file.yaml"), &raw).unwrap();
    let mut q = query();
    q.expected_revision = Some(revision("old"));
    assert_eq!(show(&s, "file", &q).unwrap_err().0, StatusCode::CONFLICT);
    q = query();
    q.scope_kind = Some(ScopeKind::Global);
    assert_eq!(show(&s, "file", &q).unwrap_err().0, StatusCode::BAD_REQUEST);
    #[cfg(unix)]
    {
        let outside = s.global_dir.join("outside.yaml");
        std::fs::write(&outside, &raw).unwrap();
        std::os::unix::fs::symlink(outside, project.join(".rupu/workflows/escape.yaml")).unwrap();
        assert_eq!(
            show(&s, "escape", &query()).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
    }
}
#[test]
fn preview_checks_selected_revision_issue_and_effective_mode_without_spawning() {
    let (_tmp, s, project) = setup();
    let raw = yaml("Selected", true);
    std::fs::write(project.join(".rupu/workflows/file.yaml"), &raw).unwrap();
    let mut q = query();
    q.expected_revision = Some(revision(&raw));
    q.repo = Some("github:acme/widgets".into());
    let (sel, mode, repo) = checked(
        &s,
        "file",
        &q,
        "github:acme/widgets/issues/42",
        Some("readonly"),
    )
    .unwrap();
    assert_eq!(sel.item.name, "Selected");
    assert_eq!(mode, "readonly");
    assert_eq!(repo, "github:acme/widgets");
    assert!(checked(
        &s,
        "file",
        &q,
        "github:other/repo/issues/42",
        Some("readonly")
    )
    .is_err());
    assert!(checked(&s, "file", &q, "github:acme/widgets/issues/42", Some("ask")).is_err());
    std::fs::write(
        project.join(".rupu/workflows/file.yaml"),
        yaml("Changed", true),
    )
    .unwrap();
    assert_eq!(
        checked(
            &s,
            "file",
            &q,
            "github:acme/widgets/issues/42",
            Some("readonly")
        )
        .err()
        .unwrap()
        .0,
        StatusCode::CONFLICT
    );
}
struct NoopLauncher;
#[async_trait::async_trait]
impl crate::launcher::RunLauncher for NoopLauncher {
    async fn launch(
        &self,
        _: crate::launcher::LaunchRequest,
    ) -> Result<String, crate::launcher::LaunchError> {
        panic!("source save must not launch")
    }
}
#[tokio::test]
async fn scoped_save_keeps_human_name_and_refuses_stale_revision() {
    let (_tmp, s, project) = setup();
    let s = s.with_launcher(Some(std::sync::Arc::new(NoopLauncher)));
    let old = yaml("HumanName", true);
    let new = old.replace("prompt: p", "prompt: revised");
    let path = project.join(".rupu/workflows/file-stem.yaml");
    std::fs::write(&path, &old).unwrap();
    let saved = save(
        State(s.clone()),
        Path("file-stem".into()),
        Query(query()),
        Json(SaveBody {
            raw: new.clone(),
            expected_revision: revision(&old),
        }),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(saved["item"]["name"], "HumanName");
    assert_eq!(saved["revision"], revision(&new));
    let err = save(
        State(s),
        Path("file-stem".into()),
        Query(query()),
        Json(SaveBody {
            raw: old.clone(),
            expected_revision: revision(&old),
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, StatusCode::CONFLICT);
    assert_eq!(std::fs::read_to_string(path).unwrap(), new);
}

#[derive(Default)]
struct RecordingOps(std::sync::Mutex<Vec<admin_ops::AutoflowRunRequest>>);
#[async_trait::async_trait]
impl admin_ops::AdminOps for RecordingOps {
    fn supports_scoped_autoflow(&self) -> bool {
        true
    }
    async fn autoflow_run(
        &self,
        req: admin_ops::AutoflowRunRequest,
    ) -> Result<serde_json::Value, admin_ops::AdminOpError> {
        self.0.lock().unwrap().push(req.clone());
        Ok(
            serde_json::json!({"started":true,"name":req.name,"issue":req.issue,"pid":12345,"log":"/test/launch.log"}),
        )
    }
    async fn cron_tick(
        &self,
        _: admin_ops::CronTickRequest,
    ) -> Result<admin_ops::CronTickOutcome, admin_ops::AdminOpError> {
        panic!("not a cron action")
    }
}

#[tokio::test]
async fn scoped_http_preview_is_read_only_and_run_forwards_pinned_exact_source() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let (_tmp, s, project) = setup();
    let raw = yaml("HumanName", true);
    std::fs::write(project.join(".rupu/workflows/file-stem.yaml"), &raw).unwrap();
    let ops = std::sync::Arc::new(RecordingOps::default());
    let s = s
        .with_launcher(Some(std::sync::Arc::new(NoopLauncher)))
        .with_admin_ops(Some(ops.clone()));
    let app = super::super::routes().with_state(s.clone());
    let uri=format!("/api/autoflows/file-stem/preview?scope_kind=project&scope_id=ws_project&issue_ref=github:acme/widgets/issues/42&repo=github:acme/widgets&mode=readonly&expected_revision={}",revision(&raw));
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(value["run_supported"], true);
    assert_eq!(value["scope_id"], "ws_project");
    assert_eq!(value["name"], "HumanName");
    assert_eq!(value["permission_mode"], "readonly");
    assert!(ops.0.lock().unwrap().is_empty());
    let req = |rev: String| {
        Request::builder().method("POST").uri("/api/autoflows/file-stem/run?scope_kind=project&scope_id=ws_project").header("content-type","application/json").body(Body::from(serde_json::json!({"issue":"github:acme/widgets/issues/42","repo":"github:acme/widgets","mode":"readonly","expected_revision":rev}).to_string())).unwrap()
    };
    assert_eq!(
        app.clone()
            .oneshot(req(revision("stale")))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert!(ops.0.lock().unwrap().is_empty());
    let response = app.oneshot(req(revision(&raw))).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let calls = ops.0.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].working_directory.as_deref(),
        Some(project.canonicalize().unwrap().as_path())
    );
    let pin: SourcePin = serde_json::from_str(calls[0].source_pin.as_ref().unwrap()).unwrap();
    assert_eq!(
        pin.path,
        project
            .join(".rupu/workflows/file-stem.yaml")
            .canonicalize()
            .unwrap()
    );
    assert_eq!(pin.read().unwrap(), raw);
}

#[tokio::test]
async fn global_preview_keeps_selected_global_file_and_reports_missing_launcher() {
    let (_tmp, s, project) = setup();
    let raw = yaml("SameName", true);
    std::fs::write(s.global_dir.join("workflows/global-file.yaml"), &raw).unwrap();
    std::fs::write(
        project.join(".rupu/workflows/project-file.yaml"),
        raw.replace("prompt: p", "prompt: different"),
    )
    .unwrap();
    rupu_workspace::RepoRegistryStore {
        root: rupu_autoflow::paths::repos_dir(&s.global_dir),
    }
    .upsert("github:acme/widgets", &project, None, None)
    .unwrap();
    let q = QueryParams {
        scope_kind: Some(ScopeKind::Global),
        expected_revision: Some(revision(&raw)),
        repo: Some("github:acme/widgets".into()),
        issue_ref: Some("github:acme/widgets/issues/42".into()),
        mode: Some("readonly".into()),
        ..Default::default()
    };
    let ops = std::sync::Arc::new(RecordingOps::default());
    let s = s.with_admin_ops(Some(ops.clone()));
    let response = preview(State(s.clone()), Path("global-file".into()), Query(q))
        .await
        .unwrap()
        .0;
    assert_eq!(response["ready"], true);
    assert_eq!(response["run_supported"], false);
    assert_eq!(response["name"], "SameName");
    assert_eq!(response["slug"], "global-file");
    assert_eq!(response["scope_kind"], "global");
    assert!(response["scope_id"].is_null());
    assert_eq!(
        response["source_path"],
        s.global_dir
            .join("workflows/global-file.yaml")
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
    );
    assert_eq!(response["revision"], revision(&raw));
    assert!(ops.0.lock().unwrap().is_empty());
}
