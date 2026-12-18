//! Integration tests for `NodeRegistry` (live tunnel connections) and
//! `NodeMirror` (stream artifacts into RunStore).
//!
//! NodeRegistry covers:
//! - register → get returns the same conn (Arc::ptr_eq).
//! - re-register same id evicts the old; old `send` errors Offline.
//! - `remove(only_if)` no-ops when a newer conn has replaced the old one.
//! - `remove(only_if)` with the current conn removes it.
//! - `is_online` reflects presence / absence.
//! - `mark_seen` updates last_seen.
//! - `send` succeeds when receiver is alive; errors Offline when dropped.
//!
//! NodeMirror covers:
//! - create_run → append(Events) ×2 → finish → load shows Completed + 2-line events.jsonl.
//!
//! WS endpoint (`GET /api/node/connect`) covers:
//! - valid Hello → Welcome + node is_online.
//! - bad token Hello → connection closed, not registered.

// Throwaway in-process mock-server client, not rupu's egress
// (choke_point.rs's guard test already exempts everything under `/tests/`
// on that basis).
#![allow(clippy::disallowed_methods)]

use rupu_cp::node::{Frame, NodeError, NodeRegistry};
use std::sync::Arc;
use tokio::sync::mpsc;

// ── register + get ────────────────────────────────────────────────────────────

#[test]
fn register_then_get_is_same_arc() {
    let reg = NodeRegistry::new();
    let (tx, _rx) = mpsc::channel(8);
    let conn = reg.register("alpha", tx);
    let got = reg.get("alpha").expect("alpha should be present");
    assert!(Arc::ptr_eq(&conn, &got), "get should return the same Arc");
}

#[test]
fn get_unknown_returns_none() {
    let reg = NodeRegistry::new();
    assert!(reg.get("no-such-node").is_none());
}

// ── is_online ─────────────────────────────────────────────────────────────────

#[test]
fn is_online_reflects_presence() {
    let reg = NodeRegistry::new();
    assert!(!reg.is_online("beta"), "should be offline before register");
    let (tx, _rx) = mpsc::channel(8);
    reg.register("beta", tx);
    assert!(reg.is_online("beta"), "should be online after register");
}

// ── eviction on re-register ───────────────────────────────────────────────────

/// After re-registering the same id, the old Arc's Sender is the only remaining
/// handle.  Dropping the Receiver (simulating the disconnect of the old tunnel)
/// makes the old `send` return Offline.
#[tokio::test]
async fn re_register_evicts_old_conn() {
    let reg = NodeRegistry::new();

    // First connection.
    let (tx1, rx1) = mpsc::channel::<Frame>(8);
    let old_conn = reg.register("gamma", tx1);

    // Second connection overwrites the first.
    let (tx2, _rx2) = mpsc::channel(8);
    reg.register("gamma", tx2);

    // The registry has dropped its clone of tx1.  Drop rx1 to close the channel.
    drop(rx1);

    // The old conn's Sender now has no receiver → Offline.
    let result = old_conn.send(Frame::Ping {}).await;
    assert!(
        matches!(result, Err(NodeError::Offline)),
        "expected Offline, got {result:?}"
    );
}

#[tokio::test]
async fn re_register_new_conn_is_gettable_and_sends() {
    let reg = NodeRegistry::new();

    let (tx1, _rx1) = mpsc::channel::<Frame>(8);
    reg.register("delta", tx1);

    let (tx2, mut rx2) = mpsc::channel(8);
    let new_conn = reg.register("delta", tx2);

    // get returns the new conn.
    let got = reg.get("delta").expect("delta should be online");
    assert!(Arc::ptr_eq(&got, &new_conn));

    // New conn can send.
    new_conn
        .send(Frame::Ping {})
        .await
        .expect("send should succeed");
    let f = rx2.recv().await.expect("should receive frame");
    assert!(matches!(f, Frame::Ping {}));
}

// ── remove(only_if) ───────────────────────────────────────────────────────────

#[test]
fn remove_only_if_noop_on_stale_arc() {
    let reg = NodeRegistry::new();

    let (tx1, _rx1) = mpsc::channel::<Frame>(8);
    let old_conn = reg.register("epsilon", tx1);

    // Replace with newer conn.
    let (tx2, _rx2) = mpsc::channel(8);
    let new_conn = reg.register("epsilon", tx2);

    // Stale remove should be a no-op.
    reg.remove("epsilon", &old_conn);
    assert!(
        reg.is_online("epsilon"),
        "newer conn should survive stale remove"
    );

    // Correct remove should work.
    reg.remove("epsilon", &new_conn);
    assert!(
        !reg.is_online("epsilon"),
        "conn should be gone after correct remove"
    );
}

#[test]
fn remove_only_if_removes_when_still_current() {
    let reg = NodeRegistry::new();

    let (tx, _rx) = mpsc::channel::<Frame>(8);
    let conn = reg.register("zeta", tx);
    assert!(reg.is_online("zeta"));

    reg.remove("zeta", &conn);
    assert!(
        !reg.is_online("zeta"),
        "should be offline after correct remove"
    );
}

#[test]
fn remove_unknown_node_is_noop() {
    let reg = NodeRegistry::new();
    let (tx, _rx) = mpsc::channel::<Frame>(8);
    // Register somewhere else so we have an Arc to pass.
    let conn = reg.register("eta", tx);
    // Remove using that Arc but for a different (non-existent) node_id.
    reg.remove("no-such-node", &conn);
    // eta should still be online.
    assert!(reg.is_online("eta"));
}

// ── mark_seen ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn mark_seen_advances_last_seen() {
    let reg = NodeRegistry::new();
    let (tx, _rx) = mpsc::channel::<Frame>(8);
    let conn = reg.register("theta", tx);

    let before = *conn.last_seen.lock().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    reg.mark_seen("theta");
    let after = *conn.last_seen.lock().unwrap();

    assert!(after >= before, "last_seen should advance after mark_seen");
}

#[test]
fn mark_seen_unknown_is_noop() {
    let reg = NodeRegistry::new();
    // Should not panic.
    reg.mark_seen("no-such-node");
}

// ── send ──────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn send_succeeds_while_receiver_alive() {
    let reg = NodeRegistry::new();
    let (tx, mut rx) = mpsc::channel(8);
    let conn = reg.register("iota", tx);

    conn.send(Frame::Ping {})
        .await
        .expect("send should succeed");
    let frame = rx.recv().await.expect("should receive a frame");
    assert!(matches!(frame, Frame::Ping {}));
}

#[tokio::test]
async fn send_errors_offline_when_receiver_dropped() {
    let reg = NodeRegistry::new();
    let (tx, rx) = mpsc::channel::<Frame>(8);
    let conn = reg.register("kappa", tx);
    drop(rx);

    let result = conn.send(Frame::Ping {}).await;
    assert!(
        matches!(result, Err(NodeError::Offline)),
        "expected Offline, got {result:?}"
    );
}

// ── NodeMirror ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn mirror_create_append_finish_round_trip() {
    use rupu_cp::node::mirror::NodeMirror;
    use rupu_cp::node::protocol::{ArtifactFile, RunSpec, RunSpecKind};
    use rupu_orchestrator::{RunStatus, RunStore};
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let dir = tempdir().expect("tempdir");
    let store = Arc::new(RunStore::new(dir.path().to_path_buf()));
    let mirror = NodeMirror::new(Arc::clone(&store));

    let spec = RunSpec {
        skill_bundle: None,
        messaging: Default::default(),
        kind: RunSpecKind::Workflow,
        name: "smoke-workflow".to_string(),
        inputs: BTreeMap::new(),
        prompt: None,
        mode: None,
        target: None,
        findings_profile: None,
        engagement_profiles: Vec::new(),
        skills: Vec::new(),
        preload_skills: Vec::new(),
        codename: None,
    };

    let run_id = "run_NODEMIRRTEST001";
    let node_id = "node-42";

    mirror
        .create_run(run_id, node_id, &spec)
        .await
        .expect("create_run");

    mirror
        .append(
            run_id,
            node_id,
            ArtifactFile::Events,
            r#"{"type":"step_started","step_id":"s1"}"#,
        )
        .await
        .expect("append event 1");

    mirror
        .append(
            run_id,
            node_id,
            ArtifactFile::Events,
            r#"{"type":"step_completed","step_id":"s1"}"#,
        )
        .await
        .expect("append event 2");

    mirror
        .finish(run_id, node_id, "completed")
        .await
        .expect("finish");

    // Status must be Completed and worker_id must carry the node attribution.
    let record = store.load(run_id).expect("load");
    assert_eq!(record.status, RunStatus::Completed, "expected Completed");
    assert_eq!(
        record.worker_id.as_deref(),
        Some("node-42"),
        "worker_id must carry node attribution"
    );
    assert!(record.finished_at.is_some(), "finished_at must be set");

    // events.jsonl must have exactly 2 lines at events_path.
    let events_path = store.events_path(run_id);
    let content = std::fs::read_to_string(&events_path).expect("read events.jsonl");
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 lines in events.jsonl");
    assert!(
        lines[0].contains("step_started"),
        "line 0 should contain step_started"
    );
    assert!(
        lines[1].contains("step_completed"),
        "line 1 should contain step_completed"
    );
}

