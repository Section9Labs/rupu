//! Durable command lifetime belongs to the private supervisor, not to the
//! inference future that may return while command cleanup is still running.
use rupu_runtime::managed_work::{Context, OwnerGuard, OwnerStamp};
use rupu_tools::command_process::SupervisorObserver;
use std::{ffi::OsString, io, process::ExitStatus};
use tokio::process::Command;

pub async fn supervise(args: impl IntoIterator<Item = OsString>) -> io::Result<ExitStatus> {
    // The original per-invocation handoff is validated against its journal.
    // Parsing it records nothing; an already-closed control lease creates no
    // command intent and starts no target.
    let mut observer = ManagedObserver::new(Context::from_environment()?);
    rupu_tools::command_process::supervise_with_observer(args, &mut observer).await
}

struct ManagedObserver {
    parent: Option<Context>,
    owner: Option<(Context, OwnerStamp)>,
    admission: Option<OwnerGuard>,
    cancellation: Option<rupu_runtime::managed_work::CancellationWatch>,
}

impl ManagedObserver {
    fn new(parent: Option<Context>) -> Self {
        Self {
            parent,
            owner: None,
            admission: None,
            cancellation: None,
        }
    }

    fn finish(&mut self, outcome: &str) -> io::Result<()> {
        // Keep a failed publication guard so a later confirmed reap can still
        // persist its fact without first forgetting the admission receipt.
        if let Some(guard) = self.admission.as_mut() {
            guard.terminal(outcome)?;
            self.admission.take();
            return Ok(());
        }
        if let Some((context, stamp)) = &self.owner {
            context.finish(stamp, outcome)?;
        }
        Ok(())
    }
}

impl SupervisorObserver for ManagedObserver {
    fn before_spawn(&mut self, command: &mut Command) -> io::Result<()> {
        let Some(parent) = &self.parent else {
            return Ok(());
        };
        if self.owner.is_some() || self.admission.is_some() {
            return Err(io::Error::other(
                "command supervision cannot reuse an admission",
            ));
        }
        // No raw command, argv, environment, or prompt enters the journal.
        let target = format!("cmd_{}", ulid::Ulid::new());
        let guard = parent.begin("command_supervisor", &target)?;
        let context = guard.context();
        self.owner = Some((context.clone(), guard.stamp().clone()));
        self.admission = Some(guard);
        self.admission
            .as_mut()
            .unwrap()
            .record_storage_root("workspace", &std::env::current_dir()?)?;
        command.envs(context.child_env()?);
        command.env("RUPU_HOME", &context.global_dir);
        self.cancellation = Some(context.cancellation_watch(&self.owner.as_ref().unwrap().1)?);
        Ok(())
    }

    fn spawned(&mut self, supervisor_pid: u32, target_pid: u32) -> io::Result<()> {
        if let Some(guard) = self.admission.as_mut() {
            guard.set_running_supervised(target_pid, supervisor_pid)?;
            self.admission.take();
        }
        Ok(())
    }

    fn spawn_failed(&mut self) -> io::Result<()> {
        self.finish("spawn_failed")
    }

    fn reaped(&mut self, _status: ExitStatus) -> io::Result<()> {
        // Successful/nonzero/signal exits all mean the observed process is no
        // longer executing. This makes no claim about command success or its
        // independently recorded detached descendants.
        self.finish("execution_returned")
    }

    fn cancel_requested(&self) -> io::Result<bool> {
        self.cancellation
            .as_ref()
            .map(|watch| watch.is_requested())
            .transpose()
            .map(|value| value.unwrap_or(false))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn admission_is_live_until_supervisor_observes_reap() {
        let temp = tempfile::tempdir().unwrap();
        let context =
            Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let mut observer = ManagedObserver::new(Some(context.clone()));
        let mut command = Command::new("/bin/sh");
        observer.before_spawn(&mut command).unwrap();
        let stamp = observer.owner.as_ref().unwrap().1.clone();
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
        observer
            .spawned(std::process::id(), std::process::id() + 1)
            .unwrap();
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
        observer.reaped(ExitStatus::from_raw(0)).unwrap();
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 0);
        assert_eq!(context.lock_owner(&stamp).unwrap().stamp(), &stamp);
    }

    #[test]
    fn dropped_observer_cannot_fabricate_command_completion() {
        let temp = tempfile::tempdir().unwrap();
        let context =
            Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let mut observer = ManagedObserver::new(Some(context.clone()));
        observer.before_spawn(&mut Command::new("/bin/sh")).unwrap();
        observer
            .spawned(std::process::id(), std::process::id() + 1)
            .unwrap();
        drop(observer);
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
    }

    #[test]
    fn unowned_supervisor_neither_creates_nor_injects_managed_authority() {
        let mut observer = ManagedObserver::new(None);
        let mut command = Command::new("/bin/sh");
        observer.before_spawn(&mut command).unwrap();
        observer
            .spawned(std::process::id(), std::process::id() + 1)
            .unwrap();
        observer.reaped(ExitStatus::from_raw(0)).unwrap();
        assert!(observer.owner.is_none());
        assert!(command.as_std().get_envs().next().is_none());
    }

    #[test]
    fn fenced_supervisor_refuses_before_any_target_or_intent_is_started() {
        let temp = tempfile::tempdir().unwrap();
        let context =
            Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        context.fence().unwrap();
        let mut observer = ManagedObserver::new(Some(context.clone()));
        assert!(observer.before_spawn(&mut Command::new("/bin/sh")).is_err());
        assert!(observer.owner.is_none());
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 0);
    }

    #[test]
    fn nested_rupu_receives_the_command_receipt_not_its_parent_agent_stamp() {
        let temp = tempfile::tempdir().unwrap();
        let context =
            Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let parent = context.begin("agent_run", "run_agent").unwrap();
        let parent_context = parent.context();
        drop(parent);
        let mut observer = ManagedObserver::new(Some(parent_context.clone()));
        let mut command = Command::new("/bin/sh");
        observer.before_spawn(&mut command).unwrap();
        let handoff = command
            .as_std()
            .get_envs()
            .find_map(|(name, value)| {
                (name == rupu_runtime::managed_work::MANAGED_CONTEXT_ENV)
                    .then_some(value)
                    .flatten()
            })
            .unwrap();
        let child: Context = serde_json::from_str(handoff.to_str().unwrap()).unwrap();
        assert_ne!(child.parent_intent, parent_context.parent_intent);
        assert_eq!(
            child.parent_intent.as_deref(),
            Some(observer.owner.as_ref().unwrap().1.intent_id.as_str())
        );
        assert_eq!(
            observer.owner.as_ref().unwrap().1.parent_intent,
            parent_context.parent_intent
        );
        observer.spawn_failed().unwrap();
    }

    #[test]
    fn command_watch_survives_parent_return_and_observes_its_exact_cancellation() {
        let temp = tempfile::tempdir().unwrap();
        let context =
            Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let parent = context.begin("agent_run", "run_agent").unwrap();
        let parent_owner = parent.stamp().clone();
        let parent_context = parent.context();
        drop(parent);
        let mut observer = ManagedObserver::new(Some(parent_context));
        observer.before_spawn(&mut Command::new("/bin/sh")).unwrap();
        observer
            .spawned(std::process::id(), std::process::id() + 1)
            .unwrap();
        context.finish(&parent_owner, "execution_returned").unwrap();
        assert!(!observer.cancel_requested().unwrap());
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
        context.request_cancel(&parent_owner).unwrap();
        assert!(observer.cancel_requested().unwrap());
        observer.reaped(ExitStatus::from_raw(9)).unwrap();
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 0);
    }
}
