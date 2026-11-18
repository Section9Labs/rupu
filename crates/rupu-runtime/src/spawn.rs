//! The one detached spawn of a `rupu` child process.
//!
//! Every launcher that starts a `rupu` child to outlive the moment (the CP's
//! local launchers, the node executor, agentiflow units and coordinators, the
//! session worker) goes through [`spawn_detached`]: the child leads its own
//! process group, so a Ctrl-C at the parent's terminal or the parent exiting
//! doesn't take it down, and a group signal reaches its grandchildren (bash
//! tools).
//!
//! Spec: `docs/superpowers/specs/2026-10-07-rupu-tool-and-launch-architecture/W6-process-spawn.md`.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use crate::argv::{RunArgv, WorkflowControl};
use crate::managed_work::{Context, OwnerStamp, MANAGED_CONTEXT_ENV};

/// What to start and how.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    /// The `rupu` binary (the caller's `current_exe()`, normally).
    pub program: PathBuf,
    /// Arguments before the rendered argv, for a `program` that wraps
    /// `rupu`. Empty in production; tests run `/bin/sh -c <script> sh`,
    /// which hands the `rupu` argv to the script as `"$@"`.
    pub pre_args: Vec<OsString>,
    pub argv: RunArgv,
    /// The child's working directory; `None` inherits ours.
    pub cwd: Option<PathBuf>,
    /// Extra environment (`RUPU_HOME`, …), on top of [`RunArgv::env`] and
    /// ours. Never secrets the child can resolve itself.
    pub env: Vec<(OsString, OsString)>,
    pub stdio: SpawnStdio,
    /// Hand the [`Child`] back (a caller that polls `try_wait` or waits on
    /// it). Otherwise a thread reaps it when it exits, so a long-lived parent
    /// (`cp serve`) never collects zombies — which `kill(pid, 0)` would read
    /// as live runners.
    pub keep_child: bool,
    /// Private session broker socket, explicitly passed only to a worker.
    #[cfg(unix)]
    pub private_stdin: Option<std::sync::Arc<std::os::fd::OwnedFd>>,
}

/// Where the child's output streams go. stdin is null except for an explicitly
/// supplied private session-worker handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnStdio {
    /// stdout and stderr to `/dev/null`.
    Null,
    /// stdout to `/dev/null`, stderr to this file (created or truncated), so
    /// a child that dies at startup leaves its error behind.
    Log(PathBuf),
}

/// A started child.
#[derive(Debug)]
pub struct Spawned {
    pub pid: u32,
    /// The child's process group: its own pid, since it leads one.
    pub pgid: u32,
    /// Present iff [`SpawnSpec::keep_child`].
    pub child: Option<Child>,
    /// A process observation only; it never asserts that a workflow or all
    /// descendants completed. Kept-child callers can report their exact wait.
    pub managed: Option<ManagedChild>,
}

#[derive(Debug, Clone)]
pub struct ManagedChild {
    context: Context,
    stamp: OwnerStamp,
}

impl ManagedChild {
    pub fn observe_exit(&self) -> io::Result<()> {
        self.context.finish(&self.stamp, "process_exited")
    }
}

impl SpawnSpec {
    /// Run `argv` with `program`, null stdio, our cwd and environment, the
    /// child not kept.
    pub fn new(program: impl Into<PathBuf>, argv: RunArgv) -> Self {
        Self {
            program: program.into(),
            pre_args: Vec::new(),
            argv,
            cwd: None,
            env: Vec::new(),
            stdio: SpawnStdio::Null,
            keep_child: false,
            #[cfg(unix)]
            private_stdin: None,
        }
    }

    /// The configured, not yet started command — for a caller that needs
    /// tokio's `Child` (`tokio::process::Command::from`). [`spawn_detached`]
    /// is the same command, started.
    pub fn command(&self) -> io::Result<Command> {
        let context = Context::current()?;
        if context.is_some() && !matches!(self.argv, RunArgv::SessionWorker(_)) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "managed execution requires the guarded detached spawn path",
            ));
        }
        self.command_with_context(if matches!(self.argv, RunArgv::SessionWorker(_)) {
            None
        } else {
            context.as_ref()
        })
    }

    fn command_with_context(&self, context: Option<&Context>) -> io::Result<Command> {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.pre_args).args(self.argv.to_args());
        cmd.envs(self.argv.env()).envs(self.env.iter().cloned());
        // Do not let an inherited worker environment override the current
        // turn's explicit unowned context, nor an extra env override ownership.
        cmd.env_remove(MANAGED_CONTEXT_ENV);
        if let Some(context) = context {
            if let Some((_, home)) = self.env.iter().rev().find(|(key, _)| key == "RUPU_HOME") {
                if PathBuf::from(home).canonicalize()? != context.global_dir {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "managed child storage scope differs from its owner",
                    ));
                }
            }
            cmd.envs(context.child_env()?);
        }
        if let Some(dir) = &self.cwd {
            cmd.current_dir(dir);
        }
        cmd.stdin(Stdio::null()).stdout(Stdio::null());
        #[cfg(unix)]
        if let Some(fd) = &self.private_stdin {
            cmd.stdin(Stdio::from(fd.try_clone()?));
        }
        match &self.stdio {
            SpawnStdio::Null => cmd.stderr(Stdio::null()),
            SpawnStdio::Log(path) => cmd.stderr(Stdio::from(std::fs::File::create(path)?)),
        };
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        Ok(cmd)
    }
}

