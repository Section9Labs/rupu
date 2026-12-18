//! Real-binary acceptance for the private captured-command supervisor.
//! No providers, services, or persisted project state are involved.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const MODE: &str = "__rupu-command-supervisor-v1";

fn qualify_helper_startup() {
    static STARTUP: OnceLock<Duration> = OnceLock::new();
    STARTUP.get_or_init(|| {
        let started = Instant::now();
        let directory = tempfile::tempdir().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rupu"));
        command
            .args([MODE, "/bin/sh", "-c", "true"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            // A cleared environment has no HOME: a `rupu` that then resolved
            // its global dir (a crash log, say) would find the user's real
            // one through the password database.
            .env("HOME", directory.path())
            .env("RUPU_HOME", directory.path().join(".rupu"))
            .current_dir(directory.path())
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let control = child.stdin.take();
        let deadline = started + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                drop(control);
                let _ = child.kill();
                let _ = child.wait();
                panic!("private supervisor cold-start qualification exceeded 20 seconds");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        drop(control);
        let elapsed = started.elapsed();
        // Keep startup timing visible in central logs independently of test
        // capture. This is Debug loader qualification, not Release timing.
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "command supervisor startup qualification: {:.3}s, status {status}",
            elapsed.as_secs_f64()
        );
        assert!(
            status.success(),
            "private supervisor startup failed: {status}"
        );
        elapsed
    });
}

struct Supervisor {
    child: Child,
    control: Option<ChildStdin>,
}

impl Supervisor {
    fn spawn(directory: &Path, script: &str) -> Self {
        qualify_helper_startup();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rupu"));
        command
            .args([MODE, "/bin/sh", "-c", script])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", directory)
            .env("RUPU_HOME", directory.join(".rupu"))
            .env("SUPERVISOR_TEST_VALUE", "preserved")
            .current_dir(directory)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let control = child.stdin.take();
        Self { child, control }
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "supervisor did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn output(&mut self) -> (Vec<u8>, Vec<u8>) {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        self.child
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut stdout)
            .unwrap();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_end(&mut stderr)
            .unwrap();
        (stdout, stderr)
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        // Closing the sole writer requests cooperative cleanup. The fallback
        // acts only on this actual Child, never a PID copied from a marker.
        self.control.take();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn recorded_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn wait_pid(path: &Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(pid) = recorded_pid(path) {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "missing process marker {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Whether `pid` names a live, non-zombie process. Linux reads
/// `/proc/<pid>/stat` (busybox `ps`, as in the Alpine CI image, has no
/// `-p`); elsewhere `ps` reports the state.
#[cfg(target_os = "linux")]
fn executing(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // The state follows the parenthesised command name, which may itself
    // hold spaces or parentheses.
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_some_and(|state| state != "Z" && state != "X")
}

#[cfg(not(target_os = "linux"))]
fn executing(pid: u32) -> bool {
    let output = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "stat="])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&output.stdout);
    !state.trim().is_empty() && !state.trim().starts_with('Z')
}

fn assert_stopped(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while executing(pid) {
        assert!(Instant::now() < deadline, "process {pid} still executing");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn preserves_output_environment_directory_and_nonzero_exit() {
    let directory = tempfile::tempdir().unwrap();
    let mut supervisor = Supervisor::spawn(
        directory.path(),
        "printf 'out:%s' \"$SUPERVISOR_TEST_VALUE\"; printf 'err' >&2; printf '%s' \"$PWD\" > cwd; exit 7",
    );
    assert_eq!(supervisor.wait().code(), Some(7));
    assert_eq!(
        supervisor.output(),
        (b"out:preserved".to_vec(), b"err".to_vec())
    );
    let actual = std::fs::read_to_string(directory.path().join("cwd")).unwrap();
    assert_eq!(
        Path::new(&actual).canonicalize().unwrap(),
        directory.path().canonicalize().unwrap()
    );
}

#[test]
fn preserves_target_signal_status() {
    let directory = tempfile::tempdir().unwrap();
    let mut supervisor = Supervisor::spawn(directory.path(), "kill -TERM $$");
    assert_eq!(supervisor.wait().signal(), Some(15));
    assert_eq!(supervisor.output(), (Vec::new(), Vec::new()));
}

#[test]
fn preserves_sigpipe_despite_rusts_ignored_default() {
    let directory = tempfile::tempdir().unwrap();
    let mut supervisor = Supervisor::spawn(directory.path(), "kill -PIPE $$");
    assert_eq!(supervisor.wait().signal(), Some(13));
    assert_eq!(supervisor.output(), (Vec::new(), Vec::new()));
}

#[test]
fn streams_before_the_target_finishes() {
    let directory = tempfile::tempdir().unwrap();
    let mut supervisor = Supervisor::spawn(directory.path(), "printf 'ready\\n'; sleep 10");
    let stdout = supervisor.child.stdout.take().unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = send.send(result);
    });
    let received = receive.recv_timeout(Duration::from_secs(3));
    // Close control even on assertion failure, so the reader cannot hang.
    supervisor.control.take();
    supervisor.wait();
    reader.join().unwrap();
    assert_eq!(received.unwrap().unwrap(), "ready\n");
}

#[test]
fn control_eof_stops_background_child_after_shell_exit() {
    let directory = tempfile::tempdir().unwrap();
    let mut supervisor = Supervisor::spawn(
        directory.path(),
        "sleep 10 & echo $! > descendant; echo $$ > shell; exit 0",
    );
    let descendant = wait_pid(&directory.path().join("descendant"));
    let shell = wait_pid(&directory.path().join("shell"));
    assert_stopped(shell);
    assert!(executing(descendant));
    assert!(supervisor.child.try_wait().unwrap().is_none());
    supervisor.control.take();
    supervisor.wait();
    assert_stopped(descendant);
}

#[test]
fn closed_control_before_start_does_not_spawn_target() {
    qualify_helper_startup();
    let directory = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rupu"))
        .args([MODE, "/bin/sh", "-c", "echo started > must-not-exist"])
        .env("HOME", directory.path())
        .env("RUPU_HOME", directory.path().join(".rupu"))
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    assert!(!directory.path().join("must-not-exist").exists());
    assert!(output.stdout.is_empty());
}

#[test]
fn missing_target_reports_failure_without_protocol_in_stdout() {
    qualify_helper_startup();
    let directory = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_rupu"))
        .arg(MODE)
        .arg(directory.path().join("missing-executable"))
        .env("HOME", directory.path())
        .env("RUPU_HOME", directory.path().join(".rupu"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let control = child.stdin.take();
    let output = child.wait_with_output().unwrap();
    drop(control);
    assert_eq!(output.status.code(), Some(125));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("command supervisor:"));
}

#[test]
fn closing_one_control_leaves_another_command_running() {
    let first_directory = tempfile::tempdir().unwrap();
    let second_directory = tempfile::tempdir().unwrap();
    let mut first = Supervisor::spawn(first_directory.path(), "echo $$ > shell; sleep 10");
    let mut second = Supervisor::spawn(second_directory.path(), "echo $$ > shell; sleep 10");
    let first_target = wait_pid(&first_directory.path().join("shell"));
    let second_target = wait_pid(&second_directory.path().join("shell"));
    first.control.take();
    first.wait();
    assert_stopped(first_target);
    assert!(executing(second_target));
    assert!(second.child.try_wait().unwrap().is_none());
    second.control.take();
    second.wait();
    assert_stopped(second_target);
}

#[test]
fn normal_exit_stops_redirected_background_child_and_preserves_status() {
    let directory = tempfile::tempdir().unwrap();
    let mut supervisor = Supervisor::spawn(
        directory.path(),
        "sleep 10 >/dev/null 2>&1 & echo $! > descendant; printf out; printf err >&2; exit 7",
    );
    assert_eq!(supervisor.wait().code(), Some(7));
    assert_eq!(supervisor.output(), (b"out".to_vec(), b"err".to_vec()));
    let descendant = wait_pid(&directory.path().join("descendant"));
    assert_stopped(descendant);
}

#[test]
fn closed_output_does_not_kill_a_command_still_computing() {
    let directory = tempfile::tempdir().unwrap();
    let mut supervisor = Supervisor::spawn(
        directory.path(),
        "exec >/dev/null 2>&1; sleep 0.2; printf finished > completed; exit 9",
    );
    assert_eq!(supervisor.wait().code(), Some(9));
    assert_eq!(supervisor.output(), (Vec::new(), Vec::new()));
    assert_eq!(
        std::fs::read_to_string(directory.path().join("completed")).unwrap(),
        "finished"
    );
}

/// Invoked only as a subprocess by the worker-death test below. The test
/// executable is the worker, so the test owns its Child handle when killing it.
#[test]
fn worker_fixture() {
    let Some(directory) = std::env::var_os("RUPU_SUPERVISOR_TEST_WORKER_DIRECTORY") else {
        return;
    };
    let directory = Path::new(&directory);
    let supervisor = Supervisor::spawn(
        directory,
        "sleep 10 & echo $! > descendant; echo $$ > shell; exit 0",
    );
    std::fs::write(
        directory.join("supervisor"),
        supervisor.child.id().to_string(),
    )
    .unwrap();
    // Keep the sole control writer open until this worker is killed.
    std::thread::sleep(Duration::from_secs(10));
    drop(supervisor);
}

#[test]
fn worker_sigkill_closes_control_and_stops_owned_descendants() {
    qualify_helper_startup();
    let directory = tempfile::tempdir().unwrap();
    let mut worker = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "command_supervisor::worker_fixture",
            "--nocapture",
        ])
        .env("RUPU_SUPERVISOR_TEST_WORKER_DIRECTORY", directory.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let supervisor = wait_pid(&directory.path().join("supervisor"));
    let descendant = wait_pid(&directory.path().join("descendant"));
    let shell = wait_pid(&directory.path().join("shell"));
    assert_stopped(shell);
    assert!(executing(supervisor));
    assert!(executing(descendant));
    // This unreaped Child reserves the group we created for it. Kill that
    // worker group, never a PID from a marker. The supervisor's separate group
    // must survive the launcher's strongest group-stop and observe control EOF.
    let owned_group = rustix::process::Pid::from_raw(worker.id() as i32).unwrap();
    rustix::process::kill_process_group(owned_group, rustix::process::Signal::KILL).unwrap();
    assert_eq!(worker.wait().unwrap().signal(), Some(9));
    assert_stopped(supervisor);
    assert_stopped(descendant);
}
