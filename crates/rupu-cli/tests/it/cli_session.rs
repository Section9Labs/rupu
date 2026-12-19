//! End-to-end tests for `rupu session ...` surfaces backed by persisted session state.
//!
//! These tests mutate process-global state (`RUPU_HOME`, cwd). Hold
//! `ENV_LOCK` for the whole body of every test to serialize them.

use assert_cmd::Command;
use chrono::Utc;
use predicates::prelude::*;
use rupu_transcript::{Event, JsonlWriter, RunMode, RunStatus};
use serde::Serialize;
use tokio::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::const_new(());
const NEWER_SESSION_VERSION: u32 = rupu_runtime::sessions::SessionRecord::VERSION + 1;

#[derive(Serialize)]
struct TestRun {
    run_id: String,
    prompt: String,
    transcript_path: String,
    started_at: String,
    completed_at: Option<String>,
    status: Option<String>,
    total_tokens_in: u64,
    total_tokens_out: u64,
    duration_ms: u64,
    pid: Option<u32>,
    error: Option<String>,
}

#[derive(Serialize)]
struct TestSession {
    version: u32,
    session_id: String,
    agent_name: String,
    description: String,
    provider_name: String,
    auth_mode: String,
    model: String,
    agent_system_prompt: String,
    agent_tools: Vec<String>,
    max_turns: u32,
    permission_mode: String,
    no_stream: bool,
    workspace_id: String,
    workspace_path: String,
    project_root: String,
    transcripts_dir: String,
    repo_ref: String,
    issue_ref: String,
    target: String,
    workspace_strategy: String,
    created_at: String,
    updated_at: String,
    status: String,
    active_run_id: Option<String>,
    active_transcript_path: Option<String>,
    active_pid: Option<u32>,
    last_run_id: String,
    last_transcript_path: String,
    last_error: Option<String>,
    total_turns: u32,
    total_tokens_in: u64,
    total_tokens_out: u64,
    message_history: Vec<serde_json::Value>,
    runs: Vec<TestRun>,
}

fn write_session(
    home: &std::path::Path,
    session_id: &str,
    status: &str,
    active_pid: Option<u32>,
    archived: bool,
) {
    let repo_root = home.parent().unwrap().join("repo");
    let transcripts_dir = repo_root.join(".rupu/transcripts");
    std::fs::create_dir_all(&transcripts_dir).unwrap();
    let archived_transcripts_dir = transcripts_dir.join("archive");
    std::fs::create_dir_all(&archived_transcripts_dir).unwrap();
    let root_dir = if archived {
        "sessions-archive"
    } else {
        "sessions"
    };
    let dir = home.join(root_dir).join(session_id);
    std::fs::create_dir_all(&dir).unwrap();
    let now = Utc::now().to_rfc3339();
    let prev_transcript_path = if archived {
        archived_transcripts_dir.join("run_prev123.jsonl")
    } else {
        transcripts_dir.join("run_prev123.jsonl")
    };
    write_transcript_file(
        &prev_transcript_path,
        "run_prev123",
        "repo summary SENTINELBODY",
    );
    let live_transcript_path = if archived {
        archived_transcripts_dir.join("run_live123.jsonl")
    } else {
        transcripts_dir.join("run_live123.jsonl")
    };
    if status == "running" {
        write_transcript_file(&live_transcript_path, "run_live123", "live summary");
    }
    let active_run_id = if status == "running" {
        Some("run_live123".to_string())
    } else {
        None
    };
    let active_transcript_path = if status == "running" {
        Some(live_transcript_path.display().to_string())
    } else {
        None
    };
    let payload = TestSession {
        version: 1,
        session_id: session_id.to_string(),
        agent_name: "issue-reader".into(),
        description: "Persistent issue reader".into(),
        provider_name: "anthropic".into(),
        auth_mode: "api-key".into(),
        model: "claude-sonnet-4-6".into(),
        agent_system_prompt: "You are a test agent.".into(),
        agent_tools: vec!["read_file".into()],
        max_turns: 50,
        permission_mode: "bypass".into(),
        no_stream: false,
        workspace_id: "ws_test".into(),
        workspace_path: repo_root.display().to_string(),
        project_root: repo_root.display().to_string(),
        transcripts_dir: transcripts_dir.display().to_string(),
        repo_ref: "github:Section9Labs/rupu".into(),
        issue_ref: "github:Section9Labs/rupu/issues/42".into(),
        target: "github:Section9Labs/rupu/issues/42".into(),
        workspace_strategy: "direct_checkout".into(),
        created_at: now.clone(),
        updated_at: now.clone(),
        status: status.into(),
        active_run_id,
        active_transcript_path,
        active_pid,
        last_run_id: "run_prev123".into(),
        last_transcript_path: prev_transcript_path.display().to_string(),
        last_error: None,
        total_turns: 3,
        total_tokens_in: 120,
        total_tokens_out: 45,
        message_history: Vec::new(),
        runs: vec![TestRun {
            run_id: "run_prev123".into(),
            prompt: "Summarize the issue.".into(),
            transcript_path: prev_transcript_path.display().to_string(),
            started_at: now.clone(),
            completed_at: Some(now),
            status: Some("ok".into()),
            total_tokens_in: 100,
            total_tokens_out: 40,
            duration_ms: 1234,
            pid: None,
            error: None,
        }],
    };
    std::fs::write(
        dir.join("session.json"),
        serde_json::to_vec_pretty(&payload).unwrap(),
    )
    .unwrap();
}

