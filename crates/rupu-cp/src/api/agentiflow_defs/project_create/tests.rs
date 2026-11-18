use super::*;
use axum::{http::StatusCode, response::IntoResponse};
use std::os::unix::fs::symlink;

fn setup() -> (tempfile::TempDir, AppState, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let global = temp.path().join("home");
    let project = temp.path().join("project");
    std::fs::create_dir_all(global.join("workspaces")).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    register(&global, "ws_project", &project);
    let state = AppState::new(global, rupu_config::PricingConfig::default());
    (temp, state, project)
}

fn register(global: &FsPath, id: &str, path: &FsPath) {
    std::fs::write(
        global.join("workspaces").join(format!("{id}.toml")),
        format!(
            "id = {id:?}\npath = {:?}\ncreated_at = \"2026-01-01T00:00:00Z\"\n",
            path.to_str().unwrap()
        ),
    )
    .unwrap();
}
fn project_query() -> DefQuery {
    DefQuery {
        scope_kind: Some(ScopeKind::Project),
        scope_id: Some("ws_project".into()),
        host: None,
    }
}
fn status(result: ApiResult<Resolved>) -> StatusCode {
    result
        .err()
        .expect("expected refusal")
        .into_response()
        .status()
}

#[test]
fn creates_only_selected_registered_project_and_preserves_global() {
    let (_temp, s, project) = setup();
    std::fs::create_dir_all(global_dir(&s)).unwrap();
    std::fs::write(global_dir(&s).join("example.yaml"), "global original").unwrap();
    let saved = create(&s, &project_query(), "example", b"project source").unwrap();
    assert_eq!(saved.scope_kind, ScopeKind::Project);
    assert_eq!(saved.scope_id.as_deref(), Some("ws_project"));
    assert_eq!(
        std::fs::read(project.join(".rupu/agentiflows/example.yaml")).unwrap(),
        b"project source"
    );
    assert_eq!(
        std::fs::read(global_dir(&s).join("example.yaml")).unwrap(),
        b"global original"
    );
    assert_eq!(
        status(create(&s, &project_query(), "example", b"replacement")),
        StatusCode::CONFLICT
    );
    assert_eq!(std::fs::read(saved.path).unwrap(), b"project source");
}

#[test]
fn legacy_global_create_retains_no_shadow_rule() {
    let (_temp, s, _) = setup();
    let saved = create(&s, &DefQuery::default(), "global", b"source").unwrap();
    assert_eq!(saved.scope_kind, ScopeKind::Global);
    create(&s, &project_query(), "project", b"project source").unwrap();
    assert_eq!(
        status(create(&s, &DefQuery::default(), "project", b"other")),
        StatusCode::CONFLICT
    );
    assert_eq!(
        status(create(&s, &DefQuery::default(), "global", b"other")),
        StatusCode::CONFLICT
    );
}

#[test]
fn rejects_missing_unknown_and_inconsistent_selectors() {
    let (_temp, s, _) = setup();
    let mut q = project_query();
    q.scope_id = None;
    assert_eq!(
        status(create(&s, &q, "example", b"source")),
        StatusCode::BAD_REQUEST
    );
    q.scope_id = Some("not_registered".into());
    assert_eq!(
        status(create(&s, &q, "example", b"source")),
        StatusCode::NOT_FOUND
    );
    q.scope_kind = Some(ScopeKind::Global);
    assert_eq!(
        status(create(&s, &q, "example", b"source")),
        StatusCode::BAD_REQUEST
    );
    q.scope_kind = None;
    assert_eq!(
        status(create(&s, &q, "example", b"source")),
        StatusCode::BAD_REQUEST
    );
}

