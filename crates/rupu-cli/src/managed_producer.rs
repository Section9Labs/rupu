//! Admission for foreground producer work inside a managed control plane.
//!
//! A dropped future never fabricates completion: its intent remains unresolved.
//!
//! Box work before returning each wrapper future. Autoflow ticks compose several
//! producers whose inline state machines otherwise multiply on a normal Tokio
//! worker stack, even when there are no configured jobs to execute. Admission
//! still occurs only when the returned future is first polled.
use std::future::Future;

use rupu_runtime::managed_work::{self, Context, OwnerStamp};

pub(crate) struct AdmittedProducer {
    owner: Option<(Context, OwnerStamp)>,
}

impl AdmittedProducer {
    /// Admit synchronously before a fire-and-forget API acknowledges acceptance.
    /// No filesystem lease remains held when the caller creates its task.
    pub(crate) fn begin(kind: &str) -> anyhow::Result<Self> {
        let Some(parent) = Context::current()? else {
            return Ok(Self { owner: None });
        };
        let target = format!("producer_{}", ulid::Ulid::new());
        let mut admitted = parent.begin(kind, &target)?;
        let stamp = admitted.stamp().clone();
        let context = admitted.context();
        admitted.set_running(Some(std::process::id()))?;
        drop(admitted);
        Ok(Self {
            owner: Some((context, stamp)),
        })
    }

    /// A bounded provider operation can be dropped at an await boundary. This
    /// is deliberately separate from producer loops whose work has detached
    /// descendants: cancellation never fabricates those descendants' endings.
    pub(crate) fn run_cancellable<T>(
        self,
        work: impl Future<Output = anyhow::Result<T>>,
    ) -> impl Future<Output = anyhow::Result<T>> {
        let work = Box::pin(work);
        async move {
            let Some((context, stamp)) = self.owner else {
                return managed_work::scope(None, work).await;
            };
            let watch = context.cancellation_watch(&stamp)?;
            let cancelled = async {
                loop {
                    if watch.is_requested()? {
                        return Ok::<(), std::io::Error>(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            };
            let (result, outcome) = managed_work::scope(Some(context.clone()), async move {
            tokio::select! {
                biased;
                requested = cancelled => {
                    match requested {
                        Ok(()) => (Err(anyhow::anyhow!("operation cancelled by operator")), "cancelled"),
                        Err(error) => (Err(error.into()), "failed"),
                    }
                }
                result = work => {
                    let outcome = if result.is_ok() { "execution_returned" } else { "failed" };
                    (result, outcome)
                }
            }
        }).await;
            // The scoped provider future has been dropped before publishing a
            // terminal outcome. An abandoned wrapper never reaches this point.
            context.finish_observed(&stamp, outcome).await?;
            result
        }
    }

    pub(crate) fn run<T>(
        self,
        work: impl Future<Output = anyhow::Result<T>>,
    ) -> impl Future<Output = anyhow::Result<T>> {
        let work = Box::pin(work);
        async move {
            let context = self.owner.as_ref().map(|(context, _)| context.clone());
            let result = managed_work::scope(context, work).await;
            if let Some((context, stamp)) = self.owner {
                // A return is a fact about this producer, not its descendants.
                context
                    .finish_observed(
                        &stamp,
                        if result.is_ok() {
                            "execution_returned"
                        } else {
                            "failed"
                        },
                    )
                    .await?;
            }
            result
        }
    }
}

/// Admit before polling `work` and explicitly carry Some/None into descendants.
pub(crate) fn run<'a, T: 'a>(
    kind: &'a str,
    work: impl Future<Output = anyhow::Result<T>> + 'a,
) -> impl Future<Output = anyhow::Result<T>> + 'a {
    let work = Box::pin(work);
    async move { AdmittedProducer::begin(kind)?.run(work).await }
}

pub(crate) fn run_cancellable<'a, T: 'a>(
    kind: &'a str,
    work: impl Future<Output = anyhow::Result<T>> + 'a,
) -> impl Future<Output = anyhow::Result<T>> + 'a {
    let work = Box::pin(work);
    async move { AdmittedProducer::begin(kind)?.run_cancellable(work).await }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    fn context(root: &std::path::Path) -> Context {
        Context::activate(root, "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap()
    }

    #[tokio::test]
    async fn fenced_producer_is_refused_before_work_is_polled() {
        let temp = tempfile::tempdir().unwrap();
        let context = context(temp.path());
        context.fence().unwrap();
        let polled = AtomicBool::new(false);
        let result = managed_work::scope(
            Some(context.clone()),
            run("cron_tick", async {
                polled.store(true, Ordering::SeqCst);
                Ok(())
            }),
        )
        .await;
        assert!(result.is_err());
        assert!(!polled.load(Ordering::SeqCst));
        assert_eq!(context.snapshot(100).unwrap().total_unresolved, 0);
    }

    #[tokio::test]
    async fn accepted_background_work_keeps_its_exact_parent_scope() {
        let temp = tempfile::tempdir().unwrap();
        let context = context(temp.path());
        let admitted = managed_work::scope(Some(context.clone()), async {
            AdmittedProducer::begin("cron_request").unwrap()
        })
        .await;
        assert_eq!(context.snapshot(100).unwrap().total_unresolved, 1);
        let target = admitted.owner.as_ref().unwrap().1.intent_id.clone();
        let observed =
            tokio::spawn(admitted.run(async { Ok(Context::current()?.unwrap().parent_intent) }))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(observed.as_deref(), Some(target.as_str()));
        assert_eq!(context.snapshot(100).unwrap().total_unresolved, 0);
    }

    #[tokio::test]
    async fn exact_generation_cancel_drops_provider_then_records_terminal() {
        let temp = tempfile::tempdir().unwrap();
        let context = context(temp.path());
        let admitted = managed_work::scope(Some(context.clone()), async {
            AdmittedProducer::begin("definition_generation").unwrap()
        })
        .await;
        let owner = admitted.owner.as_ref().unwrap().1.clone();
        let entered = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        struct OnDrop(Arc<AtomicBool>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let in_work = entered.clone();
        let on_drop = dropped.clone();
        let task = tokio::spawn(admitted.run_cancellable(async move {
            let _drop = OnDrop(on_drop);
            in_work.store(true, Ordering::SeqCst);
            std::future::pending::<anyhow::Result<()>>().await
        }));
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !entered.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        context.request_cancel(&owner).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("cancelled by operator"));
        assert!(dropped.load(Ordering::SeqCst));
        let snapshot = context.snapshot(100).unwrap();
        assert_eq!(snapshot.total_unresolved, 0);
        assert_eq!(snapshot.terminal_count, 1);
    }

    #[tokio::test]
    async fn dropped_running_producer_remains_unresolved() {
        let temp = tempfile::tempdir().unwrap();
        let context = context(temp.path());
        let admitted = managed_work::scope(Some(context.clone()), async {
            AdmittedProducer::begin("autoflow_tick").unwrap()
        })
        .await;
        let entered = Arc::new(AtomicBool::new(false));
        let work_entered = entered.clone();
        let task = tokio::spawn(admitted.run(async move {
            work_entered.store(true, Ordering::SeqCst);
            std::future::pending::<anyhow::Result<()>>().await
        }));
        while !entered.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(context.snapshot(100).unwrap().total_unresolved, 1);
    }
}
