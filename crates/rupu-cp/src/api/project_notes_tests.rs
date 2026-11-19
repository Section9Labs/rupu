use super::*;
use axum::{body::Body, http::Request};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

struct Launcher;
#[async_trait::async_trait]
impl crate::launcher::RunLauncher for Launcher {
    async fn launch(
        &self,
        _: crate::launcher::LaunchRequest,
    ) -> std::result::Result<String, crate::launcher::LaunchError> {
        panic!("Project notes must never launch work")
    }
}
fn setup() -> (tempfile::TempDir, AppState, String) {
    let tmp = tempfile::tempdir().unwrap();
    let global = tmp.path().join("global");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let workspace = rupu_workspace::register(
        &rupu_workspace::WorkspaceStore {
            root: global.join("workspaces"),
        },
        &project,
    )
    .unwrap();
    let state = AppState::new(global, rupu_config::PricingConfig::default())
        .with_launcher(Some(Arc::new(Launcher)));
    (tmp, state, workspace.id)
}
async fn call(s: AppState, method: &str, uri: &str, value: Option<Value>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(value.map_or_else(Body::empty, |v| Body::from(v.to_string())))
        .unwrap();
    let response = routes()
        .merge(super::super::host_info::routes())
        .with_state(s)
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}
fn creation() -> Value {
    json!({"note_id":"note_one","title":"Review context","content":"Original shared context"})
}