/// A node's netflow stream frames (spec 2026-10-14 §N2) go over a real
/// tunnel: `ArtifactFile::Netflow` lines, then the terminal `run.json`, then
/// `RunFinished`. The CP's read pump mirrors them in order and the mirror
/// lands the stream when the run turns terminal: a `complete` landing record
/// naming the node, and each ledger split into `<global>/netflow/<id>.jsonl`.
#[tokio::test]
async fn netflow_frames_land_when_the_run_finishes() {
    use rupu_cp::node::mirror::NodeMirror;
    use rupu_cp::node::protocol::{ArtifactFile, RunSpec, RunSpecKind};
    use rupu_netflow::land::{read_landing_record, LandingStatus};
    use rupu_orchestrator::{RunStatus, RunStore};
    use rupu_workspace::{enroll_node, HostStore};
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let host_store = HostStore {
        root: dir.path().join("hosts"),
    };
    let (host, token) = enroll_node(&host_store, "netflow-node").unwrap();
    let nid = match &host.transport {
        rupu_workspace::HostTransport::Tunnel { node_id } => node_id.clone(),
        _ => panic!("expected Tunnel transport"),
    };
    let (addr, _registry) = spawn_cp_with_state(dir.path()).await;

    // The run the node is about to report on, as the CP's dispatcher would
    // have created it: in the CP's store, owned by this node.
    let run_store = Arc::new(RunStore::new(dir.path().join("runs")));
    let run_id = "run_NETFLOWTUNNEL01";
    NodeMirror::new(Arc::clone(&run_store))
        .create_run(
            run_id,
            &nid,
            &RunSpec {
                skill_bundle: None,
                kind: RunSpecKind::Agent,
                name: "a".to_string(),
                inputs: BTreeMap::new(),
                prompt: None,
                mode: None,
                target: None,
                findings_profile: None,
                engagement_profiles: Vec::new(),
                skills: Vec::new(),
                preload_skills: Vec::new(),
                codename: None,
                messaging: Default::default(),
            },
        )
        .await
        .unwrap();

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/api/node/connect"))
        .await
        .expect("WS connect failed");
    send_frame(
        &mut ws,
        &Frame::Hello {
            node_id: nid.clone(),
            auth: rupu_cp::node::Auth::Token { token },
            rupu_version: "9.9.9".to_string(),
            capabilities: rupu_cp::node::protocol::node_capabilities(),
        },
    )
    .await;
    let welcome = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
        .await
        .expect("timed out waiting for Welcome")
        .expect("connection closed before Welcome");
    match &welcome {
        Frame::Welcome { capabilities } => assert!(
            capabilities
                .iter()
                .any(|c| c == rupu_cp::node::protocol::CAP_MIRROR_NETFLOW),
            "the node sends netflow frames only to a CP that advertised mirror.netflow: {capabilities:?}"
        ),
        other => panic!("expected Welcome, got {other:?}"),
    }

    let begin = format!(r#"{{"kind":"begin","v":1,"run_id":"{run_id}"}}"#);
    let own = r#"{"type":"dropped","count":1,"ts":"2026-10-14T00:00:00Z"}"#;
    let sub = r#"{"type":"dropped","count":2,"ts":"2026-10-14T00:00:01Z"}"#;
    let lines = [
        begin,
        format!(r#"{{"kind":"line","ledger":"{run_id}","line":{own}}}"#),
        format!(r#"{{"kind":"line","ledger":"sub_NETFLOWTUNNEL01a","line":{sub}}}"#),
    ];
    for line in &lines {
        send_frame(
            &mut ws,
            &Frame::Artifact {
                run_id: run_id.to_string(),
                file: ArtifactFile::Netflow,
                line: line.clone(),
            },
        )
        .await;
    }
    let mut terminal = run_store.load(run_id).unwrap();
    terminal.status = RunStatus::Completed;
    send_frame(
        &mut ws,
        &Frame::Artifact {
            run_id: run_id.to_string(),
            file: ArtifactFile::RunJson,
            line: serde_json::to_string(&terminal).unwrap(),
        },
    )
    .await;
    send_frame(
        &mut ws,
        &Frame::RunFinished {
            run_id: run_id.to_string(),
            status: "completed".to_string(),
        },
    )
    .await;

    // The read pump lands the stream as it mirrors the terminal run.json;
    // wait (bounded) for the record to appear.
    let record = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            if let Some(r) = read_landing_record(&run_store.root, run_id) {
                break r;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the netflow stream never landed");
    assert_eq!(record.status, LandingStatus::Complete, "{record:?}");
    assert_eq!(record.host, nid);
    assert_eq!(record.reason, None);
    assert_eq!(
        record.ledgers,
        vec![run_id.to_string(), "sub_NETFLOWTUNNEL01a".to_string()]
    );

    // The mirrored copy is whole, and each ledger landed under its own id
    // with the raw ledger lines.
    assert_eq!(
        std::fs::read_to_string(run_store.root.join(run_id).join("netflow.jsonl")).unwrap(),
        format!("{}\n{}\n{}\n", lines[0], lines[1], lines[2])
    );
    // (The lander carries each line as a `serde_json::value::RawValue` and
    // lands its bytes exactly; comparing parsed JSON keeps the assertion
    // about the content rather than the wire's spacing.)
    let landed_lines = |name: &str| -> Vec<serde_json::Value> {
        std::fs::read_to_string(dir.path().join("netflow").join(name))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    let json = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
    assert_eq!(landed_lines(&format!("{run_id}.jsonl")), vec![json(own)]);
    assert_eq!(landed_lines("sub_NETFLOWTUNNEL01a.jsonl"), vec![json(sub)]);

    // And the run itself finished through the same pump.
    let finished = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            let rec = run_store.load(run_id).unwrap();
            if rec.finished_at.is_some() {
                break rec;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("RunFinished never applied");
    assert_eq!(finished.status, RunStatus::Completed);
}

/// A node's usage ledger lines land verbatim in the run's `usage.jsonl`
/// (`RunStore::usage_ledger_path`) — the file the CP's live usage fold reads.
#[tokio::test]
async fn mirror_usage_lines_land_in_the_run_usage_ledger() {
    use rupu_cp::node::mirror::NodeMirror;
    use rupu_cp::node::protocol::{ArtifactFile, RunSpec, RunSpecKind};
    use rupu_orchestrator::RunStore;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let dir = tempdir().expect("tempdir");
    let store = Arc::new(RunStore::new(dir.path().to_path_buf()));
    let mirror = NodeMirror::new(Arc::clone(&store));

    let spec = RunSpec {
        skill_bundle: None,
        messaging: Default::default(),
        findings_profile: None,
        engagement_profiles: Vec::new(),
        skills: Vec::new(),
        preload_skills: Vec::new(),
        codename: None,
        kind: RunSpecKind::Workflow,
        name: "smoke-workflow".to_string(),
        inputs: BTreeMap::new(),
        prompt: None,
        mode: None,
        target: None,
    };
    let run_id = "run_NODEMIRRUSAGE01";
    let node_id = "node-42";
    mirror
        .create_run(run_id, node_id, &spec)
        .await
        .expect("create_run");

    let row1 = r#"{"id":"01J0000000000000000000USG1","step_id":"s1","input_tokens":10}"#;
    let row2 = r#"{"id":"01J0000000000000000000USG2","step_id":"s2","input_tokens":20}"#;
    mirror
        .append(run_id, node_id, ArtifactFile::Usage, row1)
        .await
        .expect("append usage 1");
    mirror
        .append(run_id, node_id, ArtifactFile::Usage, row2)
        .await
        .expect("append usage 2");

    let path = store.usage_ledger_path(run_id);
    assert!(path.ends_with(format!("{run_id}/usage.jsonl")));
    let content = std::fs::read_to_string(&path).expect("read usage.jsonl");
    assert_eq!(content.lines().collect::<Vec<_>>(), vec![row1, row2]);

    // Ownership is still enforced for the new artifact kind.
    let err = mirror
        .append(run_id, "intruder", ArtifactFile::Usage, row1)
        .await
        .expect_err("a different node must not append to this run's ledger");
    assert!(
        matches!(err, rupu_cp::node::mirror::MirrorError::WrongNode(_)),
        "expected WrongNode, got {err:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap().lines().count(),
        2,
        "rejected append must not touch the ledger"
    );
}

/// `replace_usage_ledger` swaps the mirrored ledger wholesale by rename: the
/// content is exactly the given body, the inode changes, no temp file is left,
/// and node ownership / run-id validation still apply.
#[cfg(unix)]
#[tokio::test]
async fn mirror_replace_usage_ledger_swaps_the_file_atomically() {
    use rupu_cp::node::mirror::{MirrorError, NodeMirror};
    use rupu_cp::node::protocol::{ArtifactFile, RunSpec, RunSpecKind};
    use rupu_orchestrator::RunStore;
    use std::collections::BTreeMap;
    use std::os::unix::fs::MetadataExt as _;
    use tempfile::tempdir;

    let dir = tempdir().expect("tempdir");
    let store = Arc::new(RunStore::new(dir.path().to_path_buf()));
    let mirror = NodeMirror::new(Arc::clone(&store));
    let spec = RunSpec {
        skill_bundle: None,
        messaging: Default::default(),
        findings_profile: None,
        engagement_profiles: Vec::new(),
        skills: Vec::new(),
        preload_skills: Vec::new(),
        codename: None,
        kind: RunSpecKind::Workflow,
        name: "smoke-workflow".to_string(),
        inputs: BTreeMap::new(),
        prompt: None,
        mode: None,
        target: None,
    };
    let run_id = "run_NODEMIRRUSAGE02";
    let node_id = "node-42";
    mirror
        .create_run(run_id, node_id, &spec)
        .await
        .expect("create_run");

    // Replacing works even when no ledger exists yet.
    let row_a = r#"{"id":"01J0000000000000000000USGA"}"#;
    let row_b = r#"{"id":"01J0000000000000000000USGB"}"#;
    mirror
        .replace_usage_ledger(run_id, node_id, &format!("{row_a}\n"))
        .await
        .expect("replace into a missing ledger");
    let path = store.usage_ledger_path(run_id);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{row_a}\n")
    );

    let inode_before = std::fs::metadata(&path).unwrap().ino();
    mirror
        .replace_usage_ledger(run_id, node_id, &format!("{row_a}\n{row_b}\n"))
        .await
        .expect("replace");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{row_a}\n{row_b}\n")
    );
    assert_ne!(
        std::fs::metadata(&path).unwrap().ino(),
        inode_before,
        "a replace is a rename over the old file"
    );
    let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

    // Appends after a replace continue the new file.
    mirror
        .append(
            run_id,
            node_id,
            ArtifactFile::Usage,
            r#"{"id":"01J0000000000000000000USGC"}"#,
        )
        .await
        .expect("append after replace");
    assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 3);

    // Ownership and run-id validation are enforced before any I/O.
    assert!(matches!(
        mirror.replace_usage_ledger(run_id, "intruder", "x\n").await,
        Err(MirrorError::WrongNode(_))
    ));
    assert!(matches!(
        mirror.replace_usage_ledger("../evil", node_id, "x\n").await,
        Err(MirrorError::InvalidRunId(_))
    ));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap().lines().count(),
        3,
        "rejected replaces must not touch the ledger"
    );
}

/// A failed replace leaves no temp file behind and the existing ledger path
/// untouched. The rename is made to fail by occupying the ledger path with a
/// non-empty directory; the write-failure path shares the same cleanup branch.
#[cfg(unix)]
#[tokio::test]
async fn mirror_replace_usage_ledger_failure_removes_the_temp_file() {
    use rupu_cp::node::mirror::{MirrorError, NodeMirror};
    use rupu_cp::node::protocol::{RunSpec, RunSpecKind};
    use rupu_orchestrator::RunStore;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let dir = tempdir().expect("tempdir");
    let store = Arc::new(RunStore::new(dir.path().to_path_buf()));
    let mirror = NodeMirror::new(Arc::clone(&store));
    let spec = RunSpec {
        skill_bundle: None,
        messaging: Default::default(),
        findings_profile: None,
        engagement_profiles: Vec::new(),
        skills: Vec::new(),
        preload_skills: Vec::new(),
        codename: None,
        kind: RunSpecKind::Workflow,
        name: "smoke-workflow".to_string(),
        inputs: BTreeMap::new(),
        prompt: None,
        mode: None,
        target: None,
    };
    let run_id = "run_NODEMIRRUSAGE03";
    let node_id = "node-43";
    mirror
        .create_run(run_id, node_id, &spec)
        .await
        .expect("create_run");
    let path = store.usage_ledger_path(run_id);
    std::fs::create_dir_all(path.join("occupied")).unwrap();

    let err = mirror
        .replace_usage_ledger(run_id, node_id, "{\"id\":\"01J0000000000000000000USGD\"}\n")
        .await
        .expect_err("a file cannot be renamed over a non-empty directory");
    assert!(
        matches!(err, MirrorError::Io(_)),
        "expected Io, got {err:?}"
    );
    assert!(
        path.join("occupied").is_dir(),
        "the ledger path is untouched"
    );
    let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
}

/// After `create_run` + `append(RunJson, <node record with bogus paths>)`,
/// the loaded record must carry the CP-side `transcript_dir` and
/// `workspace_path` (not the node's paths), while run-state fields
/// (e.g. `status`) are taken from the node's `RunRecord`.
#[tokio::test]
async fn mirror_run_json_repins_cp_local_paths() {
    use rupu_cp::node::mirror::NodeMirror;
    use rupu_cp::node::protocol::{ArtifactFile, RunSpec, RunSpecKind};
    use rupu_orchestrator::{RunStatus, RunStore};
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use tempfile::tempdir;

    let dir = tempdir().expect("tempdir");
    let store = Arc::new(RunStore::new(dir.path().to_path_buf()));
    let mirror = NodeMirror::new(Arc::clone(&store));

    let spec = RunSpec {
        skill_bundle: None,
        messaging: Default::default(),
        kind: RunSpecKind::Workflow,
        name: "repin-test".to_string(),
        inputs: BTreeMap::new(),
        prompt: None,
        mode: None,
        target: None,
        findings_profile: None,
        engagement_profiles: Vec::new(),
        skills: Vec::new(),
        preload_skills: Vec::new(),
        codename: None,
    };

    let run_id = "run_REPINTEST001";
    let node_id = "node-repin";

    mirror
        .create_run(run_id, node_id, &spec)
        .await
        .expect("create_run");

    // Record what create_run stored as the CP-side transcript_dir and
    // workspace_path so we can assert they survive the RunJson update.
    let created = store.load(run_id).expect("load after create_run");
    let cp_transcript_dir: PathBuf = created.transcript_dir.clone();
    let cp_workspace_path: PathBuf = created.workspace_path.clone();

    // Build a node-side RunRecord JSON with bogus paths and status=completed.
    let node_run_json = serde_json::json!({
        "id": run_id,
        "workflow_name": "repin-test",
        "status": "completed",
        "inputs": {},
        "workspace_id": "node-ws-id",
        "workspace_path": "/node/only/path",
        "transcript_dir": "/node/only/path/transcripts",
        "started_at": "2026-01-01T00:00:00Z",
        "worker_id": "node-worker-override"
    });
    let line = serde_json::to_string(&node_run_json).expect("serialize node record");

    mirror
        .append(run_id, node_id, ArtifactFile::RunJson, &line)
        .await
        .expect("append RunJson");

    let record = store.load(run_id).expect("load after RunJson append");

    // Run-state: status must reflect the node's completed value.
    assert_eq!(
        record.status,
        RunStatus::Completed,
        "status should come from the node RunJson"
    );

    // CP-local location fields must NOT be the node's bogus paths.
    assert_eq!(
        record.transcript_dir, cp_transcript_dir,
        "transcript_dir must remain the CP-side value"
    );
    assert_eq!(
        record.workspace_path, cp_workspace_path,
        "workspace_path must remain the CP-side value"
    );
    assert_ne!(
        record.transcript_dir,
        PathBuf::from("/node/only/path/transcripts"),
        "transcript_dir must not be the node's path"
    );
    assert_ne!(
        record.workspace_path,
        PathBuf::from("/node/only/path"),
        "workspace_path must not be the node's path"
    );

    // Host attribution: worker_id must be the original node_id (not the
    // node record's overridden value).
    assert_eq!(
        record.worker_id.as_deref(),
        Some(node_id),
        "worker_id must remain the CP's node attribution"
    );

    // workspace_id must be empty (set by create_run, not the node id).
    assert_eq!(
        record.workspace_id, "",
        "workspace_id must be empty (not the node id)"
    );
}

/// `RunJson` import must null all four `resume_*` fields regardless of what
/// the node sent.  This prevents a mirrored run from ever being picked up by
/// the central resume worker (which scans for `resume_requested_at` being
/// `Some`).
#[tokio::test]
async fn mirror_run_json_nulls_resume_fields() {
    use rupu_cp::node::mirror::NodeMirror;
    use rupu_cp::node::protocol::{ArtifactFile, RunSpec, RunSpecKind};
    use rupu_orchestrator::RunStore;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let dir = tempdir().expect("tempdir");
    let store = Arc::new(RunStore::new(dir.path().to_path_buf()));
    let mirror = NodeMirror::new(Arc::clone(&store));

    let spec = RunSpec {
        skill_bundle: None,
        messaging: Default::default(),
        kind: RunSpecKind::Workflow,
        name: "resume-null-test".to_string(),
        inputs: BTreeMap::new(),
        prompt: None,
        mode: None,
        target: None,
        findings_profile: None,
        engagement_profiles: Vec::new(),
        skills: Vec::new(),
        preload_skills: Vec::new(),
        codename: None,
    };

    let run_id = "run_RESUMENULLTEST01";
    let node_id = "node-resume-null";

    mirror
        .create_run(run_id, node_id, &spec)
        .await
        .expect("create_run");

    // Build a node-side RunRecord JSON that has all four resume_* fields set.
    let node_run_json = serde_json::json!({
        "id": run_id,
        "workflow_name": "resume-null-test",
        "status": "awaiting_approval",
        "inputs": {},
        "workspace_id": "node-ws",
        "workspace_path": "/node/path",
        "transcript_dir": "/node/path/transcripts",
        "started_at": "2026-01-01T00:00:00Z",
        "resume_requested_at": "2026-01-01T01:00:00Z",
        "resume_claimed_at": "2026-01-01T01:01:00Z",
        "resume_claimed_by": "some-worker",
        "resume_mode": "bypass"
    });
    let line = serde_json::to_string(&node_run_json).expect("serialize node record");

    mirror
        .append(run_id, node_id, ArtifactFile::RunJson, &line)
        .await
        .expect("append RunJson");

    let record = store.load(run_id).expect("load after RunJson append");

    assert!(
        record.resume_requested_at.is_none(),
        "resume_requested_at must be None after mirror RunJson import"
    );
    assert!(
        record.resume_claimed_at.is_none(),
        "resume_claimed_at must be None after mirror RunJson import"
    );
    assert!(
        record.resume_claimed_by.is_none(),
        "resume_claimed_by must be None after mirror RunJson import"
    );
    assert!(
        record.resume_mode.is_none(),
        "resume_mode must be None after mirror RunJson import"
    );
}

/// A `RunJson` artifact whose record carries `final_output` must have that
/// field preserved after the mirror re-pins CP-local identity fields.
/// `final_output` is a run-state field (not a location / identity field), so
/// the mirror must pass it through from the node's record unchanged.
#[tokio::test]
async fn mirror_run_json_preserves_final_output() {
    use rupu_cp::node::mirror::NodeMirror;
    use rupu_cp::node::protocol::{ArtifactFile, RunSpec, RunSpecKind};
    use rupu_orchestrator::{RunStatus, RunStore};
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let tmp = tempdir().expect("tempdir");
    let store = Arc::new(RunStore::new(tmp.path().to_path_buf()));
    let mirror = NodeMirror::new(Arc::clone(&store));

    let spec = RunSpec {
        skill_bundle: None,
        messaging: Default::default(),
        kind: RunSpecKind::Agent,
        name: "my-agent".to_string(),
        inputs: BTreeMap::new(),
        prompt: Some("do the thing".to_string()),
        mode: None,
        target: None,
        findings_profile: None,
        engagement_profiles: Vec::new(),
        skills: Vec::new(),
        preload_skills: Vec::new(),
        codename: None,
    };

    let run_id = "run_FINALOUTPUTTEST1";
    let node_id = "node-fo";

    mirror
        .create_run(run_id, node_id, &spec)
        .await
        .expect("create_run");

    // Build a node-side RunRecord JSON with final_output set and status=completed.
    let node_run_json = serde_json::json!({
        "id": run_id,
        "workflow_name": "my-agent",
        "status": "completed",
        "inputs": {},
        "workspace_id": "node-ws-id",
        "workspace_path": "/node/only/path",
        "transcript_dir": "/node/only/path/transcripts",
        "started_at": "2026-01-01T00:00:00Z",
        "worker_id": "node-fo",
        "final_output": "hello out"
    });
    let line = serde_json::to_string(&node_run_json).expect("serialize node record");

    mirror
        .append(run_id, node_id, ArtifactFile::RunJson, &line)
        .await
        .expect("append RunJson");

    let record = store.load(run_id).expect("load after RunJson append");

    // Run-state: status must reflect the node's completed value.
    assert_eq!(
        record.status,
        RunStatus::Completed,
        "status should come from the node RunJson"
    );

    // final_output must be preserved exactly as sent by the node.
    assert_eq!(
        record.final_output.as_deref(),
        Some("hello out"),
        "final_output must survive the mirror RunJson re-pin"
    );
}

// ── NodeMirror security tests (Finding 1) ─────────────────────────────────────

/// A run_id containing a path-traversal sequence (`/`) must be rejected by
/// both `append` and `finish` before any I/O is attempted.
#[tokio::test]
async fn mirror_traversal_run_id_rejected_before_io() {
    use rupu_cp::node::mirror::{MirrorError, NodeMirror};
    use rupu_cp::node::protocol::{ArtifactFile, RunSpec, RunSpecKind};
    use rupu_orchestrator::RunStore;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let dir = tempdir().expect("tempdir");
    let store = Arc::new(RunStore::new(dir.path().to_path_buf()));
    let mirror = NodeMirror::new(Arc::clone(&store));

    let node_id = "node-traversal";
    let evil_id = "run_../../etc/passwd";

    // append must return InvalidRunId.
    let err = mirror
        .append(evil_id, node_id, ArtifactFile::Events, "line")
        .await
        .expect_err("append with traversal id must fail");
    assert!(
        matches!(err, MirrorError::InvalidRunId(_)),
        "expected InvalidRunId for append, got {err:?}"
    );

    // finish must return InvalidRunId.
    let err = mirror
        .finish(evil_id, node_id, "completed")
        .await
        .expect_err("finish with traversal id must fail");
    assert!(
        matches!(err, MirrorError::InvalidRunId(_)),
        "expected InvalidRunId for finish, got {err:?}"
    );

    // The run store must be completely empty — no I/O was attempted.
    let runs = store.list().unwrap_or_default();
    assert!(
        runs.is_empty(),
        "run store must be empty; no I/O for traversal ids"
    );

    // Smoke-check additional invalid patterns.
    let _spec = RunSpec {
        skill_bundle: None,
        messaging: Default::default(),
        kind: RunSpecKind::Workflow,
        name: "x".into(),
        inputs: BTreeMap::new(),
        prompt: None,
        mode: None,
        target: None,
        findings_profile: None,
        engagement_profiles: Vec::new(),
        skills: Vec::new(),
        preload_skills: Vec::new(),
        codename: None,
    };
    for bad in &[
        "run_../escape",
        "run_with space",
        "run_with.dot",
        "no_run_prefix",
        "",
    ] {
        let err = mirror
            .append(bad, node_id, ArtifactFile::Events, "line")
            .await
            .expect_err(&format!("append({bad}) must fail"));
        assert!(
            matches!(err, MirrorError::InvalidRunId(_)),
            "append({bad}) should be InvalidRunId, got {err:?}"
        );
    }
}

/// A node must not be able to write into a run that belongs to a different node.
#[tokio::test]
async fn mirror_wrong_node_id_rejected() {
    use rupu_cp::node::mirror::{MirrorError, NodeMirror};
    use rupu_cp::node::protocol::{ArtifactFile, RunSpec, RunSpecKind};
    use rupu_orchestrator::RunStore;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let dir = tempdir().expect("tempdir");
    let store = Arc::new(RunStore::new(dir.path().to_path_buf()));
    let mirror = NodeMirror::new(Arc::clone(&store));

    let owner_node = "node-owner";
    let intruder_node = "node-intruder";
    let run_id = "run_SECTEST001";

    let spec = RunSpec {
        skill_bundle: None,
        messaging: Default::default(),
        kind: RunSpecKind::Workflow,
        name: "sec-workflow".to_string(),
        inputs: BTreeMap::new(),
        prompt: None,
        mode: None,
        target: None,
        findings_profile: None,
        engagement_profiles: Vec::new(),
        skills: Vec::new(),
        preload_skills: Vec::new(),
        codename: None,
    };

    // Run created by owner_node.
    mirror
        .create_run(run_id, owner_node, &spec)
        .await
        .expect("create_run by owner");

    // intruder_node tries to append — must be rejected with WrongNode.
    let err = mirror
        .append(run_id, intruder_node, ArtifactFile::Events, "injected line")
        .await
        .expect_err("append by wrong node must fail");
    assert!(
        matches!(err, MirrorError::WrongNode(_)),
        "expected WrongNode for append, got {err:?}"
    );

    // intruder_node tries to finish — must be rejected with WrongNode.
    let err = mirror
        .finish(run_id, intruder_node, "completed")
        .await
        .expect_err("finish by wrong node must fail");
    assert!(
        matches!(err, MirrorError::WrongNode(_)),
        "expected WrongNode for finish, got {err:?}"
    );

    // Verify the run still belongs to the owner and has not been tampered with.
    let record = store.load(run_id).expect("run must still be loadable");
    assert_eq!(
        record.worker_id.as_deref(),
        Some(owner_node),
        "worker_id must still be owner_node after rejected writes"
    );
    // events.jsonl must NOT exist (no successful append happened).
    let events_path = store.events_path(run_id);
    assert!(
        !events_path.exists(),
        "events.jsonl must not exist after all writes were rejected"
    );
}

/// Legitimate path: the owning node can append and finish its own run.
#[tokio::test]
async fn mirror_legitimate_owner_can_append_and_finish() {
    use rupu_cp::node::mirror::NodeMirror;
    use rupu_cp::node::protocol::{ArtifactFile, RunSpec, RunSpecKind};
    use rupu_orchestrator::{RunStatus, RunStore};
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let dir = tempdir().expect("tempdir");
    let store = Arc::new(RunStore::new(dir.path().to_path_buf()));
    let mirror = NodeMirror::new(Arc::clone(&store));

    let node_id = "node-legit";
    let run_id = "run_LEGITPATH001";

    let spec = RunSpec {
        skill_bundle: None,
        messaging: Default::default(),
        kind: RunSpecKind::Workflow,
        name: "legit-workflow".to_string(),
        inputs: BTreeMap::new(),
        prompt: None,
        mode: None,
        target: None,
        findings_profile: None,
        engagement_profiles: Vec::new(),
        skills: Vec::new(),
        preload_skills: Vec::new(),
        codename: None,
    };

    mirror
        .create_run(run_id, node_id, &spec)
        .await
        .expect("create_run");
    mirror
        .append(
            run_id,
            node_id,
            ArtifactFile::Events,
            r#"{"type":"started"}"#,
        )
        .await
        .expect("append by owner must succeed");
    mirror
        .finish(run_id, node_id, "completed")
        .await
        .expect("finish by owner must succeed");

    let record = store.load(run_id).expect("load");
    assert_eq!(record.status, RunStatus::Completed);
    assert_eq!(record.worker_id.as_deref(), Some(node_id));
}

// ── WS endpoint integration tests ─────────────────────────────────────────────
//
// Spawn the real CP router on a `TcpListener` (same pattern as tests/it/sse.rs),
// enroll a tunnel node via `enroll_node`, then connect a `tokio-tungstenite`
// client to `ws://127.0.0.1:PORT/api/node/connect`.

/// Spawn the CP router and return its bound address.
#[allow(dead_code)]
async fn spawn_cp(dir: &std::path::Path) -> std::net::SocketAddr {
    let state = rupu_cp::state::AppState::new(dir.into(), rupu_config::PricingConfig::default());
    let app = rupu_cp::server::router(state, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// Spawn the CP with an AppState whose `node_registry` is shared with the
/// caller so we can inspect it after the WS handshake.
async fn spawn_cp_with_state(
    dir: &std::path::Path,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<rupu_cp::node::NodeRegistry>,
) {
    let state = rupu_cp::state::AppState::new(dir.into(), rupu_config::PricingConfig::default());
    let registry = std::sync::Arc::clone(&state.node_registry);
    let app = rupu_cp::server::router(state, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, registry)
}

/// Send a JSON-serialised [`Frame`] as a text WS message.
async fn send_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    frame: &Frame,
) {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    let text = serde_json::to_string(frame).unwrap();
    ws.send(Message::Text(text)).await.unwrap();
}

/// Receive the next text message from the WS and deserialise it as a [`Frame`].
async fn recv_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Option<Frame> {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;
    loop {
        match ws.next().await? {
            Ok(Message::Text(t)) => return Some(serde_json::from_str(&t).expect("frame JSON")),
            Ok(Message::Close(_)) => return None,
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
}

/// Spawn the CP router **with a bearer token configured** and return its bound
/// address together with the shared `NodeRegistry`.  Used to verify that
/// `/api/node/connect` remains reachable despite the bearer middleware.
async fn spawn_cp_with_bearer(
    dir: &std::path::Path,
    bearer: &str,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<rupu_cp::node::NodeRegistry>,
) {
    let state = rupu_cp::state::AppState::new(dir.into(), rupu_config::PricingConfig::default());
    let registry = std::sync::Arc::clone(&state.node_registry);
    let app = rupu_cp::server::router(state, Some(bearer.to_string()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, registry)
}

/// Regression guard for Finding 1: `/api/node/connect` must be **outside** the
/// bearer middleware.  With a bearer token configured the WS upgrade must still
/// succeed without any `Authorization` header — the route is token-gated by the
/// Hello frame's enrollment token only.
#[tokio::test]
async fn ws_node_connect_exempt_from_bearer() {
    use rupu_workspace::{enroll_node, HostStore};
    use tempfile::tempdir;
    use tokio_tungstenite::connect_async;

    let dir = tempdir().unwrap();

    let host_store = HostStore {
        root: dir.path().join("hosts"),
    };
    let (host, token) = enroll_node(&host_store, "test-node-bearer-exempt").unwrap();

    let node_id = match &host.transport {
        rupu_workspace::HostTransport::Tunnel { node_id } => node_id.clone(),
        _ => panic!("expected Tunnel transport"),
    };

    // Spawn with a bearer token — /api/* would return 401 without an
    // Authorization header.  /api/node/connect must be exempt.
    let (addr, registry) = spawn_cp_with_bearer(dir.path(), "super-secret-bearer-token").await;

    let url = format!("ws://{addr}/api/node/connect");
    // Connect WITHOUT any Authorization header.
    let (mut ws, _) = connect_async(&url)
        .await
        .expect("WS connect should succeed without Authorization header");

    send_frame(
        &mut ws,
        &Frame::Hello {
            node_id: node_id.clone(),
            auth: rupu_cp::node::Auth::Token { token },
            rupu_version: "test".to_string(),
            capabilities: vec![],
        },
    )
    .await;

    let response = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
        .await
        .expect("timed out waiting for Welcome")
        .expect("connection closed before Welcome");

    assert!(
        matches!(response, Frame::Welcome { .. }),
        "expected Welcome, got {response:?}"
    );

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        registry.is_online(&node_id),
        "node should be online in the registry after bearer-exempt WS Hello"
    );
}

/// The capabilities a node sends in `Hello` are recorded on its live
/// connection — what `TunnelHostConnector` consults before a launch that
/// needs one.
#[tokio::test]
async fn ws_hello_capabilities_are_recorded_on_the_connection() {
    use rupu_workspace::{enroll_node, HostStore};
    use tempfile::tempdir;
    use tokio_tungstenite::connect_async;

    let dir = tempdir().unwrap();
    let host_store = HostStore {
        root: dir.path().join("hosts"),
    };
    let (host, token) = enroll_node(&host_store, "test-node-caps").unwrap();
    let nid = match &host.transport {
        rupu_workspace::HostTransport::Tunnel { node_id } => node_id.clone(),
        _ => panic!("expected Tunnel transport"),
    };
    let (addr, registry) = spawn_cp_with_state(dir.path()).await;
    let (mut ws, _) = connect_async(format!("ws://{addr}/api/node/connect"))
        .await
        .expect("WS connect failed");
    send_frame(
        &mut ws,
        &Frame::Hello {
            node_id: nid.clone(),
            auth: rupu_cp::node::Auth::Token { token },
            rupu_version: "9.9.9".to_string(),
            capabilities: rupu_cp::node::protocol::node_capabilities(),
        },
    )
    .await;
    let welcome = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
        .await
        .expect("timed out waiting for Welcome")
        .expect("connection closed before Welcome");
    assert!(matches!(welcome, Frame::Welcome { .. }), "{welcome:?}");

    let conn = registry.get(&nid).expect("node registered");
    assert!(conn.supports(rupu_cp::node::protocol::CAP_AGENT_FINDINGS_PROFILE));
    assert!(!conn.supports("something.else"));
    assert_eq!(conn.rupu_version(), Some("9.9.9"));
}

/// A valid `Hello` with an enrolled token → CP replies `Welcome` and node is online.
#[tokio::test]
async fn ws_valid_hello_receives_welcome_and_is_online() {
    use rupu_workspace::{enroll_node, HostStore};
    use tempfile::tempdir;
    use tokio_tungstenite::connect_async;

    let dir = tempdir().unwrap();

    // Enroll a tunnel host into the hosts directory.
    let host_store = HostStore {
        root: dir.path().join("hosts"),
    };
    let (host, token) = enroll_node(&host_store, "test-node-valid").unwrap();
    let node_id = host.id.clone();

    let (addr, registry) = spawn_cp_with_state(dir.path()).await;

    let url = format!("ws://{addr}/api/node/connect");
    let (mut ws, _) = connect_async(&url).await.expect("WS connect failed");

    // Determine the node_id from the Tunnel transport.
    let nid = match &host.transport {
        rupu_workspace::HostTransport::Tunnel { node_id } => node_id.clone(),
        _ => panic!("expected Tunnel transport"),
    };
    assert_eq!(nid, node_id);

    // Send Hello with the valid token.
    send_frame(
        &mut ws,
        &Frame::Hello {
            node_id: nid.clone(),
            auth: rupu_cp::node::Auth::Token { token },
            rupu_version: "test".to_string(),
            capabilities: vec![],
        },
    )
    .await;

    // Expect Welcome.
    let response = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
        .await
        .expect("timed out waiting for Welcome")
        .expect("connection closed before Welcome");

    assert!(
        matches!(response, Frame::Welcome { .. }),
        "expected Welcome, got {response:?}"
    );
    // The CP mirrors `ArtifactFile::Usage`, so it must say so — a node only
    // forwards its usage ledger to a CP that advertised this.
    assert!(
        matches!(
            &response,
            Frame::Welcome { capabilities } if capabilities.iter().any(|c| c == rupu_cp::node::protocol::CAP_USAGE_LEDGER)
        ),
        "Welcome must advertise usage_ledger, got {response:?}"
    );
    // The Welcome advertises what this CP can parse, so a node knows it may
    // send `ArtifactFile::Coverage` and `ArtifactFile::Netflow` frames.
    match response {
        Frame::Welcome { capabilities } => {
            assert!(
                capabilities
                    .iter()
                    .any(|c| c == rupu_cp::node::protocol::CAP_MIRROR_COVERAGE),
                "Welcome must advertise mirror.coverage, got {capabilities:?}"
            );
            assert!(
                capabilities
                    .iter()
                    .any(|c| c == rupu_cp::node::protocol::CAP_MIRROR_NETFLOW),
                "Welcome must advertise mirror.netflow, got {capabilities:?}"
            );
        }
        other => panic!("expected Welcome, got {other:?}"),
    }

    // Node must be online in the registry.
    // Give the server a moment to register before we check.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        registry.is_online(&nid),
        "node should be online in the registry after Welcome"
    );
}

// ── Artifact pull over a real tunnel ────────────────────────────────────────
//
// The CP's read pump decodes `ArtifactChunk` / `ArtifactPullDone` and routes
// them to the waiting `TunnelHostConnector`; a test WS client plays the node.

type NodeWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Enroll a tunnel node, connect it with the current node capabilities, and
/// return the node's socket plus a connector for it on the CP's registry.
async fn connect_pull_capable_node(
    dir: &std::path::Path,
    name: &str,
) -> (NodeWs, rupu_cp::host::tunnel::TunnelHostConnector) {
    use rupu_workspace::{enroll_node, HostStore};
    let host_store = HostStore {
        root: dir.join("hosts"),
    };
    let (host, token) = enroll_node(&host_store, name).unwrap();
    let nid = match &host.transport {
        rupu_workspace::HostTransport::Tunnel { node_id } => node_id.clone(),
        _ => panic!("expected Tunnel transport"),
    };
    let (addr, registry) = spawn_cp_with_state(dir).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/api/node/connect"))
        .await
        .expect("WS connect failed");
    send_frame(
        &mut ws,
        &Frame::Hello {
            node_id: nid.clone(),
            auth: rupu_cp::node::Auth::Token { token },
            rupu_version: "9.9.9".to_string(),
            capabilities: rupu_cp::node::protocol::node_capabilities(),
        },
    )
    .await;
    let welcome = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
        .await
        .expect("timed out waiting for Welcome")
        .expect("connection closed before Welcome");
    assert!(matches!(welcome, Frame::Welcome { .. }), "{welcome:?}");
    let run_store = Arc::new(rupu_orchestrator::RunStore::new(dir.join("runs")));
    let connector = rupu_cp::host::tunnel::TunnelHostConnector::new(
        nid,
        registry,
        Arc::new(rupu_cp::node::NodeMirror::new(Arc::clone(&run_store))),
        run_store,
        std::sync::Arc::new(rupu_cp::customers::CustomerPricing::flat(
            rupu_config::PricingConfig::default(),
        )),
    );
    (ws, connector)
}

/// The next `ArtifactPull` the node receives (keepalive pings skipped).
async fn recv_artifact_pull(ws: &mut NodeWs) -> (String, String) {
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(ws))
            .await
            .expect("timed out waiting for ArtifactPull")
            .expect("connection closed before ArtifactPull");
        match frame {
            Frame::ArtifactPull { req, sha256 } => return (req, sha256),
            Frame::Ping {} => continue,
            other => panic!("expected ArtifactPull, got {other:?}"),
        }
    }
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Real-size chunks (a whole `ARTIFACT_CHUNK_BYTES` each, ~1.4 MB as base64
/// JSON) fit the tunnel's WS message limits and reassemble in order.
#[tokio::test]
async fn ws_artifact_pull_streams_node_chunks_through_the_read_pump() {
    use rupu_cp::host::connector::HostConnector as _;
    use rupu_cp::node::protocol::ARTIFACT_CHUNK_BYTES;
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, connector) = connect_pull_capable_node(dir.path(), "node-ws-pull").await;
    let sha = "c4".repeat(32);
    let dest = dir.path().join("pulled");
    let full: Vec<u8> = (0..ARTIFACT_CHUNK_BYTES).map(|i| (i % 241) as u8).collect();
    let max = (ARTIFACT_CHUNK_BYTES + 6) as u64;
    let pull = {
        let (sha, dest) = (sha.clone(), dest.clone());
        tokio::spawn(async move { connector.pull_finding_artifact(&sha, &dest, max).await })
    };
    let (req, asked) = recv_artifact_pull(&mut ws).await;
    assert_eq!(asked, sha);
    for (seq, part) in [&full[..], b"two", b"333"].iter().enumerate() {
        send_frame(
            &mut ws,
            &Frame::ArtifactChunk {
                req: req.clone(),
                seq: seq as u64,
                data_b64: b64(part),
            },
        )
        .await;
    }
    send_frame(&mut ws, &Frame::ArtifactPullDone { req, error: None }).await;
    tokio::time::timeout(std::time::Duration::from_secs(60), pull)
        .await
        .expect("pull did not finish")
        .unwrap()
        .expect("pull failed");
    let mut want = full;
    want.extend_from_slice(b"two333");
    assert!(std::fs::read(&dest).unwrap() == want, "pulled bytes differ");
}

#[tokio::test]
async fn ws_an_undecodable_chunk_fails_the_pull() {
    use rupu_cp::host::connector::{HostConnector as _, HostConnectorError};
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, connector) = connect_pull_capable_node(dir.path(), "node-ws-bad-b64").await;
    let dest = dir.path().join("pulled");
    let pull = {
        let dest = dest.clone();
        tokio::spawn(async move {
            connector
                .pull_finding_artifact(&"c4".repeat(32), &dest, 9)
                .await
        })
    };
    let (req, _) = recv_artifact_pull(&mut ws).await;
    send_frame(
        &mut ws,
        &Frame::ArtifactChunk {
            req,
            seq: 0,
            data_b64: "%%% not base64 %%%".into(),
        },
    )
    .await;
    let err = tokio::time::timeout(std::time::Duration::from_secs(60), pull)
        .await
        .expect("pull did not finish")
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&err, HostConnectorError::NotFound(m) if m.contains("undecodable")),
        "{err:?}"
    );
}

