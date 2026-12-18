use super::*;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path, sync::Arc};
use tower::ServiceExt;

const SESSION: &str = "ses_capabilities";

#[tokio::test]
async fn mcp_capabilities_use_the_same_readonly_routes_and_forward_query_guards() {
    use rupu_mcp::{CallCx, ToolResult, ToolSource};

    let (tmp, state, workspace) = fixture();
    install(&state.global_dir, "rupu-session-operations");
    let before = tree(tmp.path());
    let source = crate::mcp::operator_source::OperatorSource::new(crate::mcp::guarded(
        routes().with_state(state.clone()),
    ));
    for (name, id, path) in [
        (
            "projects.session_capabilities",
            workspace.as_str(),
            format!("/api/projects/{workspace}/session-capabilities?host=local&skill_preset=none"),
        ),
        (
            "sessions.capabilities",
            SESSION,
            format!("/api/sessions/{SESSION}/capabilities?host=local"),
        ),
    ] {
        let mut args = json!({"id": id, "host": "local"});
        if name.starts_with("projects.") {
            args["skill_preset"] = json!("none");
        }
        let result = source.call(name, args, &CallCx::default()).await.unwrap();
        let ToolResult::Json(value) = result else {
            panic!("{name}: {result:?}");
        };
        let (status, direct) = get(state.clone(), &path).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value, direct);
        assert!(value["effective"].is_null());

        let refused = source
            .call(
                name,
                json!({"id": id, "host": "remote"}),
                &CallCx::default(),
            )
            .await
            .unwrap();
        assert!(matches!(refused, ToolResult::Error(_)), "{refused:?}");
    }
    let invalid = source
        .call(
            "projects.session_capabilities",
            json!({"id": workspace, "skill_preset": "unknown"}),
            &CallCx::default(),
        )
        .await
        .unwrap();
    assert!(matches!(invalid, ToolResult::Error(_)), "{invalid:?}");
    assert_eq!(tree(tmp.path()), before);
}

struct NoLaunch;
#[async_trait::async_trait]
impl crate::launcher::RunLauncher for NoLaunch {
    async fn launch(
        &self,
        _: crate::launcher::LaunchRequest,
    ) -> Result<String, crate::launcher::LaunchError> {
        panic!("capability reads must never launch work")
    }
}

struct NoStart;
#[async_trait::async_trait]
impl crate::session_starter::SessionStarter for NoStart {
    async fn start(
        &self,
        _: crate::session_starter::SessionStartRequest,
    ) -> Result<String, crate::session_starter::SessionStartError> {
        panic!("capability reads must never start a session")
    }
}

fn fixture() -> (tempfile::TempDir, AppState, String) {
    let tmp = tempfile::tempdir().unwrap();
    let global = tmp.path().join("global");
    let project = tmp.path().join("project");
    fs::create_dir_all(&global).unwrap();
    fs::create_dir_all(&project).unwrap();
    let workspace = rupu_workspace::register(
        &rupu_workspace::WorkspaceStore {
            root: global.join("workspaces"),
        },
        &project,
    )
    .unwrap();
    let dir = global.join("sessions").join(SESSION);
    fs::create_dir_all(&dir).unwrap();
    write_json(
        &dir.join("session.json"),
        &json!({
            "version": 4, "session_id": SESSION, "agent_name": "rupu-session",
            "builtin_harness": true, "provider_name": "fixture-provider", "model": "fixture-model",
            "agent_system_prompt": "private fixture instructions", "agent_tools": ["read_file"],
            "max_turns": 10, "permission_mode": "readonly", "no_stream": true,
            "workspace_id": workspace.id, "workspace_path": project, "project_root": project,
            "transcripts_dir": global.join("transcripts"),
            "created_at": "2026-11-06T00:00:00Z", "updated_at": "2026-11-06T00:00:00Z",
            "status": "idle", "message_history": [], "runs": []
        }),
    );
    // Invalid provider configuration is a negative control: read-only capability
    // inspection has no reason to parse config or resolve a provider.
    fs::write(global.join("config.toml"), "invalid = [").unwrap();
    let state = AppState::new(global, rupu_config::PricingConfig::default());
    (tmp, state, workspace.id)
}

