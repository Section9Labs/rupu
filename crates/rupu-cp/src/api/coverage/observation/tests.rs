use super::*;
use std::io::Write;
static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn setup(count: usize) -> (tempfile::TempDir, Owner, std::sync::MutexGuard<'static, ()>) {
    let guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(".rupu/coverage/target");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("catalog.yaml"),
        "concerns: []\nsources: {}\nrender_modes: {}\n",
    )
    .unwrap();
    let rows=(0..count).map(|i|json!({"concern_id":"test","file_path":format!("src/{i}.rs"),"status":"clean","evidence":{"summary":"reviewed","line_ranges":[],"finding_ids":[]},"declared_by":{"run_id":"run_one","model":"test","surface":"session"},"declared_at":"2026-11-18T00:00:00Z"}).to_string()+"\n").collect::<String>();
    std::fs::write(root.join("concerns.jsonl"), rows).unwrap();
    let owner = Owner {
        global: dir.path().join("global"),
        workspace: dir.path().into(),
        ws_id: "ws_test".into(),
        target: "target".into(),
    };
    (dir, owner, guard)
}
fn request(section: &str) -> Request {
    Request {
        ws_id: "ws_test".into(),
        host: Some("local".into()),
        section: section.into(),
        q: String::new(),
        limit: Some(40),
        cursor: None,
        snapshot: None,
    }
}
#[test]
fn pages_are_bounded_and_snapshot_reuses_section_data() {
    let (_dir, owner, _guard) = setup(103);
    let first = read(owner.clone(), request("assertions"), 40).unwrap();
    assert_eq!(first["rows"].as_array().unwrap().len(), 40);
    assert_eq!(first["matching_rows"], 103);
    assert_eq!(first["evidence"]["source_complete"], true);
    let mut req = request("assertions");
    req.cursor = first["next_cursor"].as_str().map(str::to_string);
    let second = read(owner.clone(), req, 40).unwrap();
    assert_eq!(second["offset"], 40);
    assert_eq!(second["rows"][0]["file_path"], "src/40.rs");
    let mut overview = request("overview");
    overview.snapshot = first["snapshot"].as_str().map(str::to_string);
    let page = read(owner, overview, 40).unwrap();
    assert_eq!(page["rows"][0]["assertions"], 103);
    assert_eq!(page["snapshot"], first["snapshot"]);
    assert!(serde_json::to_vec(&page).unwrap().len() < 1024 * 1024);
}
#[test]
fn cursor_cannot_change_owner_section_query_or_limit() {
    let (_dir, owner, _guard) = setup(60);
    let first = read(owner.clone(), request("assertions"), 40).unwrap();
    for field in ["owner", "section", "query", "limit", "token"] {
        let mut req = request("assertions");
        req.cursor = first["next_cursor"].as_str().map(str::to_string);
        let mut other = owner.clone();
        let mut limit = 40;
        match field {
            "owner" => other.ws_id = "other".into(),
            "section" => req.section = "files".into(),
            "query" => req.q = "src".into(),
            "limit" => limit = 20,
            _ => req.cursor = Some("tampered.signature".into()),
        };
        assert_eq!(
            read(other, req, limit).unwrap_err().0,
            axum::http::StatusCode::BAD_REQUEST
        );
    }
}
#[test]
fn append_invalidates_existing_observation_instead_of_mixing_pages() {
    let (dir, owner, _guard) = setup(60);
    let first = read(owner.clone(), request("assertions"), 40).unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join(".rupu/coverage/target/concerns.jsonl"))
        .unwrap()
        .write_all(b"\n")
        .unwrap();
    let mut req = request("assertions");
    req.cursor = first["next_cursor"].as_str().map(str::to_string);
    assert_eq!(
        read(owner, req, 40).unwrap_err().0,
        axum::http::StatusCode::CONFLICT
    );
}
#[test]
fn malformed_and_partial_tail_stay_qualified_at_eof() {
    let (dir, owner, _guard) = setup(2);
    std::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join(".rupu/coverage/target/concerns.jsonl"))
        .unwrap()
        .write_all(b"bad row\n{\"partial\"")
        .unwrap();
    let page = read(owner, request("assertions"), 40).unwrap();
    assert_eq!(page["rows"].as_array().unwrap().len(), 2);
    assert!(page["next_cursor"].is_null());
    assert_eq!(page["evidence"]["source_complete"], false);
    let reasons = page["evidence"]["reasons"].as_array().unwrap();
    assert!(reasons.contains(&json!("malformed_source_row")));
    assert!(reasons.contains(&json!("incomplete_source_tail")));
}
#[test]
fn query_is_literal_and_does_not_count_nonmatching_rows() {
    let (_dir, owner, _guard) = setup(103);
    let mut req = request("assertions");
    req.q = "src/10".into();
    let page = read(owner, req, 40).unwrap();
    assert_eq!(page["matching_rows"], 4);
    assert_eq!(page["query"], "src/10");
}
#[cfg(unix)]
#[test]
fn symlink_sources_are_refused() {
    let (dir, owner, _guard) = setup(0);
    let path = dir.path().join(".rupu/coverage/target/concerns.jsonl");
    std::fs::remove_file(&path).unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    std::os::unix::fs::symlink(outside.path(), path).unwrap();
    assert_eq!(
        read(owner, request("assertions"), 40).unwrap_err().0,
        axum::http::StatusCode::BAD_REQUEST
    );
}
#[test]
fn oversized_source_row_is_explicit_not_successful_empty() {
    let (dir, owner, _guard) = setup(0);
    std::fs::write(
        dir.path().join(".rupu/coverage/target/concerns.jsonl"),
        vec![b'x'; 70 * 1024],
    )
    .unwrap();
    let page = read(owner, request("assertions"), 40).unwrap();
    assert_eq!(page["evidence"]["source_complete"], false);
    assert!(page["evidence"]["reasons"]
        .as_array()
        .unwrap()
        .contains(&json!("oversized_source_row")));
}

