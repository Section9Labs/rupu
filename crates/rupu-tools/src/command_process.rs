//! Process-local command ownership. Never accepts a PID from a record or caller.
use std::ffi::{OsStr, OsString};
use std::future::{poll_fn, Future};
use std::io;
use std::path::PathBuf;
use std::process::{ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

mod group_observation;
pub use group_observation::{GroupObservation, GroupObservationFailure};

/// Private CLI entry point, handled before normal command parsing.
pub const SUPERVISOR_MODE: &str = "__rupu-command-supervisor-v1";
static SUPERVISOR_EXECUTABLE: OnceLock<PathBuf> = OnceLock::new();

/// Enable worker-death supervision in the CLI using its exact executable.
pub fn configure_supervisor(executable: PathBuf) {
    let _ = SUPERVISOR_EXECUTABLE.set(executable);
}

/// Build a captured command. The wrapper inherits the caller's exact cwd and
/// environment policy; its stdin is reserved for a private liveness pipe.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    if let Some(executable) = SUPERVISOR_EXECUTABLE.get() {
        let mut command = Command::new(executable);
        command.arg(SUPERVISOR_MODE).arg(program);
        command
    } else {
        Command::new(program)
    }
}

/// Run in a separate CLI process. No protocol is written to stdout.
pub async fn supervise(args: impl IntoIterator<Item = OsString>) -> io::Result<ExitStatus> {
    supervise_with_observer(args, &mut UnobservedSupervisor).await
}

/// Durable lifetime observation supplied by the embedding CLI. This module
/// knows only actual child spawn/reap facts, never runtime journals or PIDs
/// supplied by an operator. Implementations must not infer terminal completion
/// from dropping this observer.
pub trait SupervisorObserver {
    /// Called after the private control lease is validated, before target
    /// spawn. May attach a validated per-command handoff to the target env.
    fn before_spawn(&mut self, command: &mut Command) -> io::Result<()>;
    /// The actual unreaped target and this supervisor's kernel-issued PIDs.
    fn spawned(&mut self, supervisor_pid: u32, target_pid: u32) -> io::Result<()>;
    /// Spawn definitely did not occur. No execution is inferred from this.
    fn spawn_failed(&mut self) -> io::Result<()>;
    /// Invoked only after target wait/reap returned its observed exit status.
    fn reaped(&mut self, status: ExitStatus) -> io::Result<()>;
    /// Stronger group observation retained before the direct target was
    /// reaped. Durable drain observers must inspect this proof separately
    /// from the target's ordinary exit status.
    fn reaped_with_group(
        &mut self,
        status: ExitStatus,
        _group: &GroupObservation,
    ) -> io::Result<()> {
        self.reaped(status)
    }
    /// An optional exact execution cancellation channel. A read failure closes
    /// execution fail-closed; the retained child still must be killed/reaped.
    fn cancel_requested(&self) -> io::Result<bool> {
        Ok(false)
    }
}