/// A node that drops the tunnel mid-pull fails the pull as soon as the CP
/// sees the disconnect — not only after the idle timeout.
#[tokio::test]
async fn ws_a_node_disconnecting_mid_pull_fails_it_promptly() {
    use rupu_cp::host::connector::{HostConnector as _, HostConnectorError};
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, connector) = connect_pull_capable_node(dir.path(), "node-ws-drop").await;
    let dest = dir.path().join("pulled");
    let pull = {
        let dest = dest.clone();
        tokio::spawn(async move {
            connector
                .pull_finding_artifact(&"c4".repeat(32), &dest, 9)
                .await
        })
    };
    let (req, _) = recv_artifact_pull(&mut ws).await;
    send_frame(
        &mut ws,
        &Frame::ArtifactChunk {
            req,
            seq: 0,
            data_b64: b64(b"one"),
        },
    )
    .await;
    drop(ws);
    let err = tokio::time::timeout(std::time::Duration::from_secs(60), pull)
        .await
        .expect("the pull outlived the tunnel")
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&err, HostConnectorError::Unreachable(m) if m.contains("disconnected")),
        "{err:?}"
    );
}

/// The next frame the node receives, keepalive pings skipped.
async fn recv_non_ping(ws: &mut NodeWs) -> Frame {
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(ws))
            .await
            .expect("timed out waiting for a frame")
            .expect("connection closed");
        if !matches!(frame, Frame::Ping {}) {
            return frame;
        }
    }
}

/// A whole skill shipment over a real tunnel at real chunk size: the CP
/// offers, the node's `SkillsNeed` reaches the connector through the read
/// pump, a skill over `ARTIFACT_CHUNK_BYTES` arrives as two `SkillChunk`s
/// that verify in a node cache, and `SkillsStored` completes the ship.
#[tokio::test]
async fn ws_skills_ship_through_the_read_pump_at_real_chunk_size() {
    use rupu_cp::host::connector::HostConnector as _;
    use rupu_cp::host::skill_ship::{ShipOutcome, SkillBundle};
    use rupu_cp::node::protocol::ARTIFACT_CHUNK_BYTES;
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, connector) = connect_pull_capable_node(dir.path(), "node-ws-skills").await;
    let root = dir.path().join("skills").join("big");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("SKILL.md"),
        "---\nname: big\ndescription: A big skill.\n---\n\nUse the data.\n",
    )
    .unwrap();
    let data: Vec<u8> = (0..ARTIFACT_CHUNK_BYTES + 4096)
        .map(|i| (i % 251) as u8)
        .collect();
    std::fs::write(root.join("data.bin"), &data).unwrap();
    let bundle = SkillBundle::new(vec![Arc::new(
        rupu_skills::load_skill(&root, rupu_skills::Layer::Global).unwrap(),
    )]);
    let packed = bundle.pack().unwrap();
    assert!(packed[0].bytes.len() > ARTIFACT_CHUNK_BYTES);
    let ship = tokio::spawn(async move { connector.ship_skills(&bundle).await });

    let (id, offered) = match recv_non_ping(&mut ws).await {
        Frame::SkillsOffer { id, skills } => (id, skills),
        other => panic!("expected SkillsOffer, got {other:?}"),
    };
    assert_eq!(offered, vec![packed[0].reference()]);
    send_frame(
        &mut ws,
        &Frame::SkillsNeed {
            id: id.clone(),
            skills: offered.clone(),
            error: None,
        },
    )
    .await;
    let (mut archive, mut chunks) = (Vec::new(), 0u64);
    loop {
        match recv_non_ping(&mut ws).await {
            Frame::SkillChunk {
                id: cid,
                layer,
                name,
                hash,
                seq,
                data_b64,
                last,
            } => {
                assert_eq!(cid, id);
                assert_eq!((layer, name, hash), {
                    let r = &offered[0];
                    (r.layer, r.name.clone(), r.content_hash.clone())
                });
                assert_eq!(seq, chunks, "chunks arrive in order");
                chunks += 1;
                use base64::Engine as _;
                archive.extend(
                    base64::engine::general_purpose::STANDARD
                        .decode(data_b64)
                        .unwrap(),
                );
                if last {
                    break;
                }
            }
            other => panic!("expected SkillChunk, got {other:?}"),
        }
    }
    assert_eq!(chunks, 2, "one full chunk and the rest");
    assert!(archive == packed[0].bytes, "chunks reassemble to the pack");
    // What a node does with it: verified and cached.
    let stored = rupu_skills::ship::store(&dir.path().join("cache"), &offered[0], &archive)
        .expect("the shipped archive verifies");
    assert!(std::fs::read(stored.join("data.bin")).unwrap() == data);
    send_frame(
        &mut ws,
        &Frame::SkillsStored {
            id,
            stored: offered.clone(),
            error: None,
        },
    )
    .await;
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(60), ship)
        .await
        .expect("ship did not finish")
        .unwrap()
        .expect("ship failed");
    assert!(
        matches!(&outcome, ShipOutcome::Shipped(m) if m.skills == offered),
        "{outcome:?}"
    );
}

// ── TunnelHostConnector ───────────────────────────────────────────────────────

mod tunnel_connector {
    use rupu_cp::{
        host::connector::{HostConnector, HostConnectorError, RunKind, RunListQuery},
        host::tunnel::TunnelHostConnector,
        node::{mirror::NodeMirror, protocol::RunSpec, protocol::RunSpecKind, Frame, NodeRegistry},
    };
    use rupu_orchestrator::runs::RunStore;
    use rupu_runtime::argv::LaunchMessaging;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::sync::mpsc;

