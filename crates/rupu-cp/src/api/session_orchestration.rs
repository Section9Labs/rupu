//! Session-local orchestration configuration and effective lead-tool inventory.
use crate::{
    error::{ApiError, ApiResult},
    state::AppState,
};
use axum::{
    extract::{Path, Query, State},
    routing::get,
    Json, Router,
};
use rupu_runtime::session_orchestration::{inspect, SessionOrchestration};
use serde::Deserialize;

#[derive(Default, Deserialize)]
struct HostQuery {
    host: Option<String>,
}

pub(super) fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/sessions/:id/orchestration",
        get(get_config).put(put_config),
    )
}
async fn get_config(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HostQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    tokio::task::spawn_blocking(move || response(&s, &id, q.host.as_deref(), None))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
}
async fn put_config(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HostQuery>,
    Json(config): Json<SessionOrchestration>,
) -> ApiResult<Json<serde_json::Value>> {
    tokio::task::spawn_blocking(move || response(&s, &id, q.host.as_deref(), Some(config)))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
}
fn response(
    s: &AppState,
    id: &str,
    host: Option<&str>,
    update: Option<SessionOrchestration>,
) -> ApiResult<Json<serde_json::Value>> {
    crate::api::runs::validate_id(id)?;
    if host.is_some_and(|h| h != "local") {
        return Err(ApiError::not_available(
            "session orchestration requires a direct connection to the owning host",
        ));
    }
    if update.is_some() {
        crate::api::config::require_writable_to(s, "changing session orchestration")?;
    }
    super::active_session(s, id, "orchestration")?;
    let dir = s.global_dir.join("sessions").join(id);
    let record: serde_json::Value = serde_json::from_slice(
        &std::fs::read(dir.join("session.json")).map_err(|e| ApiError::internal(e.to_string()))?,
    )
    .map_err(|e| ApiError::internal(e.to_string()))?;
    if record["session_id"].as_str() != Some(id) {
        return Err(ApiError::conflict(
            "session identity does not match its directory",
        ));
    }
    let settings = rupu_runtime::session_settings::SessionSettings::read(&dir)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if settings.effort.is_some() {
        let scope: super::SettingsScope = serde_json::from_value(record.clone())
            .map_err(|_| ApiError::conflict("session configuration scope is missing or invalid"))?;
        let config = super::session_config(
            s,
            scope.project_root.as_deref(),
            scope.launch_dir.as_deref(),
            &scope.workspace_path,
        )?;
        settings.validate_with_config(&config)
    } else {
        // Tool inventory alone does not depend on a provider. Preserve useful
        // inspection and orchestration edits while unrelated config is broken.
        settings.validate()
    }
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let declared: Option<Vec<String>> = settings
        .tools
        .or(serde_json::from_value(record["agent_tools"].clone())
            .map_err(|e| ApiError::internal(e.to_string()))?);
    let mode = record["permission_mode"]
        .as_str()
        .and_then(|mode| rupu_tools::PermissionMode::parse(mode).ok())
        .unwrap_or(rupu_tools::PermissionMode::Readonly);
    let config = update
        .clone()
        .map(Ok)
        .unwrap_or_else(|| SessionOrchestration::read(&dir))
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let tools = inspect(
        config.enabled,
        declared.as_deref(),
        record["messaging"] != false,
        mode,
    )
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let config = if update.is_some() {
        config
            .save(&dir)
            .map_err(|e| ApiError::conflict(e.to_string()))?
    } else {
        config
    };
    Ok(Json(serde_json::json!({
        "session_id": id, "host_id": "local", "enabled": config.enabled, "revision": config.revision,
        "context_id": format!("session:{id}"), "applies": "next_turn", "execution": "turn_bound", "tools": tools,
        "permission_mode": mode.to_string(),
        "limits": [
            "Unfinished children checkpoint at turn end and resume on the next enabled turn; no background or time-based scheduler.",
            "No Agentiflow goal evaluator, envelope budget or aggregate flow coverage is attached.",
            "Availability describes configured services and grants. Provider credentials, child allowlists, depth and workflow inputs are checked on execution.",
            "Disabling suspends continuation and retains durable task and message records; active turns keep their snapshot."
        ]
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    struct NoLaunch;
    #[async_trait::async_trait]
    impl crate::launcher::RunLauncher for NoLaunch {
        async fn launch(
            &self,
            _: crate::launcher::LaunchRequest,
        ) -> Result<String, crate::launcher::LaunchError> {
            unreachable!("configuration never launches work")
        }
    }
    fn fixture() -> (tempfile::TempDir, AppState) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions/ses_test");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("session.json"),
            r#"{"session_id":"ses_test","agent_tools":[],"permission_mode":"readonly"}"#,
        )
        .unwrap();
        let state = AppState::new(tmp.path().into(), rupu_config::PricingConfig::default());
        (tmp, state)
    }
    #[test]
    fn config_and_host_guards() {
        let (tmp, s) = fixture();
        let initial = response(&s, "ses_test", None, None).unwrap().0;
        assert_eq!(initial["revision"], 0);
        assert_eq!(initial["context_id"], "session:ses_test");
        assert!(!tmp
            .path()
            .join("sessions/ses_test/orchestration.json")
            .exists());
        assert_eq!(
            response(
                &s,
                "ses_test",
                None,
                Some(SessionOrchestration {
                    revision: 0,
                    enabled: true
                })
            )
            .unwrap_err()
            .0,
            axum::http::StatusCode::NOT_IMPLEMENTED
        );
        assert!(!tmp
            .path()
            .join("sessions/ses_test/orchestration.json")
            .exists());
        let s = s.with_launcher(Some(std::sync::Arc::new(NoLaunch)));
        let save = SessionOrchestration {
            revision: 0,
            enabled: true,
        };
        assert_eq!(
            response(&s, "ses_test", Some("remote"), Some(save.clone()))
                .unwrap_err()
                .0,
            axum::http::StatusCode::NOT_IMPLEMENTED
        );
        assert_eq!(
            response(&s, "ses_test", None, Some(save.clone()))
                .unwrap()
                .0["revision"],
            1
        );
        assert_eq!(
            response(&s, "ses_test", None, Some(save)).unwrap_err().0,
            axum::http::StatusCode::CONFLICT
        );
        assert!(response(&s, "../ses_test", None, None).is_err());
        assert!(response(&s, "missing", None, None).is_err());
    }
    #[test]
    fn archived_and_mismatched_sessions_are_refused_without_writes() {
        let (tmp, s) = fixture();
        let s = s.with_launcher(Some(std::sync::Arc::new(NoLaunch)));
        let dir = tmp.path().join("sessions/ses_test");
        std::fs::write(dir.join("session.json"), r#"{"session_id":"ses_other"}"#).unwrap();
        assert_eq!(
            response(
                &s,
                "ses_test",
                None,
                Some(SessionOrchestration {
                    revision: 0,
                    enabled: true
                })
            )
            .unwrap_err()
            .0,
            axum::http::StatusCode::CONFLICT
        );
        std::fs::create_dir_all(tmp.path().join("sessions-archive")).unwrap();
        std::fs::rename(&dir, tmp.path().join("sessions-archive/ses_test")).unwrap();
        assert_eq!(
            response(&s, "ses_test", None, None).unwrap_err().0,
            axum::http::StatusCode::CONFLICT
        );
        assert!(!tmp
            .path()
            .join("sessions-archive/ses_test/orchestration.json")
            .exists());
    }

    #[tokio::test]
    async fn wire_rejects_unknown_fields() {
        use tower::ServiceExt;
        let (_tmp, s) = fixture();
        let response = crate::api::sessions::routes()
            .with_state(s)
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/sessions/ses_test/orchestration")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        r#"{"revision":0,"enabled":true,"flow_id":"unrelated"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[tokio::test]
    async fn account_effort_orchestration_get_and_put_use_recorded_project_scope() {
        use axum::{
            body::{to_bytes, Body},
            http::{Request, StatusCode},
        };
        use serde_json::{json, Value};
        use tower::ServiceExt;
        async fn request(s: AppState, method: &str, body: Value) -> (StatusCode, Value) {
            let response = crate::api::sessions::routes()
                .with_state(s)
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/api/sessions/ses_test/orchestration")
                        .header("content-type", "application/json")
                        .body(if method == "GET" {
                            Body::empty()
                        } else {
                            Body::from(body.to_string())
                        })
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }
        let (tmp, state) = fixture();
        let state = state.with_launcher(Some(std::sync::Arc::new(NoLaunch)));
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join(".rupu")).unwrap();
        std::fs::write(
            tmp.path().join("config.toml"),
            "[providers.review]\nkind='anthropic'\n",
        )
        .unwrap();
        let project_config = project.join(".rupu/config.toml");
        std::fs::write(&project_config, "[providers.review]\nkind='openai_codex'\n").unwrap();
        let dir = tmp.path().join("sessions/ses_test");
        let record = serde_json::to_vec(&json!({"session_id":"ses_test","agent_tools":[],"permission_mode":"readonly","workspace_path":project,"project_root":project,"launch_dir":project})).unwrap();
        std::fs::write(dir.join("session.json"), &record).unwrap();
        let settings = serde_json::to_vec(&json!({"revision":4,"provider":"review","model":"gpt-6.1-sol","effort":"high","tools":null})).unwrap();
        std::fs::write(dir.join("settings.json"), &settings).unwrap();
        let (status, body) = request(state.clone(), "GET", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["revision"], 0);
        let (status, body) =
            request(state.clone(), "PUT", json!({"revision":0,"enabled":true})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["revision"], 1);
        assert_eq!(std::fs::read(dir.join("session.json")).unwrap(), record);
        assert_eq!(std::fs::read(dir.join("settings.json")).unwrap(), settings);
        let orchestration = std::fs::read(dir.join("orchestration.json")).unwrap();
        std::fs::write(&project_config, "invalid=[").unwrap();
        assert_eq!(
            request(state.clone(), "GET", Value::Null).await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            request(state.clone(), "PUT", json!({"revision":1,"enabled":false}))
                .await
                .0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            std::fs::read(dir.join("orchestration.json")).unwrap(),
            orchestration
        );
        // Without effort, inspecting/editing orchestration remains independent
        // of the broken provider config, as it was before account support.
        std::fs::write(dir.join("settings.json"), b"{}").unwrap();
        assert_eq!(
            request(state.clone(), "GET", Value::Null).await.0,
            StatusCode::OK
        );
        assert_eq!(
            request(state, "PUT", json!({"revision":1,"enabled":false}))
                .await
                .0,
            StatusCode::OK
        );
    }
}