#[test]
fn rejects_project_layer_symlink_without_writing_outside() {
    let (temp, s, project) = setup();
    let outside = temp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    symlink(&outside, project.join(".rupu")).unwrap();
    assert_eq!(
        status(create(&s, &project_query(), "example", b"source")),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(std::fs::read_dir(outside).unwrap().count(), 0);
}

#[test]
fn rejects_definition_directory_and_target_symlinks() {
    let (temp, s, project) = setup();
    let outside = temp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::create_dir(project.join(".rupu")).unwrap();
    symlink(&outside, project.join(".rupu/agentiflows")).unwrap();
    assert_eq!(
        status(create(&s, &project_query(), "example", b"source")),
        StatusCode::BAD_REQUEST
    );
    std::fs::remove_file(project.join(".rupu/agentiflows")).unwrap();
    std::fs::create_dir(project.join(".rupu/agentiflows")).unwrap();
    let target = outside.join("saved");
    std::fs::write(&target, b"keep").unwrap();
    symlink(&target, project.join(".rupu/agentiflows/example.yaml")).unwrap();
    assert_eq!(
        status(create(&s, &project_query(), "example", b"source")),
        StatusCode::CONFLICT
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"keep");
}

#[test]
fn rejects_registered_global_alias_as_project() {
    let (temp, mut s, project) = setup();
    s.global_dir = project.join(".rupu");
    std::fs::create_dir_all(s.global_dir.join("workspaces")).unwrap();
    register(&s.global_dir, "ws_project", &project);
    assert_eq!(
        status(create(&s, &project_query(), "example", b"source")),
        StatusCode::BAD_REQUEST
    );
    assert!(!s.global_dir.join("agentiflows").exists());
    drop(temp);
}

#[test]
fn concurrent_publish_has_one_winner_and_no_temporary_residue() {
    let temp = tempfile::tempdir().unwrap();
    let dir = directory(&temp.path().canonicalize().unwrap()).unwrap();
    let results = std::thread::scope(|scope| {
        let a = scope.spawn(|| publish(&dir, "example.yaml", b"first complete source"));
        let b = scope.spawn(|| publish(&dir, "example.yaml", b"second complete source"));
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    let saved = std::fs::read(temp.path().join("example.yaml")).unwrap();
    assert!(saved == b"first complete source" || saved == b"second complete source");
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
}

struct NoopLauncher;
#[async_trait::async_trait]
impl crate::launcher::RunLauncher for NoopLauncher {
    async fn launch(
        &self,
        _: crate::launcher::LaunchRequest,
    ) -> Result<String, crate::launcher::LaunchError> {
        panic!("definition creation must never launch work")
    }
}

#[tokio::test]
async fn http_create_preserves_exact_scope_and_rejects_remote_and_readonly() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let (_temp, s, project) = setup();
    let raw = "name: example\nlead: lead\nengagement_profiles: [code]\ngoals:\n  - id: issues\n    objective: Find issues.\n    target: { findings: {}, count_gte: 1 }\nscope: { authorized: true }\npool: { agents: [lead] }\n";
    let request = |query: &str| {
        Request::builder()
            .method("POST")
            .uri(format!("/api/agentiflow-defs{query}"))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::json!({"raw":raw}).to_string()))
            .unwrap()
    };
    let response = routes()
        .with_state(s.clone())
        .oneshot(request("?scope_kind=project&scope_id=ws_project"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    assert!(!project.join(".rupu").exists());
    let s = s.with_launcher(Some(std::sync::Arc::new(NoopLauncher)));
    let response = routes()
        .with_state(s.clone())
        .oneshot(request(
            "?scope_kind=project&scope_id=ws_project&host=remote",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    assert!(!project.join(".rupu").exists());
    let response = routes()
        .with_state(s.clone())
        .oneshot(request("?scope_kind=project&scope_id=ws_project"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["scope_kind"], "project");
    assert_eq!(body["scope_id"], "ws_project");
    assert_eq!(body["yaml"], raw);
    assert_eq!(body["name"], "example");
    assert_eq!(
        std::fs::read(project.join(".rupu/agentiflows/example.yaml")).unwrap(),
        raw.as_bytes()
    );
    assert!(!global_dir(&s).join("example.yaml").exists());
}