    fn make_spec(name: &str) -> RunSpec {
        RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: RunSpecKind::Workflow,
            name: name.to_string(),
            inputs: BTreeMap::new(),
            prompt: None,
            mode: None,
            target: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        }
    }

    fn make_launch_req(workflow: &str) -> rupu_cp::launcher::LaunchRequest {
        rupu_cp::launcher::LaunchRequest {
            engagement_profiles: Vec::new(),
            file: None,
            workflow: workflow.to_string(),
            inputs: BTreeMap::new(),
            mode: None,
            target: None,
            working_dir: None,
        }
    }

    fn make_agent_req(agent: &str) -> rupu_cp::agent_launcher::AgentLaunchRequest {
        rupu_cp::agent_launcher::AgentLaunchRequest {
            model: None,
            provider: None,
            continue_from: None,
            codename: None,
            agent: agent.to_string(),
            prompt: Some("do the thing".to_string()),
            mode: None,
            target: None,
            working_dir: None,
            run_id: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
        }
    }

    /// Register a fake node with a channel we hold onto, and return the
    /// connector + the receiver so tests can observe frames.
    fn setup(
        node_id: &str,
        dir: &std::path::Path,
    ) -> (TunnelHostConnector, mpsc::Receiver<Frame>, Arc<RunStore>) {
        let (tx, rx) = mpsc::channel(16);
        let run_store = Arc::new(RunStore::new(dir.join("runs")));
        let registry = Arc::new(NodeRegistry::new());
        registry.register(node_id, tx);
        let mirror = Arc::new(NodeMirror::new(Arc::clone(&run_store)));
        let conn = TunnelHostConnector::new(
            node_id,
            registry,
            mirror,
            Arc::clone(&run_store),
            std::sync::Arc::new(rupu_cp::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        );
        (conn, rx, run_store)
    }

    /// (1) `launch_run` on an ONLINE node creates a mirror run AND the node
    /// receives `Frame::Run` with the allocated run_id.
    #[tokio::test]
    async fn launch_run_online_creates_mirror_and_sends_frame() {
        let dir = tempdir().unwrap();
        let node_id = "node-tunnel-1";
        let (conn, mut rx, run_store) = setup(node_id, dir.path());

        let req = make_launch_req("my-workflow");
        let run_id = conn
            .launch_run(req)
            .await
            .expect("launch_run should succeed");

        // The mirror must have a record for this run_id.
        let record = run_store
            .load(&run_id)
            .expect("run should be in mirror store");
        assert_eq!(record.worker_id.as_deref(), Some(node_id));
        assert_eq!(record.workflow_name, "my-workflow");

        // The node must have received a Run frame with that run_id.
        let frame = rx.recv().await.expect("should receive a frame");
        match frame {
            Frame::Run { run_id: fid, spec } => {
                assert_eq!(fid, run_id, "frame run_id must match allocated run_id");
                assert_eq!(spec.name, "my-workflow");
                assert_eq!(spec.kind, RunSpecKind::Workflow);
            }
            other => panic!("expected Frame::Run, got {other:?}"),
        }
    }

    /// (2) `cancel_run` sends `Frame::Cancel` with the correct run_id.
    #[tokio::test]
    async fn cancel_run_sends_cancel_frame() {
        let dir = tempdir().unwrap();
        let node_id = "node-tunnel-2";
        let (conn, mut rx, _store) = setup(node_id, dir.path());

        // `cancel_run` sends the frame regardless of whether the run exists in the
        // mirror; the node decides what to do with it.
        let run_id = "run_CANCEL001";
        conn.cancel_run(run_id)
            .await
            .expect("cancel_run should succeed");

        let frame = rx.recv().await.expect("should receive a frame");
        match frame {
            Frame::Cancel { run_id: fid } => {
                assert_eq!(fid, run_id);
            }
            other => panic!("expected Frame::Cancel, got {other:?}"),
        }
    }

    /// (3) `launch_run` on an OFFLINE node → `HostConnectorError::Unreachable`
    /// AND the run store must be empty (no orphaned Running record).
    #[tokio::test]
    async fn launch_run_offline_node_returns_unreachable() {
        let dir = tempdir().unwrap();
        let run_store = Arc::new(RunStore::new(dir.path().join("runs")));
        // Do NOT register the node → it is offline.
        let registry = Arc::new(NodeRegistry::new());
        let mirror = Arc::new(NodeMirror::new(Arc::clone(&run_store)));
        // Keep a handle so we can inspect the store after the call.
        let run_store_check = Arc::clone(&run_store);
        let conn = TunnelHostConnector::new(
            "node-offline",
            registry,
            mirror,
            run_store,
            std::sync::Arc::new(rupu_cp::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        );

        let req = make_launch_req("some-wf");
        let err = conn
            .launch_run(req)
            .await
            .expect_err("should fail when node is offline");
        assert!(
            matches!(err, HostConnectorError::Unreachable(_)),
            "expected Unreachable, got {err:?}"
        );

        // The run store must be completely empty — live_conn() fails before
        // create_run() is called, so no orphaned Running record is created.
        let runs = run_store_check.list().unwrap_or_default();
        assert!(
            runs.is_empty(),
            "run store must be empty after offline launch_run; got {} run(s)",
            runs.len()
        );
    }

    /// (4) `list_runs` returns this node's mirrored runs and excludes other
    /// nodes' runs.
    #[tokio::test]
    async fn list_runs_scoped_to_node() {
        let dir = tempdir().unwrap();
        let run_store = Arc::new(RunStore::new(dir.path().join("runs")));
        let mirror = Arc::new(NodeMirror::new(Arc::clone(&run_store)));
        let registry = Arc::new(NodeRegistry::new());

        let my_node = "node-mine";
        let other_node = "node-other";

        // Seed two runs for my_node and one for other_node.
        let my_spec = make_spec("mine-wf");
        mirror
            .create_run("run_MINE001", my_node, &my_spec)
            .await
            .unwrap();
        mirror
            .create_run("run_MINE002", my_node, &my_spec)
            .await
            .unwrap();
        let other_spec = make_spec("other-wf");
        mirror
            .create_run("run_OTHER001", other_node, &other_spec)
            .await
            .unwrap();

        // Register my_node (online) so the connector can be built; list_runs
        // doesn't require a live connection.
        let (tx, _rx) = mpsc::channel(1);
        registry.register(my_node, tx);

        let conn = TunnelHostConnector::new(
            my_node,
            registry,
            mirror,
            Arc::clone(&run_store),
            std::sync::Arc::new(rupu_cp::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        );

        let params = RunListQuery {
            kind: RunKind::All,
            offset: 0,
            limit: 100,
            lifecycle: None,
        };
        let rows = conn
            .list_runs(params)
            .await
            .expect("list_runs should succeed");

        assert_eq!(rows.len(), 2, "should return exactly 2 runs for my_node");
        for row in &rows {
            let id = row["id"].as_str().unwrap_or("");
            assert!(id.starts_with("run_MINE"), "unexpected run in list: {id}");
        }
    }

    /// `info()` returns `reachable = true` when the node is online.
    #[tokio::test]
    async fn info_reachable_when_online() {
        let dir = tempdir().unwrap();
        let (conn, _rx, _store) = setup("node-info", dir.path());
        let info = conn.info().await.expect("info should succeed");
        assert!(info.reachable, "node should be reachable when registered");
    }

    /// `info()` returns `reachable = false` when the node is offline.
    #[tokio::test]
    async fn info_not_reachable_when_offline() {
        let dir = tempdir().unwrap();
        let run_store = Arc::new(RunStore::new(dir.path().join("runs")));
        let conn = TunnelHostConnector::new(
            "node-gone",
            Arc::new(NodeRegistry::new()),
            Arc::new(NodeMirror::new(Arc::clone(&run_store))),
            run_store,
            std::sync::Arc::new(rupu_cp::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        );
        let info = conn.info().await.expect("info should succeed");
        assert!(
            !info.reachable,
            "node should not be reachable when unregistered"
        );
    }

    /// `start_session` and `send_session_turn` return `Invalid` (unsupported).
    #[tokio::test]
    async fn unsupported_session_ops_return_invalid() {
        let dir = tempdir().unwrap();
        let (conn, _rx, _store) = setup("node-unsup", dir.path());

        let err = conn
            .start_session(rupu_cp::session_starter::SessionStartRequest {
                project_notes: None,
                tool_ceiling: None,
                mcp_tools: None,
                mcp_catalog_revision: None,
                effort: None,
                skill_preset: None,
                tools: None,
                agent: "a".into(),
                provider: None,
                model: None,
                workspace_id: None,
                idle: false,
                prompt: None,
                mode: None,
                target: None,
                working_dir: None,
                skills: Vec::new(),
                preload_skills: Vec::new(),
            })
            .await
            .expect_err("start_session should fail");
        assert!(matches!(err, HostConnectorError::Invalid(_)));

        let err = conn
            .send_session_turn(rupu_cp::session_sender::SendMessageRequest {
                project_notes: None,
                session_id: "s".into(),
                prompt: Some("hi".into()),
                skills: Vec::new(),
            })
            .await
            .expect_err("send_session_turn should fail");
        assert!(matches!(err, HostConnectorError::Invalid(_)));
    }

    /// `approve_run` sends `Frame::Approve` with the correct run_id and mode.
    #[tokio::test]
    async fn approve_run_sends_approve_frame() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store) = setup("node-approve", dir.path());

        conn.approve_run("run_01ABC", "bypass")
            .await
            .expect("approve_run should succeed");

        let frame = rx.recv().await.expect("should receive a frame");
        match frame {
            Frame::Approve { run_id, mode } => {
                assert_eq!(run_id, "run_01ABC");
                assert_eq!(mode, "bypass");
            }
            other => panic!("expected Frame::Approve, got {other:?}"),
        }
    }

    /// `reject_run` sends `Frame::Reject` with the correct run_id and reason.
    #[tokio::test]
    async fn reject_run_sends_reject_frame() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store) = setup("node-reject", dir.path());

        conn.reject_run("run_01ABC", Some("nope"))
            .await
            .expect("reject_run should succeed");

        match rx.recv().await.expect("should receive a frame") {
            Frame::Reject { run_id, reason } => {
                assert_eq!(run_id, "run_01ABC");
                assert_eq!(reason.as_deref(), Some("nope"));
            }
            other => panic!("expected Frame::Reject, got {other:?}"),
        }
    }

    /// Tunnel has no `Frame::Pause`/`Frame::Resume` variant — the node side
    /// has no cooperative-pause wiring, so `pause_run`/`resume_run` inherit
    /// `HostConnector`'s default `Unsupported` rather than faking a pause
    /// the node could never honor.
    #[tokio::test]
    async fn tunnel_pause_unsupported() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store) = setup("node-pause", dir.path());

        assert!(matches!(
            conn.pause_run("run_01PAUSE").await,
            Err(HostConnectorError::Unsupported(_))
        ));
        assert!(matches!(
            conn.resume_run("run_01PAUSE").await,
            Err(HostConnectorError::Unsupported(_))
        ));
        // No frame was sent to the node for either call.
        assert!(
            rx.try_recv().is_err(),
            "unsupported pause/resume must not send any frame"
        );
    }

    /// `approve_run` and `reject_run` on an OFFLINE node return `Unreachable`.
    #[tokio::test]
    async fn approve_reject_offline_node_returns_unreachable() {
        let dir = tempdir().unwrap();
        let run_store = Arc::new(RunStore::new(dir.path().join("runs")));
        // Do NOT register the node → it is offline.
        let registry = Arc::new(NodeRegistry::new());
        let mirror = Arc::new(NodeMirror::new(Arc::clone(&run_store)));
        let conn = TunnelHostConnector::new(
            "node-offline",
            registry,
            mirror,
            run_store,
            std::sync::Arc::new(rupu_cp::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        );

        let a = conn.approve_run("run_01ABC", "").await;
        assert!(matches!(a, Err(HostConnectorError::Unreachable(_))));

        let r = conn.reject_run("run_01ABC", None).await;
        assert!(matches!(r, Err(HostConnectorError::Unreachable(_))));
    }

    /// `launch_agent` creates a mirror run with `RunSpecKind::Agent`.
    #[tokio::test]
    async fn launch_agent_online_creates_mirror_and_sends_frame() {
        let dir = tempdir().unwrap();
        let node_id = "node-agent-1";
        let (conn, mut rx, run_store) = setup(node_id, dir.path());

        let req = make_agent_req("my-agent");
        let run_id = conn
            .launch_agent(req)
            .await
            .expect("launch_agent should succeed");

        let record = run_store.load(&run_id).unwrap();
        assert_eq!(record.worker_id.as_deref(), Some(node_id));
        assert_eq!(record.workflow_name, "my-agent");

        let frame = rx.recv().await.expect("should receive a frame");
        match frame {
            Frame::Run { run_id: fid, spec } => {
                assert_eq!(fid, run_id);
                assert_eq!(spec.kind, RunSpecKind::Agent);
                assert_eq!(spec.prompt.as_deref(), Some("do the thing"));
            }
            other => panic!("expected Frame::Run, got {other:?}"),
        }
    }

    /// `setup`, but the node registered through the Hello path with
    /// `capabilities`.
    fn setup_with_capabilities(
        node_id: &str,
        dir: &std::path::Path,
        capabilities: Vec<String>,
    ) -> (
        TunnelHostConnector,
        mpsc::Receiver<Frame>,
        Arc<RunStore>,
        Arc<rupu_cp::node::NodeConn>,
    ) {
        let (tx, rx) = mpsc::channel(16);
        let run_store = Arc::new(RunStore::new(dir.join("runs")));
        let registry = Arc::new(NodeRegistry::new());
        let node_conn =
            registry.register_with_hello(node_id, tx, capabilities, Some("0.0.1-test".into()));
        let mirror = Arc::new(NodeMirror::new(Arc::clone(&run_store)));
        let conn = TunnelHostConnector::new(
            node_id,
            registry,
            mirror,
            Arc::clone(&run_store),
            std::sync::Arc::new(rupu_cp::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        );
        (conn, rx, run_store, node_conn)
    }

    /// A placed unit's findings profile reaches the node in the Run frame.
    #[tokio::test]
    async fn launch_agent_carries_the_findings_profile_to_a_capable_node() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _run_store, _node_conn) = setup_with_capabilities(
            "node-fp-1",
            dir.path(),
            rupu_cp::node::protocol::node_capabilities(),
        );
        let mut req = make_agent_req("sec");
        req.findings_profile = Some(rupu_coverage::FindingProfile::Summary);
        let run_id = conn.launch_agent(req).await.expect("launch_agent");

        match rx.recv().await.expect("should receive a frame") {
            Frame::Run { run_id: fid, spec } => {
                assert_eq!(fid, run_id);
                assert_eq!(
                    spec.findings_profile,
                    Some(rupu_coverage::FindingProfile::Summary)
                );
            }
            other => panic!("expected Frame::Run, got {other:?}"),
        }
    }

    /// A node that never advertised support (an older `rupu node`) would drop
    /// the field and run under the agent's own profile — refuse instead, and
    /// leave no mirror run or frame behind.
    #[tokio::test]
    async fn launch_agent_refuses_a_profile_for_a_node_without_the_capability() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, run_store) = setup("node-fp-old", dir.path());
        let mut req = make_agent_req("sec");
        req.findings_profile = Some(rupu_coverage::FindingProfile::Full);

        let err = conn.launch_agent(req).await.unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unsupported(m) if m.contains("node-fp-old")),
            "{err:?}"
        );
        assert!(
            run_store.list().unwrap().is_empty(),
            "no orphaned mirror run"
        );
        assert!(rx.try_recv().is_err(), "no frame sent");
    }

    /// Without a profile an old node is fine — nothing changes for it.
    #[tokio::test]
    async fn launch_agent_without_a_profile_still_works_on_an_old_node() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _run_store) = setup("node-fp-old-2", dir.path());
        conn.launch_agent(make_agent_req("sec"))
            .await
            .expect("launch_agent");
        assert!(matches!(rx.recv().await, Some(Frame::Run { .. })));
    }

    /// A placed unit's engagement reaches the node in the Run frame.
    #[tokio::test]
    async fn launch_agent_carries_the_engagement_to_a_capable_node() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _run_store, _node_conn) = setup_with_capabilities(
            "node-ep-1",
            dir.path(),
            rupu_cp::node::protocol::node_capabilities(),
        );
        let mut req = make_agent_req("recon");
        req.engagement_profiles = vec!["network".into(), "web".into()];
        let run_id = conn.launch_agent(req).await.expect("launch_agent");

        match rx.recv().await.expect("should receive a frame") {
            Frame::Run { run_id: fid, spec } => {
                assert_eq!(fid, run_id);
                assert_eq!(spec.engagement_profiles, ["network", "web"]);
            }
            other => panic!("expected Frame::Run, got {other:?}"),
        }
    }

    /// A node that advertises the findings profile but not engagements (a
    /// build between the two) would drop the ids and run the unit on the
    /// `code` path — refuse, and leave no mirror run or frame behind.
    #[tokio::test]
    async fn launch_agent_refuses_an_engagement_for_a_node_without_the_capability() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, run_store, _node_conn) = setup_with_capabilities(
            "node-ep-old",
            dir.path(),
            vec![rupu_cp::node::protocol::CAP_AGENT_FINDINGS_PROFILE.to_string()],
        );
        let mut req = make_agent_req("recon");
        req.engagement_profiles = vec!["network".into()];

        let err = conn.launch_agent(req).await.unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unsupported(m)
                if m.contains("node-ep-old") && m.contains("`network`")),
            "{err:?}"
        );
        assert!(
            run_store.list().unwrap().is_empty(),
            "no orphaned mirror run"
        );
        assert!(rx.try_recv().is_err(), "no frame sent");
    }

    /// A placed unit's workflow-step skills reach the node in the Run frame.
    #[tokio::test]
    async fn launch_agent_carries_the_skills_to_a_capable_node() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _run_store, _node_conn) = setup_with_capabilities(
            "node-sk-1",
            dir.path(),
            rupu_cp::node::protocol::node_capabilities(),
        );
        let mut req = make_agent_req("recon");
        req.skills = vec!["pdf".into()];
        req.preload_skills = vec!["house-style".into()];
        let run_id = conn.launch_agent(req).await.expect("launch_agent");

        match rx.recv().await.expect("should receive a frame") {
            Frame::Run { run_id: fid, spec } => {
                assert_eq!(fid, run_id);
                assert_eq!(spec.skills, ["pdf"]);
                assert_eq!(spec.preload_skills, ["house-style"]);
            }
            other => panic!("expected Frame::Run, got {other:?}"),
        }
    }

    /// A node that advertises the other launch features but not
    /// `agent.skills` would drop the fields and run the unit without its
    /// step's skills — refuse, and leave no mirror run or frame behind.
    #[tokio::test]
    async fn launch_agent_refuses_skills_for_a_node_without_the_capability() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, run_store, _node_conn) = setup_with_capabilities(
            "node-sk-old",
            dir.path(),
            vec![
                rupu_cp::node::protocol::CAP_AGENT_FINDINGS_PROFILE.to_string(),
                rupu_cp::node::protocol::CAP_AGENT_ENGAGEMENT_PROFILE.to_string(),
            ],
        );
        let mut req = make_agent_req("recon");
        req.preload_skills = vec!["house-style".into()];

        let err = conn.launch_agent(req).await.unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unsupported(m)
                if m.contains("node-sk-old") && m.contains("skills") && m.contains("upgrade rupu")),
            "{err:?}"
        );
        assert!(
            run_store.list().unwrap().is_empty(),
            "no orphaned mirror run"
        );
        assert!(rx.try_recv().is_err(), "no frame sent");
    }

    /// A placed unit's workflow `messaging:` switch, the capability it needs
    /// and the refusal without it.
    fn messaging_cases() -> [(LaunchMessaging, &'static str, &'static str); 2] {
        [
            (
                LaunchMessaging::Off,
                rupu_cp::node::protocol::CAP_AGENT_NO_MESSAGING,
                "cannot run with its messaging off",
            ),
            (
                LaunchMessaging::Tools(vec!["msg.send".into()]),
                rupu_cp::node::protocol::CAP_AGENT_MESSAGING_TOOLS,
                "cannot run with only its workflow's messaging tools",
            ),
        ]
    }

    /// A placed unit's workflow `messaging:` switch rides the Run frame,
    /// which the node renders as `rupu run --no-messaging` /
    /// `--messaging-tool`.
    #[tokio::test]
    async fn launch_agent_carries_messaging_to_a_capable_node() {
        for (messaging, _, _) in messaging_cases() {
            let dir = tempdir().unwrap();
            let (conn, mut rx, _run_store, _node_conn) = setup_with_capabilities(
                "node-nm-1",
                dir.path(),
                rupu_cp::node::protocol::node_capabilities(),
            );
            let mut req = make_agent_req("recon");
            req.messaging = messaging.clone();
            let run_id = conn.launch_agent(req).await.expect("launch_agent");

            match rx.recv().await.expect("should receive a frame") {
                Frame::Run { run_id: fid, spec } => {
                    assert_eq!(fid, run_id);
                    assert_eq!(spec.messaging, messaging);
                }
                other => panic!("expected Frame::Run, got {other:?}"),
            }
        }
    }

    /// A node that advertises the other launch features but not the one the
    /// launch's messaging needs (a tools launch on a node advertising only
    /// `agent.no_messaging`, and the reverse) would drop the field and give
    /// the unit the default messaging tools: refuse, and leave no mirror run
    /// or frame behind.
    #[tokio::test]
    async fn launch_agent_refuses_messaging_for_a_node_without_the_capability() {
        for (messaging, cap, refusal) in messaging_cases() {
            let other = if cap == rupu_cp::node::protocol::CAP_AGENT_NO_MESSAGING {
                rupu_cp::node::protocol::CAP_AGENT_MESSAGING_TOOLS
            } else {
                rupu_cp::node::protocol::CAP_AGENT_NO_MESSAGING
            };
            let dir = tempdir().unwrap();
            let (conn, mut rx, run_store, _node_conn) = setup_with_capabilities(
                "node-nm-old",
                dir.path(),
                vec![
                    rupu_cp::node::protocol::CAP_AGENT_FINDINGS_PROFILE.to_string(),
                    rupu_cp::node::protocol::CAP_AGENT_SKILLS.to_string(),
                    other.to_string(),
                ],
            );
            let mut req = make_agent_req("recon");
            req.messaging = messaging.clone();

            let err = conn.launch_agent(req).await.unwrap_err();
            assert!(
                matches!(&err, HostConnectorError::Unsupported(m)
                    if m.contains("node-nm-old")
                        && m.contains(cap)
                        && m.contains(refusal)
                        && m.contains("upgrade rupu")),
                "{messaging:?}: {err:?}"
            );
            assert!(
                run_store.list().unwrap().is_empty(),
                "no orphaned mirror run"
            );
            assert!(rx.try_recv().is_err(), "no frame sent");
        }
    }

    // ── pull_finding_artifact ────────────────────────────────────────────────
    //
    // These play the node side by answering the `ArtifactPull` on the
    // connection's routing table, where the read pump would deliver it.

    #[tokio::test]
    async fn pull_finding_artifact_reassembles_node_chunks() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, node_conn) = setup_with_capabilities(
            "node-pull-1",
            dir.path(),
            rupu_cp::node::protocol::node_capabilities(),
        );
        let sha = "ab".repeat(32);
        let dest = dir.path().join("pulled");
        let pull = {
            let sha = sha.clone();
            let dest = dest.clone();
            tokio::spawn(async move { conn.pull_finding_artifact(&sha, &dest, 6).await })
        };
        let req = match rx.recv().await.unwrap() {
            Frame::ArtifactPull { req, sha256 } => {
                assert_eq!(sha256, sha);
                req
            }
            other => panic!("expected ArtifactPull, got {other:?}"),
        };
        node_conn
            .route_pull(
                &req,
                rupu_cp::node::PullMsg::Chunk {
                    seq: 0,
                    data: b"abc".to_vec(),
                },
            )
            .await;
        node_conn
            .route_pull(
                &req,
                rupu_cp::node::PullMsg::Chunk {
                    seq: 1,
                    data: b"def".to_vec(),
                },
            )
            .await;
        node_conn
            .route_pull(&req, rupu_cp::node::PullMsg::Done(None))
            .await;
        pull.await.unwrap().unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"abcdef");
    }

    #[tokio::test]
    async fn an_out_of_order_chunk_fails_the_pull() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, node_conn) = setup_with_capabilities(
            "node-pull-2",
            dir.path(),
            rupu_cp::node::protocol::node_capabilities(),
        );
        let dest = dir.path().join("pulled");
        let pull = {
            let dest = dest.clone();
            tokio::spawn(
                async move { conn.pull_finding_artifact(&"ab".repeat(32), &dest, 6).await },
            )
        };
        let Frame::ArtifactPull { req, .. } = rx.recv().await.unwrap() else {
            panic!("expected ArtifactPull")
        };
        node_conn
            .route_pull(
                &req,
                rupu_cp::node::PullMsg::Chunk {
                    seq: 1,
                    data: b"x".to_vec(),
                },
            )
            .await;
        assert!(matches!(
            pull.await.unwrap(),
            Err(HostConnectorError::Invalid(m)) if m.contains("out of order")
        ));
    }

    /// Once a pull has ended, the read pump's deliveries for it return at
    /// once — even past the channel's capacity — so a node still streaming
    /// an abandoned pull can never wedge the tunnel's read pump.
    #[tokio::test]
    async fn route_pull_never_blocks_once_the_pull_has_ended() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, node_conn) = setup_with_capabilities(
            "node-pull-3",
            dir.path(),
            rupu_cp::node::protocol::node_capabilities(),
        );
        let dest = dir.path().join("pulled");
        let pull = {
            let dest = dest.clone();
            tokio::spawn(async move {
                conn.pull_finding_artifact(&"ab".repeat(32), &dest, 1 << 30)
                    .await
            })
        };
        let Frame::ArtifactPull { req, .. } = rx.recv().await.unwrap() else {
            panic!("expected ArtifactPull")
        };
        node_conn
            .route_pull(
                &req,
                rupu_cp::node::PullMsg::Chunk {
                    seq: 7,
                    data: b"x".to_vec(),
                },
            )
            .await;
        assert!(pull.await.unwrap().is_err());
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            for seq in 0..64 {
                node_conn
                    .route_pull(&req, rupu_cp::node::PullMsg::Chunk { seq, data: vec![1] })
                    .await;
            }
        })
        .await
        .expect("route_pull blocked on a pull that already ended");
    }

    #[tokio::test]
    async fn a_node_error_ends_the_pull_as_not_found_naming_the_node() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, node_conn) = setup_with_capabilities(
            "node-pull-4",
            dir.path(),
            rupu_cp::node::protocol::node_capabilities(),
        );
        let dest = dir.path().join("pulled");
        let pull = {
            let dest = dest.clone();
            tokio::spawn(
                async move { conn.pull_finding_artifact(&"ab".repeat(32), &dest, 6).await },
            )
        };
        let Frame::ArtifactPull { req, .. } = rx.recv().await.unwrap() else {
            panic!("expected ArtifactPull")
        };
        node_conn
            .route_pull(
                &req,
                rupu_cp::node::PullMsg::Done(Some("artifact is not in this node's store".into())),
            )
            .await;
        let err = pull.await.unwrap().unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::NotFound(m)
                if m.contains("node-pull-4") && m.contains("not in this node's store")),
            "{err:?}"
        );
    }

    /// The transfer cap: more bytes than the recorded size abort the pull.
    #[tokio::test]
    async fn more_bytes_than_recorded_fail_the_pull() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, node_conn) = setup_with_capabilities(
            "node-pull-5",
            dir.path(),
            rupu_cp::node::protocol::node_capabilities(),
        );
        let dest = dir.path().join("pulled");
        let pull = {
            let dest = dest.clone();
            tokio::spawn(
                async move { conn.pull_finding_artifact(&"ab".repeat(32), &dest, 4).await },
            )
        };
        let Frame::ArtifactPull { req, .. } = rx.recv().await.unwrap() else {
            panic!("expected ArtifactPull")
        };
        node_conn
            .route_pull(
                &req,
                rupu_cp::node::PullMsg::Chunk {
                    seq: 0,
                    data: b"abc".to_vec(),
                },
            )
            .await;
        node_conn
            .route_pull(
                &req,
                rupu_cp::node::PullMsg::Chunk {
                    seq: 1,
                    data: b"de".to_vec(),
                },
            )
            .await;
        let err = pull.await.unwrap().unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Invalid(m) if m.contains("exceeds")),
            "{err:?}"
        );
        // Exactly the in-cap chunk, never the one that crossed the cap. Its
        // write may still be landing (tokio finishes a dropped file's queued
        // write on the blocking pool), so wait for it — the over-cap chunk
        // was never handed to the file, so nothing can follow it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let written = loop {
            let got = std::fs::read(&dest).unwrap_or_default();
            if got.len() >= 3 || std::time::Instant::now() > deadline {
                break got;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert_eq!(written, b"abc", "only the in-cap chunk is written");
    }

    /// A node that goes quiet mid-pull fails it after the idle timeout
    /// rather than pinning the caller forever.
    #[tokio::test(start_paused = true)]
    async fn a_silent_node_times_out_the_pull() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, _node_conn) = setup_with_capabilities(
            "node-pull-6",
            dir.path(),
            rupu_cp::node::protocol::node_capabilities(),
        );
        let dest = dir.path().join("pulled");
        let pull = {
            let dest = dest.clone();
            tokio::spawn(
                async move { conn.pull_finding_artifact(&"ab".repeat(32), &dest, 6).await },
            )
        };
        assert!(matches!(rx.recv().await, Some(Frame::ArtifactPull { .. })));
        let err = pull.await.unwrap().unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unreachable(m) if m.contains("node-pull-6")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_malformed_sha_is_refused_before_any_frame() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, _node_conn) = setup_with_capabilities(
            "node-pull-7",
            dir.path(),
            rupu_cp::node::protocol::node_capabilities(),
        );
        let err = conn
            .pull_finding_artifact("../../etc/passwd", &dir.path().join("x"), 6)
            .await
            .unwrap_err();
        assert!(matches!(err, HostConnectorError::Invalid(_)), "{err:?}");
        assert!(rx.try_recv().is_err(), "no frame sent");
    }

    #[tokio::test]
    async fn pull_finding_artifact_refuses_a_node_without_the_capability() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store) = setup("node-pull-old", dir.path());
        let err = conn
            .pull_finding_artifact(&"ab".repeat(32), &dir.path().join("x"), 6)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unsupported(m) if m.contains("node-pull-old")),
            "{err:?}"
        );
        // An older node can't parse the frame (a fatal parse on its side),
        // so nothing may be sent.
        assert!(rx.try_recv().is_err(), "no frame sent");
    }

    #[tokio::test]
    async fn pull_finding_artifact_on_an_offline_node_is_unreachable() {
        let dir = tempdir().unwrap();
        let run_store = Arc::new(RunStore::new(dir.path().join("runs")));
        let conn = TunnelHostConnector::new(
            "node-pull-offline",
            Arc::new(NodeRegistry::new()),
            Arc::new(NodeMirror::new(Arc::clone(&run_store))),
            run_store,
            std::sync::Arc::new(rupu_cp::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        );
        let err = conn
            .pull_finding_artifact(&"ab".repeat(32), &dir.path().join("x"), 6)
            .await
            .unwrap_err();
        assert!(matches!(err, HostConnectorError::Unreachable(_)), "{err:?}");
    }

    // ── ship_skills ──────────────────────────────────────────────────────────
    //
    // These play the node side: read the connector's frames off the channel
    // and answer on the connection's offer table, where the read pump would
    // deliver `SkillsNeed` / `SkillsStored`.

    use rupu_cp::host::skill_ship::{ShipOutcome, SkillBundle};
    use rupu_cp::node::OfferMsg;
    use rupu_skills::ship::{PackedSkill, ShippedSkillRef};

    fn write_skill(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let root = dir.join(name);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: The {name} skill.\n---\n\nDo {name}.\n"),
        )
        .unwrap();
        root
    }

    fn bundle_of(dir: &std::path::Path, names: &[&str]) -> SkillBundle {
        SkillBundle::new(
            names
                .iter()
                .map(|n| {
                    Arc::new(
                        rupu_skills::load_skill(&write_skill(dir, n), rupu_skills::Layer::Global)
                            .unwrap(),
                    )
                })
                .collect(),
        )
    }

    fn capable(
        node_id: &str,
        dir: &std::path::Path,
    ) -> (
        TunnelHostConnector,
        mpsc::Receiver<Frame>,
        Arc<RunStore>,
        Arc<rupu_cp::node::NodeConn>,
    ) {
        setup_with_capabilities(node_id, dir, rupu_cp::node::protocol::node_capabilities())
    }

    fn without_skill_bundle() -> Vec<String> {
        rupu_cp::node::protocol::node_capabilities()
            .into_iter()
            .filter(|c| c != rupu_cp::node::protocol::CAP_AGENT_SKILL_BUNDLE)
            .collect()
    }

    /// The next `SkillsOffer` on the channel: its id and refs.
    async fn recv_offer(rx: &mut mpsc::Receiver<Frame>) -> (String, Vec<ShippedSkillRef>) {
        match tokio::time::timeout(std::time::Duration::from_secs(60), rx.recv())
            .await
            .expect("timed out waiting for SkillsOffer")
        {
            Some(Frame::SkillsOffer { id, skills }) => (id, skills),
            other => panic!("expected SkillsOffer, got {other:?}"),
        }
    }

    /// Read offer `id`'s chunks for `needed` until each has its `last` one,
    /// checking `seq` order; returns each ref's reassembled archive.
    async fn recv_chunks(
        rx: &mut mpsc::Receiver<Frame>,
        id: &str,
        needed: &[ShippedSkillRef],
    ) -> Vec<(ShippedSkillRef, Vec<u8>)> {
        use base64::Engine as _;
        let mut got: Vec<(ShippedSkillRef, Vec<u8>, u64, bool)> = needed
            .iter()
            .map(|r| (r.clone(), Vec::new(), 0, false))
            .collect();
        while got.iter().any(|g| !g.3) {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(60), rx.recv())
                .await
                .expect("timed out waiting for SkillChunk")
                .expect("channel closed");
            let Frame::SkillChunk {
                id: cid,
                layer,
                name,
                hash,
                seq,
                data_b64,
                last,
            } = frame
            else {
                panic!("expected SkillChunk, got {frame:?}")
            };
            assert_eq!(cid, id);
            let g = got
                .iter_mut()
                .find(|g| g.0.layer == layer && g.0.name == name && g.0.content_hash == hash)
                .unwrap_or_else(|| panic!("chunk for {layer}:{name}, which was not needed"));
            assert!(!g.3, "chunk after the last one");
            assert_eq!(seq, g.2, "chunk out of order");
            g.2 += 1;
            g.1.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(data_b64)
                    .unwrap(),
            );
            g.3 = last;
        }
        got.into_iter().map(|(r, b, _, _)| (r, b)).collect()
    }

    /// Answer one whole offer: need `needed(offered)`, take its chunks, say
    /// they're stored. Returns what was offered and what arrived.
    async fn play_node(
        rx: &mut mpsc::Receiver<Frame>,
        node_conn: &rupu_cp::node::NodeConn,
        needed: impl Fn(&[ShippedSkillRef]) -> Vec<ShippedSkillRef>,
    ) -> (Vec<ShippedSkillRef>, Vec<(ShippedSkillRef, Vec<u8>)>) {
        let (id, offered) = recv_offer(rx).await;
        let needed = needed(&offered);
        node_conn
            .route_offer(
                &id,
                OfferMsg::Need {
                    skills: needed.clone(),
                    error: None,
                },
            )
            .await;
        let arrived = recv_chunks(rx, &id, &needed).await;
        if !needed.is_empty() {
            node_conn
                .route_offer(
                    &id,
                    OfferMsg::Stored {
                        stored: needed,
                        error: None,
                    },
                )
                .await;
        }
        (offered, arrived)
    }

    fn packed_of(bundle: &SkillBundle) -> Vec<Arc<PackedSkill>> {
        bundle.pack().unwrap()
    }

    /// Offer → need → chunks → stored: the node is sent only what it lacks,
    /// as the exact packed archive, and the unit launches with every skill.
    #[tokio::test]
    async fn ship_skills_sends_what_the_node_needs_and_returns_the_manifest() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, node_conn) = capable("node-ship-1", dir.path());
        let bundle = bundle_of(dir.path(), &["pdf", "sql"]);
        let packed = packed_of(&bundle);
        let ship = {
            let bundle = bundle.clone();
            tokio::spawn(async move { conn.ship_skills(&bundle).await })
        };
        let (offered, arrived) = play_node(&mut rx, &node_conn, |offered| {
            offered
                .iter()
                .filter(|r| r.name == "sql")
                .cloned()
                .collect()
        })
        .await;
        assert_eq!(
            offered,
            packed.iter().map(|p| p.reference()).collect::<Vec<_>>()
        );
        let sql = packed.iter().find(|p| p.name == "sql").unwrap();
        assert_eq!(arrived.len(), 1);
        assert_eq!(arrived[0].0, sql.reference());
        assert!(arrived[0].1 == sql.bytes, "chunks reassemble to the pack");
        match ship.await.unwrap().unwrap() {
            ShipOutcome::Shipped(m) => {
                assert_eq!(m.skills, offered, "the manifest names every skill")
            }
            other => panic!("expected Shipped, got {other:?}"),
        }
        assert!(rx.try_recv().is_err(), "nothing after the transfer");
    }

    /// A node that already holds everything needs nothing: no chunks, no
    /// `SkillsStored` to wait for.
    #[tokio::test]
    async fn ship_skills_to_a_node_needing_nothing_sends_no_chunks() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, node_conn) = capable("node-ship-none", dir.path());
        let bundle = bundle_of(dir.path(), &["pdf"]);
        let ship = {
            let bundle = bundle.clone();
            tokio::spawn(async move { conn.ship_skills(&bundle).await })
        };
        play_node(&mut rx, &node_conn, |_| Vec::new()).await;
        assert!(matches!(
            ship.await.unwrap().unwrap(),
            ShipOutcome::Shipped(_)
        ));
        assert!(rx.try_recv().is_err(), "no chunk was sent");
    }

    /// Twenty units bound for one node at once: one offer goes out, the rest
    /// wait on the ship lock and find the skills confirmed. A later ship
    /// sends nothing at all.
    #[tokio::test]
    async fn concurrent_ships_send_one_offer_and_a_later_ship_sends_none() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, node_conn) = capable("node-ship-20", dir.path());
        let conn = Arc::new(conn);
        let bundle = bundle_of(dir.path(), &["pdf", "sql"]);
        let ships: Vec<_> = (0..20)
            .map(|_| {
                let (conn, bundle) = (Arc::clone(&conn), bundle.clone());
                tokio::spawn(async move { conn.ship_skills(&bundle).await })
            })
            .collect();
        play_node(&mut rx, &node_conn, |offered| offered.to_vec()).await;
        for ship in ships {
            assert!(matches!(
                ship.await.unwrap().unwrap(),
                ShipOutcome::Shipped(_)
            ));
        }
        assert!(rx.try_recv().is_err(), "exactly one SkillsOffer");

        assert!(matches!(
            conn.ship_skills(&bundle).await.unwrap(),
            ShipOutcome::Shipped(_)
        ));
        assert!(rx.try_recv().is_err(), "a second ship sends nothing");
    }

    /// An empty bundle needs nothing, whatever the node supports.
    #[tokio::test]
    async fn an_empty_bundle_is_not_needed() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, _node_conn) =
            setup_with_capabilities("node-ship-empty", dir.path(), without_skill_bundle());
        assert_eq!(
            conn.ship_skills(&SkillBundle::default()).await.unwrap(),
            ShipOutcome::NotNeeded
        );
        assert!(rx.try_recv().is_err());
    }

    /// An offline node can't be shipped to.
    #[tokio::test]
    async fn ship_skills_to_an_offline_node_is_unreachable() {
        let dir = tempdir().unwrap();
        let run_store = Arc::new(RunStore::new(dir.path().join("runs")));
        let conn = TunnelHostConnector::new(
            "node-ship-offline",
            Arc::new(NodeRegistry::new()),
            Arc::new(NodeMirror::new(Arc::clone(&run_store))),
            run_store,
            std::sync::Arc::new(rupu_cp::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        );
        let err = conn
            .ship_skills(&bundle_of(dir.path(), &["pdf"]))
            .await
            .unwrap_err();
        assert!(matches!(err, HostConnectorError::Unreachable(_)), "{err:?}");
    }

    /// A node without `agent.skill_bundle` is a visible downgrade with no
    /// frame sent (an older node's frame parse is fatal) — and not memoised:
    /// once it reconnects upgraded, the next ship offers.
    #[tokio::test]
    async fn an_incapable_node_downgrades_unmemoised_and_ships_once_upgraded() {
        let dir = tempdir().unwrap();
        let node_id = "node-ship-old";
        let (conn, mut rx, _store, _node_conn) =
            setup_with_capabilities(node_id, dir.path(), without_skill_bundle());
        let bundle = bundle_of(dir.path(), &["pdf"]);
        match conn.ship_skills(&bundle).await.unwrap() {
            ShipOutcome::Unsupported(m) => assert_eq!(
                m,
                format!(
                    "host {node_id}: node {node_id} (rupu 0.0.1-test) can't receive shipped \
                     skills; upgrade rupu there"
                )
            ),
            other => panic!("expected Unsupported, got {other:?}"),
        }
        assert!(rx.try_recv().is_err(), "no frame to an incapable node");

        let (tx2, mut rx2) = mpsc::channel(16);
        let upgraded = conn.registry.register_with_hello(
            node_id,
            tx2,
            rupu_cp::node::protocol::node_capabilities(),
            Some("9.9.9".into()),
        );
        let conn = Arc::new(conn);
        let ship = {
            let (conn, bundle) = (Arc::clone(&conn), bundle.clone());
            tokio::spawn(async move { conn.ship_skills(&bundle).await })
        };
        play_node(&mut rx2, &upgraded, |offered| offered.to_vec()).await;
        assert!(matches!(
            ship.await.unwrap().unwrap(),
            ShipOutcome::Shipped(_)
        ));
    }

    /// The tunnel closing mid-offer fails the ship at once as `Unreachable`;
    /// nothing was confirmed, so the next ship offers again.
    #[tokio::test]
    async fn a_disconnect_mid_offer_is_unreachable_and_a_retry_offers_again() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, node_conn) = capable("node-ship-drop", dir.path());
        let conn = Arc::new(conn);
        let bundle = bundle_of(dir.path(), &["pdf"]);
        let ship = {
            let (conn, bundle) = (Arc::clone(&conn), bundle.clone());
            tokio::spawn(async move { conn.ship_skills(&bundle).await })
        };
        recv_offer(&mut rx).await;
        node_conn.close_pulls();
        let err = tokio::time::timeout(std::time::Duration::from_secs(60), ship)
            .await
            .expect("the ship outlived the tunnel")
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unreachable(m) if m.contains("node-ship-drop")),
            "{err:?}"
        );

        let ship = {
            let (conn, bundle) = (Arc::clone(&conn), bundle.clone());
            tokio::spawn(async move { conn.ship_skills(&bundle).await })
        };
        let (offered, _) = play_node(&mut rx, &node_conn, |offered| offered.to_vec()).await;
        assert_eq!(offered.len(), 1, "the retry offers the skill again");
        assert!(matches!(
            ship.await.unwrap().unwrap(),
            ShipOutcome::Shipped(_)
        ));
    }

    /// `SkillsStored` must list exactly what was needed: one missing a ref
    /// fails the ship, and confirms nothing.
    #[tokio::test]
    async fn a_stored_answer_missing_a_ref_is_an_error() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, node_conn) = capable("node-ship-short", dir.path());
        let conn = Arc::new(conn);
        let bundle = bundle_of(dir.path(), &["pdf", "sql"]);
        let ship = {
            let (conn, bundle) = (Arc::clone(&conn), bundle.clone());
            tokio::spawn(async move { conn.ship_skills(&bundle).await })
        };
        let (id, offered) = recv_offer(&mut rx).await;
        node_conn
            .route_offer(
                &id,
                OfferMsg::Need {
                    skills: offered.clone(),
                    error: None,
                },
            )
            .await;
        recv_chunks(&mut rx, &id, &offered).await;
        node_conn
            .route_offer(
                &id,
                OfferMsg::Stored {
                    stored: offered[..1].to_vec(),
                    error: None,
                },
            )
            .await;
        let err = ship.await.unwrap().unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Invalid(m)
                if m.starts_with("host node-ship-short: ") && m.contains("sql")),
            "{err:?}"
        );

        let ship = {
            let (conn, bundle) = (Arc::clone(&conn), bundle.clone());
            tokio::spawn(async move { conn.ship_skills(&bundle).await })
        };
        let (offered, _) = play_node(&mut rx, &node_conn, |offered| offered.to_vec()).await;
        assert_eq!(offered.len(), 2, "nothing was confirmed");
        assert!(matches!(
            ship.await.unwrap().unwrap(),
            ShipOutcome::Shipped(_)
        ));
    }

    /// The node's errors fail the ship with its text: a refused offer
    /// (`SkillsNeed` error) and a failed transfer (`SkillsStored` error).
    #[tokio::test]
    async fn a_node_error_fails_the_ship_with_its_text() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, node_conn) = capable("node-ship-err", dir.path());
        let conn = Arc::new(conn);
        let bundle = bundle_of(dir.path(), &["pdf"]);

        let ship = {
            let (conn, bundle) = (Arc::clone(&conn), bundle.clone());
            tokio::spawn(async move { conn.ship_skills(&bundle).await })
        };
        let (id, _) = recv_offer(&mut rx).await;
        node_conn
            .route_offer(
                &id,
                OfferMsg::Need {
                    skills: Vec::new(),
                    error: Some("too many skill offers in flight".into()),
                },
            )
            .await;
        let err = ship.await.unwrap().unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Invalid(m)
                if m == "host node-ship-err: too many skill offers in flight"),
            "{err:?}"
        );

        let ship = {
            let (conn, bundle) = (Arc::clone(&conn), bundle.clone());
            tokio::spawn(async move { conn.ship_skills(&bundle).await })
        };
        let (id, offered) = recv_offer(&mut rx).await;
        node_conn
            .route_offer(
                &id,
                OfferMsg::Need {
                    skills: offered.clone(),
                    error: None,
                },
            )
            .await;
        recv_chunks(&mut rx, &id, &offered).await;
        node_conn
            .route_offer(
                &id,
                OfferMsg::Stored {
                    stored: Vec::new(),
                    error: Some("skill global:pdf: hash mismatch".into()),
                },
            )
            .await;
        let err = ship.await.unwrap().unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Invalid(m)
                if m == "host node-ship-err: skill global:pdf: hash mismatch"),
            "{err:?}"
        );
    }

    /// A `SkillsNeed` naming a skill that wasn't offered is refused before a
    /// byte is sent.
    #[tokio::test]
    async fn a_need_for_an_unoffered_skill_is_an_error() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, node_conn) = capable("node-ship-stray", dir.path());
        let bundle = bundle_of(dir.path(), &["pdf"]);
        let ship = {
            let bundle = bundle.clone();
            tokio::spawn(async move { conn.ship_skills(&bundle).await })
        };
        let (id, offered) = recv_offer(&mut rx).await;
        let mut stray = offered[0].clone();
        stray.name = "sql".into();
        node_conn
            .route_offer(
                &id,
                OfferMsg::Need {
                    skills: vec![stray],
                    error: None,
                },
            )
            .await;
        let err = ship.await.unwrap().unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Invalid(m) if m.contains("global:sql")),
            "{err:?}"
        );
        assert!(rx.try_recv().is_err(), "no chunk was sent");
    }

    fn sample_manifest() -> rupu_skills::ship::SkillBundleManifest {
        rupu_skills::ship::SkillBundleManifest {
            version: rupu_skills::ship::SkillBundleManifest::VERSION,
            skills: vec![ShippedSkillRef {
                layer: rupu_skills::Layer::Global,
                name: "pdf".into(),
                content_hash: "ab".repeat(32),
            }],
        }
    }

    /// A shipped unit's manifest reaches a capable node in the Run frame.
    #[tokio::test]
    async fn launch_agent_carries_the_skill_bundle_to_a_capable_node() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, _store, _node_conn) = capable("node-sb-1", dir.path());
        let mut req = make_agent_req("recon");
        req.skill_bundle = Some(sample_manifest());
        let run_id = conn.launch_agent(req).await.expect("launch_agent");
        match rx.recv().await.expect("should receive a frame") {
            Frame::Run { run_id: fid, spec } => {
                assert_eq!(fid, run_id);
                assert_eq!(spec.skill_bundle, Some(sample_manifest()));
            }
            other => panic!("expected Frame::Run, got {other:?}"),
        }
    }

    /// A node without `agent.skill_bundle` would drop the manifest and run
    /// the unit without its shipped skills — refuse, leaving no mirror run
    /// or frame behind.
    #[tokio::test]
    async fn launch_agent_refuses_a_skill_bundle_for_a_node_without_the_capability() {
        let dir = tempdir().unwrap();
        let (conn, mut rx, run_store, _node_conn) =
            setup_with_capabilities("node-sb-old", dir.path(), without_skill_bundle());
        let mut req = make_agent_req("recon");
        req.skill_bundle = Some(sample_manifest());
        let err = conn.launch_agent(req).await.unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unsupported(m)
                if m.starts_with("host node-sb-old: ") && m.contains("shipped skills")
                    && m.contains("upgrade rupu")),
            "{err:?}"
        );
        assert!(
            run_store.list().unwrap().is_empty(),
            "no orphaned mirror run"
        );
        assert!(rx.try_recv().is_err(), "no frame sent");
    }
}

