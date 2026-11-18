//! Admission for bounded local operations whose entire future is owned here.
//! Dropping a coordinator destroys that future before recording its end. This
//! never completes independent descendants or claims remote effects reversed.
use std::{future::Future, io, pin::Pin, time::Duration};

use crate::managed_work::{self, Context, OwnerStamp};

struct Bounded<F, K> {
    future: Option<Pin<Box<F>>>,
    owner: Option<(Context, OwnerStamp)>,
    outcome: &'static str,
    keepalive: Option<K>,
}

impl<F, K> Drop for Bounded<F, K> {
    fn drop(&mut self) {
        // Field drop order alone is insufficient: publish only after the
        // provider/tool future and its local resources have been destroyed.
        drop(self.future.take());
        if let Some((context, owner)) = self.owner.take() {
            let outcome = if std::thread::panicking() {
                "failed"
            } else {
                self.outcome
            };
            if !already_terminal(&context, &owner) {
                if let Err(error) = context.finish(&owner, outcome) {
                    tracing::warn!(%error, kind = %owner.kind, "bounded local operation ended but ownership remains unresolved");
                }
            }
        }
        drop(self.keepalive.take());
    }
}

fn already_terminal(context: &Context, owner: &OwnerStamp) -> bool {
    context
        .lock_owner(owner)
        .is_ok_and(|guard| guard.state() == managed_work::IntentState::Terminal)
}

/// Retain execution resources until the complete local agent future has been
/// destroyed and its exact existing receipt has been observed. The agent's own
/// cooperative token handles cancellation; no second receipt/watch is added.
pub async fn run_existing<F: Future, K>(
    context: Context,
    owner: OwnerStamp,
    work: F,
    keepalive: K,
) -> F::Output {
    let mut bounded = Bounded {
        future: Some(Box::pin(managed_work::scope(Some(context.clone()), work))),
        owner: Some((context.clone(), owner.clone())),
        outcome: "cancelled",
        keepalive: Some(keepalive),
    };
    let output = bounded
        .future
        .as_mut()
        .expect("bounded execution future exists")
        .await;
    bounded.outcome = "execution_returned";
    drop(bounded.future.take());
    if already_terminal(&context, &owner) {
        bounded.owner = None;
    } else {
        match context.finish_observed(&owner, "execution_returned").await {
            Ok(()) => bounded.owner = None,
            Err(error) => {
                tracing::warn!(%error, kind = %owner.kind, "agent returned but ownership remains unresolved")
            }
        }
    }
    output
}

/// Protect an admitted assembly phase, transferring its lease/monitor to the
/// next phase only after the assembly future is gone. A dropped assembly can
/// no longer enter provider work and records only that exact local receipt.
pub async fn handoff_existing<F: Future, K>(
    context: Context,
    owner: OwnerStamp,
    work: F,
    keepalive: K,
) -> (F::Output, K) {
    let mut bounded = Bounded {
        future: Some(Box::pin(managed_work::scope(Some(context.clone()), work))),
        owner: Some((context, owner)),
        outcome: "cancelled_before_execution",
        keepalive: Some(keepalive),
    };
    let output = bounded
        .future
        .as_mut()
        .expect("bounded assembly future exists")
        .await;
    drop(bounded.future.take());
    bounded.owner = None;
    let retained = bounded
        .keepalive
        .take()
        .expect("assembly retains execution guard");
    (output, retained)
}

/// Track only operations whose complete local future is owned by this wrapper.
/// Work that intentionally launches independent tasks must admit those tasks
/// separately before they can escape this future's lifetime.
pub async fn run_bounded<F: Future>(kind: &str, work: F) -> io::Result<F::Output> {
    run_bounded_with_watch(kind, work, Context::cancellation_watch).await
}

