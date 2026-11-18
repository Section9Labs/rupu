use super::*;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use std::sync::{Arc, Barrier};
use tower::ServiceExt;

struct Launcher;
#[async_trait::async_trait]
impl crate::launcher::RunLauncher for Launcher {
    async fn launch(
        &self,
        _: crate::launcher::LaunchRequest,
    ) -> Result<String, crate::launcher::LaunchError> {
        unreachable!()
    }
}
const ORIGINAL: &str = "# unrelated comment\ndefault_model = 'retain-model'\n[scm.'gh.work']\nkind = 'github'\nbase_url = 'https://git.example'\n[scm.'gl.work']\nkind = 'gitlab'\n[[scm.rules]]\nowner = 'acme/*'\naccount = 'gh.work'\n[[scm.rules]]\npath = '/work/*'\naccount = 'gl.work'\n";
fn fixture() -> (tempfile::TempDir, AppState) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), ORIGINAL).unwrap();
    let state = AppState::new(dir.path().into(), rupu_config::PricingConfig::default())
        .with_launcher(Some(Arc::new(Launcher)));
    (dir, state)
}
fn request_body(revision: String, rules: Value) -> ReplaceBody {
    serde_json::from_value(json!({"expected_revision":revision,"rules":rules})).unwrap()
}
fn current(path: &Path) -> Snapshot {
    snapshot(path, read_text(path).unwrap().as_deref()).unwrap()
}
async fn request(state: AppState, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let reply = super::super::routes()
        .with_state(state)
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = reply.status();
    let bytes = to_bytes(reply.into_body(), 2 * MAX_BYTES).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
#[test]
fn replacement_reorders_edits_deletes_and_preserves_unrelated_toml() {
    let (dir, _) = fixture();
    let path = dir.path().join("config.toml");
    let before = current(&path);
    let saved = replace(
        &path,
        request_body(
            before.revision,
            json!([
                {"path":"/work/*","account":"gl.work"}, {"owner":"new/*","account":"gh.work"}
            ]),
        ),
    )
    .unwrap();
    assert_eq!(saved.rules[0].path.as_deref(), Some("/work/*"));
    assert_eq!(saved.rules[1].owner.as_deref(), Some("new/*"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("# unrelated comment\ndefault_model = 'retain-model'"));
    assert!(text.contains("base_url = 'https://git.example'"));
    assert_eq!(current(&path).revision, saved.revision);
    let empty = replace(&path, request_body(saved.revision, json!([]))).unwrap();
    assert!(empty.rules.is_empty());
    assert!(current(&path).rules.is_empty());
    assert_eq!(
        std::fs::read_to_string(path.with_extension("toml.bak")).unwrap(),
        text
    );
}
#[test]
fn edits_to_accounts_or_unrelated_configuration_invalidate_revision() {
    let (dir, _) = fixture();
    let path = dir.path().join("config.toml");
    let before = current(&path);
    std::fs::write(&path, ORIGINAL.replace("retain-model", "changed-model")).unwrap();
    assert_eq!(
        replace(&path, request_body(before.revision, json!([])))
            .unwrap_err()
            .0,
        StatusCode::CONFLICT
    );
    let before = current(&path);
    std::fs::write(
        &path,
        ORIGINAL.replace("https://git.example", "https://other.example"),
    )
    .unwrap();
    assert_eq!(
        replace(&path, request_body(before.revision, json!([])))
            .unwrap_err()
            .0,
        StatusCode::CONFLICT
    );
    assert!(!path.with_extension("toml.bak").exists());
}
#[test]
fn revision_binds_owner_and_missing_versus_empty_file() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let a = a.path().join("config.toml");
    let b = b.path().join("config.toml");
    assert_ne!(revision(&a, None), revision(&b, None));
    assert_ne!(revision(&a, None), revision(&a, Some("")));
    let saved = replace(
        &a,
        request_body(
            current(&a).revision,
            json!([{"owner":"acme/*","account":"github"}]),
        ),
    )
    .unwrap();
    assert_eq!(saved.rules.len(), 1);
}
#[test]
fn invalid_rules_and_unknown_accounts_never_write() {
    let (dir, _) = fixture();
    let path = dir.path().join("config.toml");
    let revision = current(&path).revision;
    for rules in [
        json!([{"owner":"x","account":"missing"}]),
        json!([{"account":"github"}]),
        json!([{"owner":"x","path":"y","account":"github"}]),
        json!([{"owner":" ","account":"github"}]),
        json!([{"owner":"x\n","account":"github"}]),
        json!([{"owner":"x".repeat(4097),"account":"github"}]),
        json!([{"owner":"x","account":"a".repeat(257)}]),
        json!(vec![json!({"owner":"x","account":"github"}); 257]),
    ] {
        assert_eq!(
            replace(&path, request_body(revision.clone(), rules))
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), ORIGINAL);
        assert!(!path.with_extension("toml.bak").exists());
    }
}
#[test]
fn unicode_account_identity_is_byte_exact() {
    let (dir, _) = fixture();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[scm.'caf\u{e9}']\nkind='github'\n").unwrap();
    let rev = current(&path).revision;
    assert_eq!(
        replace(
            &path,
            request_body(rev.clone(), json!([{"owner":"x","account":"cafe\u{301}"}]))
        )
        .unwrap_err()
        .0,
        StatusCode::BAD_REQUEST
    );
    let saved = replace(
        &path,
        request_body(rev, json!([{"owner":"x","account":"caf\u{e9}"}])),
    )
    .unwrap();
    assert_eq!(saved.rules[0].account.as_bytes(), "caf\u{e9}".as_bytes());
}
#[test]
fn concurrent_replacements_have_one_winner() {
    let (dir, _) = fixture();
    let path = dir.path().join("config.toml");
    let revision = current(&path).revision;
    let barrier = Arc::new(Barrier::new(2));
    let results: Vec<_> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..2)
            .map(|i| {
                let p = &path;
                let rev = revision.clone();
                let barrier = barrier.clone();
                s.spawn(move || {
                    barrier.wait();
                    replace(
                        p,
                        request_body(
                            rev,
                            json!([{"owner":format!("team-{i}"),"account":"github"}]),
                        ),
                    )
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|r| r.as_ref().is_err_and(|e| e.0 == StatusCode::CONFLICT))
            .count(),
        1
    );
}
#[test]
fn legacy_append_serializes_with_replacement_without_lost_append() {
    let (dir, _) = fixture();
    let path = dir.path().join("config.toml");
    let revision = current(&path).revision;
    let barrier = Arc::new(Barrier::new(2));
    let replaced = std::thread::scope(|s| {
        let other = barrier.clone();
        let p = &path;
        let append = s.spawn(move || {
            other.wait();
            crate::config_write::append_scm_rule(p, Some("appended"), None, "github").unwrap();
        });
        barrier.wait();
        let result = replace(
            &path,
            request_body(
                revision,
                json!([{"owner":"replacement","account":"github"}]),
            ),
        );
        append.join().unwrap();
        result
    });
    let rules = current(&path).rules;
    assert!(rules.iter().any(|r| r.owner.as_deref() == Some("appended")));
    if replaced.is_ok() {
        assert_eq!(rules.len(), 2)
    } else {
        assert_eq!(rules.len(), 3)
    }
}
#[test]
fn invalid_large_and_nonregular_config_refused() {
    let (dir, _) = fixture();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[invalid").unwrap();
    assert!(snapshot(&path, read_text(&path).unwrap().as_deref()).is_err());
    std::fs::write(&path, vec![b' '; MAX_BYTES + 1]).unwrap();
    assert!(read_text(&path).is_err());
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(read_text(&path).is_err());
}
#[cfg(unix)]
#[test]
fn symlink_config_refused_without_touching_target() {
    let (dir, _) = fixture();
    let path = dir.path().join("config.toml");
    let target = dir.path().join("other.toml");
    std::fs::rename(&path, &target).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(read_text(&path).is_err());
    assert_eq!(std::fs::read_to_string(target).unwrap(), ORIGINAL);
}
#[tokio::test]
async fn routes_keep_legacy_shape_gate_remote_and_readonly_and_reject_unknown_fields() {
    let (dir, state) = fixture();
    let (status, snapshot) =
        request(state.clone(), "GET", "/api/scm/rules/snapshot", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(snapshot["schema"], SCHEMA);
    assert!(!dir.path().join("config.lock").exists());
    let (status, legacy) = request(state.clone(), "GET", "/api/scm/rules", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert!(legacy.is_array());
    assert_eq!(
        request(
            state.clone(),
            "GET",
            "/api/scm/rules/snapshot?host=remote",
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_IMPLEMENTED
    );
    let body = json!({"expected_revision":snapshot["revision"],"rules":[]});
    assert_eq!(
        request(
            state.clone(),
            "PUT",
            "/api/scm/rules/snapshot?host=remote",
            body.clone()
        )
        .await
        .0,
        StatusCode::NOT_IMPLEMENTED
    );
    let readonly = AppState::new(dir.path().into(), rupu_config::PricingConfig::default());
    assert_eq!(
        request(readonly, "PUT", "/api/scm/rules/snapshot", body)
            .await
            .0,
        StatusCode::NOT_IMPLEMENTED
    );
    let body = json!({"expected_revision":snapshot["revision"],"rules":[{"owner":"x","account":"github","ignored":true}]});
    assert_eq!(
        request(state, "PUT", "/api/scm/rules/snapshot", body)
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("config.toml")).unwrap(),
        ORIGINAL
    );
}
#[tokio::test]
async fn http_receipt_is_exact_and_stale_revision_is_conflict() {
    let (_dir, state) = fixture();
    let path = state.global_dir.join("config.toml");
    let old = current(&path);
    let body =
        json!({"expected_revision":old.revision,"rules":[{"path":"/new/*","account":"github"}]});
    let (status, saved) = request(
        state.clone(),
        "PUT",
        "/api/scm/rules/snapshot",
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["rules"], body["rules"]);
    assert_eq!(saved["revision"], current(&path).revision);
    assert_eq!(
        request(state, "PUT", "/api/scm/rules/snapshot", body)
            .await
            .0,
        StatusCode::CONFLICT
    );
}

#[test]
fn non_repo_account_is_not_a_routing_destination() {
    let (dir, _) = fixture();
    let path = dir.path().join("config.toml");
    let text = format!("{ORIGINAL}\n[scm.tracker]\nkind='linear'\n");
    std::fs::write(&path, &text).unwrap();
    let before = current(&path);
    let error = replace(
        &path,
        request_body(before.revision, json!([{"owner":"x","account":"tracker"}])),
    )
    .unwrap_err();
    assert_eq!(error.0, StatusCode::BAD_REQUEST);
    assert_eq!(std::fs::read_to_string(path).unwrap(), text);
}
#[tokio::test]
async fn unknown_scope_and_oversized_body_refused() {
    let (_dir, state) = fixture();
    assert_eq!(
        request(
            state.clone(),
            "GET",
            "/api/scm/rules/snapshot?project=other",
            Value::Null
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let body = json!({"expected_revision":"sha256:".to_owned()+&"0".repeat(64),"rules":[{"owner":"a".repeat(MAX_BYTES),"account":"github"}]});
    assert_eq!(
        request(state, "PUT", "/api/scm/rules/snapshot", body)
            .await
            .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[test]
fn held_legacy_lock_refuses_without_waiting_or_writing() {
    let (dir, _) = fixture();
    let path = dir.path().join("config.toml");
    let before = current(&path);
    let _legacy = crate::config_write::lock_config(&path).unwrap();
    assert_eq!(
        replace(&path, request_body(before.revision, json!([])))
            .unwrap_err()
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), ORIGINAL);
}
#[cfg(unix)]
#[test]
fn symlink_lock_refused_without_truncating_target() {
    let (dir, _) = fixture();
    let path = dir.path().join("config.toml");
    let target = dir.path().join("preserved.txt");
    std::fs::write(&target, "preserved").unwrap();
    std::os::unix::fs::symlink(&target, path.with_extension("lock")).unwrap();
    assert_eq!(
        replace(&path, request_body(current(&path).revision, json!([])))
            .unwrap_err()
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(std::fs::read_to_string(target).unwrap(), "preserved");
    assert_eq!(std::fs::read_to_string(path).unwrap(), ORIGINAL);
}