// ── Resume-worker invariant ───────────────────────────────────────────────────

/// Primary invariant: a mirrored awaiting-approval run (worker_id = tunnel
/// node) with no `resume_requested_at` marker is never returned by
/// `list_pending_resume`. The tunnel approve path sends a Frame::Approve
/// instead of calling `request_resume_approval`, so the marker is never set.
/// This test locks that invariant and will fail if a future change makes the
/// tunnel path set the marker.
#[test]
fn mirrored_awaiting_run_is_not_pending_resume() {
    use rupu_orchestrator::{RunRecord, RunStatus, RunStore};
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let store = RunStore::new(dir.path().join("runs"));

    // Construct a RunRecord in AwaitingApproval — same field layout as the
    // sample_record helper in rupu-orchestrator/src/runs.rs tests, but with
    // status = AwaitingApproval, awaiting_step_id set, and — crucially —
    // resume_requested_at = None (no marker).
    let rec = RunRecord {
        customer: None,
        id: "run_node_1".to_string(),
        workflow_name: "gate-workflow".to_string(),
        status: RunStatus::AwaitingApproval,
        inputs: BTreeMap::new(),
        event: None,
        workspace_id: String::new(),
        workspace_path: dir.path().to_path_buf(),
        transcript_dir: dir.path().to_path_buf(),
        started_at: chrono::Utc::now(),
        finished_at: None,
        error_message: None,
        awaiting: Vec::new(),
        awaiting_step_id: Some("gate-step".to_string()),
        approval_prompt: Some("approve?".to_string()),
        awaiting_since: Some(chrono::Utc::now()),
        expires_at: None,
        issue_ref: None,
        issue: None,
        parent_run_id: None,
        backend_id: None,
        worker_id: Some("node_abc".to_string()),
        artifact_manifest_path: None,
        runner_pid: None,
        source_wake_id: None,
        active_step_id: None,
        active_step_kind: None,
        active_step_agent: None,
        active_step_transcript_path: None,
        resume_requested_at: None,
        resume_claimed_at: None,
        resume_claimed_by: None,
        resume_mode: None,
        resume_gate_id: None,
        resume_approver: None,
        resume_rerequested_at: None,
        reject_cleanup_pending: None,
        engagement_profiles: Vec::new(),
        permission_mode: None,
        final_output: None,
        loop_progress: Default::default(),
        gate_decisions: Vec::new(),
        system_prompt_suffix: None,
        codename: None,
        cause: None,
    };
    store.create(rec, "").unwrap();

    let pending = store.list_pending_resume(chrono::Utc::now()).unwrap();
    assert!(
        pending.iter().all(|r| r.id != "run_node_1"),
        "mirrored awaiting-approval run must not be queued for the local resume worker"
    );
}