async fn run_bounded_with_watch<F: Future>(
    kind: &str,
    work: F,
    make_watch: impl FnOnce(&Context, &OwnerStamp) -> io::Result<managed_work::CancellationWatch>,
) -> io::Result<F::Output> {
    let admission = Context::current()?
        .map(|parent| parent.begin(kind, &format!("operation_{}", ulid::Ulid::new())))
        .transpose()?;
    let owner = admission
        .as_ref()
        .map(|guard| (guard.context(), guard.stamp().clone()));
    let context = owner.as_ref().map(|(context, _)| context.clone());
    // Own the complete local lifetime immediately after durable admission,
    // before either running-state publication or watch preparation can fail.
    let mut bounded = Bounded {
        future: Some(Box::pin(managed_work::scope(context, work))),
        owner,
        outcome: "cancelled_before_execution",
        keepalive: Some(()),
    };
    if let Some(mut admission) = admission {
        let published = admission.set_running(Some(std::process::id()));
        // Release the journal lock before error unwinding finalizes the receipt.
        drop(admission);
        published?;
    }
    let watch = bounded
        .owner
        .as_ref()
        .map(|(context, owner)| make_watch(context, owner))
        .transpose()?;
    bounded.outcome = "cancelled";
    let cancel = async move {
        let Some(watch) = watch else {
            return std::future::pending::<io::Result<()>>().await;
        };
        loop {
            if watch.is_requested()? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let result = tokio::select! {
        biased;
        requested = cancel => match requested {
            Ok(()) => Err(io::Error::new(io::ErrorKind::Interrupted, "operation cancelled by operator")),
            Err(error) => {
                bounded.outcome = "failed";
                Err(error)
            }
        },
        output = bounded.future.as_mut().expect("bounded operation future exists") => {
            bounded.outcome = "execution_returned";
            Ok(output)
        }
    };
    drop(bounded.future.take());
    if let Some((context, owner)) = &bounded.owner {
        context.finish_observed(owner, bounded.outcome).await?;
    }
    bounded.owner = None;
    result
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    #[tokio::test]
    async fn watch_setup_failure_closes_admission_without_polling_work() {
        let temp = tempfile::tempdir().unwrap();
        let context =
            Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let polled = AtomicBool::new(false);
        let result = managed_work::scope(
            Some(context.clone()),
            run_bounded_with_watch(
                "mcp_call",
                async {
                    polled.store(true, Ordering::SeqCst);
                },
                |_, _| {
                    Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "controlled watch preparation failure",
                    ))
                },
            ),
        )
        .await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert!(!polled.load(Ordering::SeqCst));
        let snapshot = context.snapshot(10).unwrap();
        assert_eq!(snapshot.total_unresolved, 0);
        assert_eq!(snapshot.terminal_count, 1);
    }

    #[tokio::test]
    async fn fenced_operation_never_polls_its_future() {
        let temp = tempfile::tempdir().unwrap();
        let context =
            Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        context.fence().unwrap();
        let polled = AtomicBool::new(false);
        let result = managed_work::scope(
            Some(context.clone()),
            run_bounded("mcp_call", async {
                polled.store(true, Ordering::SeqCst);
            }),
        )
        .await;
        assert!(result.is_err());
        assert!(!polled.load(Ordering::SeqCst));
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 0);
    }

    #[tokio::test]
    async fn task_abort_drops_inner_before_coordinator_and_preserves_descendant() {
        assert_end_order(true).await;
    }

    #[tokio::test]
    async fn cooperative_cancel_ends_only_coordinator_after_child_admission() {
        assert_end_order(false).await;
    }

    async fn assert_end_order(abort: bool) {
        let temp = tempfile::tempdir().unwrap();
        let context =
            Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let observed_order = Arc::new(AtomicBool::new(false));
        struct CheckDrop {
            context: Context,
            observed: Arc<AtomicBool>,
        }
        impl Drop for CheckDrop {
            fn drop(&mut self) {
                let unresolved = self.context.snapshot(10).unwrap().entries;
                self.observed.store(
                    unresolved.iter().any(|e| e.owner.kind == "mcp_call"),
                    Ordering::SeqCst,
                );
            }
        }
        let work_entered = entered.clone();
        let observed = observed_order.clone();
        let running = context.clone();
        let task = tokio::spawn(managed_work::scope(
            Some(context.clone()),
            run_bounded("mcp_call", async move {
                let current = Context::current().unwrap().unwrap();
                let mut child = current
                    .begin("command_process", "child_still_running")
                    .unwrap();
                child.set_running(Some(std::process::id())).unwrap();
                drop(child);
                let _order = CheckDrop {
                    context: running,
                    observed,
                };
                work_entered.store(true, Ordering::SeqCst);
                std::future::pending::<()>().await;
            }),
        ));
        tokio::time::timeout(Duration::from_secs(1), async {
            while !entered.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        if abort {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        } else {
            let owner = context
                .snapshot(10)
                .unwrap()
                .entries
                .into_iter()
                .find(|entry| entry.owner.kind == "mcp_call")
                .unwrap()
                .owner;
            context.request_cancel(&owner).unwrap();
            let error = tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        }
        assert!(observed_order.load(Ordering::SeqCst));
        let snapshot = context.snapshot(10).unwrap();
        assert_eq!(snapshot.total_unresolved, 1);
        assert_eq!(snapshot.entries[0].owner.kind, "command_process");
        assert_eq!(snapshot.terminal_count, 1);
    }
}