/// Start `spec`'s child detached: its own process group, stdin null, stdout
/// null, stderr per [`SpawnSpec::stdio`].
pub fn spawn_detached(spec: SpawnSpec) -> io::Result<Spawned> {
    let current = Context::current()?;
    // Warm workers are execution infrastructure, not owners of later turns.
    // The enqueue caller already holds the turn's admission guard, so trying
    // to acquire it again here would deadlock/refuse a legitimate enqueue.
    let tracked = !matches!(
        spec.argv,
        RunArgv::SessionWorker(_) | RunArgv::SessionStart(_) | RunArgv::SessionSend(_)
    );
    let mut admission = if tracked {
        current
            .as_ref()
            .map(|context| {
                let (kind, target) = managed_target(&spec.argv)?;
                if matches!(spec.argv, RunArgv::WorkflowControl(_)) {
                    let original = crate::managed_execution::read_owner(
                        &context.global_dir.join("runs").join(&target),
                    )?
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "managed workflow control refuses unowned execution",
                        )
                    })?;
                    if original.kind != "workflow_run"
                        || original.target != target
                        || original.instance_id != context.instance_id
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "managed workflow control ownership changed",
                        ));
                    }
                    context.begin_continuation(&original, kind, &target)
                } else {
                    context.begin(kind, &target)
                }
            })
            .transpose()?
    } else {
        None
    };
    if let Some(guard) = &mut admission {
        let cwd = spec
            .cwd
            .clone()
            .map(Ok)
            .unwrap_or_else(std::env::current_dir);
        if let Err(error) = cwd.and_then(|cwd| guard.record_storage_root("workspace", &cwd)) {
            let _ = guard.terminal("spawn_failed");
            return Err(error);
        }
    }
    let child_context = admission.as_ref().map(|guard| guard.context());
    // A worker has no permanent owner. In particular, a bash tool must not
    // inherit a CP handoff while executing a later externally submitted turn.
    let handoff = if matches!(spec.argv, RunArgv::SessionWorker(_)) {
        None
    } else {
        child_context.as_ref().or(current.as_ref())
    };
    let mut command = match spec.command_with_context(handoff) {
        Ok(command) => command,
        Err(error) => {
            if let Some(guard) = &mut admission {
                let _ = guard.terminal("spawn_failed");
            }
            return Err(error);
        }
    };
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            if let Some(guard) = &mut admission {
                // spawn() returned Err: no child was handed off. An uncertain
                // journal write remains unresolved rather than authorizing retry.
                let _ = guard.terminal("spawn_failed");
            }
            return Err(error);
        }
    };
    let pid = child.id();
    let managed = admission.as_mut().map(|guard| {
        let stamp = guard.stamp().clone();
        if let Err(error) = guard.set_running(Some(pid)) {
            // The child exists. Return its identity even if persistence failed;
            // a launch error here could cause the caller to launch it twice.
            tracing::error!(pid, %error, "managed child started but journal update failed; ownership remains unresolved");
        }
        ManagedChild { context: guard.context(), stamp }
    });
    drop(admission);
    let child = if spec.keep_child {
        Some(child)
    } else {
        reap_in_background(child, managed.clone());
        None
    };
    Ok(Spawned {
        pid,
        pgid: pid,
        child,
        managed,
    })
}

fn managed_target(argv: &RunArgv) -> io::Result<(&'static str, String)> {
    let target = match argv {
        RunArgv::Agent(run) => ("agent_process", run.run_id.clone()),
        RunArgv::Workflow(run) => ("workflow_process", run.run_id.clone()),
        RunArgv::Agentiflow(run) => ("agentiflow_process", run.run_id.clone()),
        RunArgv::SessionCompact(run) => (
            "session_compaction_process",
            run.compaction_id
                .clone()
                .unwrap_or_else(|| format!("compact_{}", ulid::Ulid::new())),
        ),
        RunArgv::AutoflowRun(_) => (
            "autoflow_process",
            format!("autoflow_{}", ulid::Ulid::new()),
        ),
        RunArgv::WorkflowControl(
            WorkflowControl::Approve { run_id, .. }
            | WorkflowControl::Reject { run_id, .. }
            | WorkflowControl::Resume { run_id, .. },
        ) => ("workflow_process", run_id.clone()),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "session infrastructure must use turn admission",
            ))
        }
    };
    if target.1.is_empty()
        || target.1.len() > 256
        || !target
            .1
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "managed execution target must be a run identifier",
        ));
    }
    Ok(target)
}