/// Primary invariant (SSH): an awaiting-approval run attributed to an SSH host
/// (`worker_id = host_ssh_1`) with no `resume_requested_at` marker is never
/// returned by `list_pending_resume`. The SSH dispatch path does not call
/// `request_resume_approval`, so the marker is never set. This test locks that
/// invariant and will fail if a future change makes the SSH path set the marker.
#[test]
fn mirrored_awaiting_run_is_not_pending_resume_ssh_host() {
    use rupu_orchestrator::{RunRecord, RunStatus, RunStore};
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let store = RunStore::new(dir.path().join("runs"));

    // Construct a RunRecord in AwaitingApproval attributed to an SSH host.
    // Crucially resume_requested_at = None (no marker).
    let rec = RunRecord {
        customer: None,
        id: "run_ssh_1".to_string(),
        workflow_name: "gate-workflow".to_string(),
        status: RunStatus::AwaitingApproval,
        inputs: BTreeMap::new(),
        event: None,
        workspace_id: String::new(),
        workspace_path: dir.path().to_path_buf(),
        transcript_dir: dir.path().to_path_buf(),
        started_at: chrono::Utc::now(),
        finished_at: None,
        error_message: None,
        awaiting: Vec::new(),
        awaiting_step_id: Some("gate-step".to_string()),
        approval_prompt: Some("approve?".to_string()),
        awaiting_since: Some(chrono::Utc::now()),
        expires_at: None,
        issue_ref: None,
        issue: None,
        parent_run_id: None,
        backend_id: None,
        worker_id: Some("host_ssh_1".to_string()),
        artifact_manifest_path: None,
        runner_pid: None,
        source_wake_id: None,
        active_step_id: None,
        active_step_kind: None,
        active_step_agent: None,
        active_step_transcript_path: None,
        resume_requested_at: None,
        resume_claimed_at: None,
        resume_claimed_by: None,
        resume_mode: None,
        resume_gate_id: None,
        resume_approver: None,
        resume_rerequested_at: None,
        reject_cleanup_pending: None,
        engagement_profiles: Vec::new(),
        permission_mode: None,
        final_output: None,
        loop_progress: Default::default(),
        gate_decisions: Vec::new(),
        system_prompt_suffix: None,
        codename: None,
        cause: None,
    };
    store.create(rec, "").unwrap();

    let pending = store.list_pending_resume(chrono::Utc::now()).unwrap();
    assert!(
        pending.iter().all(|r| r.id != "run_ssh_1"),
        "ssh-host awaiting-approval run must not be queued for the local resume worker"
    );
}

#[test]
fn mirrored_awaiting_run_is_not_pending_resume_bucket_host() {
    use rupu_orchestrator::{RunRecord, RunStatus, RunStore};
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let store = RunStore::new(dir.path().join("runs"));

    // Construct a RunRecord in AwaitingApproval attributed to a Bucket host.
    // Crucially resume_requested_at = None (no marker).
    let rec = RunRecord {
        customer: None,
        id: "run_bucket_1".to_string(),
        workflow_name: "gate-workflow".to_string(),
        status: RunStatus::AwaitingApproval,
        inputs: BTreeMap::new(),
        event: None,
        workspace_id: String::new(),
        workspace_path: dir.path().to_path_buf(),
        transcript_dir: dir.path().to_path_buf(),
        started_at: chrono::Utc::now(),
        finished_at: None,
        error_message: None,
        awaiting: Vec::new(),
        awaiting_step_id: Some("gate-step".to_string()),
        approval_prompt: Some("approve?".to_string()),
        awaiting_since: Some(chrono::Utc::now()),
        expires_at: None,
        issue_ref: None,
        issue: None,
        parent_run_id: None,
        backend_id: None,
        worker_id: Some("host_bucket_1".to_string()),
        artifact_manifest_path: None,
        runner_pid: None,
        source_wake_id: None,
        active_step_id: None,
        active_step_kind: None,
        active_step_agent: None,
        active_step_transcript_path: None,
        resume_requested_at: None,
        resume_claimed_at: None,
        resume_claimed_by: None,
        resume_mode: None,
        resume_gate_id: None,
        resume_approver: None,
        resume_rerequested_at: None,
        reject_cleanup_pending: None,
        engagement_profiles: Vec::new(),
        permission_mode: None,
        final_output: None,
        loop_progress: Default::default(),
        gate_decisions: Vec::new(),
        system_prompt_suffix: None,
        codename: None,
        cause: None,
    };
    store.create(rec, "").unwrap();

    let pending = store.list_pending_resume(chrono::Utc::now()).unwrap();
    assert!(
        pending.iter().all(|r| r.id != "run_bucket_1"),
        "bucket-host awaiting-approval run must not be queued for the local resume worker"
    );
}