struct UnobservedSupervisor;
impl SupervisorObserver for UnobservedSupervisor {
    fn before_spawn(&mut self, _: &mut Command) -> io::Result<()> {
        Ok(())
    }
    fn spawned(&mut self, _: u32, _: u32) -> io::Result<()> {
        Ok(())
    }
    fn spawn_failed(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn reaped(&mut self, _: ExitStatus) -> io::Result<()> {
        Ok(())
    }
}

/// The observer is not admitted at all when the private parent lease is
/// already closed. Metadata publication failure after spawn stops and reaps
/// the target before returning, preserving unknown state if reap is unproven.
pub async fn supervise_with_observer(
    args: impl IntoIterator<Item = OsString>,
    observer: &mut impl SupervisorObserver,
) -> io::Result<ExitStatus> {
    let mut control = Control::new()?;
    supervise_active(args, observer, control.closed()).await
}

async fn supervise_active(
    args: impl IntoIterator<Item = OsString>,
    observer: &mut impl SupervisorObserver,
    lease_closed: impl Future<Output = io::Result<()>>,
) -> io::Result<ExitStatus> {
    let mut args = args.into_iter();
    let program = args
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing supervised command"))?;
    let registry = Arc::new(Registry::default());
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Err(error) = observer.before_spawn(&mut command) {
        let _ = observer.spawn_failed();
        return Err(error);
    }
    let child = match registry.spawn(&mut command) {
        Ok(child) => child,
        Err(error) => {
            let _ = observer.spawn_failed();
            return Err(error);
        }
    };
    // The registry has not polled/reaped this child yet.
    let Some(target_pid) = child.id() else {
        if let Ok(status) = child.kill_and_reap().await {
            let _ = observer.reaped_with_group(status, &child.group_observation());
        }
        return Err(io::Error::other("spawned command identity unavailable"));
    };
    if let Err(error) = observer.spawned(std::process::id(), target_pid) {
        if let Ok(status) = child.kill_and_reap().await {
            let _ = observer.reaped_with_group(status, &child.group_observation());
        }
        return Err(error);
    }
    enum Completion {
        Output(io::Result<ExitStatus>),
        LeaseClosed,
        Cancelled(io::Result<()>),
    }
    let completion = {
        let cancelled = async {
            loop {
                if observer.cancel_requested()? {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        };
        tokio::select! {
            result = child.stream_to_parent() => Completion::Output(result),
            // Only EOF is sent by the parent. Unexpected control input or a
            // read failure closes the lease instead of extending execution.
            _ = lease_closed => Completion::LeaseClosed,
            result = cancelled => Completion::Cancelled(result),
        }
    };
    let result = match completion {
        Completion::Output(Ok(status)) => Ok(status),
        Completion::Output(Err(error)) | Completion::Cancelled(Err(error)) => {
            // Delivery or cancellation-channel failure is distinct from
            // independently observed cleanup. Preserve the original error.
            if let Ok(status) = child.kill_and_reap().await {
                let _ = observer.reaped_with_group(status, &child.group_observation());
            }
            return Err(error);
        }
        Completion::LeaseClosed | Completion::Cancelled(Ok(())) => child.kill_and_reap().await,
    };
    if let Ok(status) = result.as_ref() {
        observer.reaped_with_group(*status, &child.group_observation())?;
    }
    result
}

#[cfg(unix)]
struct Control(tokio::io::unix::AsyncFd<std::os::fd::BorrowedFd<'static>>);

#[cfg(unix)]
impl Control {
    fn new() -> io::Result<Self> {
        let fd = rustix::stdio::stdin();
        let flags = rustix::fs::fcntl_getfl(fd)?;
        rustix::fs::fcntl_setfl(fd, flags | rustix::fs::OFlags::NONBLOCK)?;
        match rustix::io::read(fd, &mut [0u8; 1]) {
            Err(rustix::io::Errno::AGAIN) => {}
            Err(error) => return Err(error.into()),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "command lease closed before spawn",
                ))
            }
        }
        Ok(Self(tokio::io::unix::AsyncFd::new(fd)?))
    }

    async fn closed(&mut self) -> io::Result<()> {
        loop {
            let mut ready = self.0.readable().await?;
            match ready.try_io(|fd| {
                rustix::io::read(fd.get_ref(), &mut [0u8; 1])
                    .map(|_| ())
                    .map_err(io::Error::from)
            }) {
                Ok(result) => return result,
                Err(_) => continue,
            }
        }
    }
}

#[cfg(not(unix))]
struct Control(tokio::io::Stdin);

#[cfg(not(unix))]
impl Control {
    fn new() -> io::Result<Self> {
        Ok(Self(tokio::io::stdin()))
    }
    async fn closed(&mut self) -> io::Result<()> {
        self.0.read(&mut [0u8; 1]).await.map(|_| ())
    }
}

#[derive(Default)]
struct Registry {
    state: Mutex<RegistryState>,
}

#[derive(Default)]
struct RegistryState {
    stopping: bool,
    children: Vec<Weak<Mutex<OwnedChild>>>,
}

struct OwnedChild {
    child: Child,
    supervised: bool,
    group_observation: Option<GroupObservation>,
    group_observation_deadline: Option<Instant>,
    terminating: bool,
    waiter: Option<Waker>,
}

/// Owns a captured command until its pipes close and the process is reaped.
pub struct CommandGuard {
    registry: Arc<Registry>,
    child: Arc<Mutex<OwnedChild>>,
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn registry() -> &'static Arc<Registry> {
    static REGISTRY: OnceLock<Arc<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Arc::new(Registry::default()))
}