/// Wait for `child` on its own thread, so it never lingers as a zombie of a
/// long-lived parent. A thread that can't start leaves it unreaped (logged).
fn reap_in_background(mut child: Child, managed: Option<ManagedChild>) {
    let pid = child.id();
    let spawned = std::thread::Builder::new()
        .name(format!("reap-{pid}"))
        .spawn(move || match child.wait() {
            Ok(status) => {
                if let Some(owner) = managed {
                    if let Err(error) = owner.observe_exit() {
                        tracing::warn!(pid, %error, "managed child exit could not be recorded");
                    }
                }
                tracing::debug!(pid, %status, "detached rupu child exited");
            }
            Err(e) => tracing::warn!(pid, error = %e, "waiting for a detached rupu child failed"),
        });
    if let Err(e) = spawned {
        tracing::warn!(pid, error = %e, "could not start a reaper thread; the detached child is left unreaped");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::argv::{AgentRun, CODENAME_ENV};

    #[tokio::test]
    async fn managed_spawn_records_intent_before_handoff_and_observed_exit() {
        let dir = tempfile::tempdir().unwrap();
        let context =
            Context::activate(dir.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let captured = dir.path().join("handoff.json");
        let mut spec = sh(
            r#"printf '%s' "$RUPU_MANAGED_WORK_CONTEXT" > "$OUT""#,
            agent(),
        );
        spec.env.push(("OUT".into(), captured.clone().into()));
        spec.keep_child = true;
        let mut spawned = crate::managed_work::scope(Some(context.clone()), async {
            spawn_detached(spec).unwrap()
        })
        .await;
        assert!(spawned.child.as_mut().unwrap().wait().unwrap().success());
        let snapshot = context.snapshot(10).unwrap();
        assert_eq!(snapshot.total_unresolved, 1);
        let owner = &snapshot.entries[0].owner;
        assert_eq!(owner.kind, "agent_process");
        assert_eq!(owner.target, "run_1");
        let handoff: Context = serde_json::from_slice(&std::fs::read(captured).unwrap()).unwrap();
        assert_eq!(
            handoff.parent_intent.as_deref(),
            Some(owner.intent_id.as_str())
        );
        spawned.managed.as_ref().unwrap().observe_exit().unwrap();
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 0);
    }

    #[tokio::test]
    async fn managed_fence_and_raw_command_refuse_before_launch() {
        let dir = tempfile::tempdir().unwrap();
        let context =
            Context::activate(dir.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        crate::managed_work::scope(Some(context.clone()), async {
            assert_eq!(
                sh("exit 0", agent()).command().unwrap_err().kind(),
                io::ErrorKind::Unsupported
            );
            context.fence().unwrap();
            assert!(spawn_detached(sh("exit 0", agent())).is_err());
        })
        .await;
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 0);
    }

    #[tokio::test]
    async fn managed_control_requires_exact_original_and_preserves_continuation() {
        let dir = tempfile::tempdir().unwrap();
        let context =
            Context::activate(dir.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let control = RunArgv::WorkflowControl(WorkflowControl::Resume {
            run_id: "run_owned".into(),
            mode: None,
            if_unfinished: true,
            restart_interrupted: false,
        });
        crate::managed_work::scope(Some(context.clone()), async {
            assert!(spawn_detached(sh("exit 0", control.clone())).is_err());
            let mut original = context.begin("workflow_run", "run_owned").unwrap();
            let original_id = original.stamp().intent_id.clone();
            let run_dir = context.global_dir.join("runs").join("run_owned");
            std::fs::create_dir_all(&run_dir).unwrap();
            crate::managed_execution::write_owner(&run_dir, Some(original.stamp())).unwrap();
            original.terminal("process_exited").unwrap();
            drop(original);
            let mut spec = sh("exit 0", control);
            spec.keep_child = true;
            let mut spawned = spawn_detached(spec).unwrap();
            assert!(spawned.child.as_mut().unwrap().wait().unwrap().success());
            let snapshot = context.snapshot(10).unwrap();
            assert_eq!(snapshot.entries[0].owner.kind, "workflow_process");
            assert_eq!(
                snapshot.entries[0].owner.continuation_of.as_deref(),
                Some(original_id.as_str())
            );
            spawned.managed.as_ref().unwrap().observe_exit().unwrap();
        })
        .await;
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 0);
    }

    #[tokio::test]
    async fn worker_spawn_does_not_reenter_held_turn_admission() {
        let dir = tempfile::tempdir().unwrap();
        let context =
            Context::activate(dir.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let turn = context.begin("session_turn", "run_turn").unwrap();
        crate::managed_work::scope(Some(context.clone()), async {
            let mut spec = sh(
                "exit 0",
                RunArgv::SessionWorker(crate::argv::SessionWorker {
                    approval_channel: false,
                    session_id: "session_test".into(),
                }),
            );
            spec.keep_child = true;
            let mut spawned = spawn_detached(spec).unwrap();
            assert!(spawned.managed.is_none());
            assert!(spawned.child.as_mut().unwrap().wait().unwrap().success());
        })
        .await;
        drop(turn);
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
    }

    #[tokio::test]
    async fn definite_spawn_failure_is_recorded_without_active_child() {
        let dir = tempfile::tempdir().unwrap();
        let context =
            Context::activate(dir.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        crate::managed_work::scope(Some(context.clone()), async {
            assert!(spawn_detached(SpawnSpec::new(dir.path().join("missing"), agent())).is_err());
        })
        .await;
        let snapshot = context.snapshot(10).unwrap();
        assert_eq!(snapshot.total_unresolved, 0);
        assert_eq!(snapshot.terminal_count, 1);
    }

    /// `/bin/sh -c <script> sh <rupu argv…>`: the script sees the argv as `"$@"`.
    fn sh(script: &str, argv: RunArgv) -> SpawnSpec {
        let mut spec = SpawnSpec::new("/bin/sh", argv);
        spec.pre_args = vec!["-c".into(), script.into(), "sh".into()];
        spec
    }

    fn agent() -> RunArgv {
        let mut r = AgentRun::new("recon", "run_1");
        r.prompt = Some("-x y".into());
        RunArgv::Agent(r)
    }

    #[test]
    fn the_child_leads_its_own_group_and_gets_the_rendered_argv() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let mut spec = sh(
            r#"printf '%s\n' "$@" > "$OUT.tmp"; mv "$OUT.tmp" "$OUT"; exec sleep 30"#,
            agent(),
        );
        spec.env = vec![("OUT".into(), out.clone().into())];
        spec.keep_child = true;
        let mut spawned = spawn_detached(spec).unwrap();
        let mut child = spawned.child.take().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !out.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "child never wrote its argv"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let pid = rustix::process::Pid::from_raw(spawned.pid as i32).unwrap();
        let pgid = rustix::process::getpgid(Some(pid)).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(pgid.as_raw_nonzero().get() as u32, spawned.pid);
        assert_eq!(spawned.pgid, spawned.pid);
        let args = std::fs::read_to_string(&out).unwrap();
        assert_eq!(args, "run\nrecon\n--run-id\nrun_1\n--prompt=-x y\n");
    }

    #[test]
    fn cwd_env_and_the_argv_env_reach_the_child() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = AgentRun::new("recon", "run_1");
        r.codename = Some("jade-reef/numbat".into());
        r.codename_env = true;
        let mut spec = sh(
            &format!(r#"printf '%s|%s|%s' "$(pwd -P)" "$EXTRA" "${CODENAME_ENV}" > out"#),
            RunArgv::Agent(r),
        );
        spec.cwd = Some(dir.path().to_path_buf());
        spec.env = vec![("EXTRA".into(), "e".into())];
        spec.keep_child = true;
        let mut spawned = spawn_detached(spec).unwrap();
        spawned.child.as_mut().unwrap().wait().unwrap();
        let got = std::fs::read_to_string(dir.path().join("out")).unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        assert_eq!(got, format!("{}|e|jade-reef/numbat", cwd.display()));
    }

    #[test]
    fn log_stdio_keeps_stderr_and_an_unkept_child_is_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("launch.log");
        let mut spec = sh("echo boom >&2; echo quiet", agent());
        spec.stdio = SpawnStdio::Log(log.clone());
        let spawned = spawn_detached(spec).unwrap();
        assert!(spawned.child.is_none());
        // The reaper waits it out: the pid stops existing rather than
        // lingering as a zombie.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while rustix::process::test_kill_process(
            rustix::process::Pid::from_raw(spawned.pid as i32).unwrap(),
        )
        .is_ok()
        {
            assert!(std::time::Instant::now() < deadline, "child never reaped");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "boom\n");
    }

    #[test]
    fn a_missing_program_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(spawn_detached(SpawnSpec::new(dir.path().join("nope"), agent())).is_err());
    }
}
