//! Producer-shaped fixture records, not live workflow/inference acceptance.
use super::*;

fn recapture(s: &AppState, q: &mut member::Selector) {
    let c = capture::capture_window(s, ID, WS, Window::Prefix).unwrap();
    q.snapshot = c.token.clone();
    let mut snapshots = s.workflow_observations.snapshots.lock().unwrap();
    snapshots.clear();
    snapshots.push(Arc::new(c));
}
fn legacy_fixture(kind: &str) -> (tempfile::TempDir, AppState, PathBuf, member::Selector) {
    let (tmp, s, transcript, mut q) = member_fixture();
    let directory = s.run_store.root.join(ID);
    // No standalone sidecar, no child ID in the event, and no attempt/checkpoint.
    fs::remove_file(directory.join("step_results.jsonl")).unwrap();
    fs::write(
        directory.join("events.jsonl"),
        lines(&[json!({
            "type":kind,"run_id":ID,"step_id":"same-step","index":27,
            "unit_key":"source/area","transcript_path":transcript
        })]),
    )
    .unwrap();
    q.section = "events".into();
    q.step_id = None;
    q.record_id = "event:0".into();
    q.expected_child_run_id = Some("run_agent".into());
    recapture(&s, &mut q);
    (tmp, s, transcript, q)
}
#[test]
fn legacy_event_assertion_needs_exact_prologue_and_no_catalog_metadata() {
    for kind in ["unit_started", "step_working"] {
        let (_tmp, s, transcript, q) = legacy_fixture(kind);
        let verified = member::initial(&s, ID, WS, &q).unwrap();
        assert_eq!(verified.authority.path, transcript.to_str().unwrap());
        assert_eq!(verified.authority.child_run_id, "run_agent");
        assert!(verified.prologue.get("status").is_none());
        assert!(verified.prologue.get("system_prompt").is_none());
        assert!(!transcript.with_extension("meta.json").exists());
        let mut wrong = q.clone();
        wrong.expected_child_run_id = Some("run_retry".into());
        assert!(member::initial(&s, ID, WS, &wrong).is_err());
        wrong.expected_child_run_id = None;
        assert!(member::initial(&s, ID, WS, &wrong).is_err());
        assert!(member::initial(&s, "run_other", WS, &q).is_err());
        assert!(member::initial(&s, ID, "ws_other", &q).is_err());
        wrong = q.clone();
        wrong.record_id = "event:1".into();
        assert!(member::initial(&s, ID, WS, &wrong).is_err());
        wrong = q.clone();
        wrong.position = 1;
        assert!(member::initial(&s, ID, WS, &wrong).is_err());
        s.workflow_observations.snapshots.lock().unwrap().clear();
        assert!(member::initial(&s, ID, WS, &q).is_err());
    }
}
#[test]
fn legacy_proof_rejects_remote_conflicting_or_incomplete_captures() {
    for mode in [
        "remote-event",
        "remote-step",
        "wrong-root",
        "wrong-kind",
        "wrong-path",
        "wrong-index",
        "conflicting-attempt",
        "conflicting-child",
        "malformed",
        "partial",
    ] {
        let (_tmp, s, transcript, mut q) = legacy_fixture("unit_started");
        let dir = s.run_store.root.join(ID);
        let mut events: Vec<Value> = fs::read_to_string(dir.join("events.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        match mode {
            "remote-event" => events[0]["host"] = json!("remote"),
            "remote-step" => events.push(json!({"type":"step_started","kind":"linear","run_id":ID,"step_id":"same-step","host_id":"remote"})),
            "wrong-root" => events[0]["run_id"] = json!("run_other"),
            "wrong-kind" => { events[0]["type"] = json!("agent_started"); events[0]["agent"] = json!("reviewer"); events[0]["agent_run_id"] = json!("run_agent"); },
            "wrong-path" => events[0]["transcript_path"] = json!("/tmp/outside-root.jsonl"),
            "wrong-index" => events[0]["index"] = json!(-1),
            "conflicting-attempt" => fs::write(dir.join("attempts.jsonl"), lines(&[json!({"v":1,"started_at":"2026-11-09T10:00:00Z","step_id":"other-step","agent_run_id":"run_agent","transcript_path":transcript})])).unwrap(),
            "conflicting-child" => fs::write(dir.join("attempts.jsonl"), lines(&[json!({"v":1,"started_at":"2026-11-09T10:00:00Z","step_id":"same-step","agent_run_id":"run_retry","transcript_path":transcript})])).unwrap(),
            _ => {}
        }
        let mut bytes = lines(&events);
        if mode == "malformed" {
            bytes.extend_from_slice(b"not-json\n");
        }
        if mode == "partial" {
            bytes.extend_from_slice(b"{\"type\":");
        }
        fs::write(dir.join("events.jsonl"), bytes).unwrap();
        recapture(&s, &mut q);
        assert!(member::initial(&s, ID, WS, &q).is_err(), "{mode}");
    }
}
#[test]
fn separate_retry_does_not_redirect_legacy_selected_run() {
    let (_tmp, s, transcript, mut q) = legacy_fixture("unit_started");
    let retry = transcript.with_file_name("retry.jsonl");
    fs::write(s.run_store.root.join(ID).join("attempts.jsonl"), lines(&[json!({"v":1,"started_at":"2026-11-09T10:00:00Z","step_id":"same-step","unit_index":27,"agent_run_id":"run_retry","transcript_path":retry})])).unwrap();
    recapture(&s, &mut q);
    assert_eq!(
        member::initial(&s, ID, WS, &q).unwrap().authority.path,
        transcript.to_str().unwrap()
    );
    q.expected_child_run_id = Some("run_retry".into());
    assert!(member::initial(&s, ID, WS, &q).is_err());
}
#[test]
fn legacy_prologue_replacement_symlink_and_owner_changes_fail() {
    for mode in [
        "workspace",
        "child",
        "incomplete",
        "oversized",
        "symlink",
        "owner",
    ] {
        let (_tmp, s, transcript, q) = legacy_fixture("unit_started");
        let verified = member::initial(&s, ID, WS, &q).unwrap();
        let bytes = fs::read_to_string(&transcript).unwrap();
        match mode {
            "workspace" => fs::write(&transcript, bytes.replace(WS, "ws_other")).unwrap(),
            "child" => fs::write(&transcript, bytes.replace("run_agent", "run_retry")).unwrap(),
            "incomplete" => fs::write(&transcript, bytes.trim_end()).unwrap(),
            "oversized" => fs::write(&transcript, vec![b'x'; 256 * 1024 + 1]).unwrap(),
            "symlink" => {
                fs::remove_file(&transcript).unwrap();
                std::os::unix::fs::symlink("/etc/passwd", &transcript).unwrap();
            }
            "owner" => {
                let p = s.run_store.root.join(ID).join("run.json");
                let mut run: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
                run["workspace_id"] = json!("ws_other");
                fs::write(p, serde_json::to_vec(&run).unwrap()).unwrap();
            }
            _ => unreachable!(),
        }
        assert!(member::initial(&s, ID, WS, &q).is_err(), "{mode}");
        assert!(
            member::reauthorize(&s, &verified.authority).is_err(),
            "{mode}"
        );
    }
}
#[tokio::test]
async fn public_legacy_window_uses_existing_cursor_without_initial_selector_reuse() {
    let (_tmp, s, _transcript, q) = legacy_fixture("unit_started");
    let url = format!("/api/runs/{ID}/observation/transcript?ws_id={WS}&action=latest&snapshot={}&section=events&position=0&record_id=event:0&expected_child_run_id=run_agent&limit=2", q.snapshot);
    let (status, body) = request(&s, &url).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["child_run_id"], "run_agent");
    let cursor = body["poll_cursor"].as_str().unwrap();
    let poll =
        format!("/api/runs/{ID}/observation/transcript?ws_id={WS}&action=poll&cursor={cursor}");
    assert_eq!(request(&s, &poll).await.0, StatusCode::OK);
    assert_eq!(
        request(&s, &(poll + "&expected_child_run_id=run_agent"))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[test]
fn legacy_selected_unit_cannot_borrow_conflicting_attempt_identity() {
    for section in ["attempts", "checkpoints"] {
        let (_tmp, s, transcript, mut q) = legacy_fixture("unit_started");
        let mut other = json!({"v":1,"started_at":"2026-11-09T10:00:00Z","step_id":"same-step","transcript_path":transcript});
        other[if section == "attempts" {
            "agent_run_id"
        } else {
            "run_id"
        }] = json!("run_agent");
        other[if section == "attempts" {
            "unit_index"
        } else {
            "index"
        }] = json!(28);
        if section == "checkpoints" {
            other["item"] = json!("source/area");
            other["output"] = json!("");
            other["success"] = json!(true);
            other["finished_at"] = json!("2026-11-09T10:01:00Z");
        }
        fs::write(
            s.run_store.root.join(ID).join(if section == "checkpoints" {
                "unit_checkpoints.jsonl"
            } else {
                "attempts.jsonl"
            }),
            lines(&[other]),
        )
        .unwrap();
        recapture(&s, &mut q);
        assert!(member::initial(&s, ID, WS, &q).is_err(), "{section}");
    }
}

#[test]
fn legacy_result_and_aggregate_attribution_cannot_contradict_selected_event() {
    for mode in ["remote-result", "path-result", "remote-item", "path-item"] {
        let (_tmp, s, transcript, mut q) = legacy_fixture("unit_started");
        let mut value = result(if mode.ends_with("item") { 1 } else { 0 });
        value["transcript_path"] = json!(transcript);
        match mode {
            "remote-result" => value["host"] = json!("remote"),
            "path-result" => {
                value["transcript_path"] = json!(transcript.with_file_name("different.jsonl"))
            }
            _ => {
                value["run_id"] = json!("");
                value["transcript_path"] = json!("");
                value["items"][0]["run_id"] = json!("run_agent");
                value["items"][0]["index"] = json!(27);
                value["items"][0]["transcript_path"] = json!(transcript);
                if mode == "remote-item" {
                    value["items"][0]["host"] = json!("remote");
                } else {
                    value["items"][0]["transcript_path"] =
                        json!(transcript.with_file_name("different.jsonl"));
                }
            }
        }
        fs::write(
            s.run_store.root.join(ID).join("step_results.jsonl"),
            lines(&[value]),
        )
        .unwrap();
        recapture(&s, &mut q);
        let snapshots = s.workflow_observations.snapshots.lock().unwrap();
        assert_eq!(
            snapshots[0].header["sections"]["results"]["malformed_rows"],
            0
        );
        drop(snapshots);
        assert!(member::initial(&s, ID, WS, &q).is_err(), "{mode}");
    }
}

#[test]
fn legacy_unspecified_branch_cannot_hide_disagreeing_recorded_branches() {
    let (_tmp, s, transcript, mut q) = legacy_fixture("step_working");
    let rows: Vec<Value> = ["review", "fix"]
        .into_iter()
        .map(|sub| {
            json!({
                "v":1,"step_id":"same-step","started_at":"2026-11-09T10:00:00Z",
                "agent_run_id":"run_agent","transcript_path":transcript,"sub_id":sub
            })
        })
        .collect();
    fs::write(
        s.run_store.root.join(ID).join("attempts.jsonl"),
        lines(&rows),
    )
    .unwrap();
    recapture(&s, &mut q);
    assert!(member::initial(&s, ID, WS, &q).is_err());
}

#[test]
fn typed_agent_started_unit_identity_must_match_selected_legacy_unit() {
    let (_tmp, s, transcript, mut q) = legacy_fixture("unit_started");
    let file = s.run_store.root.join(ID).join("events.jsonl");
    let mut rows: Vec<Value> = fs::read_to_string(&file)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    rows.push(json!({"type":"agent_started","run_id":ID,"step_id":"same-step",
        "agent":"reviewer","agent_run_id":"run_agent","transcript_path":transcript,"unit_index":28}));
    fs::write(file, lines(&rows)).unwrap();
    recapture(&s, &mut q);
    assert_eq!(
        s.workflow_observations.snapshots.lock().unwrap()[0].header["sections"]["events"]
            ["malformed_rows"],
        0
    );
    assert!(member::initial(&s, ID, WS, &q).is_err());
}
#[test]
fn remote_sibling_unit_does_not_poison_selected_local_conversation() {
    let (_tmp, s, transcript, mut q) = legacy_fixture("unit_started");
    let file = s.run_store.root.join(ID).join("events.jsonl");
    let mut rows: Vec<Value> = fs::read_to_string(&file)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let sibling_path = transcript.with_file_name("sibling.jsonl");
    rows.push(
        json!({"type":"unit_started","run_id":ID,"step_id":"same-step","index":28,
        "unit_key":"another area","transcript_path":sibling_path,"host":"remote"}),
    );
    fs::write(file, lines(&rows)).unwrap();
    fs::write(
        s.run_store.root.join(ID).join("attempts.jsonl"),
        lines(&[json!({
            "v":1,"step_id":"same-step","unit_index":28,"agent_run_id":"run_sibling",
            "transcript_path":sibling_path,"host":"remote","started_at":"2026-11-09T10:00:00Z"
        })]),
    )
    .unwrap();
    recapture(&s, &mut q);
    let verified = member::initial(&s, ID, WS, &q).unwrap();
    assert_eq!(verified.authority.path, transcript.to_str().unwrap());
}

#[test]
fn legacy_member_inherits_remote_aggregate_parent_placement() {
    let (_tmp, s, transcript, mut q) = legacy_fixture("unit_started");
    let mut value = result(1);
    value["run_id"] = json!("");
    value["transcript_path"] = json!("");
    value["host"] = json!("remote");
    value["items"][0]["run_id"] = json!("run_agent");
    value["items"][0]["index"] = json!(27);
    value["items"][0]["transcript_path"] = json!(transcript);
    fs::write(
        s.run_store.root.join(ID).join("step_results.jsonl"),
        lines(&[value]),
    )
    .unwrap();
    recapture(&s, &mut q);
    assert_eq!(
        s.workflow_observations.snapshots.lock().unwrap()[0].header["sections"]["results"]
            ["malformed_rows"],
        0
    );
    assert!(member::initial(&s, ID, WS, &q).is_err());
}

#[path = "legacy_transcript_recorded.rs"]
mod recorded;
