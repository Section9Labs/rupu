use super::*;
use std::os::unix::fs::{symlink, PermissionsExt};

#[test]
fn ignores_predictable_temp_symlink_and_preserves_original_permissions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workflows");
    std::fs::create_dir(&root).unwrap();
    let path = root.join("selected.yaml");
    std::fs::write(&path, "old source").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let outside = temp.path().join("outside");
    std::fs::write(&outside, "do not change").unwrap();
    symlink(&outside, root.join("selected.tmp")).unwrap();
    replace(
        &root,
        &path,
        &rupu_autoflow::scoped::revision("old source"),
        b"new source",
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "do not change");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new source");
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 2);
}

#[test]
fn refuses_target_symlink_and_stale_revision_without_touching_either_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let original = root.join("original.yaml");
    std::fs::write(&original, "old source").unwrap();
    let path = root.join("selected.yaml");
    symlink(&original, &path).unwrap();
    let expected = rupu_autoflow::scoped::revision("old source");
    assert!(replace(root, &path, &expected, b"replacement").is_err());
    assert_eq!(std::fs::read_to_string(&original).unwrap(), "old source");
    assert!(replace(
        root,
        &original,
        &rupu_autoflow::scoped::revision("stale"),
        b"replacement"
    )
    .is_err());
    assert_eq!(std::fs::read_to_string(&original).unwrap(), "old source");
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 2);
}

#[test]
fn rejects_path_outside_selected_directory_before_any_write() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workflows");
    std::fs::create_dir(&root).unwrap();
    let path = temp.path().join("outside.yaml");
    std::fs::write(&path, "unchanged").unwrap();
    assert!(replace(
        &root,
        &path,
        &rupu_autoflow::scoped::revision("unchanged"),
        b"new"
    )
    .is_err());
    assert_eq!(std::fs::read_to_string(path).unwrap(), "unchanged");
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 0);
}

#[test]
fn registered_global_parent_cannot_be_selected_as_project_source() {
    use super::super::{selected, QueryParams};
    use crate::{api::repo_scope::ScopeKind, state::AppState};
    let temp = tempfile::tempdir().unwrap();
    let global = temp.path().join(".rupu");
    std::fs::create_dir_all(global.join("workflows")).unwrap();
    std::fs::create_dir_all(global.join("workspaces")).unwrap();
    std::fs::write(
        global.join("workspaces/ws_parent.toml"),
        format!(
            "id = \"ws_parent\"\npath = {:?}\ncreated_at = \"2026-01-01T00:00:00Z\"\n",
            temp.path().to_str().unwrap()
        ),
    )
    .unwrap();
    std::fs::write(
        global.join("workflows/selected.yaml"),
        "not read before scope refusal",
    )
    .unwrap();
    let state = AppState::new(global, rupu_config::PricingConfig::default());
    let q = QueryParams {
        scope_kind: Some(ScopeKind::Project),
        scope_id: Some("ws_parent".into()),
        ..Default::default()
    };
    let error = selected(&state, "selected", &q)
        .err()
        .expect("global file must not be assigned project ownership");
    assert_eq!(error.0, axum::http::StatusCode::BAD_REQUEST);
    assert!(error.1.contains("separate project layer"));
}

#[tokio::test]
async fn lock_refuses_symlink_and_fifo_without_writing_or_blocking() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workflows");
    std::fs::create_dir(&root).unwrap();
    let outside = temp.path().join("outside");
    std::fs::write(&outside, "keep").unwrap();
    let lock_path = root.join(".workflow-definitions.lock");
    symlink(&outside, &lock_path).unwrap();
    assert!(lock(&root).await.is_err());
    assert_eq!(std::fs::read_to_string(outside).unwrap(), "keep");
    std::fs::remove_file(&lock_path).unwrap();
    rustix::fs::mkfifoat(
        rustix::fs::CWD,
        &lock_path,
        rustix::fs::Mode::from_raw_mode(0o600),
    )
    .unwrap();
    assert!(lock(&root).await.is_err());
    std::fs::remove_file(&lock_path).unwrap();
    let held = lock(&root).await.unwrap();
    assert!(held.metadata().unwrap().is_file());
    assert!(lock_path.is_file());
}