/// Spawn a captured command into its own owned group. Reject new commands once
/// process shutdown has begun. No PID from a caller or disk is accepted.
pub fn spawn(command: &mut Command) -> io::Result<CommandGuard> {
    registry().spawn(command)
}

/// Fence admission and stop the captured commands owned by this process.
/// Called outside signal handlers; blocks for at most the requested grace.
/// This does not discover external work or provide a durable runtime drain.
pub fn stop(grace: Duration) {
    registry().stop(grace);
}

impl Registry {
    fn spawn(self: &Arc<Self>, command: &mut Command) -> io::Result<CommandGuard> {
        // The admission decision, spawn and enrollment share this lock. A stop
        // cannot miss a command spawned between taking its snapshot and fencing.
        let mut state = lock(&self.state);
        if state.stopping {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "process is stopping; command was not started",
            ));
        }
        #[cfg(unix)]
        command.process_group(0);
        let supervised = SUPERVISOR_EXECUTABLE.get().is_some_and(|executable| {
            command.as_std().get_program() == executable.as_os_str()
                && command.as_std().get_args().next() == Some(OsStr::new(SUPERVISOR_MODE))
        });
        if supervised {
            command.stdin(Stdio::piped());
        }
        // A supervisor must survive worker destruction long enough to handle
        // control EOF and reap its target. Never SIGKILL it on guard drop.
        command.kill_on_drop(!supervised);
        let spawned = command.spawn()?;
        #[cfg(unix)]
        if supervised {
            let control = spawned.stdin.as_ref().expect("piped supervisor control");
            // std/Tokio creates pipes CLOEXEC atomically. Verify the sole
            // writer cannot leak into later children and suppress worker EOF.
            if !rustix::io::fcntl_getfd(control)?.contains(rustix::io::FdFlags::CLOEXEC) {
                return Err(io::Error::other("supervisor control pipe is inheritable"));
            }
        }
        let child = Arc::new(Mutex::new(OwnedChild {
            child: spawned,
            supervised,
            group_observation: None,
            group_observation_deadline: None,
            terminating: false,
            waiter: None,
        }));
        state.children.retain(|value| value.strong_count() != 0);
        state.children.push(Arc::downgrade(&child));
        Ok(CommandGuard {
            registry: Arc::clone(self),
            child,
        })
    }

    fn stop(&self, grace: Duration) {
        let children = {
            let mut state = lock(&self.state);
            state.stopping = true;
            let children: Vec<_> = state.children.iter().filter_map(Weak::upgrade).collect();
            for child in &children {
                let mut owner = lock(child);
                // Prevent wait/reap until the final group signal. The unreaped
                // leader keeps its PID/PGID reserved even if TERM ends it first.
                owner.terminating = true;
                signal(&mut owner, false);
            }
            children
        };
        if !children.is_empty() {
            std::thread::sleep(grace);
        }
        for child in children {
            let mut owner = lock(&child);
            signal(&mut owner, true);
            owner.terminating = false;
            let waiter = owner.waiter.take();
            drop(owner);
            if let Some(waiter) = waiter {
                waiter.wake();
            }
        }
    }
}

impl CommandGuard {
    /// Snapshot of stronger group proof, independent from the direct exit
    /// status. Unconfirmed state remains unconfirmed after retries/reaping.
    pub fn group_observation(&self) -> GroupObservation {
        lock(&self.child)
            .group_observation
            .clone()
            .unwrap_or(GroupObservation::Unknown(
                GroupObservationFailure::AnchorLost,
            ))
    }

