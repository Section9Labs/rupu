//! Opt-in read-only qualification against genuine, already recorded local work.
//! No event generation, metadata fabrication, services, or provider requests.
use super::*;
use sha2::Digest;

fn fingerprint(paths: &[PathBuf]) -> Vec<(PathBuf, String)> {
    paths
        .iter()
        .filter(|path| path.exists())
        .map(|path| {
            assert!(fs::symlink_metadata(path).unwrap().file_type().is_file());
            assert!(
                fs::metadata(path).unwrap().len() <= 64 * 1024 * 1024,
                "bounded recorded input"
            );
            (
                path.clone(),
                format!("{:x}", sha2::Sha256::digest(fs::read(path).unwrap())),
            )
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires explicit preserved local workflow owner, unit, and child environment"]
async fn exact_recorded_legacy_unit_opens_through_public_window() {
    let env = |name| std::env::var(name).expect("explicit recorded fixture environment required");
    let home = PathBuf::from(env("RUPU_C18_LEGACY_HOME"))
        .canonicalize()
        .unwrap();
    let run = env("RUPU_C18_LEGACY_RUN");
    let workspace = env("RUPU_C18_LEGACY_WORKSPACE");
    let child = env("RUPU_C18_LEGACY_CHILD");
    let unit: u64 = env("RUPU_C18_LEGACY_UNIT").parse().unwrap();
    for id in [&run, &workspace, &child] {
        crate::api::runs::validate_id(id).unwrap();
    }
    let directory = home.join("runs").join(&run);
    let inputs: Vec<PathBuf> = [
        "run.json",
        "workflow.yaml",
        "events.jsonl",
        "attempts.jsonl",
        "unit_checkpoints.jsonl",
        "step_results.jsonl",
    ]
    .iter()
    .map(|name| directory.join(name))
    .collect();
    let before = fingerprint(&inputs);
    assert!(
        before.len() >= 3,
        "real owner, source, and event records required"
    );
    let state = AppState::new(home, rupu_config::PricingConfig::default());
    let captured = capture::capture_window(&state, &run, &workspace, Window::Prefix).unwrap();
    let matches: Vec<_> = captured.sections["events"]
        .iter()
        .enumerate()
        .filter_map(|(position, bytes)| {
            let row: Value = serde_json::from_slice(bytes).unwrap();
            (row["state"] == "available"
                && row["value"]["type"] == "unit_started"
                && row["value"]["run_id"] == run
                && row["value"]["index"] == unit)
                .then_some((position, row))
        })
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "one exact retained recorded unit required"
    );
    let (position, row) = &matches[0];
    let selector = member::Selector {
        snapshot: captured.token.clone(),
        section: "events".into(),
        parent: None,
        step_id: None,
        position: *position,
        record_id: row["record_id"].as_str().unwrap().into(),
        expected_child_run_id: Some(child.clone()),
    };
    state
        .workflow_observations
        .snapshots
        .lock()
        .unwrap()
        .push(Arc::new(captured));
    let verified = member::initial(&state, &run, &workspace, &selector).unwrap();
    assert_eq!(verified.authority.child_run_id, child);
    let transcript_before = fingerprint(std::slice::from_ref(&verified.path));
    let url = format!("/api/runs/{run}/observation/transcript?ws_id={workspace}&action=latest&snapshot={}&section=events&position={position}&record_id={}&expected_child_run_id={child}&limit=100", selector.snapshot, selector.record_id);
    let (status, reply) = request(&state, &url).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "public bounded window must verify this exact owner"
    );
    assert_eq!(reply["child_run_id"], child);
    assert_eq!(reply["prologue"]["workspace_id"], workspace);
    assert_eq!(reply["path"].as_str(), verified.path.to_str());
    assert!(reply["records"].as_array().unwrap().len() <= 100);
    assert_eq!(
        before,
        fingerprint(&inputs),
        "recorded owner inputs changed"
    );
    assert_eq!(
        transcript_before,
        fingerprint(&[verified.path]),
        "recorded conversation changed"
    );
    eprintln!("genuine recorded legacy unit {unit}: verified public window; {} retained events; {} owner inputs unchanged", reply["records"].as_array().unwrap().len(), before.len());
}
