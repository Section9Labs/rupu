//! Smoke test: spawn the actual rupu binary against a TempDir and
//! parse its stdout to confirm CREATED lines for every template plus
//! the final tally line.

use std::process::Command;

#[test]
fn rupu_init_with_samples_smoke() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rupu"))
        .env("HOME", home.path())
        .env("RUPU_HOME", home.path().join(".rupu"))
        .args(["init", "--with-samples", tmp.path().to_str().unwrap()])
        .output()
        .expect("spawn rupu");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    for needle in [
        ".rupu/agents/review-diff.md",
        ".rupu/agents/repo-investigator.md",
        ".rupu/agents/scm-pr-review.md",
        ".rupu/contracts/autoflow_outcome_v1.json",
        ".rupu/workflows/investigate-then-fix.yaml",
        ".rupu/workflows/phase-delivery-cycle.yaml",
        ".rupu/workflows/issue-supervisor-dispatch.yaml",
    ] {
        assert!(
            stdout.contains(needle),
            "stdout missing {needle}:\n{stdout}"
        );
    }
    assert!(
        stdout.contains("init: created"),
        "stdout missing tally line: {stdout}"
    );
    // The netflow opt-in is the visible signal that rupu-cp's
    // project-scoped Network tab will now work for this project -- it
    // must show up as its own CREATED line and count toward the tally,
    // the same as .rupu/config.toml does, not be silently folded into
    // the `.rupu/agents`/`.rupu/workflows` directories' silent creation.
    assert!(
        stdout.contains("CREATED .rupu/netflow"),
        "stdout missing the netflow directory's own CREATED line: {stdout}"
    );

    // Spot-check a couple of files actually exist.
    assert!(tmp.path().join(".rupu/agents/review-diff.md").exists());
    assert!(tmp
        .path()
        .join(".rupu/agents/repo-investigator.md")
        .exists());
    assert!(tmp
        .path()
        .join(".rupu/workflows/investigate-then-fix.yaml")
        .exists());
    assert!(tmp
        .path()
        .join(".rupu/workflows/phase-delivery-cycle.yaml")
        .exists());
    assert!(tmp
        .path()
        .join(".rupu/workflows/issue-supervisor-dispatch.yaml")
        .exists());
    assert!(tmp
        .path()
        .join(".rupu/contracts/autoflow_outcome_v1.json")
        .exists());
    assert!(tmp.path().join(".rupu/config.toml").exists());
    assert!(tmp.path().join(".gitignore").exists());
}
