//! The line printer's inline gate prompt (`rupu workflow run --plain`, stdin
//! not a TTY) watches the run record while it waits. A gate decided in
//! another process — `rupu workflow approve|reject|cancel`, the CP, or a
//! bare store write — or a run that ends meanwhile stops the prompt with one
//! note, and the invocation carries on as that decision says: following the
//! run the decider resumed, applying a decision nothing else applies, or
//! ending with the run's final status. Before, the prompt blocked on stdin
//! for good.
//!
//! Driven through the real binary (`CARGO_BIN_EXE_rupu`): its stdin is a
//! pipe the test holds open and never writes to (or writes to on purpose),
//! which only a child process can be given. Each child runs under the
//! test's own `RUPU_HOME`.

use crate::ENV_LOCK;
use assert_fs::prelude::*;
use rupu_orchestrator::{RunStatus, RunStore};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// A gate between two `run:` steps; `ship` appends to its marker, so the
/// assertions can count how many times the post-gate path ran.
const WORKFLOW_GATED: &str = r#"
name: gated
steps:
  - id: build
    run:
      cmd: sh
      args: ["-c", "echo built"]
  - id: gate
    approval:
      prompt: "Ship?"
  - id: ship
    run:
      cmd: sh
      args: ["-c", "echo shipped >> {{ inputs.marker }}"]
"#;

/// Two independent gated paths (a DAG run): cancelling it parked at both
/// stops the whole run as `cancelled` (a single parked gate's cancel is
/// that gate's rejection).
const WORKFLOW_TWO_GATES: &str = r#"
name: two-gates
steps:
  - id: fanout
    split: [gate_a, gate_b]
  - id: gate_a
    approval:
      prompt: "Approve A?"
    next: [build_a]
  - id: gate_b
    approval:
      prompt: "Approve B?"
    next: [build_b]
  - id: build_a
    run:
      cmd: sh
      args: ["-c", "echo ran >> {{ inputs.marker }}"]
  - id: build_b
    run:
      cmd: sh
      args: ["-c", "echo ran >> {{ inputs.marker }}"]
"#;

/// How long the parked invocation may take to finish once the run is
/// decided: a few watch polls plus the post-gate step (and, for a decision
/// nothing applies, `TAKE_OVER_GRACE`), with room for a loaded machine.
const FINISH_BUDGET: Duration = Duration::from_secs(30);

struct Fixture {
    _tmp: assert_fs::TempDir,
    global: PathBuf,
    project: PathBuf,
    marker: PathBuf,
    store: RunStore,
}

/// `<tmp>/.rupu` (with `run:` steps enabled) as the rupu home and a project
/// `<tmp>/proj` holding the workflow.
fn fixture(name: &str, workflow: &str) -> Fixture {
    let tmp = assert_fs::TempDir::new().unwrap();
    let global = tmp.child(".rupu");
    global
        .child("config.toml")
        .write_str("[workflow]\nrun_step_enabled = true\n")
        .unwrap();
    let project = tmp.child("proj");
    project
        .child(format!(".rupu/workflows/{name}.yaml"))
        .write_str(workflow)
        .unwrap();
    let global = global.path().to_path_buf();
    Fixture {
        marker: tmp.path().join("marker.txt"),
        project: project.path().to_path_buf(),
        store: RunStore::new(global.join("runs")),
        global,
        _tmp: tmp,
    }
}

impl Fixture {
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rupu"));
        cmd.args(args)
            .env("RUPU_HOME", &self.global)
            .env_remove("RUPU_MOCK_PROVIDER_SCRIPT")
            .current_dir(&self.project);
        cmd
    }

    /// `rupu workflow run <name> --plain` with a stdin pipe the test holds,
    /// parked at its gate(s) when this returns.
    fn run_parked(&self, name: &str, run_id: &str) -> Parked {
        let stdout = self.global.join(format!("{run_id}.stdout"));
        let stderr = self.global.join(format!("{run_id}.stderr"));
        let marker = format!("marker={}", self.marker.display());
        let mut child = self
            .command(&[
                "workflow", "run", name, "--run-id", run_id, "--plain", "--input", &marker,
            ])
            .stdin(Stdio::piped())
            .stdout(std::fs::File::create(&stdout).unwrap())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .spawn()
            .expect("spawn rupu workflow run");
        let stdin = child.stdin.take();
        let mut parked = Parked {
            child,
            stdin,
            stdout,
            stderr,
        };
        parked.wait_for(&self.store, run_id, RunStatus::AwaitingApproval);
        // The prompt is up (the run parked before the printer saw it): give
        // the printer a poll to reach it.
        std::thread::sleep(Duration::from_millis(600));
        assert!(
            parked.child.try_wait().unwrap().is_none(),
            "the parked invocation waits at its prompt; stdout: {}",
            parked.stdout()
        );
        parked
    }

    /// Run a second `rupu` to completion, as another operator would.
    fn rupu_elsewhere(&self, args: &[&str]) -> std::process::Output {
        self.command(args)
            .stdin(Stdio::null())
            .output()
            .expect("run the other rupu")
    }

    fn ship_runs(&self) -> usize {
        std::fs::read_to_string(&self.marker)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
}