fn session_dir(state: &AppState) -> PathBuf {
    state.global_dir.join("sessions").join(SESSION)
}

fn write_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn edit_record(state: &AppState, change: impl FnOnce(&mut Value)) {
    let path = session_dir(state).join("session.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    change(&mut record);
    write_json(&path, &record);
}

fn install(root: &Path, name: &str) {
    let dir = root.join("skills").join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: Fixture skill.\n---\nFixture instructions.\n"),
    )
    .unwrap();
}

/// Include directory names as well as bytes, so accidental lock files and
/// empty state directories are observable read-only violations.
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn collect(root: &Path, here: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(here).unwrap() {
            let path = entry.unwrap().path();
            let key = path.strip_prefix(root).unwrap().to_path_buf();
            if path.is_dir() {
                out.insert(key, None);
                collect(root, &path, out);
            } else {
                out.insert(key, Some(fs::read(path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    collect(root, root, &mut out);
    out
}

async fn get(state: AppState, path: &str) -> (StatusCode, Value) {
    let response = routes()
        .with_state(state)
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1_048_576)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn observed(state: &AppState, workspace: &str) -> Value {
    edit_record(state, |record| {
        record["last_run_id"] = json!("run_first");
        record["runs"] = json!([{
            "run_id": "run_first", "prompt": "fixture turn",
            "transcript_path": "unused-fixture-transcript.jsonl",
            "started_at": "2026-11-06T00:00:00Z"
        }]);
    });
    json!({
        "schema_version": 1, "session_id": SESSION, "workspace_id": workspace,
        "settings_revision": 0, "orchestration_revision": 0,
        "effective": {
            "schema_version": 1, "run_id": "run_first", "agent": "rupu-session",
            "provider": "fixture-provider", "model": "fixture-model",
            "observed_at": "2026-11-06T00:00:00Z", "applies": "assembled_turn",
            "permission_mode": "readonly", "approval_channel_available": false,
            "tools": [], "skills": [], "connectors": [], "limitations": ["Fixture observation only."]
        }
    })
}

#[tokio::test]
async fn planning_is_readonly_explicit_and_unassembled_on_a_readonly_deployment() {
    let (tmp, state, workspace) = fixture();
    install(&state.global_dir, "coverage-assets");
    install(&state.global_dir, "unrelated");
    install(&tmp.path().join("project/.rupu"), "finding-report");
    let before = tree(tmp.path());
    for state in [
        state.clone(),
        state
            .with_launcher(Some(Arc::new(NoLaunch)))
            .with_session_starter(Some(Arc::new(NoStart))),
    ] {
        let (status, response) = get(
            state,
            &format!("/api/projects/{workspace}/session-capabilities?host=local"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["schema_version"], 1);
        assert_eq!(response["workspace_id"], workspace);
        assert_eq!(response["preset"]["id"], "rupu-session-v1");
        assert_eq!(response["preset"]["enabled"], true);
        assert_eq!(
            response["skills"]["defaults"],
            json!(["global:coverage-assets"])
        );
        assert_eq!(response["skills"]["preload_defaults"], json!([]));
        assert_eq!(response["skills"]["selected"].as_array().unwrap().len(), 1);
        assert_eq!(
            response["declared_tools"],
            json!(rupu_agent::builtin::session_agent().tools.map(|tools| tools
                .into_iter()
                .filter(|name| !name.starts_with("project.notes."))
                .collect::<Vec<_>>()))
        );
        assert_eq!(response["permission_mode"], "readonly");
        assert_eq!(response["applies"], "new_session");
        assert!(response["effective"].is_null());
        assert!(response.get("provider").is_none());
        assert!(response.get("services").is_none());
    }
    assert_eq!(tree(tmp.path()), before);
}

#[tokio::test]
async fn planning_opt_out_and_missing_skills_do_not_initialize_state() {
    let (tmp, state, workspace) = fixture();
    let before = tree(tmp.path());
    let path = format!("/api/projects/{workspace}/session-capabilities");
    let (status, response) = get(state.clone(), &path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["skills"]["selected"], json!([]));
    assert_eq!(response["skills"]["defaults"], json!([]));
    assert_eq!(response["skills"]["preload_defaults"], json!([]));
    assert_eq!(
        response["skills"]["diagnostics"].as_array().unwrap().len(),
        4
    );
    let (status, response) = get(state, &format!("{path}?skill_preset=none")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["preset"]["enabled"], false);
    assert_eq!(response["skills"]["selected"], json!([]));
    assert_eq!(response["skills"]["defaults"], json!([]));
    assert_eq!(response["skills"]["preload_defaults"], json!([]));
    assert_eq!(response["skills"]["diagnostics"], json!([]));
    assert_eq!(tree(tmp.path()), before);
}

#[tokio::test]
async fn planning_preloads_only_operating_instructions_without_granting_tools() {
    let (tmp, state, workspace) = fixture();
    for name in [
        "coverage-assets",
        "finding-report",
        "rupu-session-operations",
        "work-units",
    ] {
        install(&state.global_dir, name);
    }
    let before = tree(tmp.path());
    let path = format!("/api/projects/{workspace}/session-capabilities");
    let (status, response) = get(state.clone(), &path).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(
        response["skills"]["defaults"],
        json!([
            "global:coverage-assets",
            "global:finding-report",
            "global:rupu-session-operations",
            "global:work-units"
        ])
    );
    assert_eq!(
        response["skills"]["preload_defaults"],
        json!(["global:rupu-session-operations"])
    );
    let selected = response["skills"]["selected"].as_array().unwrap();
    assert_eq!(selected.len(), 4);
    for skill in selected {
        assert_eq!(skill["layer"], "global");
        if skill["name"] == "rupu-session-operations" {
            assert_eq!(skill["indexed"], false);
            assert_eq!(skill["preload"], true);
            assert_eq!(skill["content_hash"].as_str().unwrap().len(), 64);
        } else {
            assert_eq!(skill["indexed"], true);
            assert_eq!(skill["preload"], false);
            assert!(skill.get("content_hash").is_none());
        }
    }
    assert_eq!(
        response["declared_tools"],
        json!(rupu_agent::builtin::session_agent().tools.map(|tools| tools
            .into_iter()
            .filter(|name| !name.starts_with("project.notes."))
            .collect::<Vec<_>>()))
    );
    assert!(response["effective"].is_null());
    let (status, disabled) = get(state, &format!("{path}?skill_preset=none")).await;
    assert_eq!(status, StatusCode::OK, "{disabled}");
    assert_eq!(disabled["skills"]["selected"], json!([]));
    assert_eq!(disabled["skills"]["defaults"], json!([]));
    assert_eq!(disabled["skills"]["preload_defaults"], json!([]));
    assert_eq!(disabled["declared_tools"], response["declared_tools"]);
    assert_eq!(tree(tmp.path()), before);
}

#[tokio::test]
async fn zero_turn_legacy_session_has_no_effective_evidence_or_implied_preset() {
    let (tmp, state, workspace) = fixture();
    install(&state.global_dir, "coverage-assets");
    let before = tree(tmp.path());
    let (status, response) = get(state, &format!("/api/sessions/{SESSION}/capabilities")).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["workspace_id"], workspace);
    assert!(response["preset"].is_null());
    assert_eq!(response["preset_diagnostics"], json!([]));
    assert_eq!(response["skills"]["entries"], json!([]));
    assert!(response["effective"].is_null());
    assert!(response["effective_settings_revision"].is_null());
    assert!(response["effective_orchestration_revision"].is_null());
    assert_eq!(response["effective_current"], false);
    assert!(response["effective_notice"]
        .as_str()
        .unwrap()
        .contains("unobserved"));
    assert!(response.get("message_history").is_none());
    assert!(response.get("agent_system_prompt").is_none());
    assert_eq!(tree(tmp.path()), before);
}

#[tokio::test]
async fn frozen_selection_never_expands_and_reports_changed_and_removed_members() {
    let (tmp, state, _workspace) = fixture();
    install(&state.global_dir, "coverage-assets");
    let plan = session_skill_preset::plan(
        &LayerDirs::for_layers(&state.global_dir, None),
        true,
        &[],
        &[],
    )
    .unwrap();
    edit_record(&state, |record| {
        record["skill_index"] = json!(plan.selected);
        record["skill_preset"] = json!(plan.preset);
        record["skill_preset_diagnostics"] = json!(plan.diagnostics);
    });
    install(&state.global_dir, "finding-report");
    let skill = state.global_dir.join("skills/coverage-assets/SKILL.md");
    let mut text = fs::read_to_string(&skill).unwrap();
    text.push_str("Changed instructions.\n");
    fs::write(&skill, text).unwrap();
    let before = tree(tmp.path());
    let path = format!("/api/sessions/{SESSION}/capabilities");
    let (status, response) = get(state.clone(), &path).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["skills"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(
        response["skills"]["entries"][0]["entry"],
        "global:coverage-assets"
    );
    assert_eq!(response["skills"]["entries"][0]["changed"], true);
    assert_eq!(response["skills"]["ready"], true);
    assert_eq!(response["preset_diagnostics"].as_array().unwrap().len(), 3);
    assert!(
        response["preset_diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| {
                diagnostic["entry"] == "global:finding-report"
                    && diagnostic["code"] == "not_installed"
            }),
        "creation-time diagnostics remain frozen after later installation"
    );
    assert_eq!(tree(tmp.path()), before);
    fs::remove_dir_all(skill.parent().unwrap()).unwrap();
    let (status, response) = get(state, &path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["skills"]["ready"], false);
    assert_eq!(response["skills"]["entries"][0]["missing"], "removed");
    assert_eq!(response["skills"]["entries"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn archived_session_reads_its_own_empty_tool_override_and_revisions() {
    let (tmp, state, _workspace) = fixture();
    write_json(
        &session_dir(&state).join("settings.json"),
        &json!({"revision":7,"tools":[]}),
    );
    write_json(
        &session_dir(&state).join("orchestration.json"),
        &json!({"revision":3,"enabled":true}),
    );
    let archive = state.global_dir.join("sessions-archive");
    fs::create_dir_all(&archive).unwrap();
    fs::rename(session_dir(&state), archive.join(SESSION)).unwrap();
    let before = tree(tmp.path());
    let (status, response) = get(state, &format!("/api/sessions/{SESSION}/capabilities")).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["archived"], true);
    assert_eq!(response["declared_tools"], json!([]));
    assert_eq!(response["settings_revision"], 7);
    assert_eq!(response["orchestration_revision"], 3);
    assert!(response["effective"].is_null());
    assert_eq!(tree(tmp.path()), before);
}

#[tokio::test]
async fn current_snapshot_requires_exact_turn_and_both_revisions() {
    let (tmp, state, workspace) = fixture();
    let snapshot = observed(&state, &workspace);
    write_json(&session_dir(&state).join("capabilities.json"), &snapshot);
    let before = tree(tmp.path());
    let path = format!("/api/sessions/{SESSION}/capabilities");
    let (status, response) = get(state.clone(), &path).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["effective"], snapshot["effective"]);
    assert_eq!(response["effective_current"], true);
    assert_eq!(response["effective_settings_revision"], 0);
    assert_eq!(response["effective_orchestration_revision"], 0);
    assert_eq!(tree(tmp.path()), before);
    for (file, value) in [
        ("settings.json", json!({"revision": 1, "tools": []})),
        (
            "orchestration.json",
            json!({"revision": 1, "enabled": false}),
        ),
    ] {
        write_json(&session_dir(&state).join(file), &value);
        let (status, response) = get(state.clone(), &path).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["effective_current"], false);
        assert_eq!(response["effective"], snapshot["effective"]);
        assert!(response["effective_notice"]
            .as_str()
            .unwrap()
            .contains("historical"));
        fs::remove_file(session_dir(&state).join(file)).unwrap();
    }
    edit_record(&state, |record| {
        record["active_run_id"] = json!("run_second")
    });
    let (_, response) = get(state, &path).await;
    assert_eq!(
        response["effective_current"], false,
        "active turn takes precedence over last turn"
    );
}

#[tokio::test]
async fn foreign_corrupt_partial_and_future_snapshots_are_refused_without_writes() {
    let (tmp, state, workspace) = fixture();
    let baseline = observed(&state, &workspace);
    let path = format!("/api/sessions/{SESSION}/capabilities");
    for (pointer, value) in [
        ("/session_id", json!("ses_foreign")),
        ("/workspace_id", json!("ws_foreign")),
        ("/schema_version", json!(2)),
        ("/effective/schema_version", json!(2)),
        ("/effective/run_id", json!("run_foreign")),
        ("/effective/applies", json!("next_turn")),
        ("/settings_revision", json!(null)),
    ] {
        let mut snapshot = baseline.clone();
        *snapshot.pointer_mut(pointer).unwrap() = value;
        write_json(&session_dir(&state).join("capabilities.json"), &snapshot);
        let before = tree(tmp.path());
        let (status, response) = get(state.clone(), &path).await;
        assert_eq!(status, StatusCode::CONFLICT, "{pointer}: {response}");
        assert!(response.get("effective").is_none());
        assert_eq!(tree(tmp.path()), before);
    }
    for snapshot in [json!({}), json!({"effective": baseline["effective"]}), {
        let mut snapshot = baseline.clone();
        snapshot["unknown"] = json!(true);
        snapshot
    }] {
        write_json(&session_dir(&state).join("capabilities.json"), &snapshot);
        assert_eq!(get(state.clone(), &path).await.0, StatusCode::CONFLICT);
    }
    fs::write(session_dir(&state).join("capabilities.json"), "{").unwrap();
    assert_eq!(get(state, &path).await.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn query_host_identity_version_and_missing_guards_are_readonly() {
    let (tmp, state, workspace) = fixture();
    let before = tree(tmp.path());
    let project = format!("/api/projects/{workspace}/session-capabilities");
    let session = format!("/api/sessions/{SESSION}/capabilities");
    for route in [&project, &session] {
        for suffix in ["?host=remote", "?host=", "?host=unknown"] {
            assert_eq!(
                get(state.clone(), &format!("{route}{suffix}")).await.0,
                StatusCode::NOT_IMPLEMENTED
            );
        }
        assert_eq!(
            get(state.clone(), &format!("{route}?unknown=true")).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    for preset in ["future-preset", "*", "global:*"] {
        assert_eq!(
            get(state.clone(), &format!("{project}?skill_preset={preset}"))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        get(state.clone(), &format!("{session}?skill_preset=none"))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get(state.clone(), "/api/sessions/ses_missing/capabilities")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(
            state.clone(),
            "/api/projects/ws_missing/session-capabilities"
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(tree(tmp.path()), before);
    for (field, value) in [
        ("session_id", json!("ses_other")),
        ("version", json!(SessionRecord::VERSION + 1)),
    ] {
        edit_record(&state, |record| record[field] = value);
        let before = tree(tmp.path());
        assert_eq!(get(state.clone(), &session).await.0, StatusCode::CONFLICT);
        assert_eq!(tree(tmp.path()), before);
        edit_record(&state, |record| record["session_id"] = json!(SESSION));
    }
}

#[tokio::test]
async fn duplicate_active_and_archived_identity_is_ambiguous() {
    let (tmp, state, _workspace) = fixture();
    let archive = state.global_dir.join("sessions-archive").join(SESSION);
    fs::create_dir_all(&archive).unwrap();
    fs::copy(
        session_dir(&state).join("session.json"),
        archive.join("session.json"),
    )
    .unwrap();
    let before = tree(tmp.path());
    assert_eq!(
        get(state, &format!("/api/sessions/{SESSION}/capabilities"))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(tree(tmp.path()), before);
}

#[tokio::test]
async fn full_preset_inventory_is_exact_and_read_only_without_a_launcher() {
    let (tmp, state, workspace) = fixture();
    install(&state.global_dir, "code-review");
    install(&state.global_dir, "rupu-session-operations");
    install(&state.global_dir, "unrelated");
    let before = tree(tmp.path());
    let (status, body) = get(
        state.clone(),
        &format!(
            "/api/projects/{workspace}/session-capabilities?skill_preset=rupu-session-full-v1"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["preset"]["id"], "rupu-session-full-v1");
    assert_eq!(
        body["skills"]["inventory"]["expected_entries"]
            .as_array()
            .unwrap()
            .len(),
        110
    );
    assert_eq!(body["skills"]["selected"].as_array().unwrap().len(), 2);
    assert_eq!(body["skills"]["diagnostics"].as_array().unwrap().len(), 108);
    assert!(body["effective"].is_null());
    {
        use rupu_mcp::{CallCx, ToolResult, ToolSource};
        let source = crate::mcp::operator_source::OperatorSource::new(crate::mcp::guarded(
            routes().with_state(state.clone()),
        ));
        let response = source
            .call(
                "projects.session_capabilities",
                json!({"id": workspace, "skill_preset": "rupu-session-full-v1"}),
                &CallCx::default(),
            )
            .await
            .unwrap();
        let ToolResult::Json(value) = response else {
            panic!("unexpected MCP response");
        };
        assert_eq!(value, body);
    }
    let (_, legacy) = get(
        state,
        &format!("/api/projects/{workspace}/session-capabilities"),
    )
    .await;
    assert_eq!(legacy["preset"]["id"], "rupu-session-v1");
    assert_eq!(legacy["declared_tools"], body["declared_tools"]);
    assert_eq!(tree(tmp.path()), before);
}

#[tokio::test]
async fn tool_preset_provenance_is_gated_and_never_replaces_frozen_or_empty_declarations() {
    struct ScopedStarter;
    #[async_trait::async_trait]
    impl crate::session_starter::SessionStarter for ScopedStarter {
        fn supports_session_scoped_reads(&self) -> bool {
            true
        }
        async fn start(
            &self,
            _: crate::session_starter::SessionStartRequest,
        ) -> Result<String, crate::session_starter::SessionStartError> {
            panic!("capability projection must not launch")
        }
    }
    let (tmp, state, workspace) = fixture();
    let project_path = format!("/api/projects/{workspace}/session-capabilities?host=local");
    let (_, unsupported) = get(state.clone(), &project_path).await;
    assert!(unsupported["builtin_tools_preset"].is_null());
    assert!(unsupported["scoped_reads_version"].is_null());
    let supported = state
        .clone()
        .with_session_starter(Some(Arc::new(ScopedStarter)));
    let (_, planned) = get(supported, &project_path).await;
    assert_eq!(planned["scoped_reads_version"], json!(1));
    assert_eq!(planned["builtin_tools_preset"], "rupu-session-tools-v2");
    assert_eq!(
        planned["declared_tools"],
        serde_json::to_value(rupu_agent::builtin::session_agent().tools.map(|tools| {
            tools
                .into_iter()
                .filter(|name| !name.starts_with("project.notes."))
                .collect::<Vec<_>>()
        }))
        .unwrap()
    );
    let session_path = format!("/api/sessions/{SESSION}/capabilities?host=local");
    let (_, legacy) = get(state.clone(), &session_path).await;
    assert!(legacy["builtin_tools_preset"].is_null());
    assert!(legacy["scoped_reads_version"].is_null());
    assert_eq!(legacy["declared_tools"], json!(["read_file"]));
    edit_record(&state, |record| {
        record["version"] = json!(6);
        record["builtin_tools_preset"] = json!(rupu_agent::builtin::SESSION_TOOLS_PRESET);
        record["scoped_reads_version"] = json!(1);
    });
    SessionSettings {
        tools: Some(Vec::new()),
        ..Default::default()
    }
    .save(&session_dir(&state))
    .unwrap();
    let before = tree(tmp.path());
    let (_, current) = get(state.clone(), &session_path).await;
    assert_eq!(current["scoped_reads_version"], json!(1));
    assert_eq!(
        current["builtin_tools_preset"],
        rupu_agent::builtin::SESSION_TOOLS_PRESET
    );
    assert_eq!(current["declared_tools"], json!([]));
    assert!(current["effective"].is_null());
    assert_eq!(tree(tmp.path()), before);
}

#[tokio::test]
async fn account_effort_capability_read_uses_project_kind_without_changing_recorded_settings() {
    let (_tmp, state, _) = fixture();
    fs::write(
        state.global_dir.join("config.toml"),
        "[providers.review]\nkind='anthropic'\n",
    )
    .unwrap();
    let record: Value =
        serde_json::from_slice(&fs::read(session_dir(&state).join("session.json")).unwrap())
            .unwrap();
    let project = PathBuf::from(record["project_root"].as_str().unwrap());
    fs::create_dir_all(project.join(".rupu")).unwrap();
    let path = project.join(".rupu/config.toml");
    fs::write(&path, "[providers.review]\nkind='openai_codex'\n").unwrap();
    write_json(
        &session_dir(&state).join("settings.json"),
        &json!({"revision":3,"provider":"review","model":"gpt-6.1-sol","effort":"high","tools":null}),
    );
    let before = tree(&state.global_dir);
    let (status, body) = get(
        state.clone(),
        &format!("/api/sessions/{SESSION}/capabilities"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["settings_revision"], 3);
    assert_eq!(tree(&state.global_dir), before);
    fs::write(path, "invalid=[").unwrap();
    let (status, _) = get(state, &format!("/api/sessions/{SESSION}/capabilities")).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn project_note_retrieval_plan_requires_an_actual_supporting_worker() {
    struct NotesStarter;
    #[async_trait::async_trait]
    impl crate::session_starter::SessionStarter for NotesStarter {
        fn supports_session_scoped_reads(&self) -> bool {
            true
        }
        fn supports_session_project_note_reads(&self) -> bool {
            true
        }
        async fn start(
            &self,
            _: crate::session_starter::SessionStartRequest,
        ) -> Result<String, crate::session_starter::SessionStartError> {
            panic!("capability planning never starts a session")
        }
    }
    let (_tmp, state, workspace) = fixture();
    let path = format!("/api/projects/{workspace}/session-capabilities?host=local");
    let (_, unsupported) = get(state.clone(), &path).await;
    assert!(!unsupported["declared_tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| value
            .as_str()
            .is_some_and(|name| name.starts_with("project.notes."))));
    let supported = state.with_session_starter(Some(Arc::new(NotesStarter)));
    let (_, body) = get(supported, &path).await;
    assert_eq!(body["scoped_reads_version"], 2);
    assert_eq!(
        body["builtin_tools_preset"],
        rupu_agent::builtin::SESSION_TOOLS_PRESET
    );
    for name in ["project.notes.list", "project.notes.read"] {
        assert!(body["declared_tools"]
            .as_array()
            .unwrap()
            .contains(&json!(name)));
    }
}
