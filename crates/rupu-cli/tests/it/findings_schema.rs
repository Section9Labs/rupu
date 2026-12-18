use assert_cmd::Command;

/// A throwaway home for the child, so nothing it resolves (a crash log, the
/// global config) can reach the user's real `~/.rupu`.
struct IsolatedHome(tempfile::TempDir);

impl IsolatedHome {
    fn envs(&self) -> [(&'static str, std::path::PathBuf); 2] {
        [
            ("HOME", self.0.path().to_path_buf()),
            ("RUPU_HOME", self.0.path().join(".rupu")),
        ]
    }
}

fn isolated_home() -> IsolatedHome {
    IsolatedHome(tempfile::tempdir().unwrap())
}

#[test]
fn prints_the_embedded_schema() {
    let out = Command::cargo_bin("rupu")
        .unwrap()
        .envs(isolated_home().envs())
        .args(["findings", "schema"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["title"], "rupu finding report");
    assert!(v["properties"]["regression_test"]["oneOf"].is_array());
}

#[test]
fn advertised_flag_prints_the_provider_safe_copy() {
    let out = Command::cargo_bin("rupu")
        .unwrap()
        .envs(isolated_home().envs())
        .args(["findings", "schema", "--advertised"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains("\"oneOf\""));
    assert!(text.contains("\"anyOf\""));
}