#[tokio::test]
async fn round_trip_preserves_history_and_idempotent_creation_without_execution() {
    let (_tmp, s, id) = setup();
    let root = format!("/api/projects/{id}/notes");
    let (status, first) = call(s.clone(), "POST", &root, Some(creation())).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["revision"], 1);
    let uri = format!("{root}/note_one");
    let (status, second) = call(
        s.clone(),
        "PUT",
        &uri,
        Some(json!({"expected_revision":1,"title":"Review context","content":"Edited context"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["revision"], 2);
    let (status, replay) = call(s.clone(), "POST", &root, Some(creation())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay, first);
    let (_, current) = call(s.clone(), "GET", &uri, None).await;
    assert_eq!(current, second);
    let (_, historical) = call(s.clone(), "GET", &format!("{uri}?revision=1"), None).await;
    assert_eq!(historical, first);
    let (_, archive) = call(
        s.clone(),
        "POST",
        &format!("{uri}/archive"),
        Some(json!({"expected_revision":2,"archived":true})),
    )
    .await;
    assert_eq!(archive["revision"], 3);
    assert_eq!(archive["archived"], true);
    let (_, page) = call(s.clone(), "GET", &root, None).await;
    assert_eq!(page["total"], 0);
    let (_, page) = call(
        s.clone(),
        "GET",
        &format!("{root}?include_archived=true"),
        None,
    )
    .await;
    assert_eq!(page["total"], 1);
    let (_, restored) = call(
        s.clone(),
        "POST",
        &format!("{uri}/archive"),
        Some(json!({"expected_revision":3,"archived":false})),
    )
    .await;
    assert_eq!(restored["revision"], 4);
    assert_eq!(restored["archived"], false);
    let (_, history) = call(s, "GET", &format!("{uri}/history?limit=2"), None).await;
    assert_eq!(history["total"], 4);
    assert_eq!(history["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(history["next_offset"], 2);
}

#[tokio::test]
async fn stale_revision_is_typed_and_preserves_current_content() {
    let (_tmp, s, id) = setup();
    let root = format!("/api/projects/{id}/notes");
    call(s.clone(), "POST", &root, Some(creation())).await;
    let uri = format!("{root}/note_one");
    let (status, error) = call(
        s.clone(),
        "PUT",
        &uri,
        Some(json!({"expected_revision":99,"title":"Changed","content":"Do not save"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "revision_conflict");
    assert_eq!(error["current_revision"], 1);
    let (_, current) = call(s.clone(), "GET", &uri, None).await;
    assert_eq!(current["content"], "Original shared context");
    let (status, error) = call(
        s,
        "POST",
        &root,
        Some(json!({"note_id":"note_one","title":"Other","content":"Other"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "already_exists");
}

#[tokio::test]
async fn local_scope_and_write_capability_are_explicit() {
    let (_tmp, s, id) = setup();
    let root = format!("/api/projects/{id}/notes");
    let (status, error) = call(
        s.clone(),
        "POST",
        &format!("{root}?host=peer"),
        Some(creation()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(error["code"], "unsupported_host");
    let read_only = s.clone().with_launcher(None);
    let (status, error) = call(read_only.clone(), "POST", &root, Some(creation())).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(error["code"], "read_only");
    let (_, before) = call(read_only.clone(), "GET", &root, None).await;
    assert_eq!(before["total"], 0);
    let (_, info) = call(read_only, "GET", "/api/host/info", None).await;
    assert!(info["features"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == READ_FEATURE));
    assert!(!info["features"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == WRITE_FEATURE));
    let (_, info) = call(s, "GET", "/api/host/info", None).await;
    assert!(info["features"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == WRITE_FEATURE));
}

#[tokio::test]
async fn rejects_bad_bounds_unknown_fields_and_cross_project_reads() {
    let (tmp, s, id) = setup();
    let root = format!("/api/projects/{id}/notes");
    call(s.clone(), "POST", &root, Some(creation())).await;
    for suffix in ["?limit=51", "?limit=0", "?offset=-1", "?unknown=true"] {
        let (status, _) = call(s.clone(), "GET", &format!("{root}{suffix}"), None).await;
        assert!(status.is_client_error(), "{suffix} {status}");
    }
    let (status, error) = call(
        s.clone(),
        "POST",
        &root,
        Some(json!({"note_id":"two","title":"Two","content":"Text","workspace_id":"another"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(error["code"], "invalid_body");
    let other = tmp.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let ws = rupu_workspace::register(
        &rupu_workspace::WorkspaceStore {
            root: s.global_dir.join("workspaces"),
        },
        &other,
    )
    .unwrap();
    let (status, error) = call(
        s.clone(),
        "GET",
        &format!("/api/projects/{}/notes/note_one", ws.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "not_found");
    let (status, error) = call(s, "GET", "/api/projects/ws_unknown/notes", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "not_found");
}

#[tokio::test]
async fn explicit_import_preserves_source_and_requires_the_reviewed_digest() {
    use sha2::{Digest, Sha256};
    let (tmp, s, id) = setup();
    let root = format!("/api/projects/{id}/notes");
    let source = tmp.path().join("project/.rupu/memory/context.md");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, "Reviewed source").unwrap();
    let hash = format!("{:x}", Sha256::digest(b"Reviewed source"));
    let (status, note) = call(s.clone(), "POST", &format!("{root}/imported/import"), Some(json!({"title":"Imported","relative_path":".rupu/memory/context.md","expected_sha256":hash}))).await;
    assert_eq!(status, StatusCode::OK, "{note}");
    assert_eq!(note["source"]["kind"], "imported");
    assert_eq!(note["source"]["sha256"], hash);
    assert_eq!(std::fs::read_to_string(&source).unwrap(), "Reviewed source");
    std::fs::write(&source, "Changed source").unwrap();
    let (status, error) = call(s, "POST", &format!("{root}/other/import"), Some(json!({"title":"Other","relative_path":".rupu/memory/context.md","expected_sha256":hash}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "source_changed");
}

#[test]
fn operator_mcp_routes_share_handler_schemas_and_do_not_claim_execution() {
    let ops = crate::mcp::ops::ops();
    let notes: Vec<_> = ops
        .iter()
        .filter(|op| op.name.starts_with("projects.notes."))
        .collect();
    assert_eq!(notes.len(), 7);
    for op in notes {
        assert!(op.path.starts_with("/api/projects/:ws_id/notes"));
        assert!((op.query)().is_some());
        assert_eq!(op.hints.read_only, op.method == http::Method::GET);
        if op.method != http::Method::GET {
            assert!((op.body)().is_some());
        }
    }
}

#[tokio::test]
async fn reassignment_during_operation_cannot_publish_old_owner_success() {
    let (tmp, s, id) = setup();
    let record = s.global_dir.join("workspaces").join(format!("{id}.toml"));
    let alternate = tmp.path().join("replacement");
    std::fs::create_dir(&alternate).unwrap();
    let mut workspace = super::super::projects::load_workspace(&s, &id).unwrap();
    workspace.path = alternate
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let error = with_store(s.clone(), id.clone(), move |store| {
        let result = store.create(CreateNote {
            note_id: "interrupted".into(),
            title: "Known original".into(),
            content: "Saved before reassignment".into(),
        })?;
        std::fs::write(record, toml::to_string(&workspace).unwrap()).unwrap();
        Ok(result)
    })
    .await
    .unwrap_err();
    assert_eq!(error.0, StatusCode::CONFLICT);
    assert_eq!(error.1.code, "owner_changed");
    // The original write is retained, not rolled back or replayed against the new project binding.
    let original = ProjectNotesStore::new(&s.global_dir, &id, &tmp.path().join("project")).unwrap();
    assert_eq!(original.read("interrupted", None).unwrap().revision, 1);
}