/// A `Hello` with a wrong token → server closes the connection and the node
/// is NOT registered.
#[tokio::test]
async fn ws_bad_token_closes_connection_and_not_registered() {
    use rupu_workspace::{enroll_node, HostStore};
    use tempfile::tempdir;
    use tokio_tungstenite::connect_async;

    let dir = tempdir().unwrap();

    // Enroll a tunnel host.
    let host_store = HostStore {
        root: dir.path().join("hosts"),
    };
    let (host, _correct_token) = enroll_node(&host_store, "test-node-bad").unwrap();

    let node_id = match &host.transport {
        rupu_workspace::HostTransport::Tunnel { node_id } => node_id.clone(),
        _ => panic!("expected Tunnel transport"),
    };

    let (addr, registry) = spawn_cp_with_state(dir.path()).await;

    let url = format!("ws://{addr}/api/node/connect");
    let (mut ws, _) = connect_async(&url).await.expect("WS connect failed");

    // Send Hello with a WRONG token.
    send_frame(
        &mut ws,
        &Frame::Hello {
            node_id: node_id.clone(),
            auth: rupu_cp::node::Auth::Token {
                token: "this-is-not-the-right-token".to_string(),
            },
            rupu_version: "test".to_string(),
            capabilities: vec![],
        },
    )
    .await;

    // Expect the server to close (None from recv_frame) or send Close.
    let response = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
        .await
        .expect("timed out waiting for server close");

    assert!(
        response.is_none(),
        "expected connection close after bad token, got frame {response:?}"
    );

    // Node must NOT be online.
    assert!(
        !registry.is_online(&node_id),
        "node should NOT be registered after bad-token Hello"
    );
}

// ── Dial-home tunnel end-to-end ───────────────────────────────────────────────