    async fn kill_and_reap(&self) -> io::Result<ExitStatus> {
        signal(&mut lock(&self.child), true);
        tokio::time::timeout(Duration::from_secs(3), self.wait())
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "command did not reap after kill")
            })?
    }

    /// Current unreaped child identity for capture attribution only.
    pub fn id(&self) -> Option<u32> {
        lock(&self.child).child.id()
    }

    /// Capture both pipes before reaping, retaining ownership on cancellation.
    pub async fn output(self) -> io::Result<Output> {
        let (stdout, stderr) = {
            let mut owner = lock(&self.child);
            (owner.child.stdout.take(), owner.child.stderr.take())
        };
        // Drain concurrently, but do not reap the leader while descendants keep
        // inherited pipes open. Cancellation still owns the original process
        // group even when its leader has exited.
        let read_stdout = async {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = stdout {
                pipe.read_to_end(&mut bytes).await?;
            }
            Ok::<_, io::Error>(bytes)
        };
        let read_stderr = async {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = stderr {
                pipe.read_to_end(&mut bytes).await?;
            }
            Ok::<_, io::Error>(bytes)
        };
        let (stdout, stderr) = tokio::try_join!(read_stdout, read_stderr)?;
        let status = self.wait().await?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }

    async fn stream_to_parent(&self) -> io::Result<ExitStatus> {
        let (stdout, stderr) = {
            let mut owner = lock(&self.child);
            (owner.child.stdout.take(), owner.child.stderr.take())
        };
        let forward_stdout = async {
            let mut target = tokio::io::stdout();
            if let Some(mut pipe) = stdout {
                tokio::io::copy(&mut pipe, &mut target).await?;
            }
            target.flush().await
        };
        let forward_stderr = async {
            let mut target = tokio::io::stderr();
            if let Some(mut pipe) = stderr {
                tokio::io::copy(&mut pipe, &mut target).await?;
            }
            target.flush().await
        };
        tokio::try_join!(forward_stdout, forward_stderr)?;
        self.wait().await
    }

    async fn wait(&self) -> io::Result<ExitStatus> {
        self.finish_group_after_exit().await?;
        poll_fn(|cx| {
            let mut owner = lock(&self.child);
            if owner.terminating {
                owner.waiter = Some(cx.waker().clone());
                return Poll::Pending;
            }
            // Child::wait is cancellation-safe. Recreating its future retains
            // Tokio's child/waker state; no mutex is held across an await.
            let mut wait = std::pin::pin!(owner.child.wait());
            wait.as_mut().poll(cx)
        })
        .await
    }

    async fn finish_group_after_exit(&self) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        loop {
            let observed = {
                let mut owner = lock(&self.child);
                if owner.supervised || owner.group_observation.is_some() {
                    // Cached uncertainty must survive retries after Child::wait
                    // has cached a status and released the original anchor.
                    return Ok(());
                }
                if owner.terminating {
                    return Ok(());
                }
                let Some(pid) = owner
                    .child
                    .id()
                    .and_then(|pid| i32::try_from(pid).ok())
                    .and_then(rustix::process::Pid::from_raw)
                else {
                    owner.group_observation = Some(GroupObservation::Unknown(
                        GroupObservationFailure::AnchorLost,
                    ));
                    return Ok(());
                };
                let options = rustix::process::WaitIdOptions::EXITED
                    | rustix::process::WaitIdOptions::NOHANG
                    | rustix::process::WaitIdOptions::NOWAIT;
                match rustix::process::waitid(rustix::process::WaitId::Pid(pid), options) {
                    Ok(Some(_)) => {
                        signal(&mut owner, true);
                        let deadline = *owner
                            .group_observation_deadline
                            .get_or_insert_with(|| Instant::now() + Duration::from_millis(250));
                        Some((pid.as_raw_pid() as u32, deadline))
                    }
                    Ok(None) | Err(rustix::io::Errno::INTR) => None,
                    Err(error) => return Err(error.into()),
                }
            };
            if let Some((pgid, deadline)) = observed {
                // No wait/reap occurs while this await holds the ownership
                // anchor. A cancelled observation resumes against the SAME
                // deadline when kill_and_reap retries it.
                let receipt = group_observation::observe_exited_anchor(pgid, deadline).await;
                let mut owner = lock(&self.child);
                owner.group_observation = Some(if owner.child.id() == Some(pgid) {
                    receipt
                } else {
                    GroupObservation::Unknown(GroupObservationFailure::AnchorLost)
                });
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            lock(&self.child).group_observation = Some(GroupObservation::Unknown(
                GroupObservationFailure::Unsupported,
            ));
            Ok(())
        }
    }
}

impl Drop for CommandGuard {
    fn drop(&mut self) {
        // Timeout, task cancellation and read errors stop the entire owned
        // group. Normal completion has already reaped the child, so id is None.
        signal(&mut lock(&self.child), true);
        let mut state = lock(&self.registry.state);
        state.children.retain(|value| {
            !value.ptr_eq(&Arc::downgrade(&self.child)) && value.strong_count() != 0
        });
    }
}

