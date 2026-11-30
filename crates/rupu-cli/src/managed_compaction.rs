//! Exact managed cancellation for the offline session-compaction provider call.
//! The process intent stays unresolved until its parent observes process exit.
//! Cancelling this future never rewrites history or signals a worker process.
use std::{future::Future, path::Path, time::Duration};

use rupu_runtime::managed_work::Context;

pub(crate) async fn run<T>(
    session_dir: &Path,
    compaction_id: &str,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let Some(context) = Context::current()? else {
        return work.await;
    };
    let owner = context.owner_stamp()?.ok_or_else(|| {
        anyhow::anyhow!("managed compaction is missing its exact process ownership")
    })?;
    anyhow::ensure!(
        owner.kind == "session_compaction_process" && owner.target == compaction_id,
        "managed compaction process ownership does not match this request"
    );
    let sessions = session_dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("session storage root is missing"))?;
    context.record_storage_root(&owner, "sessions", sessions)?;
    let watch = context.cancellation_watch(&owner)?;
    // Check before polling the provider setup future, so a pre-cancelled
    // compaction cannot spend tokens while waiting for the first timer tick.
    anyhow::ensure!(
        !watch.is_requested()?,
        "compaction cancelled by operator; session history was kept"
    );
    let cancellation = rupu_runtime::session_cancel::TurnCancellation::start(
        session_dir,
        compaction_id,
        std::process::id(),
        rupu_launch::proc::own_start_stamp(),
    )?;
    let managed_cancel = async {
        loop {
            if watch.is_requested()? {
                return Ok::<(), std::io::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::select! {
        biased;
        _ = cancellation.token.cancelled() => {
            anyhow::bail!("compaction cancelled by operator; session history was kept")
        }
        requested = managed_cancel => {
            requested?;
            cancellation.token.cancel();
            anyhow::bail!("compaction cancelled by operator; session history was kept")
        }
        result = work => result,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rupu_runtime::managed_work::{self, OwnerStamp};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    fn owned(root: &Path) -> (Context, OwnerStamp) {
        let context = Context::activate(root, "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let mut guard = context
            .begin("session_compaction_process", "compact_test")
            .unwrap();
        guard.set_running(Some(std::process::id())).unwrap();
        let stamp = guard.stamp().clone();
        let child = guard.context();
        drop(guard);
        (child, stamp)
    }

    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn exact_cancel_drops_pending_provider_without_claiming_process_exit() {
        let temp = tempfile::tempdir().unwrap();
        let (context, owner) = owned(temp.path());
        let dir = temp.path().join("session");
        std::fs::create_dir(&dir).unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let in_work = entered.clone();
        let on_drop = dropped.clone();
        let executing = context.clone();
        let task = tokio::spawn(managed_work::scope(Some(executing), async move {
            run(&dir, "compact_test", async {
                let _drop = Dropped(on_drop);
                in_work.store(true, Ordering::SeqCst);
                std::future::pending::<anyhow::Result<()>>().await
            })
            .await
        }));
        tokio::time::timeout(Duration::from_secs(1), async {
            while !entered.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        context.request_cancel(&owner).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("cancelled by operator"));
        assert!(dropped.load(Ordering::SeqCst));
        // A returned provider future isn't proof that the process has exited.
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
    }

    #[tokio::test]
    async fn wrong_or_pre_cancelled_identity_never_polls_provider() {
        let temp = tempfile::tempdir().unwrap();
        let (context, owner) = owned(temp.path());
        let dir = temp.path().join("session");
        std::fs::create_dir(&dir).unwrap();
        let polled = AtomicBool::new(false);
        managed_work::scope(Some(context.clone()), async {
            assert!(run(&dir, "another_compaction", async {
                polled.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .is_err());
            context.request_cancel(&owner).unwrap();
            assert!(run(&dir, "compact_test", async {
                polled.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .is_err());
        })
        .await;
        assert!(!polled.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn unowned_compaction_preserves_standalone_behavior() {
        let temp = tempfile::tempdir().unwrap();
        let result =
            managed_work::scope(None, run(temp.path(), "external", async { Ok(42) })).await;
        assert_eq!(result.unwrap(), 42);
        assert!(!temp.path().join("cancel-external.owner.json").exists());
    }
}
