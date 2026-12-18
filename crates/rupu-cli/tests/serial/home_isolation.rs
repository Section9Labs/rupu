//! This binary never writes the user's real home (see [`TestHome`]).

use crate::{rupu, TestHome, ENV_LOCK};
use std::path::Path;

fn crash_logs(cache: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(cache)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("crash-"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Running the CLI in process installs its panic hook in this process, and
/// from then on any panic — a later test's failed assertion included —
/// writes a crash log under the global dir. With `RUPU_HOME` unset in the
/// test process that was the user's real `~/.rupu/cache`.
#[tokio::test]
async fn a_panic_after_the_cli_ran_logs_its_crash_in_the_isolated_home() {
    let _env = ENV_LOCK.lock().await;
    let home = TestHome::get();
    let real = home.real_rupu().map(|r| r.join("cache"));
    assert_ne!(
        Some(home.path().join(".rupu")),
        home.real_rupu().map(Path::to_path_buf)
    );
    let _ = rupu(vec!["rupu".into(), "findings".into(), "schema".into()]).await;
    let isolated = home.path().join(".rupu/cache");
    let before = crash_logs(&isolated);
    let real_before = real.as_deref().map(crash_logs);

    let caught = std::panic::catch_unwind(|| panic!("a deliberate test failure"));
    assert!(caught.is_err());

    assert_eq!(
        crash_logs(&isolated).len(),
        before.len() + 1,
        "the crash log lands in the isolated home"
    );
    assert_eq!(
        real.as_deref().map(crash_logs),
        real_before,
        "nothing reaches the real home"
    );
}

/// A child spawned without its own `HOME` / `RUPU_HOME` inherits the
/// isolated ones.
#[tokio::test]
async fn a_spawned_child_inherits_the_isolated_home() {
    let _env = ENV_LOCK.lock().await;
    let home = TestHome::get();
    let out = std::process::Command::new("/bin/sh")
        .args(["-c", "printf '%s\\n%s' \"$HOME\" \"$RUPU_HOME\""])
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(
        text,
        format!(
            "{}\n{}",
            home.path().display(),
            home.path().join(".rupu").display()
        )
    );
}