fn signal(owner: &mut OwnedChild, force: bool) {
    if owner.supervised {
        // Closing the only worker-side writer survives even SIGKILL. The
        // supervisor owns the real command and performs kill/reap itself.
        owner.child.stdin.take();
        return;
    }
    let child = &mut owner.child;
    #[cfg(unix)]
    if let Some(pid) = child
        .id()
        .and_then(|value| i32::try_from(value).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        // This ID comes only from this unreaped Child and the group was created
        // in spawn. Wait/reap is serialized with every signal by the same lock.
        let signal = if force {
            rustix::process::Signal::KILL
        } else {
            rustix::process::Signal::TERM
        };
        let _ = rustix::process::kill_process_group(pid, signal);
        // The original group may still contain descendants after the command
        // moves elsewhere, so successful group signalling does not prove the
        // direct child received it. Signal that unreaped child as well, never
        // its new group (which may contain unrelated processes).
        let _ = rustix::process::kill_process(pid, signal);
    }
    #[cfg(not(unix))]
    {
        let _ = force;
        let _ = child.start_kill();
    }
}

#[cfg(all(test, unix))]
mod tests {
    #[derive(Default)]
    struct LifetimeObserver {
        events: Vec<&'static str>,
        reject_spawn_publication: bool,
        cancel_now: bool,
    }

    impl super::SupervisorObserver for LifetimeObserver {
        fn before_spawn(&mut self, command: &mut super::Command) -> std::io::Result<()> {
            self.events.push("admitted");
            command.env("RUPU_TEST_ADMITTED", "yes");
            Ok(())
        }
        fn spawned(&mut self, supervisor: u32, target: u32) -> std::io::Result<()> {
            assert!(supervisor > 0 && target > 0);
            self.events.push("spawned");
            if self.reject_spawn_publication {
                return Err(std::io::Error::other("fixture publication failure"));
            }
            Ok(())
        }
        fn spawn_failed(&mut self) -> std::io::Result<()> {
            self.events.push("spawn_failed");
            Ok(())
        }
        fn reaped(&mut self, _status: std::process::ExitStatus) -> std::io::Result<()> {
            self.events.push("reaped");
            Ok(())
        }
        fn cancel_requested(&self) -> std::io::Result<bool> {
            Ok(self.cancel_now)
        }
    }

    #[tokio::test]
    async fn supervisor_observer_admits_before_target_and_finishes_after_reap() {
        let mut observer = LifetimeObserver::default();
        let args =
            ["/bin/sh", "-c", "test \"$RUPU_TEST_ADMITTED\" = yes"].map(std::ffi::OsString::from);
        let result = super::supervise_active(args, &mut observer, std::future::pending())
            .await
            .unwrap();
        assert!(result.success());
        assert_eq!(observer.events, ["admitted", "spawned", "reaped"]);
    }

    #[tokio::test]
    async fn supervisor_spawn_failure_is_never_reported_as_reaped_work() {
        let mut observer = LifetimeObserver::default();
        let args = [std::ffi::OsString::from(
            "/definitely-missing-rupu-command-fixture",
        )];
        assert!(
            super::supervise_active(args, &mut observer, std::future::pending())
                .await
                .is_err()
        );
        assert_eq!(observer.events, ["admitted", "spawn_failed"]);
    }