fn write_transcript_file(path: &std::path::Path, run_id: &str, assistant_content: &str) {
    let mut writer = JsonlWriter::create(path).unwrap();
    writer
        .write(&Event::RunStart {
            run_id: run_id.to_string(),
            workspace_id: "ws_test".into(),
            agent: "issue-reader".into(),
            provider: "anthropic".into(),
            model: "claude-sonnet-4-6".into(),
            started_at: Utc::now(),
            mode: RunMode::Bypass,
            schema: None,
            system_prompt: None,
            codename: None,
            customer: None,
            launch_skills: Vec::new(),
            launch_preload_skills: Vec::new(),
            launch_args: Vec::new(),
        })
        .unwrap();
    writer.write(&Event::TurnStart { turn_idx: 0 }).unwrap();
    writer
        .write(&Event::AssistantMessage {
            content: assistant_content.to_string(),
            thinking: None,
        })
        .unwrap();
    writer
        .write(&Event::RunComplete {
            run_id: run_id.to_string(),
            status: RunStatus::Ok,
            total_tokens: 123,
            duration_ms: 1234,
            error: None,
            outcome: None,
        })
        .unwrap();
    writer.flush().unwrap();
}

fn rewrite_session_updated_at(
    home: &std::path::Path,
    root: &str,
    session_id: &str,
    updated_at: &str,
) {
    let path = home.join(root).join(session_id).join("session.json");
    let mut payload: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    payload["updated_at"] = serde_json::Value::String(updated_at.to_string());
    std::fs::write(&path, serde_json::to_vec_pretty(&payload).unwrap()).unwrap();
}

#[tokio::test]
async fn session_list_supports_json_output() {
    let _guard = ENV_LOCK.lock().await;

    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_01", "idle", None, false);

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["--format", "json", "session", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"kind\": \"session_list\""))
        .stdout(predicate::str::contains("\"session_id\": \"ses_01\""));
}

#[tokio::test]
async fn session_list_survives_a_malformed_config_across_all_formats() {
    // C-1 regression guard: `list()` reads the layered config purely to
    // build `UiPrefs` for the human table, but (pre-fix) it propagated a
    // parse failure with `?` unconditionally — before `emit_collection`
    // even branches on format. A syntactically invalid config.toml took
    // down `--format json` and `--format csv` too, even though neither
    // format consumes `prefs` at all. All three invocations below must
    // exit 0 and produce valid output despite the malformed config.
    let _guard = ENV_LOCK.lock().await;

    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_cfgfail01", "idle", None, false);
    // Deliberately invalid TOML: an unterminated key-value assignment.
    std::fs::write(home.join("config.toml"), "default_model = \n[[[not toml").unwrap();

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["session", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("ses_cfgfail01"));

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["--format", "json", "session", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"kind\": \"session_list\""))
        .stdout(predicate::str::contains(
            "\"session_id\": \"ses_cfgfail01\"",
        ));

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["--format", "csv", "session", "list"])
        .assert()
        .success()
        // The codename column is additive: appended last, never shifting
        // the positional columns existing consumers read.
        .stdout(predicate::str::starts_with(
            "session_id,agent,scope,status,target,active_run_id,updated_at,codename\n",
        ))
        .stdout(predicate::str::contains("ses_cfgfail01"));
}