/// End-to-end integration test proving the full dial-home tunnel flow.
///
/// Uses a hand-rolled fake WS client (not the real `rupu node` agent).
///
/// Flow:
///   1. Spin the CP router on a real `TcpListener` (AppState already wires
///      tunnel deps — no separate launcher required for the remote-host path).
///   2. Enroll a node via `state.hosts.enroll_node` → get (host, token, node_id).
///   3. Fake WS client sends `Hello` with the valid token → asserts `Welcome`.
///   4. Central: `POST /api/agents/smoke-agent/run` with `host=node_id` → node
///      receives `Frame::Run`; capture the CP-allocated `run_id`.
///   5. Fake node replies: two `Artifact(Events)` frames + `RunFinished(completed)`.
///      Event lines are valid `rupu_orchestrator::executor::Event` JSON so the
///      `FileTailRunSource` SSE reader can parse them.
///   6. Poll `GET /api/runs?host=node_id` until `run_id` appears with
///      `host_id == node_id` (bounded 3 s retry loop).
///   7. `GET /api/runs/<run_id>/log?host=node_id` → SSE stream; assert
///      `text/event-stream` and find the `step_started` event in the stream.
///   8. `POST /api/runs/<run_id>/cancel?host=node_id` → assert the fake node
///      receives `Frame::Cancel{run_id}`.
#[tokio::test]
async fn tunnel_e2e_dispatch_mirror_observe_cancel() {
    use futures_util::TryStreamExt as _;
    use rupu_cp::node::{ArtifactFile, Auth, Frame, RunSpecKind};
    use rupu_workspace::HostTransport;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::io::AsyncBufReadExt as _;
    use tokio_tungstenite::connect_async;

    let dir = tempdir().unwrap();

    // ── 1. Build AppState ─────────────────────────────────────────────────────
    //
    // `AppState::new` already wires node_registry + node_mirror + tunnel deps
    // into the HostRegistry, so no `.with_launcher()` is needed: the remote-
    // host path (`host != "local"`) routes via TunnelHostConnector directly.
    let state =
        rupu_cp::state::AppState::new(dir.path().into(), rupu_config::PricingConfig::default());
    let run_store = Arc::clone(&state.run_store);
    let node_registry = Arc::clone(&state.node_registry);

    // ── 2. Enroll a tunnel node ────────────────────────────────────────────────
    let (host, token) = state
        .hosts
        .enroll_node("e2e-smoke-node")
        .expect("enroll_node should succeed");

    let node_id = match &host.transport {
        HostTransport::Tunnel { node_id } => node_id.clone(),
        _ => panic!("expected Tunnel transport after enroll_node"),
    };
    // For Tunnel hosts, host.id == node_id (by construction in enroll_node).
    assert_eq!(
        host.id, node_id,
        "host.id must equal node_id for Tunnel hosts"
    );

    // ── Spin the server ────────────────────────────────────────────────────────
    let app = rupu_cp::server::router(state, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // ── 3. Fake WS client: Hello → Welcome ────────────────────────────────────
    let ws_url = format!("ws://{addr}/api/node/connect");
    let (mut ws, _) = connect_async(&ws_url)
        .await
        .expect("WS connect should succeed");

    send_frame(
        &mut ws,
        &Frame::Hello {
            node_id: node_id.clone(),
            auth: Auth::Token { token },
            rupu_version: "e2e-test".to_string(),
            capabilities: vec![],
        },
    )
    .await;

    let welcome = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
        .await
        .expect("timed out waiting for Welcome")
        .expect("WS closed before Welcome");
    assert!(
        matches!(welcome, Frame::Welcome { .. }),
        "expected Welcome, got {welcome:?}"
    );

    // Give the server's WS task time to register the node before dispatching.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        node_registry.is_online(&node_id),
        "node should be online in the registry after Welcome"
    );

    // ── 4. Dispatch via central HTTP ────────────────────────────────────────────
    //
    // POST /api/agents/:name/run with host=node_id routes to
    // TunnelHostConnector::launch_agent, which creates a mirror run and sends
    // Frame::Run to the connected node. No agent definition file is needed on
    // the central CP — the connector sends the spec to the node as-is.
    let dispatch_resp = client
        .post(format!("http://{addr}/api/agents/smoke-agent/run"))
        .json(&serde_json::json!({
            "host": node_id,
            "prompt": "e2e smoke test"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        dispatch_resp.status(),
        reqwest::StatusCode::OK,
        "agent dispatch should return 200"
    );

    let dispatch_body: serde_json::Value = dispatch_resp.json().await.unwrap();
    let run_id = dispatch_body["run_id"]
        .as_str()
        .expect("dispatch response must include run_id")
        .to_string();
    assert_eq!(
        dispatch_body["host_id"].as_str(),
        Some(node_id.as_str()),
        "dispatch response must echo the node_id as host_id"
    );

    // Fake node receives Frame::Run with the CP-allocated run_id.
    let run_frame = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
        .await
        .expect("timed out waiting for Run frame")
        .expect("WS closed before Run frame");

    if let Frame::Run {
        run_id: ref fid,
        ref spec,
    } = run_frame
    {
        assert_eq!(
            fid, &run_id,
            "frame run_id must match the CP-allocated run_id"
        );
        assert_eq!(spec.kind, RunSpecKind::Agent, "spec kind must be Agent");
        assert_eq!(spec.name, "smoke-agent", "spec name must match");
        assert_eq!(
            spec.prompt.as_deref(),
            Some("e2e smoke test"),
            "prompt must be forwarded in the spec"
        );
    } else {
        panic!("expected Frame::Run, got {run_frame:?}");
    }

    // ── 5. Fake node streams artifacts + signals completion ─────────────────────
    //
    // Event lines must be valid rupu_orchestrator::executor::Event JSON so that
    // FileTailRunSource can parse and re-emit them via the SSE log endpoint.
    // StepStarted requires: run_id, step_id, kind (snake_case StepKind), agent.
    // StepCompleted requires: run_id, step_id, success, duration_ms.
    let event_step_started = format!(
        r#"{{"type":"step_started","run_id":"{run_id}","step_id":"s1","kind":"linear","agent":"smoke-agent"}}"#
    );
    let event_step_completed = format!(
        r#"{{"type":"step_completed","run_id":"{run_id}","step_id":"s1","success":true,"duration_ms":1}}"#
    );

    send_frame(
        &mut ws,
        &Frame::Artifact {
            run_id: run_id.clone(),
            file: ArtifactFile::Events,
            line: event_step_started,
        },
    )
    .await;
    send_frame(
        &mut ws,
        &Frame::Artifact {
            run_id: run_id.clone(),
            file: ArtifactFile::Events,
            line: event_step_completed,
        },
    )
    .await;
    send_frame(
        &mut ws,
        &Frame::RunFinished {
            run_id: run_id.clone(),
            status: "completed".to_string(),
        },
    )
    .await;

    // ── 6. Poll central mirror ─────────────────────────────────────────────────
    //
    // The server's WS read pump processes frames asynchronously; wait up to 3 s
    // for the run to appear in GET /api/runs?host=<node_id>.
    //
    // NOTE: the run row appearing does NOT imply both Artifact lines have hit
    // disk. This block used to claim TCP ordering made that guaranteed; it
    // does not, and the events.jsonl assertion below raced through on a fast
    // dev machine while failing in CI. That assertion now polls too.
    let run_id_for_poll = run_id.clone();
    let node_id_for_poll = node_id.clone();
    let client_for_poll = client.clone();
    tokio::time::timeout(std::time::Duration::from_secs(60), async move {
        loop {
            let resp = client_for_poll
                .get(format!("http://{addr}/api/runs?host={node_id_for_poll}"))
                .send()
                .await
                .unwrap();
            if resp.status() == reqwest::StatusCode::OK {
                let rows: Vec<serde_json::Value> = resp.json().await.unwrap();
                if let Some(row) = rows
                    .iter()
                    .find(|r| r["id"].as_str() == Some(run_id_for_poll.as_str()))
                {
                    assert_eq!(
                        row["host_id"].as_str(),
                        Some(node_id_for_poll.as_str()),
                        "run row must carry node_id as host_id"
                    );
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("run should appear in the central mirror within 3 s");

    // Verify directly via RunStore: status must be Completed, worker_id == node_id.
    let record = run_store
        .load(&run_id)
        .expect("run must be loadable from central store");
    assert_eq!(
        record.worker_id.as_deref(),
        Some(node_id.as_str()),
        "worker_id must carry the node_id attribution"
    );

    // events.jsonl must have exactly two lines (the Artifact frames we sent).
    let events_path = run_store.events_path(&run_id);
    // Poll for both lines rather than reading once: the writes are async with
    // respect to the run row appearing in the mirror.
    let events_content = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&events_path) {
                if text.lines().count() >= 2 {
                    return text;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let seen = std::fs::read_to_string(&events_path).unwrap_or_default();
        panic!(
            "events.jsonl did not reach 2 lines within 3 s; saw {} line(s)",
            seen.lines().count()
        )
    });
    let event_lines: Vec<&str> = events_content.lines().collect();
    assert_eq!(
        event_lines.len(),
        2,
        "events.jsonl must have exactly 2 lines after 2 Artifact frames"
    );

    // ── 7. GET log endpoint → SSE stream contains the step_started event ────────
    //
    // GET /api/runs/:id/log?host=<node_id> calls TunnelHostConnector::stream_run_events
    // → open_run_events_tail → FileTailRunSource tails the central events.jsonl.
    let log_resp = client
        .get(format!(
            "http://{addr}/api/runs/{run_id}/log?host={node_id}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(
        log_resp.status(),
        reqwest::StatusCode::OK,
        "log endpoint must return 200"
    );
    let ct = log_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.contains("text/event-stream"),
        "log endpoint must return text/event-stream; got {ct:?}"
    );

    let stream = log_resp.bytes_stream().map_err(std::io::Error::other);
    let async_reader = tokio_util::io::StreamReader::new(stream);
    let mut lines = tokio::io::BufReader::new(async_reader).lines();

    let found_event = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(data) = line.strip_prefix("data: ") {
                if data.contains("step_started") {
                    return true;
                }
            }
        }
        false
    })
    .await
    .expect("SSE log stream read timed out");
    assert!(
        found_event,
        "SSE log stream must contain the step_started event"
    );

    // ── 8. Cancel → fake node receives Frame::Cancel ────────────────────────────
    //
    // TunnelHostConnector::cancel_run sends Frame::Cancel to the node via the
    // live WS connection (still open — the fake WS client stays connected after
    // RunFinished; only the node decides when to close).
    let cancel_resp = client
        .post(format!(
            "http://{addr}/api/runs/{run_id}/cancel?host={node_id}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(
        cancel_resp.status(),
        reqwest::StatusCode::OK,
        "cancel must return 200"
    );
    let cancel_body: serde_json::Value = cancel_resp.json().await.unwrap();
    assert_eq!(
        cancel_body["ok"].as_bool(),
        Some(true),
        "cancel response must include ok:true"
    );
    assert_eq!(
        cancel_body["host_id"].as_str(),
        Some(node_id.as_str()),
        "cancel response must echo the node_id as host_id"
    );

    // Fake node receives Frame::Cancel with the correct run_id.
    let cancel_frame =
        tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
            .await
            .expect("timed out waiting for Cancel frame")
            .expect("WS closed before Cancel frame");

    if let Frame::Cancel { run_id: ref fid } = cancel_frame {
        assert_eq!(
            fid, &run_id,
            "Cancel frame run_id must match the dispatched run_id"
        );
    } else {
        panic!("expected Frame::Cancel, got {cancel_frame:?}");
    }
}

/// End-to-end: approve a tunnel run through the real central HTTP endpoint.
///
/// Flow:
///   1. Spin CP, enroll node, fake WS Hello → Welcome (reuse harness).
///   2. Dispatch agent run → fake node reads Frame::Run, captures run_id.
///   3. Fake node streams run.json Artifact with status "awaiting_approval".
///   4. Poll GET /api/runs/{id}?host={node_id} until mirror shows awaiting_approval.
///   5. POST /api/runs/{id}/approve?host={node_id}  body {"mode":"bypass"}.
///   6. Assert fake node receives Frame::Approve { run_id, mode: "bypass" }.
///   7. Fake node streams run.json "completed" + Frame::RunFinished "completed".
///   8. Poll mirror until GET /api/runs/{id}?host={node_id} shows "completed".
#[tokio::test]
async fn e2e_approve_over_tunnel() {
    use rupu_cp::node::{ArtifactFile, Auth, Frame, RunSpecKind};
    use rupu_workspace::HostTransport;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio_tungstenite::connect_async;

    let dir = tempdir().unwrap();

    // ── 1. Build AppState & spin server ──────────────────────────────────────
    let state =
        rupu_cp::state::AppState::new(dir.path().into(), rupu_config::PricingConfig::default());
    let run_store = Arc::clone(&state.run_store);
    let node_registry = Arc::clone(&state.node_registry);

    let (host, token) = state
        .hosts
        .enroll_node("e2e-approve-node")
        .expect("enroll_node should succeed");
    let node_id = match &host.transport {
        HostTransport::Tunnel { node_id } => node_id.clone(),
        _ => panic!("expected Tunnel transport after enroll_node"),
    };

    let app = rupu_cp::server::router(state, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // ── 2. Fake WS: Hello → Welcome ──────────────────────────────────────────
    let ws_url = format!("ws://{addr}/api/node/connect");
    let (mut ws, _) = connect_async(&ws_url).await.expect("WS connect failed");
    send_frame(
        &mut ws,
        &Frame::Hello {
            node_id: node_id.clone(),
            auth: Auth::Token { token },
            rupu_version: "e2e-approve-test".to_string(),
            capabilities: vec![],
        },
    )
    .await;
    let welcome = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
        .await
        .expect("timed out waiting for Welcome")
        .expect("WS closed before Welcome");
    assert!(
        matches!(welcome, Frame::Welcome { .. }),
        "expected Welcome, got {welcome:?}"
    );

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        node_registry.is_online(&node_id),
        "node should be online after Welcome"
    );

    // ── 3. Dispatch agent run ─────────────────────────────────────────────────
    let dispatch_resp = client
        .post(format!("http://{addr}/api/agents/gate-agent/run"))
        .json(&serde_json::json!({
            "host": node_id,
            "prompt": "approve e2e test"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        dispatch_resp.status(),
        reqwest::StatusCode::OK,
        "dispatch should return 200"
    );
    let dispatch_body: serde_json::Value = dispatch_resp.json().await.unwrap();
    let run_id = dispatch_body["run_id"]
        .as_str()
        .expect("dispatch response must include run_id")
        .to_string();

    // Fake node reads Frame::Run.
    let run_frame = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
        .await
        .expect("timed out waiting for Run frame")
        .expect("WS closed before Run frame");
    let frame_run_id = match &run_frame {
        Frame::Run { run_id: fid, spec } => {
            assert_eq!(fid, &run_id, "frame run_id must match CP-allocated run_id");
            assert_eq!(spec.kind, RunSpecKind::Agent, "spec kind must be Agent");
            fid.clone()
        }
        other => panic!("expected Frame::Run, got {other:?}"),
    };

    // ── 4. Fake node streams awaiting_approval run.json ───────────────────────
    let awaiting_json = serde_json::json!({
        "id": frame_run_id,
        "workflow_name": "gate-agent",
        "status": "awaiting_approval",
        "inputs": {},
        "workspace_id": "",
        "workspace_path": "/node/path",
        "transcript_dir": "/node/path/transcripts",
        "started_at": "2026-01-01T00:00:00Z",
        "awaiting_step_id": "gate-step",
        "approval_prompt": "approve this action?"
    });
    send_frame(
        &mut ws,
        &Frame::Artifact {
            run_id: frame_run_id.clone(),
            file: ArtifactFile::RunJson,
            line: serde_json::to_string(&awaiting_json).unwrap(),
        },
    )
    .await;

    // ── 5. Poll mirror until awaiting_approval ────────────────────────────────
    let run_id_poll = frame_run_id.clone();
    let node_id_poll = node_id.clone();
    let client_poll = client.clone();
    tokio::time::timeout(std::time::Duration::from_secs(60), async move {
        loop {
            let resp = client_poll
                .get(format!(
                    "http://{addr}/api/runs/{run_id_poll}?host={node_id_poll}"
                ))
                .send()
                .await
                .unwrap();
            if resp.status() == reqwest::StatusCode::OK {
                let body: serde_json::Value = resp.json().await.unwrap();
                if body["run"]["status"].as_str() == Some("awaiting_approval") {
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("mirror should show awaiting_approval within 3 s");

    // ── 6. POST /api/runs/{id}/approve?host={node_id}  body {"mode":"bypass"} ─
    let approve_resp = client
        .post(format!(
            "http://{addr}/api/runs/{run_id}/approve?host={node_id}"
        ))
        .json(&serde_json::json!({ "mode": "bypass" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        approve_resp.status(),
        reqwest::StatusCode::OK,
        "approve should return 200"
    );
    let approve_body: serde_json::Value = approve_resp.json().await.unwrap();
    assert_eq!(
        approve_body["ok"].as_bool(),
        Some(true),
        "approve response must include ok:true"
    );
    assert_eq!(
        approve_body["host_id"].as_str(),
        Some(node_id.as_str()),
        "approve response must echo node_id as host_id"
    );

    // ── 7. Assert fake node receives Frame::Approve ───────────────────────────
    let approve_frame =
        tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
            .await
            .expect("timed out waiting for Approve frame")
            .expect("WS closed before Approve frame");
    match approve_frame {
        Frame::Approve { run_id: fid, mode } => {
            assert_eq!(fid, run_id, "Approve frame run_id must match");
            assert_eq!(mode, "bypass", "Approve frame mode must be 'bypass'");
        }
        other => panic!("expected Frame::Approve, got {other:?}"),
    }

    // ── 8. Fake node streams completed run.json + RunFinished ─────────────────
    let completed_json = serde_json::json!({
        "id": run_id,
        "workflow_name": "gate-agent",
        "status": "completed",
        "inputs": {},
        "workspace_id": "",
        "workspace_path": "/node/path",
        "transcript_dir": "/node/path/transcripts",
        "started_at": "2026-01-01T00:00:00Z"
    });
    send_frame(
        &mut ws,
        &Frame::Artifact {
            run_id: run_id.clone(),
            file: ArtifactFile::RunJson,
            line: serde_json::to_string(&completed_json).unwrap(),
        },
    )
    .await;
    send_frame(
        &mut ws,
        &Frame::RunFinished {
            run_id: run_id.clone(),
            status: "completed".to_string(),
        },
    )
    .await;

    // ── 9. Poll mirror until completed ────────────────────────────────────────
    let run_id_fin = run_id.clone();
    let node_id_fin = node_id.clone();
    let client_fin = client.clone();
    tokio::time::timeout(std::time::Duration::from_secs(60), async move {
        loop {
            let resp = client_fin
                .get(format!(
                    "http://{addr}/api/runs/{run_id_fin}?host={node_id_fin}"
                ))
                .send()
                .await
                .unwrap();
            if resp.status() == reqwest::StatusCode::OK {
                let body: serde_json::Value = resp.json().await.unwrap();
                if body["run"]["status"].as_str() == Some("completed") {
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("mirror should show completed within 3 s");

    // Verify directly from RunStore.
    let record = run_store
        .load(&run_id)
        .expect("run must be loadable from central store");
    assert_eq!(
        record.worker_id.as_deref(),
        Some(node_id.as_str()),
        "worker_id must carry node_id attribution"
    );
}

/// End-to-end: reject a tunnel run through the real central HTTP endpoint.
///
/// Flow:
///   1. Spin CP, enroll node, fake WS Hello → Welcome (reuse harness).
///   2. Dispatch agent run → fake node reads Frame::Run, captures run_id.
///   3. Fake node streams run.json Artifact with status "awaiting_approval".
///   4. Poll GET /api/runs/{id}?host={node_id} until mirror shows awaiting_approval.
///   5. POST /api/runs/{id}/reject?host={node_id}  body {"reason":"nope"}.
///   6. Assert fake node receives Frame::Reject { run_id, reason: Some("nope") }.
///   7. Fake node streams Frame::RunFinished "rejected".
///   8. Poll mirror until GET /api/runs/{id}?host={node_id} shows "rejected".
#[tokio::test]
async fn e2e_reject_over_tunnel() {
    use rupu_cp::node::{ArtifactFile, Auth, Frame, RunSpecKind};
    use rupu_workspace::HostTransport;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio_tungstenite::connect_async;

    let dir = tempdir().unwrap();

    // ── 1. Build AppState & spin server ──────────────────────────────────────
    let state =
        rupu_cp::state::AppState::new(dir.path().into(), rupu_config::PricingConfig::default());
    let run_store = Arc::clone(&state.run_store);
    let node_registry = Arc::clone(&state.node_registry);

    let (host, token) = state
        .hosts
        .enroll_node("e2e-reject-node")
        .expect("enroll_node should succeed");
    let node_id = match &host.transport {
        HostTransport::Tunnel { node_id } => node_id.clone(),
        _ => panic!("expected Tunnel transport after enroll_node"),
    };

    let app = rupu_cp::server::router(state, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // ── 2. Fake WS: Hello → Welcome ──────────────────────────────────────────
    let ws_url = format!("ws://{addr}/api/node/connect");
    let (mut ws, _) = connect_async(&ws_url).await.expect("WS connect failed");
    send_frame(
        &mut ws,
        &Frame::Hello {
            node_id: node_id.clone(),
            auth: Auth::Token { token },
            rupu_version: "e2e-reject-test".to_string(),
            capabilities: vec![],
        },
    )
    .await;
    let welcome = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
        .await
        .expect("timed out waiting for Welcome")
        .expect("WS closed before Welcome");
    assert!(
        matches!(welcome, Frame::Welcome { .. }),
        "expected Welcome, got {welcome:?}"
    );

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        node_registry.is_online(&node_id),
        "node should be online after Welcome"
    );

    // ── 3. Dispatch agent run ─────────────────────────────────────────────────
    let dispatch_resp = client
        .post(format!("http://{addr}/api/agents/gate-agent/run"))
        .json(&serde_json::json!({
            "host": node_id,
            "prompt": "reject e2e test"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        dispatch_resp.status(),
        reqwest::StatusCode::OK,
        "dispatch should return 200"
    );
    let dispatch_body: serde_json::Value = dispatch_resp.json().await.unwrap();
    let run_id = dispatch_body["run_id"]
        .as_str()
        .expect("dispatch response must include run_id")
        .to_string();

    // Fake node reads Frame::Run.
    let run_frame = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
        .await
        .expect("timed out waiting for Run frame")
        .expect("WS closed before Run frame");
    let frame_run_id = match &run_frame {
        Frame::Run { run_id: fid, spec } => {
            assert_eq!(fid, &run_id, "frame run_id must match CP-allocated run_id");
            assert_eq!(spec.kind, RunSpecKind::Agent, "spec kind must be Agent");
            fid.clone()
        }
        other => panic!("expected Frame::Run, got {other:?}"),
    };

    // ── 4. Fake node streams awaiting_approval run.json ───────────────────────
    let awaiting_json = serde_json::json!({
        "id": frame_run_id,
        "workflow_name": "gate-agent",
        "status": "awaiting_approval",
        "inputs": {},
        "workspace_id": "",
        "workspace_path": "/node/path",
        "transcript_dir": "/node/path/transcripts",
        "started_at": "2026-01-01T00:00:00Z",
        "awaiting_step_id": "gate-step",
        "approval_prompt": "approve or reject this action?"
    });
    send_frame(
        &mut ws,
        &Frame::Artifact {
            run_id: frame_run_id.clone(),
            file: ArtifactFile::RunJson,
            line: serde_json::to_string(&awaiting_json).unwrap(),
        },
    )
    .await;

    // ── 5. Poll mirror until awaiting_approval ────────────────────────────────
    let run_id_poll = frame_run_id.clone();
    let node_id_poll = node_id.clone();
    let client_poll = client.clone();
    tokio::time::timeout(std::time::Duration::from_secs(60), async move {
        loop {
            let resp = client_poll
                .get(format!(
                    "http://{addr}/api/runs/{run_id_poll}?host={node_id_poll}"
                ))
                .send()
                .await
                .unwrap();
            if resp.status() == reqwest::StatusCode::OK {
                let body: serde_json::Value = resp.json().await.unwrap();
                if body["run"]["status"].as_str() == Some("awaiting_approval") {
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("mirror should show awaiting_approval within 3 s");

    // ── 6. POST /api/runs/{id}/reject?host={node_id}  body {"reason":"nope"} ──
    let reject_resp = client
        .post(format!(
            "http://{addr}/api/runs/{run_id}/reject?host={node_id}"
        ))
        .json(&serde_json::json!({ "reason": "nope" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        reject_resp.status(),
        reqwest::StatusCode::OK,
        "reject should return 200"
    );
    let reject_body: serde_json::Value = reject_resp.json().await.unwrap();
    assert_eq!(
        reject_body["ok"].as_bool(),
        Some(true),
        "reject response must include ok:true"
    );
    assert_eq!(
        reject_body["host_id"].as_str(),
        Some(node_id.as_str()),
        "reject response must echo node_id as host_id"
    );

    // ── 7. Assert fake node receives Frame::Reject ────────────────────────────
    let reject_frame =
        tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
            .await
            .expect("timed out waiting for Reject frame")
            .expect("WS closed before Reject frame");
    match reject_frame {
        Frame::Reject {
            run_id: fid,
            reason,
        } => {
            assert_eq!(fid, run_id, "Reject frame run_id must match");
            assert_eq!(
                reason.as_deref(),
                Some("nope"),
                "Reject frame reason must be 'nope'"
            );
        }
        other => panic!("expected Frame::Reject, got {other:?}"),
    }

    // ── 8. Fake node streams RunFinished "rejected" ───────────────────────────
    send_frame(
        &mut ws,
        &Frame::RunFinished {
            run_id: run_id.clone(),
            status: "rejected".to_string(),
        },
    )
    .await;

    // ── 9. Poll mirror until rejected ─────────────────────────────────────────
    let run_id_fin = run_id.clone();
    let node_id_fin = node_id.clone();
    let client_fin = client.clone();
    tokio::time::timeout(std::time::Duration::from_secs(60), async move {
        loop {
            let resp = client_fin
                .get(format!(
                    "http://{addr}/api/runs/{run_id_fin}?host={node_id_fin}"
                ))
                .send()
                .await
                .unwrap();
            if resp.status() == reqwest::StatusCode::OK {
                let body: serde_json::Value = resp.json().await.unwrap();
                if body["run"]["status"].as_str() == Some("rejected") {
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("mirror should show rejected within 3 s");

    // Verify directly from RunStore.
    let record = run_store
        .load(&run_id)
        .expect("run must be loadable from central store");
    assert_eq!(
        record.worker_id.as_deref(),
        Some(node_id.as_str()),
        "worker_id must carry node_id attribution"
    );
}

/// A placed agent run's transcript streams in as `ArtifactFile::Transcript`
/// lines. The mirror must write them to `<global>/transcripts/<run_id>.jsonl`
/// — the coordinator's own transcript layout, NOT inside the run directory —
/// and `finish` must synthesize a single `"agent"` step-result row pointing
/// at that file, because every CP read path (`/api/runs/:id` steps, the run
/// graph, the usage rollup) locates transcripts through `step_results.jsonl`.
#[tokio::test]
async fn mirror_transcript_append_finish_synthesizes_agent_step_result() {
    use rupu_cp::node::mirror::NodeMirror;
    use rupu_cp::node::protocol::{ArtifactFile, RunSpec, RunSpecKind};
    use rupu_orchestrator::RunStore;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let dir = tempdir().expect("tempdir");
    // Root the store at `<global>/runs` (the coordinator's real layout) so
    // the transcript lands at the sibling `<global>/transcripts/`.
    let store = Arc::new(RunStore::new(dir.path().join("runs")));
    let mirror = NodeMirror::new(Arc::clone(&store));

    let spec = RunSpec {
        skill_bundle: None,
        messaging: Default::default(),
        kind: RunSpecKind::Agent,
        name: "reviewer".to_string(),
        inputs: BTreeMap::new(),
        prompt: None,
        mode: None,
        target: None,
        findings_profile: None,
        engagement_profiles: Vec::new(),
        skills: Vec::new(),
        preload_skills: Vec::new(),
        codename: None,
    };
    let run_id = "run_NODEMIRRTRANS01";
    let node_id = "node-42";
    mirror
        .create_run(run_id, node_id, &spec)
        .await
        .expect("create_run");

    let t1 = r#"{"type":"run_start","agent":"reviewer"}"#;
    let t2 = r#"{"type":"run_complete","status":"ok"}"#;
    mirror
        .append(run_id, node_id, ArtifactFile::Transcript, t1)
        .await
        .expect("append transcript 1");
    mirror
        .append(run_id, node_id, ArtifactFile::Transcript, t2)
        .await
        .expect("append transcript 2");
    mirror
        .finish(run_id, node_id, "completed")
        .await
        .expect("finish");

    // Bytes land at <global>/transcripts/<run_id>.jsonl — outside runs/.
    let transcript_path = dir
        .path()
        .join("transcripts")
        .join(format!("{run_id}.jsonl"));
    let content = std::fs::read_to_string(&transcript_path).expect("read mirrored transcript");
    assert_eq!(content, format!("{t1}\n{t2}\n"));

    // Nothing leaked into events.jsonl.
    let events = std::fs::read_to_string(store.events_path(run_id)).unwrap_or_default();
    assert!(
        !events.contains("run_start"),
        "transcript lines must not be misfiled into events.jsonl: {events:?}"
    );

    // Reachability: one synthesized "agent" row in step_results.jsonl.
    let steps = store.read_step_results(run_id).expect("read step results");
    assert_eq!(steps.len(), 1, "expected one synthesized step-result row");
    assert_eq!(steps[0].step_id, "agent");
    assert_eq!(steps[0].transcript_path, transcript_path);
    assert!(steps[0].success, "completed run → success:true");

    // Repeated finish (pump fallback path) must not duplicate the row.
    mirror
        .finish(run_id, node_id, "completed")
        .await
        .expect("finish again");
    let steps = store.read_step_results(run_id).expect("read step results");
    assert_eq!(steps.len(), 1, "finish must be idempotent for synthesis");
}

/// `tail -n +1 -F` replays the remote transcript from byte zero, so a
/// respawned pump re-sends every already-mirrored line. The pump calls
/// `reset_transcript` when the replay starts; the mirror must truncate so
/// the replay overwrites instead of appending a duplicate copy.
#[tokio::test]
async fn mirror_reset_transcript_makes_replay_idempotent() {
    use rupu_cp::node::mirror::NodeMirror;
    use rupu_cp::node::protocol::{ArtifactFile, RunSpec, RunSpecKind};
    use rupu_orchestrator::RunStore;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    let dir = tempdir().expect("tempdir");
    let store = Arc::new(RunStore::new(dir.path().join("runs")));
    let mirror = NodeMirror::new(Arc::clone(&store));

    let spec = RunSpec {
        skill_bundle: None,
        messaging: Default::default(),
        kind: RunSpecKind::Agent,
        name: "reviewer".to_string(),
        inputs: BTreeMap::new(),
        prompt: None,
        mode: None,
        target: None,
        findings_profile: None,
        engagement_profiles: Vec::new(),
        skills: Vec::new(),
        preload_skills: Vec::new(),
        codename: None,
    };
    let run_id = "run_NODEMIRRTRANS02";
    let node_id = "node-42";
    mirror
        .create_run(run_id, node_id, &spec)
        .await
        .expect("create_run");

    let line = r#"{"type":"run_start","agent":"reviewer"}"#;

    // First pump lifetime: replay starts → reset → line mirrored.
    mirror
        .reset_transcript(run_id, node_id)
        .await
        .expect("reset 1");
    mirror
        .append(run_id, node_id, ArtifactFile::Transcript, line)
        .await
        .expect("append 1");

    // Respawned pump: same full replay again.
    mirror
        .reset_transcript(run_id, node_id)
        .await
        .expect("reset 2");
    mirror
        .append(run_id, node_id, ArtifactFile::Transcript, line)
        .await
        .expect("append 2");

    let transcript_path = dir
        .path()
        .join("transcripts")
        .join(format!("{run_id}.jsonl"));
    let content = std::fs::read_to_string(&transcript_path).expect("read mirrored transcript");
    assert_eq!(
        content,
        format!("{line}\n"),
        "replay after reset must overwrite, not duplicate"
    );

    // Ownership is enforced like every other mirror write.
    assert!(
        mirror.reset_transcript(run_id, "other-node").await.is_err(),
        "reset from a non-owning node must be refused"
    );
    assert!(
        mirror
            .replace_transcript(run_id, "other-node", "stolen")
            .await
            .is_err(),
        "replace from a non-owning node must be refused"
    );
}

/// Removing a tunnel host closes its live node connection: the node is no
/// longer registered, so it must stop serving (and mirroring) at once rather
/// than until it happens to reconnect.
#[tokio::test]
async fn removing_a_tunnel_host_closes_its_live_tunnel() {
    use rupu_workspace::{enroll_node, HostStore};
    use tokio_tungstenite::connect_async;

    let dir = tempfile::tempdir().unwrap();
    let host_store = HostStore {
        root: dir.path().join("hosts"),
    };
    let (host, token) = enroll_node(&host_store, "doomed-node").unwrap();
    let node_id = match &host.transport {
        rupu_workspace::HostTransport::Tunnel { node_id } => node_id.clone(),
        _ => panic!("expected Tunnel transport"),
    };
    let (addr, registry) = spawn_cp_with_bearer(dir.path(), "tok").await;
    let (mut ws, _) = connect_async(format!("ws://{addr}/api/node/connect"))
        .await
        .unwrap();
    send_frame(
        &mut ws,
        &Frame::Hello {
            node_id: node_id.clone(),
            auth: rupu_cp::node::Auth::Token { token },
            rupu_version: "test".to_string(),
            capabilities: vec![],
        },
    )
    .await;
    let welcome = tokio::time::timeout(std::time::Duration::from_secs(60), recv_frame(&mut ws))
        .await
        .unwrap();
    assert!(matches!(welcome, Some(Frame::Welcome { .. })));
    assert!(registry.is_online(&node_id));

    let resp = reqwest::Client::new()
        .delete(format!("http://{addr}/api/hosts/{}", host.id))
        .header("Authorization", "Bearer tok")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);

    // The socket closes (no more frames), and the node is offline.
    let rest = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while recv_frame(&mut ws).await.is_some() {}
    })
    .await;
    assert!(
        rest.is_ok(),
        "the tunnel must close after its host is removed"
    );
    assert!(!registry.is_online(&node_id));
}