    #[tokio::test]
    async fn supervisor_persistence_failure_after_spawn_kills_and_observes_reap() {
        let mut observer = LifetimeObserver {
            reject_spawn_publication: true,
            ..Default::default()
        };
        let args = ["/bin/sh", "-c", "sleep 30"].map(std::ffi::OsString::from);
        let result = super::supervise_active(args, &mut observer, std::future::pending()).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "fixture publication failure"
        );
        assert_eq!(observer.events, ["admitted", "spawned", "reaped"]);
    }

    #[tokio::test]
    async fn supervisor_closed_lease_records_only_observed_cleanup() {
        let mut observer = LifetimeObserver::default();
        let args = ["/bin/sh", "-c", "sleep 30"].map(std::ffi::OsString::from);
        let result = super::supervise_active(args, &mut observer, async { Ok(()) })
            .await
            .unwrap();
        assert!(!result.success());
        assert_eq!(observer.events, ["admitted", "spawned", "reaped"]);
    }

    #[tokio::test]
    async fn supervisor_exact_cancel_stops_retained_target_before_terminal_observation() {
        let mut observer = LifetimeObserver {
            cancel_now: true,
            ..Default::default()
        };
        let args = ["/bin/sh", "-c", "sleep 30"].map(std::ffi::OsString::from);
        let result = super::supervise_active(args, &mut observer, std::future::pending())
            .await
            .unwrap();
        assert!(!result.success());
        assert_eq!(observer.events, ["admitted", "spawned", "reaped"]);
    }

    use super::*;
    use std::process::Stdio;
    use std::time::Instant;

    fn command(program: &str, args: &[&str]) -> Command {
        let mut value = Command::new(program);
        value
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        value
    }

    async fn stopped(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            // A reparented descendant may briefly remain a zombie until init
            // reaps it; it has stopped executing and cannot retain open pipes.
            let state = std::process::Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "stat="])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&state.stdout);
            if state.trim().is_empty() || state.trim().starts_with('Z') {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "owned process {pid} still executing: {state}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn descendant(registry: &Arc<Registry>) -> (CommandGuard, u32, u32) {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("child-pid");
        // The shell exits before its descendant. Keeping the Child unreaped
        // while output is still inherited is essential to safe group cleanup.
        let mut cmd = command(
            "sh",
            &[
                "-c",
                "sleep 30 & printf '%s' \"$!\" > \"$1\"; exit 0",
                "sh",
                marker.to_str().unwrap(),
            ],
        );
        let child = registry.spawn(&mut cmd).unwrap();
        let leader = lock(&child.child).child.id().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let pid = loop {
            if let Ok(text) = std::fs::read_to_string(&marker) {
                if let Ok(pid) = text.parse::<u32>() {
                    break pid;
                }
            }
            assert!(
                Instant::now() < deadline,
                "child did not publish its own pid"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        (child, leader, pid)
    }

    #[tokio::test]
    async fn stop_kills_the_owned_command_and_fences_later_spawns() {
        let registry = Arc::new(Registry::default());
        let child = registry.spawn(&mut command("sleep", &["30"])).unwrap();
        let pid = lock(&child.child).child.id().unwrap();
        let output = tokio::spawn(child.output());
        let closing = Arc::clone(&registry);
        tokio::task::spawn_blocking(move || closing.stop(Duration::from_millis(30)))
            .await
            .unwrap();
        let output = tokio::time::timeout(Duration::from_secs(3), output)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!output.status.success());
        stopped(pid).await;
        let result = registry.spawn(&mut command("true", &[]));
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Interrupted));
    }

    #[tokio::test]
    async fn stop_reaches_descendant_after_group_leader_exits() {
        let registry = Arc::new(Registry::default());
        let (child, leader, descendant) = descendant(&registry).await;
        let output = tokio::spawn(child.output());
        let closing = Arc::clone(&registry);
        tokio::task::spawn_blocking(move || closing.stop(Duration::from_millis(30)))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), output)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        stopped(leader).await;
        stopped(descendant).await;
    }

    #[test]
    fn moved_group_child_fixture() {
        let Some(marker) = std::env::var_os("RUPU_TEST_MOVED_GROUP_MARKER") else {
            return;
        };
        let parent_group = std::env::var("RUPU_TEST_MOVED_GROUP_TARGET")
            .unwrap()
            .parse::<i32>()
            .unwrap();
        // This descendant retains the original dedicated group. The direct
        // child joins the test parent's existing group, which must never be
        // signalled by production cleanup.
        let mut descendant = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        rustix::process::setpgid(None, rustix::process::Pid::from_raw(parent_group)).unwrap();
        std::fs::write(
            marker,
            format!(
                "{} {}",
                descendant.id(),
                rustix::process::getpgrp().as_raw_pid()
            ),
        )
        .unwrap();
        // Do not exit when the descendant does: that would hide a failure to
        // signal this direct child after successful original-group cleanup.
        std::thread::sleep(Duration::from_secs(30));
        let _ = descendant.kill();
        let _ = descendant.wait();
    }

    #[tokio::test]
    async fn stop_reaches_moved_direct_child_and_original_group_descendant() {
        let registry = Arc::new(Registry::default());
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("moved-group");
        let parent_group = rustix::process::getpgrp().as_raw_pid();
        let executable = std::env::current_exe().unwrap();
        let mut cmd = command(
            executable.to_str().unwrap(),
            &[
                "--exact",
                "command_process::tests::moved_group_child_fixture",
                "--nocapture",
            ],
        );
        cmd.env("RUPU_TEST_MOVED_GROUP_MARKER", &marker)
            .env("RUPU_TEST_MOVED_GROUP_TARGET", parent_group.to_string());
        let child = registry.spawn(&mut cmd).unwrap();
        let leader = lock(&child.child).child.id().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let descendant = loop {
            if let Ok(text) = std::fs::read_to_string(&marker) {
                let fields: Vec<_> = text.split_whitespace().collect();
                if fields.len() == 2 {
                    if let (Ok(pid), Ok(group)) =
                        (fields[0].parse::<u32>(), fields[1].parse::<i32>())
                    {
                        assert_eq!(group, parent_group);
                        assert_ne!(group, leader as i32);
                        break pid;
                    }
                }
            }
            assert!(Instant::now() < deadline, "child did not move its group");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let closing = Arc::clone(&registry);
        tokio::task::spawn_blocking(move || closing.stop(Duration::from_millis(30)))
            .await
            .unwrap();
        // Keep the guard in this future so a failing timeout also cleans up.
        let output = tokio::time::timeout(Duration::from_secs(3), child.output())
            .await
            .expect("moved direct child survived original-group termination")
            .unwrap();
        assert!(!output.status.success());
        stopped(leader).await;
        stopped(descendant).await;
    }

    #[tokio::test]
    async fn timing_out_output_stops_descendants_without_fencing_next_command() {
        let registry = Arc::new(Registry::default());
        let (child, leader, descendant) = descendant(&registry).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(30), child.output())
                .await
                .is_err()
        );
        stopped(leader).await;
        stopped(descendant).await;
        assert!(registry
            .spawn(&mut command("true", &[]))
            .unwrap()
            .output()
            .await
            .unwrap()
            .status
            .success());
    }

    #[tokio::test]
    async fn dropping_execution_future_stops_owned_descendants() {
        let registry = Arc::new(Registry::default());
        let (child, leader, descendant) = descendant(&registry).await;
        let output = tokio::spawn(child.output());
        output.abort();
        assert!(output.await.unwrap_err().is_cancelled());
        stopped(leader).await;
        stopped(descendant).await;
        assert!(lock(&registry.state).children.is_empty());
    }

    #[tokio::test]
    async fn stopping_one_registry_does_not_stop_another_owned_command() {
        let stopped_registry = Arc::new(Registry::default());
        let retained_registry = Arc::new(Registry::default());
        let retained = retained_registry
            .spawn(&mut command("sleep", &["30"]))
            .unwrap();
        stopped_registry.stop(Duration::ZERO);
        assert!(lock(&retained.child).child.try_wait().unwrap().is_none());
        drop(retained);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn cached_uncertainty_survives_reaping_and_cleanup_retry() {
        let registry = Arc::new(Registry::default());
        let child = registry.spawn(&mut command("true", &[])).unwrap();
        lock(&child.child).group_observation_deadline = Some(Instant::now());
        assert!(child.wait().await.unwrap().success());
        let receipt = child.group_observation();
        assert_eq!(
            receipt,
            GroupObservation::Unknown(GroupObservationFailure::DeadlineExceeded)
        );
        assert!(child.kill_and_reap().await.unwrap().success());
        assert_eq!(child.group_observation(), receipt);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn exact_owned_group_observes_redirected_child_terminal() {
        let directory = tempfile::tempdir().unwrap();
        let registry = Arc::new(Registry::default());
        let mut cmd = command(
            "sh",
            &[
                "-c",
                "sleep 10 >/dev/null 2>&1 & echo $! > descendant; exit 7",
            ],
        );
        cmd.current_dir(directory.path());
        let child = registry.spawn(&mut cmd).unwrap();
        let pgid = child.id().unwrap();
        assert_eq!(child.wait().await.unwrap().code(), Some(7));
        let observation = child.group_observation();
        assert!(
            matches!(observation, GroupObservation::Terminal { pgid: observed, .. } if observed == pgid),
            "actual owned group observation: {observation:?}"
        );
        let descendant: u32 = std::fs::read_to_string(directory.path().join("descendant"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        stopped(descendant).await;
    }
}