#[tokio::test]
async fn session_show_supports_json_output() {
    let _guard = ENV_LOCK.lock().await;

    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_show01", "idle", None, false);

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["--format", "json", "session", "show", "ses_show01"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"kind\": \"session_show\""))
        .stdout(predicate::str::contains("\"agent\": \"issue-reader\""))
        .stdout(predicate::str::contains("\"session_id\": \"ses_show01\""));
}

#[tokio::test]
async fn session_show_supports_focused_compact_and_full_views() {
    let _guard = ENV_LOCK.lock().await;

    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_show_view01", "idle", None, false);

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["session", "show", "ses_show_view01"])
        .assert()
        .success()
        .stdout(predicate::str::contains("session show"))
        .stdout(predicate::str::contains("runs  ·  recent turns"))
        .stdout(predicate::str::contains("SENTINELBODY").not());

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["session", "show", "ses_show_view01", "--view", "compact"])
        .assert()
        .success()
        .stdout(predicate::str::contains("·  compact"))
        .stdout(predicate::str::contains("transcript "))
        .stdout(predicate::str::contains("SENTINELBODY").not());

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["session", "show", "ses_show_view01", "--view", "full"])
        .assert()
        .success()
        .stdout(predicate::str::contains("·  full"))
        .stdout(predicate::str::contains("completed "))
        .stdout(predicate::str::contains("1234ms"))
        .stdout(predicate::str::contains("assistant"))
        .stdout(predicate::str::contains("SENTINELBODY"));
}