/// The parked `rupu workflow run`, killed if the test ends first.
struct Parked {
    child: Child,
    /// Held open — the prompt's stdin never reaches EOF — until dropped.
    stdin: Option<ChildStdin>,
    stdout: PathBuf,
    stderr: PathBuf,
}

impl Parked {
    fn stdout(&self) -> String {
        std::fs::read_to_string(&self.stdout).unwrap_or_default()
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    fn wait_for(&mut self, store: &RunStore, run_id: &str, status: RunStatus) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if store.load(run_id).is_ok_and(|r| r.status == status) {
                return;
            }
            if let Some(exit) = self.child.try_wait().unwrap() {
                panic!(
                    "rupu exited ({exit}) before the run reached `{}`; stdout: {}\nstderr: {}",
                    status.as_str(),
                    self.stdout(),
                    self.stderr()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "run {run_id} did not reach `{}`: {:?}",
            status.as_str(),
            store.load(run_id).map(|r| r.status)
        );
    }

    /// Its exit status once it exits within `budget` — with its stdin STILL
    /// open, so nothing but the watch can have ended the prompt.
    fn finish(&mut self, budget: Duration) -> (ExitStatus, Duration) {
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return (status, started.elapsed());
            }
            assert!(
                started.elapsed() < budget,
                "rupu workflow run did not finish within {budget:?} of the decision; stdout: {}\nstderr: {}",
                self.stdout(),
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn answer(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin still held");
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }
}

impl Drop for Parked {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `rupu workflow approve` from another process resumes the run there; the
/// parked invocation says the gate was approved elsewhere, by whom, follows
/// the run to its end and exits 0 — and the post-gate step ran once.
#[test]
fn approved_by_another_process_follows_the_run_to_completion() {
    let _guard = ENV_LOCK.blocking_lock();
    let fx = fixture("gated", WORKFLOW_GATED);
    let run_id = "run_oob_approve_cli";
    let mut parked = fx.run_parked("gated", run_id);

    let approve = fx.rupu_elsewhere(&["workflow", "approve", run_id, "--approver", "alice"]);
    assert!(
        approve.status.success(),
        "the other approve: {}",
        String::from_utf8_lossy(&approve.stderr)
    );

    let (status, _) = parked.finish(FINISH_BUDGET);
    assert!(status.success(), "exits 0; stderr: {}", parked.stderr());
    let stdout = parked.stdout();
    assert!(
        stdout.contains("gate `gate` was approved elsewhere by alice (via human)"),
        "one note names the decision and its actor: {stdout}"
    );
    assert_eq!(fx.store.load(run_id).unwrap().status, RunStatus::Completed);
    assert_eq!(fx.ship_runs(), 1, "the approved path ran exactly once");
}

/// An approval recorded from another store handle, with no runner coming to
/// apply it (its decider went away): the run's own invocation applies the
/// recorded decision itself once `TAKE_OVER_GRACE` passes — exactly once —
/// and finishes the run.
#[test]
fn approved_from_another_handle_with_no_runner_is_applied_here() {
    let _guard = ENV_LOCK.blocking_lock();
    let fx = fixture("gated", WORKFLOW_GATED);
    let run_id = "run_oob_approve_handle";
    let mut parked = fx.run_parked("gated", run_id);

    fx.store
        .approve_gate(run_id, "bob", chrono::Utc::now(), None)
        .expect("approve from another handle");

    let (status, _) = parked.finish(FINISH_BUDGET);
    assert!(status.success(), "exits 0; stderr: {}", parked.stderr());
    let stdout = parked.stdout();
    assert!(
        stdout.contains("gate `gate` was approved elsewhere by bob (via human)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("applying it here"),
        "it says it took the decision over: {stdout}"
    );
    let record = fx.store.load(run_id).unwrap();
    assert_eq!(record.status, RunStatus::Completed);
    assert!(record.gate_decisions.is_empty(), "the decision was applied");
    assert_eq!(fx.ship_runs(), 1, "the approved path ran exactly once");
}

/// `rupu workflow reject` from another process ends the (single-cursor)
/// run `rejected`; the parked invocation says so, with the reason, and
/// exits as an inline reject does (0) — the post-gate step never ran.
#[test]
fn rejected_by_another_process_ends_with_the_rejection() {
    let _guard = ENV_LOCK.blocking_lock();
    let fx = fixture("gated", WORKFLOW_GATED);
    let run_id = "run_oob_reject_cli";
    let mut parked = fx.run_parked("gated", run_id);

    let reject = fx.rupu_elsewhere(&["workflow", "reject", run_id, "--reason", "not today"]);
    assert!(
        reject.status.success(),
        "the other reject: {}",
        String::from_utf8_lossy(&reject.stderr)
    );

    let (status, _) = parked.finish(FINISH_BUDGET);
    assert!(
        status.success(),
        "a rejected run exits as an inline reject does; stderr: {}",
        parked.stderr()
    );
    let stdout = parked.stdout();
    assert!(
        stdout.contains("gate `gate` was rejected elsewhere by ")
            && stdout.contains("(via human): not today"),
        "one note names the rejection and its reason: {stdout}"
    );
    assert_eq!(fx.store.load(run_id).unwrap().status, RunStatus::Rejected);
    assert_eq!(fx.ship_runs(), 0, "the rejected path never ran");
}

/// `rupu workflow cancel` from another process while the run is parked at
/// two gates: the parked invocation stops prompting, reports the run
/// cancelled, and fails (exit 1) as a run cancelled mid-flight does.
#[test]
fn cancelled_by_another_process_reports_the_cancel() {
    let _guard = ENV_LOCK.blocking_lock();
    let fx = fixture("two-gates", WORKFLOW_TWO_GATES);
    let run_id = "run_oob_cancel_cli";
    let mut parked = fx.run_parked("two-gates", run_id);

    let cancel = fx.rupu_elsewhere(&["workflow", "cancel", run_id]);
    assert!(
        cancel.status.success(),
        "the other cancel: {}",
        String::from_utf8_lossy(&cancel.stderr)
    );

    let (status, _) = parked.finish(FINISH_BUDGET);
    assert_eq!(status.code(), Some(1), "stderr: {}", parked.stderr());
    let stdout = parked.stdout();
    assert!(
        stdout.contains("the run was cancelled elsewhere while gate `gate_a` waited"),
        "one note says the run was cancelled: {stdout}"
    );
    assert!(
        parked.stderr().contains("was cancelled"),
        "the error says so: {}",
        parked.stderr()
    );
    assert_eq!(fx.store.load(run_id).unwrap().status, RunStatus::Cancelled);
    assert_eq!(fx.ship_runs(), 0);
}

/// The operator types `a` right after another process approved the gate:
/// whichever the prompt sees first — the watch, or the answer (refused by
/// the store, the first decision standing) — the decision is applied once.
#[test]
fn an_inline_answer_after_a_decision_elsewhere_is_not_applied_twice() {
    let _guard = ENV_LOCK.blocking_lock();
    let fx = fixture("gated", WORKFLOW_GATED);
    let run_id = "run_oob_then_inline";
    let mut parked = fx.run_parked("gated", run_id);

    fx.store
        .approve_gate(run_id, "carol", chrono::Utc::now(), None)
        .expect("approve from another handle");
    parked.answer("a\n");

    let (status, _) = parked.finish(FINISH_BUDGET);
    assert!(status.success(), "exits 0; stderr: {}", parked.stderr());
    let stdout = parked.stdout();
    assert!(
        stdout.contains("gate `gate` was approved elsewhere by carol (via human)"),
        "{stdout}"
    );
    assert!(
        !parked.stderr().contains("approve failed"),
        "the late answer is not an error: {}",
        parked.stderr()
    );
    assert_eq!(fx.store.load(run_id).unwrap().status, RunStatus::Completed);
    assert_eq!(fx.ship_runs(), 1, "the approved path ran exactly once");
}

/// Stdin at EOF can answer nothing: the prompt says the gate stays parked,
/// how to decide it, and detaches — it neither hangs nor decides.
#[test]
fn a_closed_stdin_leaves_the_gate_parked_and_says_so() {
    let _guard = ENV_LOCK.blocking_lock();
    let fx = fixture("gated", WORKFLOW_GATED);
    let run_id = "run_oob_closed_stdin";
    let marker = format!("marker={}", fx.marker.display());
    let out = fx
        .command(&[
            "workflow", "run", "gated", "--run-id", run_id, "--plain", "--input", &marker,
        ])
        .stdin(Stdio::null())
        .output()
        .expect("run rupu");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("stdin is closed, so nothing here can answer"),
        "{stdout}"
    );
    assert_eq!(
        fx.store.load(run_id).unwrap().status,
        RunStatus::AwaitingApproval,
        "the gate stays parked, undecided"
    );
    assert_eq!(fx.ship_runs(), 0);
}