#[test]
fn file_events_fold_duplicate_ranges_and_preserve_contribution_counts() {
    let (dir, owner, _guard) = setup(0);
    let path = dir.path().join(".rupu/coverage/target/files.jsonl");
    let row = json!({"kind":"read","path":"src/a.rs","line_range":[1,10],"tool":"read","run_id":"run_file","model":"test","surface":"session","at":"2026-11-18T00:00:00Z"});
    std::fs::write(path, (row.to_string() + "\n").repeat(300)).unwrap();
    let page = read(owner.clone(), request("files"), 40).unwrap();
    assert_eq!(page["rows"].as_array().unwrap().len(), 1);
    assert_eq!(page["rows"][0]["read_lines"], json!([[1, 10]]));
    assert_eq!(page["evidence"]["source_complete"], true);
    let mut req = request("runs");
    req.snapshot = page["snapshot"].as_str().map(str::to_string);
    let runs = read(owner, req, 40).unwrap();
    assert_eq!(runs["rows"][0]["files_touched"], 1);
    assert_eq!(runs["rows"][0]["run_id"], "run_file");
}

#[test]
fn replaced_catalog_invalidates_cross_section_snapshot() {
    let (dir, owner, _guard) = setup(1);
    let first = read(owner.clone(), request("overview"), 40).unwrap();
    let path = dir.path().join(".rupu/coverage/target/catalog.yaml");
    std::fs::remove_file(&path).unwrap();
    std::fs::write(path, "concerns: []\nsources: {}\nrender_modes: {}\n").unwrap();
    let mut req = request("files");
    req.snapshot = first["snapshot"].as_str().map(str::to_string);
    assert_eq!(
        read(owner, req, 40).unwrap_err().0,
        axum::http::StatusCode::CONFLICT
    );
}