/// A session whose workspace's customer assignment can't be read is still
/// listed — without its customer keys — with one warning on stderr; stdout
/// stays valid JSON.
#[tokio::test]
async fn session_list_degrades_on_an_unreadable_assignment() {
    let _guard = ENV_LOCK.lock().await;

    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_01", "idle", None, false);
    write_session(&home, "ses_02", "idle", None, false);
    std::fs::create_dir_all(home.join("workspaces/ws_test.customer")).unwrap();

    let out = Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        .env_remove("RUPU_LOG")
        .current_dir(tmp.path())
        .args(["--format", "json", "session", "list"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let rows = report["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for r in rows {
        let r = r.as_object().unwrap();
        assert!(!r.contains_key("customer"), "{r:?}");
        assert!(!r.contains_key("customer_derived"), "{r:?}");
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.matches("listed without a customer").count(),
        1,
        "one warning: {stderr}"
    );
    assert!(stderr.contains("ws_test"), "names the workspace: {stderr}");
}

#[tokio::test]
async fn session_list_reconciles_stale_running_workers() {
    let _guard = ENV_LOCK.lock().await;

    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_stale01", "running", Some(999_999), false);

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["--format", "json", "session", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"status\": \"failed\""));

    let persisted: serde_json::Value = serde_json::from_slice(
        &std::fs::read(home.join("sessions/ses_stale01/session.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(persisted["status"], "failed");
    assert!(persisted["active_run_id"].is_null());
}

/// Marks `session_id`'s record as written by a newer rupu: a later version
/// and a field this rupu doesn't know. Returns the record's bytes.
fn make_newer(home: &std::path::Path, root: &str, session_id: &str) -> Vec<u8> {
    let path = home.join(root).join(session_id).join("session.json");
    let mut payload: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    payload["version"] = NEWER_SESSION_VERSION.into();
    payload["from_the_future"] = "kept".into();
    std::fs::write(&path, serde_json::to_vec_pretty(&payload).unwrap()).unwrap();
    std::fs::read(&path).unwrap()
}

/// A record a newer rupu wrote is listed, as that, with a warning, and
/// never written back: its stale worker is not reconciled.
#[tokio::test]
async fn session_list_shows_a_newer_record_and_never_writes_it() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_newer01", "running", Some(999_999), false);
    write_session(&home, "ses_current01", "idle", None, false);
    let before = make_newer(&home, "sessions", "ses_newer01");

    let out = Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["--format", "json", "session", "list"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let statuses: std::collections::BTreeMap<String, String> = report["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["session_id"].as_str().unwrap().to_owned(),
                r["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        statuses,
        [
            ("ses_current01".to_owned(), "idle".to_owned()),
            ("ses_newer01".to_owned(), "newer rupu".to_owned()),
        ]
        .into_iter()
        .collect()
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!(
            "session ses_newer01 was written by a newer rupu (record version {NEWER_SESSION_VERSION})"
        )),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read(home.join("sessions/ses_newer01/session.json")).unwrap(),
        before,
        "the record is never written"
    );
}

/// `session prune` leaves an archived record a newer rupu wrote alone: what
/// it owns may be named in fields this rupu doesn't know.
#[tokio::test]
async fn session_prune_skips_a_newer_record() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_newer02", "idle", None, true);
    rewrite_session_updated_at(
        &home,
        "sessions-archive",
        "ses_newer02",
        &(Utc::now() - chrono::Duration::days(45)).to_rfc3339(),
    );
    let before = make_newer(&home, "sessions-archive", "ses_newer02");

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args([
            "--format",
            "json",
            "session",
            "prune",
            "--older-than",
            "30d",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("ses_newer02").not())
        .stderr(predicate::str::contains(format!(
            "session ses_newer02 was written by a newer rupu (record version {NEWER_SESSION_VERSION})"
        )));
    assert_eq!(
        std::fs::read(home.join("sessions-archive/ses_newer02/session.json")).unwrap(),
        before
    );
}

#[tokio::test]
async fn session_archive_restore_round_trip_moves_owned_transcripts() {
    let _guard = ENV_LOCK.lock().await;

    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_archive01", "idle", None, false);
    let before: serde_json::Value = serde_json::from_slice(
        &std::fs::read(home.join("sessions/ses_archive01/session.json")).unwrap(),
    )
    .unwrap();
    assert!(before.get("archived_at").is_none());
    let archive_started = Utc::now();

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["session", "archive", "ses_archive01"])
        .assert()
        .success();

    let archived: serde_json::Value = serde_json::from_slice(
        &std::fs::read(home.join("sessions-archive/ses_archive01/session.json")).unwrap(),
    )
    .unwrap();
    let archived_at =
        chrono::DateTime::parse_from_rfc3339(archived["archived_at"].as_str().unwrap()).unwrap();
    assert!(archived_at >= archive_started);
    assert!(archived_at <= Utc::now());
    assert_eq!(archived["session_id"], before["session_id"]);
    assert!(!home.join("sessions/ses_archive01").is_dir());
    assert!(home
        .join("sessions-archive/ses_archive01/session.json")
        .is_file());
    assert!(tmp
        .path()
        .join("repo/.rupu/transcripts/archive/run_prev123.jsonl")
        .is_file());

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["--format", "json", "session", "list", "--archived"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "\"session_id\": \"ses_archive01\"",
        ))
        .stdout(predicate::str::contains("\"scope\": \"archived\""));

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["session", "restore", "ses_archive01"])
        .assert()
        .success();

    assert!(home.join("sessions/ses_archive01/session.json").is_file());
    let restored: serde_json::Value = serde_json::from_slice(
        &std::fs::read(home.join("sessions/ses_archive01/session.json")).unwrap(),
    )
    .unwrap();
    assert!(restored.get("archived_at").is_none());
    assert_eq!(restored["session_id"], before["session_id"]);
    assert!(tmp
        .path()
        .join("repo/.rupu/transcripts/run_prev123.jsonl")
        .is_file());
}

#[tokio::test]
async fn session_delete_requires_force_and_removes_files() {
    let _guard = ENV_LOCK.lock().await;

    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_delete01", "idle", None, false);

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["session", "delete", "ses_delete01"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("requires --force"));

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["session", "delete", "ses_delete01", "--force"])
        .assert()
        .success();

    assert!(!home.join("sessions/ses_delete01").exists());
    assert!(!tmp
        .path()
        .join("repo/.rupu/transcripts/run_prev123.jsonl")
        .exists());
}