#[test]
#[ignore = "explicit copied real-recorded dataset acceptance; no service or provider"]
fn copied_recorded_target_has_bounded_pages() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let root = std::env::var("C18_COVERAGE_WORKSPACE").expect("explicit copied workspace");
    assert!(root.starts_with("/private/tmp/"));
    let target = std::env::var("C18_COVERAGE_TARGET").expect("explicit target");
    assert!(target.bytes().all(|b| b.is_ascii_alphanumeric()));
    let owner = Owner {
        global: PathBuf::from(&root).join("isolated-global"),
        workspace: PathBuf::from(&root),
        ws_id: "ws_recorded_copy".into(),
        target,
    };
    let started = Instant::now();
    let overview = read(owner.clone(), request("overview"), 40).unwrap();
    let capture_ms = started.elapsed().as_millis();
    let mut samples = Vec::new();
    for section in SECTIONS {
        let mut req = request(section);
        req.snapshot = overview["snapshot"].as_str().map(str::to_string);
        let start = Instant::now();
        let page = read(owner.clone(), req, 40).unwrap();
        let bytes = serde_json::to_vec(&page).unwrap().len();
        assert!(bytes < 1024 * 1024);
        assert!(page["rows"].as_array().unwrap().len() <= 40);
        samples.push(json!({"section":section,"bytes":bytes,"milliseconds":start.elapsed().as_millis(),"matching_rows":page["matching_rows"],"returned_rows":page["rows"].as_array().unwrap().len()}));
    }
    let query_sample = std::env::var("C18_COVERAGE_QUERY").ok().map(|query| {
        let mut req=request("files"); req.q=query;
        let start=Instant::now(); let page=read(owner.clone(),req,40).unwrap();
        assert!(!page["rows"].as_array().unwrap().is_empty());
        json!({"milliseconds":start.elapsed().as_millis(),"rows":page["rows"].as_array().unwrap().len(),"evidence":page["evidence"]})
    });
    let concern_sample = std::env::var("C18_COVERAGE_CONCERN").ok().map(|query| {
        let mut req=request("gaps"); req.q=query;
        let start=Instant::now(); let page=read(owner.clone(),req,40).unwrap();
        assert!(!page["evidence"]["reasons"].as_array().unwrap().contains(&json!("audit_projection_work_limit")));
        json!({"milliseconds":start.elapsed().as_millis(),"rows":page["rows"].as_array().unwrap().len(),"matching_rows":page["matching_rows"],"evidence":page["evidence"]})
    });
    let report = json!({"capture_ms":capture_ms,"overview":overview["rows"],"evidence":overview["evidence"],"pages":samples,"late_query":query_sample,"concern_query":concern_sample,"scope":"Copied genuine ledger through observation reader; no HTTP, provider or GUI claim"});
    std::fs::write(
        PathBuf::from(root).join("observation-acceptance.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
    println!("{}", report);
}

#[test]
fn snapshot_reuse_rejects_changed_query() {
    let (_dir, owner, _guard) = setup(10);
    let page = read(owner.clone(), request("overview"), 40).unwrap();
    let mut req = request("assertions");
    req.snapshot = page["snapshot"].as_str().map(str::to_string);
    req.q = "src".into();
    assert_eq!(
        read(owner, req, 40).unwrap_err().0,
        axum::http::StatusCode::BAD_REQUEST
    );
}
#[test]
fn path_query_scans_past_earlier_file_projection_limit() {
    let (dir, owner, _guard) = setup(0);
    let path = dir.path().join(".rupu/coverage/target/files.jsonl");
    let mut output = std::fs::File::create(path).unwrap();
    for i in 0..20_010 {
        let row = json!({"kind":"glob","path":format!("src/file{i}.rs"),"pattern":"*","tool":"glob","run_id":"run_file","model":"test","surface":"session","at":"2026-11-18T00:00:00Z"});
        writeln!(output, "{row}").unwrap();
    }
    drop(output);
    let mut req = request("files");
    req.q = "file20009.rs".into();
    let page = read(owner, req, 40).unwrap();
    assert_eq!(page["rows"].as_array().unwrap().len(), 1);
    assert_eq!(page["rows"][0]["path"], "src/file20009.rs");
    assert_eq!(page["evidence"]["source_complete"], false);
    assert!(page["evidence"]["reasons"]
        .as_array()
        .unwrap()
        .contains(&json!("query_scoped")));
}

#[test]
fn concern_query_preserves_in_scope_files_for_gap_review() {
    let (dir, owner, _guard) = setup(0);
    let root = dir.path().join(".rupu/coverage/target");
    std::fs::write(root.join("catalog.yaml"),"concerns:\n- id: authz-check\n  name: Authorization\n  description: Check authorization\n  applicable_globs: ['**']\nsources: {}\nrender_modes: {}\n").unwrap();
    let row = json!({"kind":"read","path":"src/a.rs","line_range":[1,10],"tool":"read","run_id":"run_onlyfile","model":"test","surface":"session","at":"2026-11-18T00:00:00Z"});
    std::fs::write(root.join("files.jsonl"), row.to_string() + "\n").unwrap();
    let mut req = request("gaps");
    req.q = "authz-check".into();
    let page = read(owner, req, 40).unwrap();
    assert_eq!(
        page["rows"],
        json!([{"concern_id":"authz-check","file":"src/a.rs"}])
    );
}
#[test]
fn run_query_retains_a_file_only_contribution() {
    let (dir, owner, _guard) = setup(0);
    let root = dir.path().join(".rupu/coverage/target");
    let row = json!({"kind":"read","path":"src/a.rs","line_range":[1,10],"tool":"read","run_id":"run_onlyfile","model":"test","surface":"session","at":"2026-11-18T00:00:00Z"});
    std::fs::write(root.join("files.jsonl"), row.to_string() + "\n").unwrap();
    let mut req = request("runs");
    req.q = "run_onlyfile".into();
    let page = read(owner, req, 40).unwrap();
    assert_eq!(page["rows"].as_array().unwrap().len(), 1);
    assert_eq!(page["rows"][0]["run_id"], "run_onlyfile");
    assert_eq!(page["rows"][0]["files_touched"], 1);
}

#[test]
fn concern_query_excludes_unrelated_assertions_from_audit_work() {
    let (dir, owner, _guard) = setup(11_000);
    let root = dir.path().join(".rupu/coverage/target");
    std::fs::write(root.join("catalog.yaml"), "concerns:\n- id: authz-check\n  name: Authorization\n  description: Check authorization\n  applicable_globs: ['**']\n- id: test\n  name: Other\n  description: Other concern\n  applicable_globs: ['**']\nsources: {}\nrender_modes: {}\n").unwrap();
    let mut output = std::fs::File::create(root.join("files.jsonl")).unwrap();
    for i in 0..1_000 {
        let row = json!({"kind":"read","path":format!("src/{i}.rs"),"line_range":[1,10],"tool":"read","run_id":"run_onlyfile","model":"test","surface":"session","at":"2026-11-18T00:00:00Z"});
        writeln!(output, "{row}").unwrap();
    }
    drop(output);
    let mut req = request("gaps");
    req.q = "authz-check".into();
    let page = read(owner, req, 40).unwrap();
    assert_eq!(page["matching_rows"], 1000);
    assert!(!page["evidence"]["reasons"]
        .as_array()
        .unwrap()
        .contains(&json!("audit_projection_work_limit")));
}

#[test]
fn audit_bounds_duplicated_path_bytes_before_joining() {
    let (dir, owner, _guard) = setup(0);
    let root = dir.path().join(".rupu/coverage/target");
    let mut assertion = json!({"concern_id":"concern-0","file_path":"src/assessed.rs","status":"clean","evidence":{"summary":"reviewed"},"declared_by":{"run_id":"run_one","model":"one","surface":"session"},"declared_at":"2026-11-18T00:00:00Z"});
    let first = assertion.to_string();
    assertion["declared_by"]["model"] = json!("two");
    assertion["declared_by"]["run_id"] = json!("run_two");
    assertion["status"] = json!("finding");
    std::fs::write(
        root.join("concerns.jsonl"),
        format!("{first}\n{assertion}\n"),
    )
    .unwrap();
    let concerns = (0..20).map(|i| format!("- id: concern-{i}\n  name: Concern\n  description: Review\n  applicable_globs: ['**']\n")).collect::<String>();
    std::fs::write(
        root.join("catalog.yaml"),
        format!("concerns:\n{concerns}sources: {{}}\nrender_modes: {{}}\n"),
    )
    .unwrap();
    let mut output = std::fs::File::create(root.join("files.jsonl")).unwrap();
    for i in 0..100 {
        let row = json!({"kind":"read","path":format!("src/{i}/{}", "p".repeat(10_000)),"line_range":[1,10],"tool":"read","run_id":"run_onlyfile","model":"test","surface":"session","at":"2026-11-18T00:00:00Z"});
        writeln!(output, "{row}").unwrap();
    }
    drop(output);
    let page = read(owner.clone(), request("audit"), 40).unwrap();
    let mut req = request("agreement");
    req.snapshot = page["snapshot"].as_str().map(str::to_string);
    let agreement = read(owner, req, 40).unwrap();
    assert_eq!(agreement["rows"].as_array().unwrap().len(), 1);
    assert_eq!(agreement["rows"][0]["disagreement"], true);
    assert!(page["rows"].as_array().unwrap().is_empty());
    assert!(page["evidence"]["reasons"]
        .as_array()
        .unwrap()
        .contains(&json!("audit_projection_byte_limit")));
}

#[tokio::test]
// `setup`'s guard serializes this test with the module's other tests for its
// whole body, awaits included; each `#[tokio::test]` has its own
// current-thread runtime, so nothing else in it can wait on the lock.
#[allow(clippy::await_holding_lock)]
async fn observation_route_requires_local_registered_owner_and_valid_bounds() {
    use tower::ServiceExt as _;
    let (_dir, owner, _guard) = setup(3);
    std::fs::create_dir_all(owner.global.join("workspaces")).unwrap();
    let workspace = rupu_workspace::Workspace {
        id: owner.ws_id.clone(),
        path: owner.workspace.to_string_lossy().into_owned(),
        repo_remote: None,
        initial_branch: None,
        created_at: "2026-11-18T00:00:00Z".into(),
        last_run_at: None,
    };
    std::fs::write(
        owner.global.join("workspaces/ws_test.toml"),
        toml::to_string(&workspace).unwrap(),
    )
    .unwrap();
    let state = AppState::new(owner.global.clone(), Default::default());
    let route = super::super::routes().with_state(state);
    for (uri, expected) in [
        (
            "/api/coverage/target/observation?ws_id=ws_test&section=assertions",
            200,
        ),
        (
            "/api/coverage/target/observation?ws_id=missing&section=assertions",
            404,
        ),
        (
            "/api/coverage/missing/observation?ws_id=ws_test&section=assertions",
            404,
        ),
        (
            "/api/coverage/target/observation?ws_id=ws_test&section=assertions&host=remote",
            501,
        ),
        (
            "/api/coverage/target/observation?ws_id=ws_test&section=assertions&limit=0",
            400,
        ),
        (
            "/api/coverage/target/observation?ws_id=ws_test&section=assertions&limit=101",
            400,
        ),
        (
            "/api/coverage/target/observation?ws_id=ws_test&section=unknown",
            400,
        ),
        (
            "/api/coverage/bad.name/observation?ws_id=ws_test&section=assertions",
            400,
        ),
        ("/api/coverage/target/observation?section=assertions", 400),
    ] {
        let request = axum::http::Request::builder()
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap();
        let response = route.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status().as_u16(), expected, "{uri}");
        if expected == 200 {
            let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let page: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(page["rows"].as_array().unwrap().len(), 3);
            assert_eq!(page["ws_id"], "ws_test");
        }
    }
}

#[test]
fn query_scoped_overview_retains_its_capture_summary() {
    let (_dir, owner, _guard) = setup(3);
    let mut req = request("overview");
    req.q = "src/2.rs".into();
    let page = read(owner, req, 40).unwrap();
    assert_eq!(page["rows"].as_array().unwrap().len(), 1);
    assert_eq!(page["query"], "src/2.rs");
    assert_eq!(page["evidence"]["source_complete"], false);
}