#[tokio::test]
async fn session_delete_refuses_running_worker() {
    let _guard = ENV_LOCK.lock().await;

    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(
        &home,
        "ses_running01",
        "running",
        Some(std::process::id()),
        false,
    );

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["session", "delete", "ses_running01", "--force"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot delete session"));
}

#[tokio::test]
async fn session_prune_removes_archived_sessions_older_than_cutoff() {
    let _guard = ENV_LOCK.lock().await;

    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_old01", "idle", None, true);
    write_session(&home, "ses_new01", "idle", None, true);
    rewrite_session_updated_at(
        &home,
        "sessions-archive",
        "ses_old01",
        &(Utc::now() - chrono::Duration::days(45)).to_rfc3339(),
    );
    rewrite_session_updated_at(
        &home,
        "sessions-archive",
        "ses_new01",
        &(Utc::now() - chrono::Duration::days(2)).to_rfc3339(),
    );

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args([
            "--format",
            "json",
            "session",
            "prune",
            "--older-than",
            "30d",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"session_id\": \"ses_old01\""))
        .stdout(predicate::str::contains("\"action\": \"deleted\""));

    assert!(!home.join("sessions-archive/ses_old01").exists());
    assert!(home.join("sessions-archive/ses_new01").exists());
}

#[tokio::test]
async fn session_prune_dry_run_uses_config_default() {
    let _guard = ENV_LOCK.lock().await;

    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[storage]\narchived_session_retention = \"7d\"\n",
    )
    .unwrap();
    write_session(&home, "ses_cfg01", "idle", None, true);
    rewrite_session_updated_at(
        &home,
        "sessions-archive",
        "ses_cfg01",
        &(Utc::now() - chrono::Duration::days(10)).to_rfc3339(),
    );

    Command::cargo_bin("rupu")
        .unwrap()
        .env("RUPU_HOME", &home)
        // These assert on plain text. The binary honors FORCE_COLOR (correctly)
        // even through a pipe, so a developer shell exporting it would embed
        // ANSI in every assertion here.
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(tmp.path())
        .args(["--format", "json", "session", "prune", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"session_id\": \"ses_cfg01\""))
        .stdout(predicate::str::contains("\"action\": \"would_delete\""));

    assert!(home.join("sessions-archive/ses_cfg01").exists());
}

fn write_agent(home: &std::path::Path, name: &str, keys: &str) {
    let agents = home.join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join(format!("{name}.md")),
        format!("---\nname: {name}\nprovider: anthropic\nmodel: claude-sonnet-4-6\n{keys}\n---\nYou are a test agent.\n"),
    )
    .unwrap();
}

fn install_skill(home: &std::path::Path, name: &str) {
    let dir = home.join("skills").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: d.\n---\nx\n"),
    )
    .unwrap();
}

const ACK: &str = r#"[{ "AssistantText": { "text": "ack", "stop": "end_turn" } }]"#;

fn rupu(home: &std::path::Path, dir: &std::path::Path) -> Command {
    let mut cmd = Command::cargo_bin("rupu").unwrap();
    cmd.env("RUPU_HOME", home)
        .env("RUPU_MOCK_PROVIDER_SCRIPT", ACK)
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .current_dir(dir);
    cmd
}

/// The one session record under `home`.
fn only_session(home: &std::path::Path) -> serde_json::Value {
    let dirs: Vec<_> = std::fs::read_dir(home.join("sessions"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    serde_json::from_str(&std::fs::read_to_string(dirs[0].join("session.json")).unwrap()).unwrap()
}

/// `session start` freezes the agent's skills and the `--skill` /
/// `--preload-skill` ones (reason `session`) on the session record; an
/// uninstalled skill is refused before anything is written.
#[tokio::test]
async fn session_start_accepts_an_agent_that_declares_skills() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    install_skill(&home, "pdf");
    install_skill(&home, "code-review");
    write_agent(&home, "with-missing", "skills: [not-installed]");
    rupu(&home, &work)
        .args([
            "session",
            "start",
            "with-missing",
            "--mode",
            "bypass",
            "--detach",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "agent `with-missing`: skills: unknown skill \"not-installed\" (looked in",
        ))
        .stderr(predicate::str::contains(
            "install it with `rupu skill install`",
        ));
    assert!(
        !home.join("sessions").exists()
            || std::fs::read_dir(home.join("sessions"))
                .unwrap()
                .next()
                .is_none(),
        "nothing was written"
    );

    write_agent(&home, "with-skill", "skills: [pdf]");
    std::fs::remove_file(home.join("agents/with-missing.md")).unwrap();
    rupu(&home, &work)
        .args([
            "session",
            "start",
            "with-skill",
            "--mode",
            "bypass",
            "--detach",
            "--skill",
            "code-review",
            "--preload-skill",
            "code-review",
        ])
        .assert()
        .success();
    let record = only_session(&home);
    let index: Vec<(String, String, bool)> = record["skill_index"]
        .as_array()
        .expect("a skill_index")
        .iter()
        .map(|f| {
            (
                f["name"].as_str().unwrap().to_owned(),
                f["reason"].as_str().unwrap().to_owned(),
                f["preload"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        index,
        vec![
            ("code-review".to_owned(), "session".to_owned(), true),
            ("pdf".to_owned(), "agent".to_owned(), false),
        ]
    );
    let prompt = record["skill_prompt"].as_str().expect("a skill_prompt");
    assert!(prompt.starts_with("## Skill: code-review"), "{prompt}");
    assert!(prompt.contains("- pdf: d."), "{prompt}");
    let id = record["session_id"].as_str().unwrap().to_owned();
    rupu(&home, &work)
        .args(["session", "stop", &id])
        .assert()
        .success();
}

/// A session started before sessions carried skills has no frozen set: its
/// turn runs, without skills, even though its agent file now declares
/// them.
#[tokio::test]
async fn an_old_session_turn_runs_without_skills_its_agent_now_declares() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_skills", "idle", None, false);
    install_skill(&home, "pdf");
    write_agent(&home, "issue-reader", "skills: [pdf]");
    rupu(&home, tmp.path())
        .args([
            "session",
            "_run-turn",
            "--session-id",
            "ses_skills",
            "--run-id",
            "run_skills1",
            "--prompt",
            "hi",
        ])
        .assert()
        .success();
    let transcript = tmp.path().join("repo/.rupu/transcripts/run_skills1.jsonl");
    let events: Vec<Event> = rupu_transcript::JsonlReader::iter(&transcript)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(events.iter().any(|e| matches!(
        e,
        Event::RunComplete {
            status: RunStatus::Ok,
            ..
        }
    )));
    assert!(!events.iter().any(|e| matches!(e, Event::SkillIndex { .. })));
}

/// `session send --skill` with a typo exits non-zero with a did-you-mean
/// before anything is enqueued; the prompt may be left out when a skill is
/// named, and is required otherwise.
#[tokio::test]
async fn session_send_refuses_an_unknown_skill_before_enqueue() {
    let _guard = ENV_LOCK.lock().await;
    let tmp = assert_fs::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_send_skill", "idle", None, false);
    install_skill(&home, "pdf");
    let record = home.join("sessions/ses_send_skill/session.json");
    let before = std::fs::read(&record).unwrap();
    rupu(&home, tmp.path())
        .args(["session", "send", "--skill", "pdff", "ses_send_skill"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains(
            "unknown skill \"pdff\" (did you mean pdf?)",
        ));
    assert!(!home.join("sessions/ses_send_skill/queue").exists());
    assert_eq!(std::fs::read(&record).unwrap(), before);
    rupu(&home, tmp.path())
        .args(["session", "send", "ses_send_skill"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("<PROMPT>"));
}

#[tokio::test]
async fn session_command_reads_do_not_reconcile_records() {
    let _env = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    write_session(&home, "ses_inspect", "running", Some(4_000_000), false);
    let path = home.join("sessions/ses_inspect/session.json");
    let before = std::fs::read(&path).unwrap();
    for args in [
        vec!["session", "show", "ses_inspect", "--no-pager"],
        vec!["session", "list"],
    ] {
        rupu(&home, tmp.path())
            .env("RUPU_SESSION_READ_ONLY", "1")
            .args(args)
            .assert()
            .success();
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    rupu(&home, tmp.path())
        .env_remove("RUPU_SESSION_READ_ONLY")
        .args(["session", "show", "ses_inspect", "--no-pager"])
        .assert()
        .success();
    assert_ne!(
        std::fs::read(&path).unwrap(),
        before,
        "ordinary CLI inspection still reconciles the stale fixture"
    );
}
